//! 预编译二进制剧本格式 `SAKIBC01`（`scripts.sakibc`）。
//!
//! 设计目标：
//! 1. **零源码泄漏**：发布模式自动剥离 `.rpy` 文本、注释、缩进、`PythonBlock.raw`、
//!    `Dollar.code` 以及运行期无副作用的 `ScreenDecl` / `StyleDecl` / `Pass`；
//! 2. **极致紧凑与高速加载**：所有标识符、对白、路径统一驻留到去重字符串池并用 varint 索引，
//!    所有语句/表达式以单字节 opcode 编码，节点 `id`（16 位 hex）压缩为 8 字节原始二进制，
//!    `SourceSpan.file` 不再逐节点重复存储；
//! 3. **100% 存档兼容**：完整保留内容寻址 `Node.id`、`ScriptFile.path` 与 `SourceSpan.line`，
//!    确保预编译包与开发期 `.rpy` 产生的 VM 指令流、label 位置与存档（含 Ren'Py 旧存档导入）完全一致；
//! 4. **完整性与混淆**：整体 payload 经 zlib 压缩 + 基于校验和派生的确定性 XOR 密钥流混淆
//!    （文件头不再存放明文密钥），解码时校验 FNV-1a 64 位校验和。

use std::collections::HashMap;
use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use thiserror::Error;

use crate::ast::{
    AtlStmt, BinOp, DollarStmt, Expr, ImageSpec, LayeredAttribute, LayeredGroup, LayeredImageDecl,
    MenuItem, Node, RecognizedConfigStmt, ScreenDecl, ScriptFile, SksAnimKeyframe,
    SksAnimationDecl, SksCharacterDecl, SksPoseDecl, SksSayStmt, SourceSpan, Stmt, UnaryOp,
    WebTextAction,
};

/// 发布包内预编译二进制剧本的标准逻辑路径。
pub const COMPILED_SCRIPTS_ASSET_PATH: &str = "scripts.sakibc";
/// 二进制剧本文件魔数。
pub const SAKIBC_MAGIC: &[u8; 8] = b"SAKIBC01";
/// 当前二进制格式版本。
pub const SAKIBC_VERSION: u32 = 1;

const HEADER_SIZE: usize = 32;
const FLAG_ZLIB: u32 = 1 << 0;
const FLAG_XOR: u32 = 1 << 1;
const FLAG_STRIPPED: u32 = 1 << 2;

/// 内部密钥材料（不写入文件头，与每次编译的 payload 校验和混合派生密钥流）。
const BC_STREAM_SECRET: u64 = 0x7A4B_91C3_D5E2_6F81;
/// 单包解压上限（防畸形文件导致 OOM）。
const MAX_DECODED_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum BytecodeError {
    #[error("二进制剧本文件头无效或长度不足")]
    InvalidHeader,
    #[error("不支持的二进制剧本格式版本: {0}")]
    UnsupportedVersion(u32),
    #[error("二进制剧本数据损坏或超出边界: {0}")]
    CorruptData(String),
    #[error("二进制剧本校验和不匹配（文件已损坏或被篡改）")]
    ChecksumMismatch,
    #[error("二进制剧本压缩/解压失败: {0}")]
    Compression(String),
}

#[derive(Debug, Clone)]
pub struct BytecodeOptions {
    /// 剥离所有源码级文本字段（`PythonBlock.raw`、`Dollar.code`）并剔除运行期无副作用节点。
    pub strip_source: bool,
    /// 对序列化后的字节码启用 zlib 压缩。
    pub compress: bool,
    /// 使用基于校验和派生的流式 XOR 对字节码进行混淆。
    pub obfuscate: bool,
}

impl Default for BytecodeOptions {
    fn default() -> Self {
        Self {
            strip_source: true,
            compress: true,
            obfuscate: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BytecodeStats {
    pub file_count: usize,
    pub statement_count: usize,
    pub string_pool_count: usize,
    pub raw_bytes: usize,
    pub encoded_bytes: usize,
}

/// 将已解析的 `ScriptFile` 集合编码为 `SAKIBC01` 二进制字节流。
pub fn encode_script_bundle(
    files: &[ScriptFile],
    opts: &BytecodeOptions,
) -> Result<(Vec<u8>, BytecodeStats), BytecodeError> {
    let mut enc = Encoder::new(opts.strip_source);
    let mut body = Vec::with_capacity(64 * 1024);

    write_var_u64(&mut body, files.len() as u64);
    for sf in files {
        let path_id = enc.intern(&sf.path);
        write_var_u64(&mut body, path_id as u64);
        write_var_i64(&mut body, sf.init_offset as i64);
        enc.encode_nodes(&mut body, &sf.statements);
    }

    // 拼装最终未压缩 IR：[string_pool][body]
    let mut raw_ir = Vec::with_capacity(body.len() + enc.pool.len() * 16);
    write_var_u64(&mut raw_ir, enc.pool.len() as u64);
    for s in &enc.pool {
        let b = s.as_bytes();
        write_var_u64(&mut raw_ir, b.len() as u64);
        raw_ir.extend_from_slice(b);
    }
    raw_ir.extend_from_slice(&body);

    let raw_bytes = raw_ir.len();
    let checksum = fnv1a_64(&raw_ir);

    let mut flags = 0u32;
    if opts.strip_source {
        flags |= FLAG_STRIPPED;
    }

    let mut payload = if opts.compress {
        let mut z = ZlibEncoder::new(Vec::with_capacity(raw_bytes / 3), Compression::best());
        z.write_all(&raw_ir)
            .map_err(|e| BytecodeError::Compression(e.to_string()))?;
        let comp = z
            .finish()
            .map_err(|e| BytecodeError::Compression(e.to_string()))?;
        if comp.len() < raw_ir.len() {
            flags |= FLAG_ZLIB;
            comp
        } else {
            raw_ir
        }
    } else {
        raw_ir
    };

    if opts.obfuscate {
        flags |= FLAG_XOR;
        xor_stream_in_place(&mut payload, checksum);
    }

    let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(SAKIBC_MAGIC);
    out.extend_from_slice(&SAKIBC_VERSION.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&checksum.to_le_bytes());
    out.extend_from_slice(&(raw_bytes as u64).to_le_bytes());
    out.extend_from_slice(&payload);

    let stats = BytecodeStats {
        file_count: files.len(),
        statement_count: enc.stmt_count,
        string_pool_count: enc.pool.len(),
        raw_bytes,
        encoded_bytes: out.len(),
    };
    Ok((out, stats))
}

/// 从 `SAKIBC01` 二进制字节流解码还原 `Vec<ScriptFile>` 供 `GameVm` 直接执行。
pub fn decode_script_bundle(bytes: &[u8]) -> Result<Vec<ScriptFile>, BytecodeError> {
    if bytes.len() < HEADER_SIZE || &bytes[0..8] != SAKIBC_MAGIC {
        return Err(BytecodeError::InvalidHeader);
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    if version != SAKIBC_VERSION {
        return Err(BytecodeError::UnsupportedVersion(version));
    }
    let flags = u32::from_le_bytes(bytes[12..16].try_into().unwrap());
    let expected_checksum = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
    let expected_raw_len = u64::from_le_bytes(bytes[24..32].try_into().unwrap()) as usize;
    if expected_raw_len > MAX_DECODED_BYTES {
        return Err(BytecodeError::CorruptData(format!(
            "raw_len 超过上限: {expected_raw_len}"
        )));
    }

    let mut payload = bytes[HEADER_SIZE..].to_vec();
    if (flags & FLAG_XOR) != 0 {
        xor_stream_in_place(&mut payload, expected_checksum);
    }

    let raw_ir = if (flags & FLAG_ZLIB) != 0 {
        let mut dec = ZlibDecoder::new(payload.as_slice());
        let mut out = Vec::with_capacity(expected_raw_len.min(16 * 1024 * 1024));
        dec.read_to_end(&mut out)
            .map_err(|e| BytecodeError::Compression(e.to_string()))?;
        out
    } else {
        payload
    };

    if raw_ir.len() != expected_raw_len || fnv1a_64(&raw_ir) != expected_checksum {
        return Err(BytecodeError::ChecksumMismatch);
    }

    let mut cur = Cursor::new(&raw_ir);
    let pool_len = cur.read_usize()?;
    let mut pool = Vec::with_capacity(pool_len);
    for _ in 0..pool_len {
        let slen = cur.read_usize()?;
        let sbytes = cur.read_slice(slen)?;
        let s = std::str::from_utf8(sbytes)
            .map_err(|e| BytecodeError::CorruptData(format!("非法 UTF-8 字符串池条目: {e}")))?;
        pool.push(s.to_owned());
    }

    let mut dec = Decoder { cur, pool };
    let file_count = dec.cur.read_usize()?;
    let mut files = Vec::with_capacity(file_count);
    for _ in 0..file_count {
        let path = dec.read_str()?;
        let init_offset = dec.cur.read_var_i64()? as i32;
        let statements = dec.decode_nodes(&path)?;
        files.push(ScriptFile {
            path,
            init_offset,
            statements,
        });
    }

    if dec.cur.remaining() != 0 {
        return Err(BytecodeError::CorruptData(format!(
            "解码完成后仍有 {} 字节未消费",
            dec.cur.remaining()
        )));
    }

    Ok(files)
}

// ==================== 哈希、混淆与基础整数编码 ====================

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[inline]
fn splitmix64_next(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn xor_stream_in_place(data: &mut [u8], nonce: u64) {
    let mut state = BC_STREAM_SECRET ^ nonce.wrapping_mul(0x9E37_79B9_7F4A_7C15);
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
fn write_var_u64(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

#[inline]
fn write_var_i64(buf: &mut Vec<u8>, v: i64) {
    let zigzag = ((v << 1) ^ (v >> 63)) as u64;
    write_var_u64(buf, zigzag);
}

// ==================== 编码器 ====================

struct Encoder {
    strip_source: bool,
    pool: Vec<String>,
    pool_map: HashMap<String, u32>,
    stmt_count: usize,
}

impl Encoder {
    fn new(strip_source: bool) -> Self {
        Self {
            strip_source,
            pool: Vec::new(),
            pool_map: HashMap::new(),
            stmt_count: 0,
        }
    }

    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.pool_map.get(s) {
            return id;
        }
        let id = self.pool.len() as u32;
        self.pool.push(s.to_owned());
        self.pool_map.insert(s.to_owned(), id);
        id
    }

    fn write_str(&mut self, buf: &mut Vec<u8>, s: &str) {
        let id = self.intern(s);
        write_var_u64(buf, id as u64);
    }

    fn write_opt_str(&mut self, buf: &mut Vec<u8>, s: Option<&str>) {
        match s {
            Some(v) => {
                buf.push(1);
                self.write_str(buf, v);
            }
            None => buf.push(0),
        }
    }

    fn write_str_vec(&mut self, buf: &mut Vec<u8>, list: &[String]) {
        write_var_u64(buf, list.len() as u64);
        for s in list {
            self.write_str(buf, s);
        }
    }

    fn should_keep_node(&self, node: &Node) -> bool {
        if !self.strip_source {
            return true;
        }
        match &node.stmt {
            Stmt::Pass | Stmt::StyleDecl { .. } | Stmt::ScreenDecl(_) => false,
            Stmt::PythonBlock { recognized, .. } => !recognized.is_empty(),
            _ => true,
        }
    }

    fn encode_nodes(&mut self, buf: &mut Vec<u8>, nodes: &[Node]) {
        let kept: Vec<&Node> = nodes
            .iter()
            .filter(|n| self.should_keep_node(n))
            .collect();
        write_var_u64(buf, kept.len() as u64);
        for node in kept {
            self.encode_node(buf, node);
        }
    }

    fn encode_node(&mut self, buf: &mut Vec<u8>, node: &Node) {
        self.stmt_count += 1;
        // 16 位十六进制内容寻址 ID 压缩为 8 字节原始字节
        if node.id.len() == 16 && node.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(raw8) = hex::decode(&node.id) {
                if raw8.len() == 8 {
                    buf.push(1);
                    buf.extend_from_slice(&raw8);
                } else {
                    buf.push(0);
                    self.write_str(buf, &node.id);
                }
            } else {
                buf.push(0);
                self.write_str(buf, &node.id);
            }
        } else {
            buf.push(0);
            self.write_str(buf, &node.id);
        }

        write_var_u64(buf, node.span.line as u64);
        self.encode_stmt(buf, &node.stmt);
    }

    fn encode_stmt(&mut self, buf: &mut Vec<u8>, stmt: &Stmt) {
        match stmt {
            Stmt::Label { name, body } => {
                buf.push(1);
                self.write_str(buf, name);
                self.encode_nodes(buf, body);
            }
            Stmt::Say {
                who,
                what,
                with_expr,
            } => {
                buf.push(2);
                self.write_opt_str(buf, who.as_deref());
                self.write_str(buf, what);
                self.encode_opt_expr(buf, with_expr.as_ref());
            }
            Stmt::Scene {
                imspec,
                layer,
                with_expr,
                atl,
            } => {
                buf.push(3);
                match imspec {
                    Some(spec) => {
                        buf.push(1);
                        self.encode_image_spec(buf, spec);
                    }
                    None => buf.push(0),
                }
                self.write_opt_str(buf, layer.as_deref());
                self.encode_opt_expr(buf, with_expr.as_ref());
                self.encode_atl_vec(buf, atl);
            }
            Stmt::Show {
                imspec,
                with_expr,
                atl,
            } => {
                buf.push(4);
                self.encode_image_spec(buf, imspec);
                self.encode_opt_expr(buf, with_expr.as_ref());
                self.encode_atl_vec(buf, atl);
            }
            Stmt::ShowLayer { layer, at, atl } => {
                buf.push(5);
                self.write_str(buf, layer);
                self.encode_expr_vec(buf, at);
                self.encode_atl_vec(buf, atl);
            }
            Stmt::Hide {
                name,
                layer,
                with_expr,
            } => {
                buf.push(6);
                self.write_str_vec(buf, name);
                self.write_opt_str(buf, layer.as_deref());
                self.encode_opt_expr(buf, with_expr.as_ref());
            }
            Stmt::With { expr } => {
                buf.push(7);
                self.encode_expr(buf, expr);
            }
            Stmt::Play {
                channel,
                file,
                fadein,
                fadeout,
                looping,
                volume,
            } => {
                buf.push(8);
                self.write_str(buf, channel);
                self.encode_expr(buf, file);
                self.encode_opt_expr(buf, fadein.as_ref());
                self.encode_opt_expr(buf, fadeout.as_ref());
                encode_opt_bool(buf, *looping);
                self.encode_opt_expr(buf, volume.as_ref());
            }
            Stmt::Stop { channel, fadeout } => {
                buf.push(9);
                self.write_str(buf, channel);
                self.encode_opt_expr(buf, fadeout.as_ref());
            }
            Stmt::Queue {
                channel,
                file,
                looping,
            } => {
                buf.push(10);
                self.write_str(buf, channel);
                self.encode_expr(buf, file);
                encode_opt_bool(buf, *looping);
            }
            Stmt::Voice { file } => {
                buf.push(11);
                self.encode_expr(buf, file);
            }
            Stmt::VoiceSustain => {
                buf.push(12);
            }
            Stmt::Window { mode } => {
                buf.push(13);
                self.write_str(buf, mode);
            }
            Stmt::Pause { duration } => {
                buf.push(14);
                self.encode_opt_expr(buf, duration.as_ref());
            }
            Stmt::Jump { target, expression } => {
                buf.push(15);
                self.write_str(buf, target);
                buf.push(u8::from(*expression));
            }
            Stmt::Call { target, expression } => {
                buf.push(16);
                self.write_str(buf, target);
                buf.push(u8::from(*expression));
            }
            Stmt::Return { expr } => {
                buf.push(17);
                self.encode_opt_expr(buf, expr.as_ref());
            }
            Stmt::If { branches } => {
                buf.push(18);
                write_var_u64(buf, branches.len() as u64);
                for (cond, body) in branches {
                    self.encode_opt_expr(buf, cond.as_ref());
                    self.encode_nodes(buf, body);
                }
            }
            Stmt::While { condition, body } => {
                buf.push(19);
                self.encode_expr(buf, condition);
                self.encode_nodes(buf, body);
            }
            Stmt::Menu {
                name,
                caption,
                items,
            } => {
                buf.push(20);
                self.write_opt_str(buf, name.as_deref());
                match caption {
                    Some((who, what)) => {
                        buf.push(1);
                        self.write_opt_str(buf, who.as_deref());
                        self.write_str(buf, what);
                    }
                    None => buf.push(0),
                }
                write_var_u64(buf, items.len() as u64);
                for item in items {
                    self.write_str(buf, &item.caption);
                    self.encode_opt_expr(buf, item.condition.as_ref());
                    self.encode_nodes(buf, &item.body);
                }
            }
            Stmt::Define {
                priority,
                target,
                value,
            } => {
                buf.push(21);
                write_var_i64(buf, *priority as i64);
                self.write_str(buf, target);
                self.encode_expr(buf, value);
            }
            Stmt::Default { target, value } => {
                buf.push(22);
                self.write_str(buf, target);
                self.encode_expr(buf, value);
            }
            Stmt::ImageDef { name, value, atl } => {
                buf.push(23);
                self.write_str_vec(buf, name);
                self.encode_opt_expr(buf, value.as_ref());
                self.encode_atl_vec(buf, atl);
            }
            Stmt::TransformDef { name, params, atl } => {
                buf.push(24);
                self.write_str(buf, name);
                self.write_str_vec(buf, params);
                self.encode_atl_vec(buf, atl);
            }
            Stmt::LayeredImageDef(decl) => {
                buf.push(25);
                self.encode_layered_image(buf, decl);
            }
            Stmt::NvlMode { mode, end } => {
                buf.push(26);
                self.write_str(buf, mode);
                buf.push(u8::from(*end));
            }
            Stmt::WebText { action } => {
                buf.push(27);
                match action {
                    WebTextAction::Show {
                        text,
                        preset,
                        duration,
                    } => {
                        buf.push(1);
                        self.write_str(buf, text);
                        self.write_str(buf, preset);
                        match duration {
                            Some(d) => {
                                buf.push(1);
                                buf.extend_from_slice(&d.to_le_bytes());
                            }
                            None => buf.push(0),
                        }
                    }
                    WebTextAction::Hide => buf.push(0),
                }
            }
            Stmt::Dollar { code, parsed } => {
                buf.push(28);
                let stored_code = if self.strip_source { "" } else { code.as_str() };
                self.write_str(buf, stored_code);
                self.encode_dollar_stmt(buf, parsed);
            }
            Stmt::PythonBlock {
                priority,
                early,
                raw,
                recognized,
            } => {
                buf.push(29);
                write_var_i64(buf, *priority as i64);
                buf.push(u8::from(*early));
                let stored_raw = if self.strip_source { "" } else { raw.as_str() };
                self.write_str(buf, stored_raw);
                write_var_u64(buf, recognized.len() as u64);
                for rec in recognized {
                    self.encode_recognized_config(buf, rec);
                }
            }
            Stmt::ScreenDecl(decl) => {
                buf.push(30);
                self.encode_screen_decl(buf, decl);
            }
            Stmt::StyleDecl { name } => {
                buf.push(31);
                self.write_str(buf, name);
            }
            Stmt::Pass => {
                buf.push(32);
            }
            Stmt::SksSay(s) => {
                let needs_multi_tags = s.dialogue_tags.len() > 1
                    || (!s.dialogue_tags.is_empty()
                        && s.dialogue_tag.as_deref() != Some(s.dialogue_tags[0].as_str()));
                buf.push(if needs_multi_tags { 49 } else { 33 });
                self.write_opt_str(buf, s.character.as_deref());
                self.write_str(buf, &s.dialogue);
                self.write_opt_str(buf, s.pose.as_deref());
                self.write_opt_str(buf, s.expression.as_deref());
                self.write_opt_str(buf, s.position.as_deref());
                self.write_opt_str(buf, s.animation.as_deref());
                encode_opt_i32(buf, s.repeat_count);
                match &s.timed_expression {
                    Some((st, d, en)) => {
                        buf.push(1);
                        self.write_str(buf, st);
                        buf.extend_from_slice(&d.to_le_bytes());
                        self.write_str(buf, en);
                    }
                    None => buf.push(0),
                }
                self.write_opt_str(buf, s.inline_api_token.as_deref());
                self.write_opt_str(buf, s.dialogue_tag.as_deref());
                self.write_opt_str(buf, s.tail_character.as_deref());
                self.write_opt_str(buf, s.tail_pose.as_deref());
                self.write_opt_str(buf, s.tail_expression.as_deref());
                self.write_opt_str(buf, s.tail_animation.as_deref());
                encode_opt_i32(buf, s.tail_repeat_count);
                match &s.condition {
                    Some((var, val)) => {
                        buf.push(1);
                        self.write_str(buf, var);
                        buf.push(u8::from(*val));
                    }
                    None => buf.push(0),
                }
                if needs_multi_tags {
                    self.write_str_vec(buf, &s.dialogue_tags);
                }
            }
            Stmt::SksScene {
                background,
                layers,
                timer,
                transition,
                animation,
                repeat_count,
                fx,
            } => {
                buf.push(34);
                self.write_str(buf, background);
                self.write_str_vec(buf, layers);
                encode_opt_f64(buf, *timer);
                self.write_opt_str(buf, transition.as_deref());
                self.write_opt_str(buf, animation.as_deref());
                encode_opt_i32(buf, *repeat_count);
                self.write_opt_str(buf, fx.as_deref());
            }
            Stmt::SksShow {
                character,
                pose,
                expression,
                position,
                animation,
                repeat_count,
            } => {
                buf.push(35);
                self.write_str(buf, character);
                self.write_opt_str(buf, pose.as_deref());
                self.write_opt_str(buf, expression.as_deref());
                self.write_opt_str(buf, position.as_deref());
                self.write_opt_str(buf, animation.as_deref());
                encode_opt_i32(buf, *repeat_count);
            }
            Stmt::SksCg {
                character,
                pose,
                expression,
                position,
                transition,
                animation,
                repeat_count,
            } => {
                buf.push(36);
                self.write_str(buf, character);
                self.write_opt_str(buf, pose.as_deref());
                self.write_opt_str(buf, expression.as_deref());
                self.write_opt_str(buf, position.as_deref());
                self.write_opt_str(buf, transition.as_deref());
                self.write_opt_str(buf, animation.as_deref());
                encode_opt_i32(buf, *repeat_count);
            }
            Stmt::SksHide {
                character,
                immediate,
            } => {
                buf.push(37);
                self.write_str(buf, character);
                buf.push(u8::from(*immediate));
            }
            Stmt::SksMovie {
                file,
                timer,
                layers,
                transition,
                animation,
                repeat_count,
            } => {
                buf.push(38);
                self.write_str(buf, file);
                encode_opt_f64(buf, *timer);
                self.write_str_vec(buf, layers);
                self.write_opt_str(buf, transition.as_deref());
                self.write_opt_str(buf, animation.as_deref());
                encode_opt_i32(buf, *repeat_count);
            }
            Stmt::SksAnime {
                name,
                looping,
                keep,
                transition,
                timer,
            } => {
                buf.push(39);
                self.write_str(buf, name);
                buf.push(u8::from(*looping));
                buf.push(u8::from(*keep));
                self.write_opt_str(buf, transition.as_deref());
                encode_opt_f64(buf, *timer);
            }
            Stmt::SksStopAnime => {
                buf.push(40);
            }
            Stmt::SksCanvas { id } => {
                buf.push(41);
                self.write_opt_str(buf, id.as_deref());
            }
            Stmt::SksFx { filter } => {
                buf.push(42);
                self.write_str(buf, filter);
            }
            Stmt::SksShake {
                duration,
                intensity,
                target,
            } => {
                buf.push(43);
                encode_opt_f64(buf, *duration);
                encode_opt_f64(buf, *intensity);
                self.write_opt_str(buf, target.as_deref());
            }
            Stmt::SksApiCall { name, params } => {
                buf.push(44);
                self.write_str(buf, name);
                write_var_u64(buf, params.len() as u64);
                for (k, v) in params {
                    self.write_str(buf, k);
                    self.write_str(buf, v);
                }
            }
            Stmt::SksCharacterDecl(c) => {
                buf.push(45);
                self.write_str(buf, &c.id);
                self.write_str(buf, &c.display_name);
                self.write_str(buf, &c.resource_id);
                self.write_opt_str(buf, c.default_pose_id.as_deref());
                self.write_opt_str(buf, c.slot_id.as_deref());
                self.write_opt_str(buf, c.default_animation.as_deref());
                encode_opt_i32(buf, c.default_animation_repeat);
            }
            Stmt::SksPoseDecl(p) => {
                buf.push(46);
                self.write_str(buf, &p.id);
                buf.extend_from_slice(&p.scale.to_le_bytes());
                buf.extend_from_slice(&p.xcenter.to_le_bytes());
                buf.extend_from_slice(&p.ycenter.to_le_bytes());
                self.write_str(buf, &p.anchor);
            }
            Stmt::SksAnimationDecl(a) => {
                buf.push(47);
                self.write_str(buf, &a.name);
                self.write_str(buf, &a.profile);
                write_var_u64(buf, a.preset_properties.len() as u64);
                for (k, v) in &a.preset_properties {
                    self.write_str(buf, k);
                    buf.extend_from_slice(&v.to_le_bytes());
                }
                write_var_u64(buf, a.keyframes.len() as u64);
                for kf in &a.keyframes {
                    self.write_str(buf, &kf.kind);
                    buf.extend_from_slice(&kf.duration.to_le_bytes());
                    write_var_u64(buf, kf.properties.len() as u64);
                    for (k, v) in &kf.properties {
                        self.write_str(buf, k);
                        buf.extend_from_slice(&v.to_le_bytes());
                    }
                }
            }
            Stmt::SksConfigEntry { key, value } => {
                buf.push(48);
                self.write_str(buf, key);
                self.write_str(buf, value);
            }
        }
    }

    fn encode_image_spec(&mut self, buf: &mut Vec<u8>, spec: &ImageSpec) {
        self.write_str_vec(buf, &spec.name);
        self.encode_expr_vec(buf, &spec.at);
        self.write_opt_str(buf, spec.alias.as_deref());
        self.write_str_vec(buf, &spec.behind);
        self.write_opt_str(buf, spec.onlayer.as_deref());
        self.encode_opt_expr(buf, spec.zorder.as_ref());
    }

    fn encode_layered_image(&mut self, buf: &mut Vec<u8>, decl: &LayeredImageDecl) {
        self.write_str(buf, &decl.name);
        self.encode_opt_expr(buf, decl.zoom.as_ref());
        self.encode_expr_vec(buf, &decl.always);
        write_var_u64(buf, decl.groups.len() as u64);
        for g in &decl.groups {
            self.write_str(buf, &g.name);
            write_var_u64(buf, g.attributes.len() as u64);
            for a in &g.attributes {
                self.encode_layered_attr(buf, a);
            }
        }
        write_var_u64(buf, decl.standalone_attrs.len() as u64);
        for a in &decl.standalone_attrs {
            self.encode_layered_attr(buf, a);
        }
    }

    fn encode_layered_attr(&mut self, buf: &mut Vec<u8>, attr: &LayeredAttribute) {
        self.write_str(buf, &attr.name);
        buf.push(u8::from(attr.is_default));
        self.write_str_vec(buf, &attr.if_all);
        self.write_str_vec(buf, &attr.if_any);
        self.write_str_vec(buf, &attr.if_not);
        self.encode_opt_expr(buf, attr.displayable.as_ref());
    }

    fn encode_atl_vec(&mut self, buf: &mut Vec<u8>, atl: &[AtlStmt]) {
        write_var_u64(buf, atl.len() as u64);
        for a in atl {
            match a {
                AtlStmt::Properties(props) => {
                    buf.push(1);
                    write_var_u64(buf, props.len() as u64);
                    for (k, e) in props {
                        self.write_str(buf, k);
                        self.encode_expr(buf, e);
                    }
                }
                AtlStmt::Interpolate {
                    warper,
                    duration,
                    properties,
                } => {
                    buf.push(2);
                    self.write_str(buf, warper);
                    self.encode_expr(buf, duration);
                    write_var_u64(buf, properties.len() as u64);
                    for (k, e) in properties {
                        self.write_str(buf, k);
                        self.encode_expr(buf, e);
                    }
                }
                AtlStmt::Pause(e) => {
                    buf.push(3);
                    self.encode_expr(buf, e);
                }
                AtlStmt::Repeat(opt) => {
                    buf.push(4);
                    self.encode_opt_expr(buf, opt.as_ref());
                }
            }
        }
    }

    fn encode_screen_decl(&mut self, buf: &mut Vec<u8>, decl: &ScreenDecl) {
        self.write_str(buf, &decl.name);
        self.write_str_vec(buf, &decl.params);
        self.write_opt_str(buf, decl.tag.as_deref());
        match decl.zorder {
            Some(z) => {
                buf.push(1);
                write_var_i64(buf, z as i64);
            }
            None => buf.push(0),
        }
        write_var_u64(buf, decl.keys.len() as u64);
        for (k, v) in &decl.keys {
            self.write_str(buf, k);
            self.write_str(buf, v);
        }
        self.write_str_vec(buf, &decl.on_show);
        self.write_str_vec(buf, &decl.on_hide);
    }

    fn encode_recognized_config(&mut self, buf: &mut Vec<u8>, rec: &RecognizedConfigStmt) {
        match rec {
            RecognizedConfigStmt::TagTransform { tag, transform } => {
                buf.push(1);
                self.write_str(buf, tag);
                self.write_str(buf, transform);
            }
            RecognizedConfigStmt::MouseParallaxTagDepth { tag, depth } => {
                buf.push(2);
                self.write_str(buf, tag);
                buf.extend_from_slice(&depth.to_le_bytes());
            }
            RecognizedConfigStmt::MouseParallaxNameDepth { name, depth } => {
                buf.push(3);
                self.write_str(buf, name);
                buf.extend_from_slice(&depth.to_le_bytes());
            }
            RecognizedConfigStmt::BuildField { key, value } => {
                buf.push(4);
                self.write_str(buf, key);
                self.encode_expr(buf, value);
            }
            RecognizedConfigStmt::ConfigField { key, value } => {
                buf.push(5);
                self.write_str(buf, key);
                self.encode_expr(buf, value);
            }
        }
    }

    fn encode_dollar_stmt(&mut self, buf: &mut Vec<u8>, stmt: &DollarStmt) {
        match stmt {
            DollarStmt::Assign { target, value } => {
                buf.push(1);
                self.write_str(buf, target);
                self.encode_expr(buf, value);
            }
            DollarStmt::AugAssign { target, op, value } => {
                buf.push(2);
                self.write_str(buf, target);
                buf.push(bin_op_to_u8(*op));
                self.encode_expr(buf, value);
            }
            DollarStmt::Expr(e) => {
                buf.push(3);
                self.encode_expr(buf, e);
            }
        }
    }

    fn encode_opt_expr(&mut self, buf: &mut Vec<u8>, expr: Option<&Expr>) {
        match expr {
            Some(e) => {
                buf.push(1);
                self.encode_expr(buf, e);
            }
            None => buf.push(0),
        }
    }

    fn encode_expr_vec(&mut self, buf: &mut Vec<u8>, list: &[Expr]) {
        write_var_u64(buf, list.len() as u64);
        for e in list {
            self.encode_expr(buf, e);
        }
    }

    fn encode_expr(&mut self, buf: &mut Vec<u8>, expr: &Expr) {
        match expr {
            Expr::None => buf.push(0),
            Expr::Bool(b) => {
                buf.push(1);
                buf.push(u8::from(*b));
            }
            Expr::Int(i) => {
                buf.push(2);
                write_var_i64(buf, *i);
            }
            Expr::Float(f) => {
                buf.push(3);
                buf.extend_from_slice(&f.to_le_bytes());
            }
            Expr::Str(s) => {
                buf.push(4);
                self.write_str(buf, s);
            }
            Expr::Ident(s) => {
                buf.push(5);
                self.write_str(buf, s);
            }
            Expr::Attr { object, attr } => {
                buf.push(6);
                self.encode_expr(buf, object);
                self.write_str(buf, attr);
            }
            Expr::Index { object, index } => {
                buf.push(7);
                self.encode_expr(buf, object);
                self.encode_expr(buf, index);
            }
            Expr::List(items) => {
                buf.push(8);
                self.encode_expr_vec(buf, items);
            }
            Expr::Tuple(items) => {
                buf.push(9);
                self.encode_expr_vec(buf, items);
            }
            Expr::Dict(pairs) => {
                buf.push(10);
                write_var_u64(buf, pairs.len() as u64);
                for (k, v) in pairs {
                    self.encode_expr(buf, k);
                    self.encode_expr(buf, v);
                }
            }
            Expr::Unary { op, operand } => {
                buf.push(11);
                buf.push(unary_op_to_u8(*op));
                self.encode_expr(buf, operand);
            }
            Expr::Binary { op, left, right } => {
                buf.push(12);
                buf.push(bin_op_to_u8(*op));
                self.encode_expr(buf, left);
                self.encode_expr(buf, right);
            }
            Expr::Call {
                callee,
                args,
                kwargs,
            } => {
                buf.push(13);
                self.encode_expr(buf, callee);
                self.encode_expr_vec(buf, args);
                write_var_u64(buf, kwargs.len() as u64);
                for (k, v) in kwargs {
                    self.write_str(buf, k);
                    self.encode_expr(buf, v);
                }
            }
            Expr::Ternary {
                condition,
                then_expr,
                else_expr,
            } => {
                buf.push(14);
                self.encode_expr(buf, condition);
                self.encode_expr(buf, then_expr);
                self.encode_expr(buf, else_expr);
            }
        }
    }
}

fn encode_opt_bool(buf: &mut Vec<u8>, v: Option<bool>) {
    match v {
        None => buf.push(0),
        Some(false) => buf.push(1),
        Some(true) => buf.push(2),
    }
}

fn encode_opt_i32(buf: &mut Vec<u8>, v: Option<i32>) {
    match v {
        Some(n) => {
            buf.push(1);
            write_var_i64(buf, n as i64);
        }
        None => buf.push(0),
    }
}

fn encode_opt_f64(buf: &mut Vec<u8>, v: Option<f64>) {
    match v {
        Some(f) => {
            buf.push(1);
            buf.extend_from_slice(&f.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn unary_op_to_u8(op: UnaryOp) -> u8 {
    match op {
        UnaryOp::Not => 1,
        UnaryOp::Neg => 2,
        UnaryOp::Pos => 3,
    }
}

fn unary_op_from_u8(b: u8) -> Result<UnaryOp, BytecodeError> {
    match b {
        1 => Ok(UnaryOp::Not),
        2 => Ok(UnaryOp::Neg),
        3 => Ok(UnaryOp::Pos),
        other => Err(BytecodeError::CorruptData(format!("未知 UnaryOp: {other}"))),
    }
}

fn bin_op_to_u8(op: BinOp) -> u8 {
    match op {
        BinOp::Add => 1,
        BinOp::Sub => 2,
        BinOp::Mul => 3,
        BinOp::Div => 4,
        BinOp::FloorDiv => 5,
        BinOp::Mod => 6,
        BinOp::Eq => 7,
        BinOp::NotEq => 8,
        BinOp::Lt => 9,
        BinOp::LtEq => 10,
        BinOp::Gt => 11,
        BinOp::GtEq => 12,
        BinOp::And => 13,
        BinOp::Or => 14,
        BinOp::In => 15,
        BinOp::NotIn => 16,
    }
}

fn bin_op_from_u8(b: u8) -> Result<BinOp, BytecodeError> {
    match b {
        1 => Ok(BinOp::Add),
        2 => Ok(BinOp::Sub),
        3 => Ok(BinOp::Mul),
        4 => Ok(BinOp::Div),
        5 => Ok(BinOp::FloorDiv),
        6 => Ok(BinOp::Mod),
        7 => Ok(BinOp::Eq),
        8 => Ok(BinOp::NotEq),
        9 => Ok(BinOp::Lt),
        10 => Ok(BinOp::LtEq),
        11 => Ok(BinOp::Gt),
        12 => Ok(BinOp::GtEq),
        13 => Ok(BinOp::And),
        14 => Ok(BinOp::Or),
        15 => Ok(BinOp::In),
        16 => Ok(BinOp::NotIn),
        other => Err(BytecodeError::CorruptData(format!("未知 BinOp: {other}"))),
    }
}

// ==================== 解码器 ====================

struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }

    fn read_u8(&mut self) -> Result<u8, BytecodeError> {
        if self.pos >= self.data.len() {
            return Err(BytecodeError::CorruptData("意外到达字节流末尾".into()));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }

    fn read_bool(&mut self) -> Result<bool, BytecodeError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(BytecodeError::CorruptData(format!("非法 bool 字节: {other}"))),
        }
    }

    fn read_opt_bool(&mut self) -> Result<Option<bool>, BytecodeError> {
        match self.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(false)),
            2 => Ok(Some(true)),
            other => Err(BytecodeError::CorruptData(format!(
                "非法 Option<bool> 字节: {other}"
            ))),
        }
    }

    fn read_slice(&mut self, n: usize) -> Result<&'a [u8], BytecodeError> {
        if self.remaining() < n {
            return Err(BytecodeError::CorruptData(format!(
                "剩余字节不足: 需要 {n}, 剩余 {}",
                self.remaining()
            )));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    fn read_f64(&mut self) -> Result<f64, BytecodeError> {
        let s = self.read_slice(8)?;
        Ok(f64::from_le_bytes(s.try_into().unwrap()))
    }

    fn read_var_u64(&mut self) -> Result<u64, BytecodeError> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            out |= ((b & 0x7F) as u64) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
            if shift >= 64 {
                return Err(BytecodeError::CorruptData("varint 溢出".into()));
            }
        }
    }

    fn read_var_i64(&mut self) -> Result<i64, BytecodeError> {
        let z = self.read_var_u64()?;
        Ok(((z >> 1) as i64) ^ (-((z & 1) as i64)))
    }

    fn read_usize(&mut self) -> Result<usize, BytecodeError> {
        let v = self.read_var_u64()?;
        usize::try_from(v)
            .map_err(|_| BytecodeError::CorruptData(format!("usize 溢出: {v}")))
    }
}

struct Decoder<'a> {
    cur: Cursor<'a>,
    pool: Vec<String>,
}

impl<'a> Decoder<'a> {
    fn read_str(&mut self) -> Result<String, BytecodeError> {
        let id = self.cur.read_usize()?;
        self.pool
            .get(id)
            .cloned()
            .ok_or_else(|| BytecodeError::CorruptData(format!("字符串池索引越界: {id}")))
    }

    fn read_opt_str(&mut self) -> Result<Option<String>, BytecodeError> {
        match self.cur.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.read_str()?)),
            other => Err(BytecodeError::CorruptData(format!(
                "非法 Option<String> 标签: {other}"
            ))),
        }
    }

    fn read_opt_i32(&mut self) -> Result<Option<i32>, BytecodeError> {
        match self.cur.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.cur.read_var_i64()? as i32)),
            other => Err(BytecodeError::CorruptData(format!(
                "非法 Option<i32> 标签: {other}"
            ))),
        }
    }

    fn read_opt_f64(&mut self) -> Result<Option<f64>, BytecodeError> {
        match self.cur.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.cur.read_f64()?)),
            other => Err(BytecodeError::CorruptData(format!(
                "非法 Option<f64> 标签: {other}"
            ))),
        }
    }

    fn read_str_vec(&mut self) -> Result<Vec<String>, BytecodeError> {
        let n = self.cur.read_usize()?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.read_str()?);
        }
        Ok(out)
    }

    fn decode_nodes(&mut self, file: &str) -> Result<Vec<Node>, BytecodeError> {
        let n = self.cur.read_usize()?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.decode_node(file)?);
        }
        Ok(out)
    }

    fn decode_node(&mut self, file: &str) -> Result<Node, BytecodeError> {
        let id = match self.cur.read_u8()? {
            1 => {
                let raw8 = self.cur.read_slice(8)?;
                hex::encode(raw8)
            }
            0 => self.read_str()?,
            other => {
                return Err(BytecodeError::CorruptData(format!(
                    "非法 Node.id 编码标签: {other}"
                )));
            }
        };
        let line = self.cur.read_usize()?;
        let stmt = self.decode_stmt(file)?;
        Ok(Node {
            id,
            span: SourceSpan {
                file: file.to_owned(),
                line,
            },
            stmt,
        })
    }

    fn decode_stmt(&mut self, file: &str) -> Result<Stmt, BytecodeError> {
        let tag = self.cur.read_u8()?;
        match tag {
            1 => Ok(Stmt::Label {
                name: self.read_str()?,
                body: self.decode_nodes(file)?,
            }),
            2 => Ok(Stmt::Say {
                who: self.read_opt_str()?,
                what: self.read_str()?,
                with_expr: self.decode_opt_expr()?,
            }),
            3 => {
                let imspec = match self.cur.read_u8()? {
                    0 => None,
                    1 => Some(self.decode_image_spec()?),
                    other => {
                        return Err(BytecodeError::CorruptData(format!(
                            "非法 Option<ImageSpec> 标签: {other}"
                        )));
                    }
                };
                let layer = self.read_opt_str()?;
                let with_expr = self.decode_opt_expr()?;
                let atl = self.decode_atl_vec()?;
                Ok(Stmt::Scene {
                    imspec,
                    layer,
                    with_expr,
                    atl,
                })
            }
            4 => Ok(Stmt::Show {
                imspec: self.decode_image_spec()?,
                with_expr: self.decode_opt_expr()?,
                atl: self.decode_atl_vec()?,
            }),
            5 => Ok(Stmt::ShowLayer {
                layer: self.read_str()?,
                at: self.decode_expr_vec()?,
                atl: self.decode_atl_vec()?,
            }),
            6 => Ok(Stmt::Hide {
                name: self.read_str_vec()?,
                layer: self.read_opt_str()?,
                with_expr: self.decode_opt_expr()?,
            }),
            7 => Ok(Stmt::With {
                expr: self.decode_expr()?,
            }),
            8 => Ok(Stmt::Play {
                channel: self.read_str()?,
                file: self.decode_expr()?,
                fadein: self.decode_opt_expr()?,
                fadeout: self.decode_opt_expr()?,
                looping: self.cur.read_opt_bool()?,
                volume: self.decode_opt_expr()?,
            }),
            9 => Ok(Stmt::Stop {
                channel: self.read_str()?,
                fadeout: self.decode_opt_expr()?,
            }),
            10 => Ok(Stmt::Queue {
                channel: self.read_str()?,
                file: self.decode_expr()?,
                looping: self.cur.read_opt_bool()?,
            }),
            11 => Ok(Stmt::Voice {
                file: self.decode_expr()?,
            }),
            12 => Ok(Stmt::VoiceSustain),
            13 => Ok(Stmt::Window {
                mode: self.read_str()?,
            }),
            14 => Ok(Stmt::Pause {
                duration: self.decode_opt_expr()?,
            }),
            15 => Ok(Stmt::Jump {
                target: self.read_str()?,
                expression: self.cur.read_bool()?,
            }),
            16 => Ok(Stmt::Call {
                target: self.read_str()?,
                expression: self.cur.read_bool()?,
            }),
            17 => Ok(Stmt::Return {
                expr: self.decode_opt_expr()?,
            }),
            18 => {
                let n = self.cur.read_usize()?;
                let mut branches = Vec::with_capacity(n);
                for _ in 0..n {
                    let cond = self.decode_opt_expr()?;
                    let body = self.decode_nodes(file)?;
                    branches.push((cond, body));
                }
                Ok(Stmt::If { branches })
            }
            19 => Ok(Stmt::While {
                condition: self.decode_expr()?,
                body: self.decode_nodes(file)?,
            }),
            20 => {
                let name = self.read_opt_str()?;
                let caption = match self.cur.read_u8()? {
                    0 => None,
                    1 => Some((self.read_opt_str()?, self.read_str()?)),
                    other => {
                        return Err(BytecodeError::CorruptData(format!(
                            "非法 Menu.caption 标签: {other}"
                        )));
                    }
                };
                let n = self.cur.read_usize()?;
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    let caption = self.read_str()?;
                    let condition = self.decode_opt_expr()?;
                    let body = self.decode_nodes(file)?;
                    items.push(MenuItem {
                        caption,
                        condition,
                        body,
                    });
                }
                Ok(Stmt::Menu {
                    name,
                    caption,
                    items,
                })
            }
            21 => Ok(Stmt::Define {
                priority: self.cur.read_var_i64()? as i32,
                target: self.read_str()?,
                value: self.decode_expr()?,
            }),
            22 => Ok(Stmt::Default {
                target: self.read_str()?,
                value: self.decode_expr()?,
            }),
            23 => Ok(Stmt::ImageDef {
                name: self.read_str_vec()?,
                value: self.decode_opt_expr()?,
                atl: self.decode_atl_vec()?,
            }),
            24 => Ok(Stmt::TransformDef {
                name: self.read_str()?,
                params: self.read_str_vec()?,
                atl: self.decode_atl_vec()?,
            }),
            25 => Ok(Stmt::LayeredImageDef(self.decode_layered_image()?)),
            26 => Ok(Stmt::NvlMode {
                mode: self.read_str()?,
                end: self.cur.read_bool()?,
            }),
            27 => {
                let action = match self.cur.read_u8()? {
                    0 => WebTextAction::Hide,
                    1 => {
                        let text = self.read_str()?;
                        let preset = self.read_str()?;
                        let duration = match self.cur.read_u8()? {
                            0 => None,
                            1 => Some(self.cur.read_f64()?),
                            other => {
                                return Err(BytecodeError::CorruptData(format!(
                                    "非法 WebText.duration 标签: {other}"
                                )));
                            }
                        };
                        WebTextAction::Show {
                            text,
                            preset,
                            duration,
                        }
                    }
                    other => {
                        return Err(BytecodeError::CorruptData(format!(
                            "未知 WebTextAction 标签: {other}"
                        )));
                    }
                };
                Ok(Stmt::WebText { action })
            }
            28 => Ok(Stmt::Dollar {
                code: self.read_str()?,
                parsed: self.decode_dollar_stmt()?,
            }),
            29 => {
                let priority = self.cur.read_var_i64()? as i32;
                let early = self.cur.read_bool()?;
                let raw = self.read_str()?;
                let n = self.cur.read_usize()?;
                let mut recognized = Vec::with_capacity(n);
                for _ in 0..n {
                    recognized.push(self.decode_recognized_config()?);
                }
                Ok(Stmt::PythonBlock {
                    priority,
                    early,
                    raw,
                    recognized,
                })
            }
            30 => Ok(Stmt::ScreenDecl(self.decode_screen_decl()?)),
            31 => Ok(Stmt::StyleDecl {
                name: self.read_str()?,
            }),
            32 => Ok(Stmt::Pass),
            op @ (33 | 49) => {
                let has_multi_tags = op == 49;
                let character = self.read_opt_str()?;
                let dialogue = self.read_str()?;
                let pose = self.read_opt_str()?;
                let expression = self.read_opt_str()?;
                let position = self.read_opt_str()?;
                let animation = self.read_opt_str()?;
                let repeat_count = self.read_opt_i32()?;
                let timed_expression = match self.cur.read_u8()? {
                    0 => None,
                    1 => {
                        let st = self.read_str()?;
                        let d = self.cur.read_f64()?;
                        let en = self.read_str()?;
                        Some((st, d, en))
                    }
                    other => {
                        return Err(BytecodeError::CorruptData(format!(
                            "非法 timed_expression 标签: {other}"
                        )));
                    }
                };
                let inline_api_token = self.read_opt_str()?;
                let dialogue_tag = self.read_opt_str()?;
                let tail_character = self.read_opt_str()?;
                let tail_pose = self.read_opt_str()?;
                let tail_expression = self.read_opt_str()?;
                let tail_animation = self.read_opt_str()?;
                let tail_repeat_count = self.read_opt_i32()?;
                let condition = match self.cur.read_u8()? {
                    0 => None,
                    1 => {
                        let var = self.read_str()?;
                        let val = self.cur.read_bool()?;
                        Some((var, val))
                    }
                    other => {
                        return Err(BytecodeError::CorruptData(format!(
                            "非法 condition 标签: {other}"
                        )));
                    }
                };
                let dialogue_tags = if has_multi_tags {
                    self.read_str_vec()?
                } else {
                    dialogue_tag.clone().into_iter().collect()
                };
                Ok(Stmt::SksSay(SksSayStmt {
                    character,
                    dialogue,
                    pose,
                    expression,
                    position,
                    animation,
                    repeat_count,
                    timed_expression,
                    inline_api_token,
                    dialogue_tag,
                    dialogue_tags,
                    tail_character,
                    tail_pose,
                    tail_expression,
                    tail_animation,
                    tail_repeat_count,
                    condition,
                }))
            }
            34 => Ok(Stmt::SksScene {
                background: self.read_str()?,
                layers: self.read_str_vec()?,
                timer: self.read_opt_f64()?,
                transition: self.read_opt_str()?,
                animation: self.read_opt_str()?,
                repeat_count: self.read_opt_i32()?,
                fx: self.read_opt_str()?,
            }),
            35 => Ok(Stmt::SksShow {
                character: self.read_str()?,
                pose: self.read_opt_str()?,
                expression: self.read_opt_str()?,
                position: self.read_opt_str()?,
                animation: self.read_opt_str()?,
                repeat_count: self.read_opt_i32()?,
            }),
            36 => Ok(Stmt::SksCg {
                character: self.read_str()?,
                pose: self.read_opt_str()?,
                expression: self.read_opt_str()?,
                position: self.read_opt_str()?,
                transition: self.read_opt_str()?,
                animation: self.read_opt_str()?,
                repeat_count: self.read_opt_i32()?,
            }),
            37 => Ok(Stmt::SksHide {
                character: self.read_str()?,
                immediate: self.cur.read_bool()?,
            }),
            38 => Ok(Stmt::SksMovie {
                file: self.read_str()?,
                timer: self.read_opt_f64()?,
                layers: self.read_str_vec()?,
                transition: self.read_opt_str()?,
                animation: self.read_opt_str()?,
                repeat_count: self.read_opt_i32()?,
            }),
            39 => Ok(Stmt::SksAnime {
                name: self.read_str()?,
                looping: self.cur.read_bool()?,
                keep: self.cur.read_bool()?,
                transition: self.read_opt_str()?,
                timer: self.read_opt_f64()?,
            }),
            40 => Ok(Stmt::SksStopAnime),
            41 => Ok(Stmt::SksCanvas {
                id: self.read_opt_str()?,
            }),
            42 => Ok(Stmt::SksFx {
                filter: self.read_str()?,
            }),
            43 => Ok(Stmt::SksShake {
                duration: self.read_opt_f64()?,
                intensity: self.read_opt_f64()?,
                target: self.read_opt_str()?,
            }),
            44 => {
                let name = self.read_str()?;
                let n = self.cur.read_usize()?;
                let mut params = Vec::with_capacity(n);
                for _ in 0..n {
                    let k = self.read_str()?;
                    let v = self.read_str()?;
                    params.push((k, v));
                }
                Ok(Stmt::SksApiCall { name, params })
            }
            45 => Ok(Stmt::SksCharacterDecl(SksCharacterDecl {
                id: self.read_str()?,
                display_name: self.read_str()?,
                resource_id: self.read_str()?,
                default_pose_id: self.read_opt_str()?,
                slot_id: self.read_opt_str()?,
                default_animation: self.read_opt_str()?,
                default_animation_repeat: self.read_opt_i32()?,
            })),
            46 => Ok(Stmt::SksPoseDecl(SksPoseDecl {
                id: self.read_str()?,
                scale: self.cur.read_f64()?,
                xcenter: self.cur.read_f64()?,
                ycenter: self.cur.read_f64()?,
                anchor: self.read_str()?,
            })),
            47 => {
                let name = self.read_str()?;
                let profile = self.read_str()?;
                let pn = self.cur.read_usize()?;
                let mut preset_properties = Vec::with_capacity(pn);
                for _ in 0..pn {
                    let k = self.read_str()?;
                    let v = self.cur.read_f64()?;
                    preset_properties.push((k, v));
                }
                let kn = self.cur.read_usize()?;
                let mut keyframes = Vec::with_capacity(kn);
                for _ in 0..kn {
                    let kind = self.read_str()?;
                    let duration = self.cur.read_f64()?;
                    let props_n = self.cur.read_usize()?;
                    let mut properties = Vec::with_capacity(props_n);
                    for _ in 0..props_n {
                        let k = self.read_str()?;
                        let v = self.cur.read_f64()?;
                        properties.push((k, v));
                    }
                    keyframes.push(SksAnimKeyframe {
                        kind,
                        duration,
                        properties,
                    });
                }
                Ok(Stmt::SksAnimationDecl(SksAnimationDecl {
                    name,
                    profile,
                    preset_properties,
                    keyframes,
                }))
            }
            48 => Ok(Stmt::SksConfigEntry {
                key: self.read_str()?,
                value: self.read_str()?,
            }),
            other => Err(BytecodeError::CorruptData(format!(
                "未知 Stmt opcode: {other}"
            ))),
        }
    }

    fn decode_image_spec(&mut self) -> Result<ImageSpec, BytecodeError> {
        Ok(ImageSpec {
            name: self.read_str_vec()?,
            at: self.decode_expr_vec()?,
            alias: self.read_opt_str()?,
            behind: self.read_str_vec()?,
            onlayer: self.read_opt_str()?,
            zorder: self.decode_opt_expr()?,
        })
    }

    fn decode_layered_image(&mut self) -> Result<LayeredImageDecl, BytecodeError> {
        let name = self.read_str()?;
        let zoom = self.decode_opt_expr()?;
        let always = self.decode_expr_vec()?;
        let g_count = self.cur.read_usize()?;
        let mut groups = Vec::with_capacity(g_count);
        for _ in 0..g_count {
            let gname = self.read_str()?;
            let a_count = self.cur.read_usize()?;
            let mut attributes = Vec::with_capacity(a_count);
            for _ in 0..a_count {
                attributes.push(self.decode_layered_attr()?);
            }
            groups.push(LayeredGroup {
                name: gname,
                attributes,
            });
        }
        let sa_count = self.cur.read_usize()?;
        let mut standalone_attrs = Vec::with_capacity(sa_count);
        for _ in 0..sa_count {
            standalone_attrs.push(self.decode_layered_attr()?);
        }
        Ok(LayeredImageDecl {
            name,
            zoom,
            always,
            groups,
            standalone_attrs,
        })
    }

    fn decode_layered_attr(&mut self) -> Result<LayeredAttribute, BytecodeError> {
        Ok(LayeredAttribute {
            name: self.read_str()?,
            is_default: self.cur.read_bool()?,
            if_all: self.read_str_vec()?,
            if_any: self.read_str_vec()?,
            if_not: self.read_str_vec()?,
            displayable: self.decode_opt_expr()?,
        })
    }

    fn decode_atl_vec(&mut self) -> Result<Vec<AtlStmt>, BytecodeError> {
        let n = self.cur.read_usize()?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            let tag = self.cur.read_u8()?;
            let stmt = match tag {
                1 => {
                    let pn = self.cur.read_usize()?;
                    let mut props = Vec::with_capacity(pn);
                    for _ in 0..pn {
                        props.push((self.read_str()?, self.decode_expr()?));
                    }
                    AtlStmt::Properties(props)
                }
                2 => {
                    let warper = self.read_str()?;
                    let duration = self.decode_expr()?;
                    let pn = self.cur.read_usize()?;
                    let mut properties = Vec::with_capacity(pn);
                    for _ in 0..pn {
                        properties.push((self.read_str()?, self.decode_expr()?));
                    }
                    AtlStmt::Interpolate {
                        warper,
                        duration,
                        properties,
                    }
                }
                3 => AtlStmt::Pause(self.decode_expr()?),
                4 => AtlStmt::Repeat(self.decode_opt_expr()?),
                other => {
                    return Err(BytecodeError::CorruptData(format!(
                        "未知 AtlStmt opcode: {other}"
                    )));
                }
            };
            out.push(stmt);
        }
        Ok(out)
    }

    fn decode_screen_decl(&mut self) -> Result<ScreenDecl, BytecodeError> {
        let name = self.read_str()?;
        let params = self.read_str_vec()?;
        let tag = self.read_opt_str()?;
        let zorder = match self.cur.read_u8()? {
            0 => None,
            1 => Some(self.cur.read_var_i64()? as i32),
            other => {
                return Err(BytecodeError::CorruptData(format!(
                    "非法 ScreenDecl.zorder 标签: {other}"
                )));
            }
        };
        let kn = self.cur.read_usize()?;
        let mut keys = Vec::with_capacity(kn);
        for _ in 0..kn {
            keys.push((self.read_str()?, self.read_str()?));
        }
        let on_show = self.read_str_vec()?;
        let on_hide = self.read_str_vec()?;
        Ok(ScreenDecl {
            name,
            params,
            tag,
            zorder,
            keys,
            on_show,
            on_hide,
        })
    }

    fn decode_recognized_config(&mut self) -> Result<RecognizedConfigStmt, BytecodeError> {
        match self.cur.read_u8()? {
            1 => Ok(RecognizedConfigStmt::TagTransform {
                tag: self.read_str()?,
                transform: self.read_str()?,
            }),
            2 => Ok(RecognizedConfigStmt::MouseParallaxTagDepth {
                tag: self.read_str()?,
                depth: self.cur.read_f64()?,
            }),
            3 => Ok(RecognizedConfigStmt::MouseParallaxNameDepth {
                name: self.read_str()?,
                depth: self.cur.read_f64()?,
            }),
            4 => Ok(RecognizedConfigStmt::BuildField {
                key: self.read_str()?,
                value: self.decode_expr()?,
            }),
            5 => Ok(RecognizedConfigStmt::ConfigField {
                key: self.read_str()?,
                value: self.decode_expr()?,
            }),
            other => Err(BytecodeError::CorruptData(format!(
                "未知 RecognizedConfigStmt 标签: {other}"
            ))),
        }
    }

    fn decode_dollar_stmt(&mut self) -> Result<DollarStmt, BytecodeError> {
        match self.cur.read_u8()? {
            1 => Ok(DollarStmt::Assign {
                target: self.read_str()?,
                value: self.decode_expr()?,
            }),
            2 => Ok(DollarStmt::AugAssign {
                target: self.read_str()?,
                op: bin_op_from_u8(self.cur.read_u8()?)?,
                value: self.decode_expr()?,
            }),
            3 => Ok(DollarStmt::Expr(self.decode_expr()?)),
            other => Err(BytecodeError::CorruptData(format!(
                "未知 DollarStmt 标签: {other}"
            ))),
        }
    }

    fn decode_opt_expr(&mut self) -> Result<Option<Expr>, BytecodeError> {
        match self.cur.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.decode_expr()?)),
            other => Err(BytecodeError::CorruptData(format!(
                "非法 Option<Expr> 标签: {other}"
            ))),
        }
    }

    fn decode_expr_vec(&mut self) -> Result<Vec<Expr>, BytecodeError> {
        let n = self.cur.read_usize()?;
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.decode_expr()?);
        }
        Ok(out)
    }

    fn decode_expr(&mut self) -> Result<Expr, BytecodeError> {
        match self.cur.read_u8()? {
            0 => Ok(Expr::None),
            1 => Ok(Expr::Bool(self.cur.read_bool()?)),
            2 => Ok(Expr::Int(self.cur.read_var_i64()?)),
            3 => Ok(Expr::Float(self.cur.read_f64()?)),
            4 => Ok(Expr::Str(self.read_str()?)),
            5 => Ok(Expr::Ident(self.read_str()?)),
            6 => Ok(Expr::Attr {
                object: Box::new(self.decode_expr()?),
                attr: self.read_str()?,
            }),
            7 => Ok(Expr::Index {
                object: Box::new(self.decode_expr()?),
                index: Box::new(self.decode_expr()?),
            }),
            8 => Ok(Expr::List(self.decode_expr_vec()?)),
            9 => Ok(Expr::Tuple(self.decode_expr_vec()?)),
            10 => {
                let n = self.cur.read_usize()?;
                let mut pairs = Vec::with_capacity(n);
                for _ in 0..n {
                    pairs.push((self.decode_expr()?, self.decode_expr()?));
                }
                Ok(Expr::Dict(pairs))
            }
            11 => Ok(Expr::Unary {
                op: unary_op_from_u8(self.cur.read_u8()?)?,
                operand: Box::new(self.decode_expr()?),
            }),
            12 => Ok(Expr::Binary {
                op: bin_op_from_u8(self.cur.read_u8()?)?,
                left: Box::new(self.decode_expr()?),
                right: Box::new(self.decode_expr()?),
            }),
            13 => {
                let callee = Box::new(self.decode_expr()?);
                let args = self.decode_expr_vec()?;
                let kn = self.cur.read_usize()?;
                let mut kwargs = Vec::with_capacity(kn);
                for _ in 0..kn {
                    kwargs.push((self.read_str()?, self.decode_expr()?));
                }
                Ok(Expr::Call {
                    callee,
                    args,
                    kwargs,
                })
            }
            14 => Ok(Expr::Ternary {
                condition: Box::new(self.decode_expr()?),
                then_expr: Box::new(self.decode_expr()?),
                else_expr: Box::new(self.decode_expr()?),
            }),
            other => Err(BytecodeError::CorruptData(format!(
                "未知 Expr opcode: {other}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse_rpy_file;
    use std::path::Path;

    #[test]
    fn roundtrip_and_strip_source_on_synthetic_script() {
        let src = r##"
# 绝密注释：绝不应出现在预编译字节码里
init -1 python:
    config.tag_transform["heroine"] = "heroine_fit"
    secret_comment_var = "NEVER_LEAK_PYTHON_RAW"

init python:
    unused_helper = "PURE_UNUSED_PYTHON"

define hc = Character("女主", who_color="#f4d56a")
default affection = 0

screen dummy_screen():
    text "UNUSED_SCREEN"

label start:
    scene bg alley with dissolve
    show heroine happy at center:
        linear 0.3 alpha 1.0
    $ affection += 1
    hc "你好，示例世界。"
    menu:
        "继续":
            pass
            jump next_part
        "回头":
            return

label next_part:
    play music "assets/music/bgm.ogg" fadein 1.0 volume 0.8
    voice "assets/voice/cp1_001.ogg"
    pause 0.5
    return
"##;
        let sf = parse_rpy_file("codes/test.rpy", src).unwrap();

        // 1. 不剥离源码时应做到 100% 全等回环
        let full_opts = BytecodeOptions {
            strip_source: false,
            compress: true,
            obfuscate: true,
        };
        let (full_bytes, _) = encode_script_bundle(&[sf.clone()], &full_opts).unwrap();
        let decoded_full = decode_script_bundle(&full_bytes).unwrap();
        assert_eq!(decoded_full, vec![sf.clone()]);

        // 2. 默认发布模式（剥离源码 + 压缩 + 混淆）
        let (rel_bytes, stats) =
            encode_script_bundle(&[sf.clone()], &BytecodeOptions::default()).unwrap();
        assert_eq!(&rel_bytes[0..8], SAKIBC_MAGIC);
        assert_eq!(stats.file_count, 1);

        // 原始字节流里不应包含任何明文源码/台词/注释
        let haystack = String::from_utf8_lossy(&rel_bytes);
        assert!(!haystack.contains("绝密注释"));
        assert!(!haystack.contains("NEVER_LEAK_PYTHON_RAW"));
        assert!(!haystack.contains("PURE_UNUSED_PYTHON"));
        assert!(!haystack.contains("你好，示例世界"));

        // 解码后也不应保留 PythonBlock.raw / Dollar.code / ScreenDecl / Pass / 空 PythonBlock
        let decoded = decode_script_bundle(&rel_bytes).unwrap();
        assert_eq!(decoded.len(), 1);
        let stmts = &decoded[0].statements;
        assert!(!stmts.iter().any(|n| matches!(n.stmt, Stmt::ScreenDecl(_))));
        let py_blocks: Vec<_> = stmts
            .iter()
            .filter_map(|n| match &n.stmt {
                Stmt::PythonBlock { raw, recognized, .. } => Some((raw, recognized)),
                _ => None,
            })
            .collect();
        assert_eq!(py_blocks.len(), 1, "空 PythonBlock 应被剔除，只保留有 recognized 的块");
        assert!(py_blocks[0].0.is_empty(), "PythonBlock.raw 必须已被剥离");
        assert_eq!(py_blocks[0].1.len(), 1);

        // 检查 label 内 Dollar.code 已剥离且 Pass 已剔除，但所有剩余 Node.id 不变
        let orig_label = sf
            .statements
            .iter()
            .find_map(|n| match &n.stmt {
                Stmt::Label { name, body } if name == "start" => Some(body),
                _ => None,
            })
            .unwrap();
        let dec_label = stmts
            .iter()
            .find_map(|n| match &n.stmt {
                Stmt::Label { name, body } if name == "start" => Some(body),
                _ => None,
            })
            .unwrap();
        let dollar = dec_label
            .iter()
            .find_map(|n| match &n.stmt {
                Stmt::Dollar { code, parsed } => Some((code, parsed)),
                _ => None,
            })
            .unwrap();
        assert!(dollar.0.is_empty(), "Dollar.code 必须已被剥离");
        assert!(matches!(dollar.1, DollarStmt::AugAssign { .. }));

        let orig_say_id = orig_label
            .iter()
            .find(|n| matches!(n.stmt, Stmt::Say { .. }))
            .unwrap()
            .id
            .clone();
        let dec_say_id = dec_label
            .iter()
            .find(|n| matches!(n.stmt, Stmt::Say { .. }))
            .unwrap()
            .id
            .clone();
        assert_eq!(orig_say_id, dec_say_id, "内容寻址 Node.id 必须 100% 保持一致");

        // 3. 篡改任意字节必须触发校验和错误
        let mut tampered = rel_bytes.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 0x5A;
        assert!(decode_script_bundle(&tampered).is_err());
    }

    #[test]
    fn roundtrip_all_real_rpy_project_files() {
        let Ok(project_root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let root = Path::new(&project_root).join("game/codes");
        if !root.is_dir() {
            return;
        }
        let mut paths = Vec::new();
        fn collect(base: &Path, dir: &Path, out: &mut Vec<(String, std::path::PathBuf)>) {
            let Ok(rd) = std::fs::read_dir(dir) else { return };
            let mut entries: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            entries.sort();
            for p in entries {
                if p.is_dir() {
                    collect(base, &p, out);
                } else if p.extension().and_then(|e| e.to_str()) == Some("rpy") {
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    out.push((format!("codes/{rel}"), p));
                }
            }
        }
        collect(&root, &root, &mut paths);
        assert!(!paths.is_empty());

        let mut files = Vec::with_capacity(paths.len());
        let mut raw_rpy_bytes = 0usize;
        for (rel, full) in &paths {
            let src = std::fs::read_to_string(full).unwrap();
            raw_rpy_bytes += src.len();
            files.push(parse_rpy_file(rel, &src).unwrap());
        }

        let (bc, stats) = encode_script_bundle(&files, &BytecodeOptions::default()).unwrap();
        let decoded = decode_script_bundle(&bc).unwrap();
        assert_eq!(decoded.len(), files.len());
        println!(
            "[sakibc] {} 个 .rpy ({:.1} KB) -> scripts.sakibc ({:.1} KB, 字符串池 {} 项, 语句 {} 条)",
            stats.file_count,
            raw_rpy_bytes as f64 / 1024.0,
            stats.encoded_bytes as f64 / 1024.0,
            stats.string_pool_count,
            stats.statement_count,
        );
    }

    #[test]
    fn sks_scene_inline_fx_parses_into_stmt_and_roundtrips_bytecode() {
        let src = r#"
label start
scene [chapter0,title:bottom=0.0 left=0.0 zoom=0.3] timer 5.0 fx blur
"done"
"#;
        let sf = crate::parse_script_file("GameScript/labels/chapter0.sks", src).unwrap();
        let Stmt::Label { body, .. } = &sf.statements[0].stmt else {
            panic!("expected label");
        };
        assert_eq!(body.len(), 2, "fx 应内联在 SksScene 上，不再拆成独立 SksFx");
        match &body[0].stmt {
            Stmt::SksScene {
                background,
                layers,
                timer,
                fx,
                ..
            } => {
                assert_eq!(background, "chapter0");
                assert_eq!(
                    layers,
                    &vec![
                        "chapter0".to_string(),
                        "title:bottom=0.0 left=0.0 zoom=0.3".to_string()
                    ]
                );
                assert_eq!(*timer, Some(5.0));
                assert_eq!(fx.as_deref(), Some("blur"));
            }
            other => panic!("expected SksScene, got {other:?}"),
        }

        let (bc, _) = encode_script_bundle(&[sf.clone()], &BytecodeOptions::default()).unwrap();
        let decoded = decode_script_bundle(&bc).unwrap();
        assert_eq!(decoded, vec![sf]);
    }
}
