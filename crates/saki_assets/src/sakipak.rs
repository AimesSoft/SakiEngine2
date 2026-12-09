//! 统一二进制资源封包格式 `SAKIPAK2`（`.sakipak`）读写实现。
//!
//! 二进制布局（全小端序）：
//! - Header (48 bytes):
//!   - `[0..8]`   Magic: `b"SAKIPAK2"`
//!   - `[8..12]`  Version: `u32` (= 1)
//!   - `[12..16]` Flags: `u32` (bit0 = XOR 混淆启用, bit1 = 索引表使用 zlib 压缩)
//!   - `[16..24]` XorKey: `u64`
//!   - `[24..32]` IndexOffset: `u64`
//!   - `[32..40]` IndexLen: `u64`
//!   - `[40..44]` EntryCount: `u32`
//!   - `[44..48]` Reserved: `u32` (= 0)
//! - Data Region (`[48..IndexOffset]`):
//!   - 连续存放每个条目的原始/压缩/混淆字节负载，支持 O(1) 随机 `seek` 读取。
//! - Index Region (`[IndexOffset..IndexOffset+IndexLen]`):
//!   - 按需 zlib + XOR 处理后的条目索引表：
//!     每条：`path_len(u32) + path_utf8 + offset(u64) + stored_len(u64) + raw_len(u64) + compression(u8) + entry_flags(u8) + reserved(u16)`。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;

use crate::{AssetError, Result, normalize_asset_path};

pub const SAKIPAK_MAGIC: &[u8; 8] = b"SAKIPAK2";
pub const SAKIPAK_VERSION: u32 = 1;
const HEADER_SIZE: usize = 48;

const FLAG_XOR: u32 = 1 << 0;
const FLAG_INDEX_ZLIB: u32 = 1 << 1;

const COMP_STORED: u8 = 0;
const COMP_ZLIB: u8 = 1;

const ENTRY_FLAG_XOR: u8 = 1 << 0;

const INDEX_XOR_SALT: u64 = 0xA5A5_5A5A_1357_2468;
pub const DEFAULT_SAKIPAK_XOR_KEY: u64 = 0x5341_4B49_454E_4732; // "SAKIENG2"

#[derive(Debug, Clone)]
pub struct SakipakOptions {
    /// 对可压缩文件（脚本、JSON、字体、未压缩素材等）启用 zlib 压缩。
    pub compress: bool,
    /// 对索引与负载启用轻量确定性 XOR 混淆。
    pub obfuscate: bool,
    /// XOR 混淆密钥（仅在 `obfuscate == true` 时生效）。
    pub xor_key: u64,
}

impl Default for SakipakOptions {
    fn default() -> Self {
        Self {
            compress: true,
            obfuscate: true,
            xor_key: DEFAULT_SAKIPAK_XOR_KEY,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SakipakStats {
    pub file_count: usize,
    pub raw_bytes: u64,
    pub stored_bytes: u64,
    pub pak_size: u64,
}

#[derive(Debug, Clone)]
pub struct SakipakEntryMeta {
    pub offset: u64,
    pub stored_len: u64,
    pub raw_len: u64,
    pub compression: u8,
    pub entry_flags: u8,
}

/// 轻量高速流式 XOR 混淆（与自身异或即还原）。
fn xor_transform_in_place(data: &mut [u8], key: u64, salt: u64) {
    if key == 0 || data.is_empty() {
        return;
    }
    let mut state = key ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if state == 0 {
        state = 0xD1B5_4A32_D192_ED03;
    }
    let mut chunks = data.chunks_exact_mut(8);
    for chunk in &mut chunks {
        state = splitmix64_next(state);
        let mask = state.to_le_bytes();
        for i in 0..8 {
            chunk[i] ^= mask[i];
        }
    }
    let rem = chunks.into_remainder();
    if !rem.is_empty() {
        state = splitmix64_next(state);
        let mask = state.to_le_bytes();
        for (i, b) in rem.iter_mut().enumerate() {
            *b ^= mask[i];
        }
    }
}

#[inline]
fn splitmix64_next(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn should_compress_path(logical_path: &str) -> bool {
    let ext = Path::new(logical_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(
        ext.as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "gif"
            | "ogg"
            | "mp3"
            | "opus"
            | "aac"
            | "flac"
            | "m4a"
            | "webm"
            | "mp4"
            | "mkv"
            | "mov"
            | "zip"
            | "rpa"
            | "sakipak"
            | "sakibc"
            | "sakiui"
            | "woff2"
    )
}

/// 流式 `.sakipak` 写入器（避免把所有素材先拷贝进临时目录，直接边读边封包）。
pub struct SakipakWriter {
    writer: BufWriter<File>,
    opts: SakipakOptions,
    current_offset: u64,
    entries: Vec<(String, SakipakEntryMeta)>,
    seen: HashSet<String>,
    raw_bytes: u64,
    stored_bytes: u64,
}

impl SakipakWriter {
    pub fn create(out_pak: &Path, opts: SakipakOptions) -> Result<Self> {
        if let Some(parent) = out_pak.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(out_pak)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        writer.write_all(&[0u8; HEADER_SIZE])?;
        Ok(Self {
            writer,
            opts,
            current_offset: HEADER_SIZE as u64,
            entries: Vec::new(),
            seen: HashSet::new(),
            raw_bytes: 0,
            stored_bytes: 0,
        })
    }

    pub fn contains(&self, logical_path: &str) -> bool {
        normalize_asset_path(logical_path)
            .map(|norm| self.seen.contains(&norm))
            .unwrap_or(false)
    }

    /// 写入内存字节条目；若逻辑路径已存在则跳过并返回 `Ok(false)`（实现高优先级源覆盖低优先级源）。
    pub fn add_bytes(&mut self, logical_path: &str, raw_data: &[u8]) -> Result<bool> {
        let norm = normalize_asset_path(logical_path)?;
        if norm.is_empty() || !self.seen.insert(norm.clone()) {
            return Ok(false);
        }

        let raw_len = raw_data.len() as u64;
        let mut compression = COMP_STORED;
        let mut payload: Vec<u8> = if self.opts.compress
            && raw_data.len() >= 64
            && should_compress_path(&norm)
        {
            let mut enc = ZlibEncoder::new(Vec::with_capacity(raw_data.len() / 2), Compression::fast());
            enc.write_all(raw_data)?;
            let compressed = enc.finish()?;
            if compressed.len() + 16 < raw_data.len() {
                compression = COMP_ZLIB;
                compressed
            } else {
                raw_data.to_vec()
            }
        } else {
            raw_data.to_vec()
        };

        let offset = self.current_offset;
        let mut entry_flags = 0u8;
        if self.opts.obfuscate && self.opts.xor_key != 0 {
            xor_transform_in_place(&mut payload, self.opts.xor_key, offset);
            entry_flags |= ENTRY_FLAG_XOR;
        }

        self.writer.write_all(&payload)?;
        let stored_len = payload.len() as u64;
        self.current_offset += stored_len;
        self.raw_bytes += raw_len;
        self.stored_bytes += stored_len;

        self.entries.push((
            norm,
            SakipakEntryMeta {
                offset,
                stored_len,
                raw_len,
                compression,
                entry_flags,
            },
        ));
        Ok(true)
    }

    /// 写入磁盘文件条目。
    pub fn add_file(&mut self, logical_path: &str, disk_path: &Path) -> Result<bool> {
        let norm = normalize_asset_path(logical_path)?;
        if norm.is_empty() || self.seen.contains(&norm) {
            return Ok(false);
        }
        let data = fs::read(disk_path)?;
        self.add_bytes(&norm, &data)
    }

    /// 落盘索引表并回写文件头，返回打包统计。
    pub fn finish(mut self) -> Result<SakipakStats> {
        let index_offset = self.current_offset;
        let mut raw_index = Vec::with_capacity(self.entries.len() * 64);
        for (path, meta) in &self.entries {
            let pb = path.as_bytes();
            raw_index.extend_from_slice(&(pb.len() as u32).to_le_bytes());
            raw_index.extend_from_slice(pb);
            raw_index.extend_from_slice(&meta.offset.to_le_bytes());
            raw_index.extend_from_slice(&meta.stored_len.to_le_bytes());
            raw_index.extend_from_slice(&meta.raw_len.to_le_bytes());
            raw_index.push(meta.compression);
            raw_index.push(meta.entry_flags);
            raw_index.extend_from_slice(&0u16.to_le_bytes());
        }

        let mut flags = 0u32;
        let mut index_bytes = if self.opts.compress && !raw_index.is_empty() {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&raw_index)?;
            let comp = enc.finish()?;
            if comp.len() < raw_index.len() {
                flags |= FLAG_INDEX_ZLIB;
                comp
            } else {
                raw_index
            }
        } else {
            raw_index
        };

        let xor_key = if self.opts.obfuscate && self.opts.xor_key != 0 {
            flags |= FLAG_XOR;
            xor_transform_in_place(&mut index_bytes, self.opts.xor_key, INDEX_XOR_SALT);
            self.opts.xor_key
        } else {
            0
        };

        self.writer.write_all(&index_bytes)?;
        let index_len = index_bytes.len() as u64;
        let pak_size = index_offset + index_len;

        let mut header = [0u8; HEADER_SIZE];
        header[0..8].copy_from_slice(SAKIPAK_MAGIC);
        header[8..12].copy_from_slice(&SAKIPAK_VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&flags.to_le_bytes());
        header[16..24].copy_from_slice(&xor_key.to_le_bytes());
        header[24..32].copy_from_slice(&index_offset.to_le_bytes());
        header[32..40].copy_from_slice(&index_len.to_le_bytes());
        header[40..44].copy_from_slice(&(self.entries.len() as u32).to_le_bytes());
        header[44..48].copy_from_slice(&0u32.to_le_bytes());

        self.writer.flush()?;
        let mut file = self
            .writer
            .into_inner()
            .map_err(|e| AssetError::Io(e.into_error()))?;
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.flush()?;

        Ok(SakipakStats {
            file_count: self.entries.len(),
            raw_bytes: self.raw_bytes,
            stored_bytes: self.stored_bytes,
            pak_size,
        })
    }
}

/// 将整个目录递归打包为 `.sakipak` 归档（自动跳过隐藏文件如 `.DS_Store`）。
pub fn pack_directory_to_sakipak(
    src_dir: &Path,
    out_pak: &Path,
    opts: &SakipakOptions,
) -> Result<SakipakStats> {
    if !src_dir.is_dir() {
        return Err(AssetError::NotFound(src_dir.display().to_string()));
    }
    let mut rel_files = BTreeMap::<String, PathBuf>::new();
    collect_dir_files(src_dir, src_dir, &mut rel_files);
    let mut writer = SakipakWriter::create(out_pak, opts.clone())?;
    for (rel, full) in rel_files {
        writer.add_file(&rel, &full)?;
    }
    writer.finish()
}

fn collect_dir_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            collect_dir_files(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let s = rel.to_string_lossy().replace('\\', "/");
                out.insert(s, path);
            }
        }
    }
}

/// 只读 `.sakipak` 归档索引句柄（磁盘按需随机 `seek` 读取）。
#[derive(Debug, Clone)]
pub struct SakipakArchive {
    pub path: PathBuf,
    pub xor_key: u64,
    pub entries: HashMap<String, SakipakEntryMeta>,
    /// ASCII 小写逻辑路径 -> 归档内规范键（用于消除 macOS/Windows 与 `.sakipak`/Linux 大小写分叉）。
    pub(crate) entries_lower: HashMap<String, String>,
}

/// 内存驻留只读 `.sakipak` 归档（面向 Web/WASM 分块下载后的零磁盘 IO 访问）。
#[derive(Debug, Clone)]
pub struct SakipakMemArchive {
    pub data: std::sync::Arc<Vec<u8>>,
    pub xor_key: u64,
    pub entries: HashMap<String, SakipakEntryMeta>,
    /// ASCII 小写逻辑路径 -> 归档内规范键（用于大小写不敏感回退查询）。
    pub(crate) entries_lower: HashMap<String, String>,
}

fn parse_sakipak_header(
    header: &[u8; HEADER_SIZE],
    label: &str,
) -> Result<(u32, u64, u64, u64, usize)> {
    if &header[0..8] != SAKIPAK_MAGIC {
        return Err(AssetError::Archive(format!("无效的 sakipak 魔数: {label}")));
    }
    let version = u32::from_le_bytes(header[8..12].try_into().unwrap());
    if version != SAKIPAK_VERSION {
        return Err(AssetError::Archive(format!(
            "不支持的 sakipak 版本 {version}: {label}"
        )));
    }
    let flags = u32::from_le_bytes(header[12..16].try_into().unwrap());
    let xor_key = u64::from_le_bytes(header[16..24].try_into().unwrap());
    let index_offset = u64::from_le_bytes(header[24..32].try_into().unwrap());
    let index_len = u64::from_le_bytes(header[32..40].try_into().unwrap());
    let entry_count = u32::from_le_bytes(header[40..44].try_into().unwrap()) as usize;
    Ok((flags, xor_key, index_offset, index_len, entry_count))
}

fn decode_sakipak_index(
    mut index_buf: Vec<u8>,
    flags: u32,
    xor_key: u64,
    entry_count: usize,
    label: &str,
) -> Result<(HashMap<String, SakipakEntryMeta>, HashMap<String, String>)> {
    if (flags & FLAG_XOR) != 0 && xor_key != 0 {
        xor_transform_in_place(&mut index_buf, xor_key, INDEX_XOR_SALT);
    }

    let raw_index = if (flags & FLAG_INDEX_ZLIB) != 0 {
        let mut dec = ZlibDecoder::new(&index_buf[..]);
        let mut inflated = Vec::new();
        dec.read_to_end(&mut inflated).map_err(|e| {
            AssetError::Archive(format!("sakipak 索引解压失败 ({label}): {e}"))
        })?;
        inflated
    } else {
        index_buf
    };

    let mut entries = HashMap::with_capacity(entry_count);
    let mut entries_lower = HashMap::with_capacity(entry_count);
    let mut pos = 0usize;
    for _ in 0..entry_count {
        if pos + 4 > raw_index.len() {
            return Err(AssetError::Archive("sakipak 索引条目标头越界".into()));
        }
        let path_len = u32::from_le_bytes(raw_index[pos..pos + 4].try_into().unwrap()) as usize;
        pos += 4;
        if pos + path_len + 28 > raw_index.len() {
            return Err(AssetError::Archive("sakipak 索引条目内容越界".into()));
        }
        let path_str = String::from_utf8_lossy(&raw_index[pos..pos + path_len]).into_owned();
        pos += path_len;
        let offset = u64::from_le_bytes(raw_index[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let stored_len = u64::from_le_bytes(raw_index[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let raw_len = u64::from_le_bytes(raw_index[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let compression = raw_index[pos];
        let entry_flags = raw_index[pos + 1];
        pos += 4; // 1 + 1 + 2 reserved

        if let Ok(norm) = normalize_asset_path(&path_str) {
            let lower = norm.to_ascii_lowercase();
            entries_lower.entry(lower).or_insert_with(|| norm.clone());
            entries.insert(
                norm,
                SakipakEntryMeta {
                    offset,
                    stored_len,
                    raw_len,
                    compression,
                    entry_flags,
                },
            );
        }
    }
    Ok((entries, entries_lower))
}

fn decode_sakipak_entry_payload(
    mut buf: Vec<u8>,
    xor_key: u64,
    meta: &SakipakEntryMeta,
) -> Result<Vec<u8>> {
    if (meta.entry_flags & ENTRY_FLAG_XOR) != 0 && xor_key != 0 {
        xor_transform_in_place(&mut buf, xor_key, meta.offset);
    }

    let out = match meta.compression {
        COMP_STORED => buf,
        COMP_ZLIB => {
            let mut dec = ZlibDecoder::new(&buf[..]);
            let mut inflated = Vec::with_capacity(meta.raw_len as usize);
            dec.read_to_end(&mut inflated)
                .map_err(|e| AssetError::Archive(format!("sakipak 条目解压失败: {e}")))?;
            inflated
        }
        other => {
            return Err(AssetError::Archive(format!(
                "不支持的 sakipak 条目压缩算法: {other}"
            )));
        }
    };

    if out.len() as u64 != meta.raw_len {
        return Err(AssetError::Archive(format!(
            "sakipak 条目长度校验失败: 期望 {}，实际 {}",
            meta.raw_len,
            out.len()
        )));
    }
    Ok(out)
}

impl SakipakMemArchive {
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        if bytes.len() < HEADER_SIZE {
            return Err(AssetError::Archive("内存 sakipak 文件头不完整".into()));
        }
        let header: [u8; HEADER_SIZE] = bytes[0..HEADER_SIZE].try_into().unwrap();
        let (flags, xor_key, index_offset, index_len, entry_count) =
            parse_sakipak_header(&header, "<memory>")?;
        let start = index_offset as usize;
        let end = start
            .checked_add(index_len as usize)
            .ok_or_else(|| AssetError::Archive("内存 sakipak 索引偏移溢出".into()))?;
        if end > bytes.len() {
            return Err(AssetError::Archive("内存 sakipak 索引区截断".into()));
        }
        let (entries, entries_lower) = decode_sakipak_index(
            bytes[start..end].to_vec(),
            flags,
            xor_key,
            entry_count,
            "<memory>",
        )?;
        Ok(Self {
            data: std::sync::Arc::new(bytes),
            xor_key,
            entries,
            entries_lower,
        })
    }

    /// 按精确大小写优先、ASCII 小写回退解析归档内真实规范键。
    pub fn resolve_entry_path(&self, logical_path: &str) -> Option<&str> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some((key, _)) = self.entries.get_key_value(&norm) {
            return Some(key.as_str());
        }
        let lower = norm.to_ascii_lowercase();
        self.entries_lower.get(&lower).map(String::as_str)
    }

    /// 按精确大小写优先、ASCII 小写回退查询条目元数据。
    pub fn get_entry_meta(&self, logical_path: &str) -> Option<&SakipakEntryMeta> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some(meta) = self.entries.get(&norm) {
            return Some(meta);
        }
        let lower = norm.to_ascii_lowercase();
        self.entries_lower
            .get(&lower)
            .and_then(|canonical| self.entries.get(canonical))
    }

    pub fn contains(&self, logical_path: &str) -> bool {
        self.get_entry_meta(logical_path).is_some()
    }

    pub fn read_entry(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        let Some(meta) = self.entries.get(&norm).or_else(|| {
            let lower = norm.to_ascii_lowercase();
            self.entries_lower
                .get(&lower)
                .and_then(|canonical| self.entries.get(canonical))
        }) else {
            return Err(AssetError::NotFound(norm));
        };
        self.read_entry_meta(meta)
    }

    pub fn read_entry_meta(&self, meta: &SakipakEntryMeta) -> Result<Vec<u8>> {
        let start = meta.offset as usize;
        let end = start
            .checked_add(meta.stored_len as usize)
            .ok_or_else(|| AssetError::Archive("内存 sakipak 条目偏移溢出".into()))?;
        if end > self.data.len() {
            return Err(AssetError::Archive("内存 sakipak 条目内容截断".into()));
        }
        decode_sakipak_entry_payload(self.data[start..end].to_vec(), self.xor_key, meta)
    }

    pub fn list_files(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.entries.keys().cloned().collect();
        keys.sort();
        keys
    }
}

impl SakipakArchive {
    pub fn open(path: &Path) -> Result<Self> {
        let label = path.display().to_string();
        let mut file = File::open(path)?;
        let mut header = [0u8; HEADER_SIZE];
        file.read_exact(&mut header)
            .map_err(|_| AssetError::Archive(format!("sakipak 文件头不完整: {label}")))?;
        let (flags, xor_key, index_offset, index_len, entry_count) =
            parse_sakipak_header(&header, &label)?;

        file.seek(SeekFrom::Start(index_offset))?;
        let mut index_buf = vec![0u8; index_len as usize];
        file.read_exact(&mut index_buf)
            .map_err(|_| AssetError::Archive(format!("sakipak 索引区截断: {label}")))?;

        let (entries, entries_lower) =
            decode_sakipak_index(index_buf, flags, xor_key, entry_count, &label)?;
        Ok(Self {
            path: path.to_path_buf(),
            xor_key,
            entries,
            entries_lower,
        })
    }

    /// 按精确大小写优先、ASCII 小写回退解析归档内真实规范键。
    pub fn resolve_entry_path(&self, logical_path: &str) -> Option<&str> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some((key, _)) = self.entries.get_key_value(&norm) {
            return Some(key.as_str());
        }
        let lower = norm.to_ascii_lowercase();
        self.entries_lower.get(&lower).map(String::as_str)
    }

    /// 按精确大小写优先、ASCII 小写回退查询条目元数据。
    pub fn get_entry_meta(&self, logical_path: &str) -> Option<&SakipakEntryMeta> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some(meta) = self.entries.get(&norm) {
            return Some(meta);
        }
        let lower = norm.to_ascii_lowercase();
        self.entries_lower
            .get(&lower)
            .and_then(|canonical| self.entries.get(canonical))
    }

    pub fn contains(&self, logical_path: &str) -> bool {
        self.get_entry_meta(logical_path).is_some()
    }

    pub fn read_entry(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        let Some(meta) = self.entries.get(&norm).or_else(|| {
            let lower = norm.to_ascii_lowercase();
            self.entries_lower
                .get(&lower)
                .and_then(|canonical| self.entries.get(canonical))
        }) else {
            return Err(AssetError::NotFound(norm));
        };
        read_sakipak_entry_from_disk(&self.path, self.xor_key, meta)
    }

    pub fn list_files(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.entries.keys().cloned().collect();
        keys.sort();
        keys
    }
}

pub(crate) fn read_sakipak_entry_from_disk(
    archive_path: &Path,
    xor_key: u64,
    meta: &SakipakEntryMeta,
) -> Result<Vec<u8>> {
    let mut file = File::open(archive_path)?;
    file.seek(SeekFrom::Start(meta.offset))?;
    let mut buf = vec![0u8; meta.stored_len as usize];
    file.read_exact(&mut buf)?;
    decode_sakipak_entry_payload(buf, xor_key, meta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sakipak_skips_recompression_for_sakiui_and_sakibc() {
        assert!(!should_compress_path("ui_baked/ui_manifest.sakiui"));
        assert!(!should_compress_path("ui_baked/UI_MANIFEST.SAKIUI"));
        assert!(!should_compress_path("scripts/main.sakibc"));
        assert!(should_compress_path("ui_baked/ui_manifest.json"));
    }

    #[test]
    fn sakipak_archive_and_mem_archive_case_insensitive_fallback_and_exact_priority() {
        let base = std::env::temp_dir().join(format!(
            "saki_sakipak_ci_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let pak_path = base.join("ci_test.sakipak");

        {
            let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default()).unwrap();
            writer
                .add_bytes("Assets/Images/Hero.PNG", b"HERO_BYTES")
                .unwrap();
            writer
                .add_bytes("Assets/Sound/BGM.ogg", b"BGM_BYTES")
                .unwrap();
            writer
                .add_bytes("Assets/Case/Item.txt", b"UPPER_ITEM")
                .unwrap();
            writer
                .add_bytes("Assets/Case/item.txt", b"LOWER_ITEM")
                .unwrap();
            writer.finish().unwrap();
        }

        let disk = SakipakArchive::open(&pak_path).unwrap();
        let mem = SakipakMemArchive::from_bytes(fs::read(&pak_path).unwrap()).unwrap();

        // 1. 精确大小写命中
        assert!(disk.contains("Assets/Images/Hero.PNG"));
        assert!(mem.contains("Assets/Images/Hero.PNG"));
        assert_eq!(disk.read_entry("Assets/Images/Hero.PNG").unwrap(), b"HERO_BYTES");
        assert_eq!(mem.read_entry("Assets/Images/Hero.PNG").unwrap(), b"HERO_BYTES");
        assert_eq!(
            disk.resolve_entry_path("Assets/Images/Hero.PNG"),
            Some("Assets/Images/Hero.PNG")
        );

        // 2. ASCII 大小写不敏感回退
        for q in [
            "assets/images/hero.png",
            "ASSETS/IMAGES/HERO.PNG",
            "./assets\\images\\Hero.png",
        ] {
            assert!(disk.contains(q), "disk contains({q})");
            assert!(mem.contains(q), "mem contains({q})");
            assert_eq!(disk.read_entry(q).unwrap(), b"HERO_BYTES");
            assert_eq!(mem.read_entry(q).unwrap(), b"HERO_BYTES");
            assert_eq!(disk.resolve_entry_path(q), Some("Assets/Images/Hero.PNG"));
            assert_eq!(mem.resolve_entry_path(q), Some("Assets/Images/Hero.PNG"));
        }
        assert_eq!(disk.read_entry("assets/sound/bgm.OGG").unwrap(), b"BGM_BYTES");
        assert_eq!(mem.read_entry("assets/sound/bgm.OGG").unwrap(), b"BGM_BYTES");

        // 3. 同路径多大小写共存时，精确大小写优先于小写回退
        assert_eq!(disk.read_entry("Assets/Case/Item.txt").unwrap(), b"UPPER_ITEM");
        assert_eq!(disk.read_entry("Assets/Case/item.txt").unwrap(), b"LOWER_ITEM");
        assert_eq!(mem.read_entry("Assets/Case/Item.txt").unwrap(), b"UPPER_ITEM");
        assert_eq!(mem.read_entry("Assets/Case/item.txt").unwrap(), b"LOWER_ITEM");
        // 非精确查询按索引首条目确定性回退
        assert_eq!(disk.read_entry("assets/case/ITEM.TXT").unwrap(), b"UPPER_ITEM");
        assert_eq!(mem.read_entry("assets/case/ITEM.TXT").unwrap(), b"UPPER_ITEM");

        // 4. 不存在路径返回 NotFound
        assert!(!disk.contains("assets/images/missing.png"));
        assert!(!mem.contains("assets/images/missing.png"));
        assert!(matches!(
            disk.read_entry("assets/images/missing.png"),
            Err(AssetError::NotFound(_))
        ));
        assert!(matches!(
            mem.read_entry("assets/images/missing.png"),
            Err(AssetError::NotFound(_))
        ));

        let _ = fs::remove_dir_all(&base);
    }
}
