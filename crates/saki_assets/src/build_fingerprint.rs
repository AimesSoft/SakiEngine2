//! 运行时二进制构建指纹（`SAKI_RUNTIME_STAMP_V1`）的格式化、流式扫描与比对。
//!
//! 纯 Rust 零外部依赖实现，供 `saki_cli` 等工具校验桌面/Web 运行时模板是否与当前引擎源码一致。

use std::fs::File;
use std::hint::black_box;
use std::io::{self, Read};
use std::path::Path;

/// 将前缀拆成两段并在尾部保留 NUL 哨兵，运行时再去掉哨兵拼接，
/// 彻底避免链接器将两个 `.rodata` 字面量紧邻排布而在 `saki_cli` 二进制里拼出完整魔数。
const STAMP_PREFIX_A_WITH_NUL: &[u8] = b"SAKI_RUNTIME_\0";
const STAMP_PREFIX_B_WITH_NUL: &[u8] = b"STAMP_V1{\0";
const STAMP_PREFIX_A_LEN: usize = STAMP_PREFIX_A_WITH_NUL.len() - 1;
const STAMP_PREFIX_B_LEN: usize = STAMP_PREFIX_B_WITH_NUL.len() - 1;
const STAMP_PREFIX_LEN: usize = STAMP_PREFIX_A_LEN + STAMP_PREFIX_B_LEN;

/// 印记正文（`{` 与 `}` 之间）最大字节数，确保总长度不超过流式重叠窗口（256 B）。
const MAX_STAMP_BODY_LEN: usize = 224;
const STREAM_CHUNK_SIZE: usize = 1024 * 1024;
const STREAM_OVERLAP_SIZE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeBuildStamp {
    pub ver: String,
    pub src: String,
    pub git: String,
}

impl RuntimeBuildStamp {
    /// 比较运行时版本与引擎源码哈希（`git` 仅用于日志展示，不参与相等判定）。
    pub fn matches(&self, expected_ver: &str, expected_src: &str) -> bool {
        self.ver == expected_ver && self.src == expected_src
    }

    pub fn format_stamp(&self) -> String {
        format_runtime_stamp(&self.ver, &self.src, &self.git)
    }

    pub fn summary(&self) -> String {
        format!("ver={} | src={} | git={}", self.ver, self.src, self.git)
    }
}

fn build_prefix_bytes() -> [u8; STAMP_PREFIX_LEN] {
    let mut prefix = [0u8; STAMP_PREFIX_LEN];
    let a = black_box(&STAMP_PREFIX_A_WITH_NUL[..STAMP_PREFIX_A_LEN]);
    let b = black_box(&STAMP_PREFIX_B_WITH_NUL[..STAMP_PREFIX_B_LEN]);
    prefix[..STAMP_PREFIX_A_LEN].copy_from_slice(a);
    prefix[STAMP_PREFIX_A_LEN..].copy_from_slice(b);
    prefix
}

/// 构造标准印记字符串：`SAKI_RUNTIME_STAMP_V1{ver=<ver>;src=<src>;git=<git>}`。
pub fn format_runtime_stamp(ver: &str, src: &str, git: &str) -> String {
    let prefix = build_prefix_bytes();
    let prefix_str = std::str::from_utf8(&prefix).unwrap_or_default();
    let mut out = String::with_capacity(prefix.len() + 24 + ver.len() + src.len() + git.len());
    out.push_str(prefix_str);
    out.push_str("ver=");
    out.push_str(ver);
    out.push_str(";src=");
    out.push_str(src);
    out.push_str(";git=");
    out.push_str(git);
    out.push('}');
    out
}

fn is_valid_field_value(v: &str) -> bool {
    !v.is_empty()
        && v.bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b';' | b'{' | b'}' | b'='))
}

fn parse_stamp_body(body: &str) -> Option<RuntimeBuildStamp> {
    let mut ver: Option<&str> = None;
    let mut src: Option<&str> = None;
    let mut git: Option<&str> = None;

    for pair in body.split(';') {
        let (k, v) = pair.split_once('=')?;
        if !is_valid_field_value(v) {
            return None;
        }
        match k {
            "ver" if ver.is_none() => ver = Some(v),
            "src" if src.is_none() => src = Some(v),
            "git" if git.is_none() => git = Some(v),
            _ => return None,
        }
    }

    Some(RuntimeBuildStamp {
        ver: ver?.to_string(),
        src: src?.to_string(),
        git: git?.to_string(),
    })
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    let first = needle[0];
    let mut i = 0usize;
    let last_start = haystack.len() - needle.len();
    while i <= last_start {
        if let Some(rel) = haystack[i..=last_start].iter().position(|&b| b == first) {
            let pos = i + rel;
            if &haystack[pos..pos + needle.len()] == needle {
                return Some(pos);
            }
            i = pos + 1;
        } else {
            break;
        }
    }
    None
}

/// 从内存字节切片中扫描首个合法的 `RuntimeBuildStamp`。
pub fn extract_runtime_stamp_from_bytes(bytes: &[u8]) -> Option<RuntimeBuildStamp> {
    let prefix = build_prefix_bytes();
    let mut cursor = 0usize;
    while cursor + prefix.len() < bytes.len() {
        let Some(rel) = find_subslice(&bytes[cursor..], &prefix) else {
            break;
        };
        let body_start = cursor + rel + prefix.len();
        let search_end = (body_start + MAX_STAMP_BODY_LEN).min(bytes.len());
        if let Some(close_rel) = bytes[body_start..search_end].iter().position(|&b| b == b'}') {
            if let Ok(body_str) = std::str::from_utf8(&bytes[body_start..body_start + close_rel]) {
                if let Some(stamp) = parse_stamp_body(body_str) {
                    return Some(stamp);
                }
            }
        }
        cursor = cursor + rel + 1;
    }
    None
}

/// 以 1 MiB 流式分块 + 256 B 重叠窗口扫描二进制文件，提取内嵌的 `RuntimeBuildStamp`。
pub fn extract_runtime_stamp_from_file(path: &Path) -> io::Result<Option<RuntimeBuildStamp>> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; STREAM_OVERLAP_SIZE + STREAM_CHUNK_SIZE];
    let mut carry = 0usize;

    loop {
        let n = file.read(&mut buf[carry..carry + STREAM_CHUNK_SIZE])?;
        if n == 0 {
            break;
        }
        let valid_len = carry + n;
        if let Some(stamp) = extract_runtime_stamp_from_bytes(&buf[..valid_len]) {
            return Ok(Some(stamp));
        }
        let keep = valid_len.min(STREAM_OVERLAP_SIZE);
        buf.copy_within(valid_len - keep..valid_len, 0);
        carry = keep;
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn format_and_extract_stamp_from_bytes() {
        let stamp_str = format_runtime_stamp("0.1.1", "0123456789abcdef", "abc123def456-dirty");
        assert!(stamp_str.ends_with('}'));
        assert!(stamp_str.contains("ver=0.1.1;src=0123456789abcdef;git=abc123def456-dirty"));

        let mut blob = Vec::new();
        blob.extend_from_slice(b"\x00\xffFAKE_ELF_HEADER");
        // 前面放置一个残缺前缀，验证扫描器不会卡死在非法片段上
        blob.extend_from_slice(&build_prefix_bytes());
        blob.extend_from_slice(b"corrupted_without_close_brace_and_fields");
        blob.extend_from_slice(b"PADDING");
        blob.extend_from_slice(stamp_str.as_bytes());
        blob.extend_from_slice(b"\x00TAIL");

        let parsed = extract_runtime_stamp_from_bytes(&blob).expect("should parse valid stamp");
        assert_eq!(parsed.ver, "0.1.1");
        assert_eq!(parsed.src, "0123456789abcdef");
        assert_eq!(parsed.git, "abc123def456-dirty");
        assert!(parsed.matches("0.1.1", "0123456789abcdef"));
        assert!(!parsed.matches("0.1.2", "0123456789abcdef"));
        assert!(!parsed.matches("0.1.1", "fedcba9876543210"));
    }

    #[test]
    fn extract_runtime_stamp_from_file_crosses_1mib_chunk_boundary() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "saki_assets_stamp_boundary_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let stamp_str = format_runtime_stamp("0.1.1", "a1b2c3d4e5f60718", "123456789abc");
        let file_path = tmp_dir.join("cross_boundary.bin");
        {
            let mut f = File::create(&file_path).unwrap();
            // 精确让印记跨越 1 MiB 边界：前段在 [1 MiB - 18, 1 MiB)，后段在 [1 MiB, ...)
            let prefix_pad = vec![0x5Au8; STREAM_CHUNK_SIZE - 18];
            f.write_all(&prefix_pad).unwrap();
            f.write_all(stamp_str.as_bytes()).unwrap();
            let tail_pad = vec![0xA5u8; 4096];
            f.write_all(&tail_pad).unwrap();
        }

        let parsed = extract_runtime_stamp_from_file(&file_path)
            .expect("io ok")
            .expect("should find stamp across 1 MiB boundary");
        assert_eq!(parsed.ver, "0.1.1");
        assert_eq!(parsed.src, "a1b2c3d4e5f60718");
        assert_eq!(parsed.git, "123456789abc");

        // 无印记大文件应返回 Ok(None)
        let empty_path = tmp_dir.join("no_stamp.bin");
        fs::write(&empty_path, vec![0x11u8; STREAM_CHUNK_SIZE + 8192]).unwrap();
        assert_eq!(
            extract_runtime_stamp_from_file(&empty_path).expect("io ok"),
            None
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
