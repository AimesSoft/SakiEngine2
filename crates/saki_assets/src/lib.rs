//! 跨平台资源存储（`AssetStore`）、存档存储（`SaveStorage`）、项目配置（`saki.config.json`）
//! 与 `.sakipak` / `.rpa` / `media_parts` 支持。全部采用纯 Rust 实现，便于移植到 WASM 与主机。

pub mod build_fingerprint;
pub mod sakipak;

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub use sakipak::{
    DEFAULT_SAKIPAK_XOR_KEY, SAKIPAK_MAGIC, SAKIPAK_VERSION, SakipakArchive, SakipakEntryMeta,
    SakipakMemArchive, SakipakOptions, SakipakStats, SakipakWriter, pack_directory_to_sakipak,
};

#[derive(Debug, Error)]
pub enum AssetError {
    #[error("资源不存在: {0}")]
    NotFound(String),
    #[error("非法路径: {0}")]
    InvalidPath(String),
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 解析错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("图片解码错误: {0}")]
    Image(#[from] image::ImageError),
    #[error("配置校验失败: {0}")]
    InvalidConfig(String),
    #[error("归档格式错误: {0}")]
    Archive(String),
}

pub type Result<T> = std::result::Result<T, AssetError>;

/// 引擎统一音频无扩展名试探优先级。
pub const AUDIO_PROBE_EXTENSIONS: &[&str] = &["ogg", "flac", "wav", "mp3", "m4a", "opus"];

/// 引擎统一视频无扩展名试探优先级。
pub const VIDEO_PROBE_EXTENSIONS: &[&str] = &["mp4", "webm", "mkv", "mov"];

/// 引擎统一视频默认子目录前缀。
pub const DEFAULT_VIDEO_SUB_PREFIXES: &[&str] = &["movies", "videos"];

/// 规范化游戏内部逻辑路径（统一使用正斜杠，禁止路径穿越）。
pub fn normalize_asset_path(raw: &str) -> Result<String> {
    let replaced = raw.replace('\\', "/");
    let trimmed = replaced.trim_start_matches('/');
    let mut parts = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(AssetError::InvalidPath(raw.to_string()));
        }
        parts.push(seg);
    }
    Ok(parts.join("/"))
}

/// 统一逻辑资源路径规范化（面向全仓调用方）：
/// - `trim` 去除首尾空白；
/// - 反斜杠 `\` 统一转为 `/`；
/// - 剥离开头连续 `./` 与 `/`、折叠连续 `//` 与中间 `.` 段；
/// - 保留原始大小写（因为物理路径或归档键可能区分大小写），保留 `..` 供下游安全校验拦截。
pub fn normalize_logical_asset_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced = trimmed.replace('\\', "/");
    let mut parts = Vec::new();
    for seg in replaced.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        parts.push(seg);
    }
    parts.join("/")
}

/// 若规范路径以 `Assets/` 或 `assets/`（ASCII 大小写不敏感）开头，则剥离该首段；否则返回原串。
pub fn strip_assets_root_prefix(norm: &str) -> &str {
    strip_prefix_dir_ignore_ascii_case(norm, "assets").unwrap_or(norm)
}

/// 基于统一逻辑路径按稳定优先顺序生成去重候选路径列表：
/// 1. `norm`（原规范路径）
/// 2. `stripped`（剥离 `Assets/` / `assets/` 首段后的路径，若与 `norm` 不同）
/// 3. `Assets/{stripped}`、`assets/{stripped}`
/// 4. 对每个 `sub`（规范化去除首尾 `/`）：若 `stripped` 尚未以 `{sub}/` 开头，生成
///    `{sub}/{stripped}`、`Assets/{sub}/{stripped}`、`assets/{sub}/{stripped}`。
pub fn expand_asset_path_candidates(raw: &str, extra_sub_prefixes: &[&str]) -> Vec<String> {
    let norm = normalize_logical_asset_path(raw);
    if norm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(3 + extra_sub_prefixes.len() * 3);
    let push_unique = |list: &mut Vec<String>, cand: String| {
        if !cand.is_empty() && !list.iter().any(|existing| existing == &cand) {
            list.push(cand);
        }
    };

    push_unique(&mut out, norm.clone());
    let stripped = strip_assets_root_prefix(&norm);
    if !stripped.is_empty() {
        push_unique(&mut out, stripped.to_string());
        push_unique(&mut out, format!("Assets/{stripped}"));
        push_unique(&mut out, format!("assets/{stripped}"));
    }

    if !stripped.is_empty() {
        for raw_sub in extra_sub_prefixes {
            let sub = normalize_logical_asset_path(raw_sub);
            if sub.is_empty() || sub.eq_ignore_ascii_case("assets") {
                continue;
            }
            if strip_prefix_dir_ignore_ascii_case(stripped, &sub).is_some() {
                continue;
            }
            if let Some(sub_stripped) = strip_prefix_dir_ignore_ascii_case(&sub, "assets") {
                if sub_stripped.is_empty()
                    || strip_prefix_dir_ignore_ascii_case(stripped, sub_stripped).is_some()
                {
                    continue;
                }
                push_unique(&mut out, format!("{sub}/{stripped}"));
                push_unique(&mut out, format!("{sub_stripped}/{stripped}"));
                push_unique(&mut out, format!("Assets/{sub_stripped}/{stripped}"));
                push_unique(&mut out, format!("assets/{sub_stripped}/{stripped}"));
            } else {
                push_unique(&mut out, format!("{sub}/{stripped}"));
                push_unique(&mut out, format!("Assets/{sub}/{stripped}"));
                push_unique(&mut out, format!("assets/{sub}/{stripped}"));
            }
        }
    }

    out
}

/// 遍历 `expand_asset_path_candidates` 返回首个 `store.exists(&cand)` 命中的真实逻辑路径。
pub fn resolve_asset_path_in_store(
    store: &dyn AssetStore,
    raw: &str,
    extra_sub_prefixes: &[&str],
) -> Option<String> {
    for cand in expand_asset_path_candidates(raw, extra_sub_prefixes) {
        if store.exists(&cand) {
            return Some(cand);
        }
    }
    None
}

/// 按统一候选路径顺序查找并直接读取资源字节，返回 `(命中逻辑路径, 字节内容)`。
pub fn read_asset_bytes_resolved(
    store: &dyn AssetStore,
    raw: &str,
    extra_sub_prefixes: &[&str],
) -> Option<(String, Vec<u8>)> {
    for cand in expand_asset_path_candidates(raw, extra_sub_prefixes) {
        if let Ok(bytes) = store.read_bytes(&cand) {
            return Some((cand, bytes));
        }
    }
    None
}

fn has_known_file_extension(norm: &str, known_exts: &[&str]) -> bool {
    let file_name = norm.rsplit('/').next().unwrap_or(norm);
    let Some((_, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    known_exts.iter().any(|k| ext.eq_ignore_ascii_case(k))
}

/// 在 `AssetStore` 中解析音频资源路径：
/// - 先按 `expand_asset_path_candidates(raw, default_channel_dirs)` 直接查找；
/// - 若未命中且文件名未带已知音频扩展名，则按引擎统一优先级
///   `["ogg", "flac", "wav", "mp3", "m4a", "opus"]` 试探扩展名。
pub fn resolve_audio_path_in_store(
    store: &dyn AssetStore,
    raw: &str,
    default_channel_dirs: &[&str],
) -> Option<String> {
    let norm = normalize_logical_asset_path(raw);
    if norm.is_empty() {
        return None;
    }
    if let Some(hit) = resolve_asset_path_in_store(store, &norm, default_channel_dirs) {
        return Some(hit);
    }
    const KNOWN_AUDIO_EXTS: &[&str] = &["ogg", "flac", "wav", "mp3", "m4a", "opus", "aac", "wma"];
    if has_known_file_extension(&norm, KNOWN_AUDIO_EXTS) {
        return None;
    }
    for cand in expand_asset_path_candidates(&norm, default_channel_dirs) {
        for ext in AUDIO_PROBE_EXTENSIONS {
            let with_ext = format!("{cand}.{ext}");
            if store.exists(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

/// 在 `AssetStore` 中解析视频资源路径：
/// - 默认子目录前缀为 `["movies", "videos"]`；
/// - 同时兼容普通资源（`exists`）与 Web/WASM 外部流式媒体映射（`resolve_disk_path`）；
/// - 若未命中且文件名未带已知视频扩展名，则按引擎统一优先级
///   `["mp4", "webm", "mkv", "mov"]` 试探扩展名。
pub fn resolve_video_path_in_store(store: &dyn AssetStore, raw: &str) -> Option<String> {
    let norm = normalize_logical_asset_path(raw);
    if norm.is_empty() {
        return None;
    }
    let has_video = |cand: &str| store.exists(cand) || store.resolve_disk_path(cand).is_some();
    for cand in expand_asset_path_candidates(&norm, DEFAULT_VIDEO_SUB_PREFIXES) {
        if has_video(&cand) {
            return Some(cand);
        }
    }
    const KNOWN_VIDEO_EXTS: &[&str] = &["mp4", "webm", "mkv", "mov", "avi", "m4v", "ogv"];
    if has_known_file_extension(&norm, KNOWN_VIDEO_EXTS) {
        return None;
    }
    for cand in expand_asset_path_candidates(&norm, DEFAULT_VIDEO_SUB_PREFIXES) {
        for ext in VIDEO_PROBE_EXTENSIONS {
            let with_ext = format!("{cand}.{ext}");
            if has_video(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

fn strip_prefix_dir_exact<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    rest.strip_prefix('/')
}

fn strip_prefix_dir_ignore_ascii_case<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if path.len() <= prefix.len() || !path.is_char_boundary(prefix.len()) {
        return None;
    }
    if path.as_bytes()[prefix.len()] != b'/' {
        return None;
    }
    if !path[..prefix.len()].eq_ignore_ascii_case(prefix) {
        return None;
    }
    Some(&path[prefix.len() + 1..])
}

/// 过滤并规范化虚拟资源根前缀（剔除绝对路径、空串、`..`，保序去重）。
pub fn sanitize_virtual_roots(raw: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for item in raw {
        let trimmed = item.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('/')
            || trimmed.starts_with('\\')
            || Path::new(trimmed).is_absolute()
            || (trimmed.len() >= 2
                && trimmed.as_bytes()[0].is_ascii_alphabetic()
                && trimmed.as_bytes()[1] == b':')
        {
            continue;
        }
        let Ok(norm) = normalize_asset_path(trimmed) else {
            continue;
        };
        if norm.is_empty() || out.iter().any(|existing| existing == &norm) {
            continue;
        }
        out.push(norm);
    }
    out
}

/// 按优先级展开逻辑路径与 `virtual_roots` 组合候选（保序去重）：
/// 1. 候选 0 恒为原始 `norm`（根目录资源最高优先级）；
/// 2. 依次遍历每条 `prefix`：
///    - 若 `norm` 精确以 `"{prefix}/"` 开头：不重复追加原串，记录剥离前缀后的 `<rel>` 作为末尾最低优先级兜底；
///    - 若 `norm` 忽略 ASCII 大小写以 `"{prefix}/"` 开头：追加大小写规范化后的 `"{prefix}/{rel}"`，并记录 `<rel>` 兜底；
///    - 否则追加 `"{prefix}/{norm}"`；
/// 3. 将所有兜底 `<rel>` 按序去重追加到候选末尾。
pub fn expand_virtual_root_candidates(norm: &str, virtual_roots: &[String]) -> Vec<String> {
    let mut candidates = Vec::with_capacity(1 + virtual_roots.len());
    candidates.push(norm.to_string());
    if norm.is_empty() || virtual_roots.is_empty() {
        return candidates;
    }
    let mut fallbacks = Vec::new();
    let push_unique = |list: &mut Vec<String>, val: String| {
        if !val.is_empty() && !list.iter().any(|existing| existing == &val) {
            list.push(val);
        }
    };

    for prefix in virtual_roots {
        if prefix.is_empty() {
            continue;
        }
        if let Some(rel) = strip_prefix_dir_exact(norm, prefix) {
            if !rel.is_empty() {
                push_unique(&mut fallbacks, rel.to_string());
            }
        } else if let Some(rel) = strip_prefix_dir_ignore_ascii_case(norm, prefix) {
            if !rel.is_empty() {
                push_unique(&mut candidates, format!("{prefix}/{rel}"));
                push_unique(&mut fallbacks, rel.to_string());
            }
        } else {
            push_unique(&mut candidates, format!("{prefix}/{norm}"));
        }
    }
    for fb in fallbacks {
        push_unique(&mut candidates, fb);
    }
    candidates
}

/// 将 `seen` 中位于各虚拟根前缀下的路径投影出无前缀别名（与开发期多根展开的 `list_files()` 视图对齐）。
pub fn project_virtual_root_aliases(seen: &mut BTreeMap<String, ()>, virtual_roots: &[String]) {
    if virtual_roots.is_empty() {
        return;
    }
    let mut aliases = Vec::new();
    for key in seen.keys() {
        for prefix in virtual_roots {
            if prefix.is_empty() {
                continue;
            }
            if let Some(rel) = strip_prefix_dir_ignore_ascii_case(key, prefix) {
                if !rel.is_empty() {
                    aliases.push(rel.to_string());
                }
            }
        }
    }
    for alias in aliases {
        seen.insert(alias, ());
    }
}

/// 与 `sakipak::xor_transform_in_place` 逐字节等价的 O(1) 顺序 / 随机可寻址流式 XOR 还原器。
#[derive(Debug, Clone)]
struct SakipakXorStream {
    key: u64,
    salt: u64,
    init_state: u64,
    cached_block: u64,
    state: u64,
    mask: [u8; 8],
}

impl SakipakXorStream {
    fn new(key: u64, salt: u64) -> Self {
        let mut init_state = key ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if init_state == 0 {
            init_state = 0xD1B5_4A32_D192_ED03;
        }
        Self {
            key,
            salt,
            init_state,
            cached_block: u64::MAX,
            state: init_state,
            mask: [0u8; 8],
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

    fn ensure_block(&mut self, target_block: u64) {
        if self.cached_block == target_block {
            return;
        }
        if self.cached_block != u64::MAX && target_block > self.cached_block {
            let steps = target_block - self.cached_block;
            for _ in 0..steps {
                self.state = Self::splitmix64_next(self.state);
            }
        } else {
            self.state = self.init_state;
            for _ in 0..=target_block {
                self.state = Self::splitmix64_next(self.state);
            }
        }
        self.cached_block = target_block;
        self.mask = self.state.to_le_bytes();
    }

    fn apply_in_place(&mut self, start_pos: u64, buf: &mut [u8]) {
        if self.key == 0 || buf.is_empty() {
            return;
        }
        let mut cur = start_pos;
        let mut offset = 0usize;
        while offset < buf.len() {
            let block = cur / 8;
            self.ensure_block(block);
            let in_block = (cur % 8) as usize;
            let take = (8 - in_block).min(buf.len() - offset);
            for i in 0..take {
                buf[offset + i] ^= self.mask[in_block + i];
            }
            cur += take as u64;
            offset += take;
        }
    }
}

/// 轻量可重开流式资源描述符（不持有打开的文件描述符，支持后台音频流循环重绕与队列延迟启动）。
#[derive(Debug, Clone)]
pub struct AssetStreamHandle {
    inner: AssetStreamHandleInner,
}

#[derive(Debug, Clone)]
enum AssetStreamHandleInner {
    File {
        path: PathBuf,
        len: u64,
    },
    BoundedFile {
        path: PathBuf,
        start: u64,
        len: u64,
        xor_key: Option<(u64, u64)>,
    },
    Memory(std::sync::Arc<Vec<u8>>),
}

impl AssetStreamHandle {
    pub fn from_shared_bytes(bytes: std::sync::Arc<Vec<u8>>) -> Self {
        Self {
            inner: AssetStreamHandleInner::Memory(bytes),
        }
    }

    pub fn byte_len(&self) -> Option<u64> {
        match &self.inner {
            AssetStreamHandleInner::File { len, .. } => Some(*len),
            AssetStreamHandleInner::BoundedFile { len, .. } => Some(*len),
            AssetStreamHandleInner::Memory(bytes) => Some(bytes.len() as u64),
        }
    }

    pub fn is_memory_backed(&self) -> bool {
        matches!(self.inner, AssetStreamHandleInner::Memory(_))
    }

    pub fn shared_bytes(&self) -> Option<std::sync::Arc<Vec<u8>>> {
        match &self.inner {
            AssetStreamHandleInner::Memory(bytes) => Some(std::sync::Arc::clone(bytes)),
            _ => None,
        }
    }

    /// 打开一个独立的只读 `AssetStream`（各自拥有独立的文件偏移量，安全无竞态）。
    pub fn open(&self) -> Result<AssetStream> {
        match &self.inner {
            AssetStreamHandleInner::File { path, .. } => AssetStream::open_file(path),
            AssetStreamHandleInner::BoundedFile {
                path,
                start,
                len,
                xor_key,
            } => match *xor_key {
                Some((key, salt)) => AssetStream::open_sakipak_stream(path, *start, *len, key, true, salt),
                None => AssetStream::open_bounded_file(path, *start, *len),
            },
            AssetStreamHandleInner::Memory(bytes) => {
                Ok(AssetStream::from_shared_bytes(std::sync::Arc::clone(bytes)))
            }
        }
    }
}

/// 跨平台只读可随机寻址流式资源句柄（实现 `Read + Seek + Send + Sync`）：
/// - 散文件直接持有 `std::fs::File`（零整文件堆拷贝）；
/// - `.sakipak` / `.rpa` 未压缩条目直接持有封包 `std::fs::File` 的有界切片视图（支持流式 XOR 还原）；
/// - 仅当封包条目经压缩或处于纯内存仓库时才回退为内存缓冲。
#[derive(Debug)]
pub struct AssetStream {
    inner: AssetStreamInner,
}

#[derive(Debug, Clone)]
struct SharedBytes(std::sync::Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Debug)]
enum AssetStreamInner {
    File {
        path: PathBuf,
        file: fs::File,
        len: u64,
    },
    BoundedFile {
        path: PathBuf,
        file: fs::File,
        start: u64,
        len: u64,
        pos: u64,
        xor: Option<SakipakXorStream>,
    },
    Memory {
        cursor: std::io::Cursor<SharedBytes>,
        len: u64,
    },
}

impl AssetStream {
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self::from_shared_bytes(std::sync::Arc::new(bytes))
    }

    pub fn from_shared_bytes(bytes: std::sync::Arc<Vec<u8>>) -> Self {
        let len = bytes.len() as u64;
        Self {
            inner: AssetStreamInner::Memory {
                cursor: std::io::Cursor::new(SharedBytes(bytes)),
                len,
            },
        }
    }

    pub fn open_file(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        let file = fs::File::open(&path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            inner: AssetStreamInner::File { path, file, len },
        })
    }

    pub fn open_bounded_file(path: impl Into<PathBuf>, start: u64, len: u64) -> Result<Self> {
        let path = path.into();
        let mut file = fs::File::open(&path)?;
        file.seek(SeekFrom::Start(start))?;
        Ok(Self {
            inner: AssetStreamInner::BoundedFile {
                path,
                file,
                start,
                len,
                pos: 0,
                xor: None,
            },
        })
    }

    fn open_sakipak_stream(
        path: impl Into<PathBuf>,
        start: u64,
        len: u64,
        xor_key: u64,
        obfuscated: bool,
        salt: u64,
    ) -> Result<Self> {
        let path = path.into();
        let mut file = fs::File::open(&path)?;
        file.seek(SeekFrom::Start(start))?;
        let xor = if obfuscated && xor_key != 0 {
            Some(SakipakXorStream::new(xor_key, salt))
        } else {
            None
        };
        Ok(Self {
            inner: AssetStreamInner::BoundedFile {
                path,
                file,
                start,
                len,
                pos: 0,
                xor,
            },
        })
    }

    pub fn is_seekable(&self) -> bool {
        true
    }

    pub fn byte_len(&self) -> Option<u64> {
        match &self.inner {
            AssetStreamInner::File { len, .. } => Some(*len),
            AssetStreamInner::BoundedFile { len, .. } => Some(*len),
            AssetStreamInner::Memory { len, .. } => Some(*len),
        }
    }

    pub fn is_memory_backed(&self) -> bool {
        matches!(self.inner, AssetStreamInner::Memory { .. })
    }

    pub fn shared_bytes(&self) -> Option<std::sync::Arc<Vec<u8>>> {
        match &self.inner {
            AssetStreamInner::Memory { cursor, .. } => Some(std::sync::Arc::clone(&cursor.get_ref().0)),
            _ => None,
        }
    }

    /// 导出可独立重新打开的轻量句柄（文件/封包流仅保留路径与切片元数据，不额外占用 FD 或内存）。
    pub fn reopen_handle(&self) -> AssetStreamHandle {
        match &self.inner {
            AssetStreamInner::File { path, len, .. } => AssetStreamHandle {
                inner: AssetStreamHandleInner::File {
                    path: path.clone(),
                    len: *len,
                },
            },
            AssetStreamInner::BoundedFile {
                path,
                start,
                len,
                xor,
                ..
            } => AssetStreamHandle {
                inner: AssetStreamHandleInner::BoundedFile {
                    path: path.clone(),
                    start: *start,
                    len: *len,
                    xor_key: xor.as_ref().map(|x| (x.key, x.salt)),
                },
            },
            AssetStreamInner::Memory { cursor, .. } => AssetStreamHandle {
                inner: AssetStreamHandleInner::Memory(std::sync::Arc::clone(&cursor.get_ref().0)),
            },
        }
    }
}

impl Read for AssetStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.inner {
            AssetStreamInner::File { file, .. } => file.read(buf),
            AssetStreamInner::BoundedFile {
                file,
                len,
                pos,
                xor,
                ..
            } => {
                if *pos >= *len || buf.is_empty() {
                    return Ok(0);
                }
                let remaining = (*len - *pos) as usize;
                let max_read = buf.len().min(remaining);
                let n = file.read(&mut buf[..max_read])?;
                if n > 0 {
                    if let Some(xor_stream) = xor.as_mut() {
                        xor_stream.apply_in_place(*pos, &mut buf[..n]);
                    }
                    *pos += n as u64;
                }
                Ok(n)
            }
            AssetStreamInner::Memory { cursor, .. } => cursor.read(buf),
        }
    }
}

impl Seek for AssetStream {
    fn seek(&mut self, pos_req: SeekFrom) -> std::io::Result<u64> {
        match &mut self.inner {
            AssetStreamInner::File { file, .. } => file.seek(pos_req),
            AssetStreamInner::BoundedFile {
                file,
                start,
                len,
                pos,
                ..
            } => {
                let target: i128 = match pos_req {
                    SeekFrom::Start(off) => off as i128,
                    SeekFrom::Current(delta) => *pos as i128 + delta as i128,
                    SeekFrom::End(delta) => *len as i128 + delta as i128,
                };
                if target < 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "cannot seek before start of bounded asset stream",
                    ));
                }
                let clamped = (target as u64).min(*len);
                let phys = start.checked_add(clamped).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "bounded asset stream offset overflow",
                    )
                })?;
                file.seek(SeekFrom::Start(phys))?;
                *pos = clamped;
                Ok(clamped)
            }
            AssetStreamInner::Memory { cursor, .. } => cursor.seek(pos_req),
        }
    }
}

/// 跨平台只读资源抽象（桌面读本地目录/`.rpa`/`.sakipak`，WASM 走内存分块 `.sakipak` + `media/` URL，主机走 VFS）。
pub trait AssetStore: Send + Sync {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>>;
    fn exists(&self, logical_path: &str) -> bool;
    fn list_files(&self) -> Vec<String>;
    fn byte_len(&self, _logical_path: &str) -> Option<u64> {
        None
    }
    /// 打开只读流式资源句柄（桌面端散文件与 `.sakipak` 未压缩条目零整文件堆拷贝直读；压缩条目或内存仓回退内存缓冲）。
    fn open_stream(&self, logical_path: &str) -> Result<AssetStream> {
        Ok(AssetStream::from_bytes(self.read_bytes(logical_path)?))
    }
    fn read_text(&self, logical_path: &str) -> Result<String> {
        let bytes = self.read_bytes(logical_path)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
    fn resolve_disk_path(&self, _logical_path: &str) -> Option<PathBuf> {
        None
    }

    /// 扫描指定目录下的背景图，返回 `(image_name, logical_path)` 列表（对应原 `auto_backgrounds.rpy`）。
    fn discover_auto_backgrounds(&self, prefix: &str) -> Vec<(String, String)> {
        let norm_prefix = normalize_asset_path(prefix).unwrap_or_default();
        let norm_prefix = if norm_prefix.ends_with('/') || norm_prefix.is_empty() {
            norm_prefix
        } else {
            format!("{norm_prefix}/")
        };
        let mut result = Vec::new();
        for rel in self.list_files() {
            if !rel.starts_with(&norm_prefix) {
                continue;
            }
            let lower = rel.to_ascii_lowercase();
            if !(lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".webp"))
            {
                continue;
            }
            let sub = &rel[norm_prefix.len()..];
            let stem = match sub.rfind('.') {
                Some(idx) => &sub[..idx],
                None => sub,
            };
            let tokens: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
            if tokens.is_empty() {
                continue;
            }
            let image_name = format!("bg {}", tokens.join(" "));
            result.push((image_name, rel));
        }
        result
    }
}

/// 内存分块 `.sakipak` + 可选散字节与外部流式媒体 URL 映射（面向 Web/WASM 预下载全量缓存）。
#[derive(Default)]
pub struct MemoryAssetStore {
    chunks: Vec<SakipakMemArchive>,
    pak_index: HashMap<String, (usize, SakipakEntryMeta)>,
    pak_index_lower: HashMap<String, String>,
    loose: HashMap<String, Vec<u8>>,
    loose_lower: HashMap<String, String>,
    media_uris: HashMap<String, String>,
    media_uris_lower: HashMap<String, String>,
    virtual_roots: Vec<String>,
}

enum MemoryAssetHit<'a> {
    Loose(&'a [u8]),
    Pak(usize, &'a SakipakEntryMeta),
}

impl MemoryAssetStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_virtual_roots(&mut self, roots: Vec<String>) {
        self.virtual_roots = sanitize_virtual_roots(&roots);
    }

    pub fn virtual_roots(&self) -> &[String] {
        &self.virtual_roots
    }

    fn expand_candidates(&self, norm: &str) -> Vec<String> {
        let mut candidates = expand_virtual_root_candidates(norm, &self.virtual_roots);
        if norm.is_empty() {
            return candidates;
        }
        let push_unique = |list: &mut Vec<String>, val: String| {
            if !val.is_empty() && !list.iter().any(|existing| existing == &val) {
                list.push(val);
            }
        };
        let stripped = strip_assets_root_prefix(norm);
        if !stripped.is_empty() {
            push_unique(&mut candidates, stripped.to_string());
            push_unique(&mut candidates, format!("Assets/{stripped}"));
            push_unique(&mut candidates, format!("assets/{stripped}"));
        }
        candidates
    }

    fn locate_candidate(&self, cand: &str) -> Option<MemoryAssetHit<'_>> {
        if let Some(bytes) = self.loose.get(cand) {
            return Some(MemoryAssetHit::Loose(bytes.as_slice()));
        }
        if let Some((chunk_idx, meta)) = self.pak_index.get(cand) {
            return Some(MemoryAssetHit::Pak(*chunk_idx, meta));
        }
        let lower = cand.to_ascii_lowercase();
        if let Some(bytes) = self
            .loose_lower
            .get(&lower)
            .and_then(|canonical| self.loose.get(canonical))
        {
            return Some(MemoryAssetHit::Loose(bytes.as_slice()));
        }
        if let Some((chunk_idx, meta)) = self
            .pak_index_lower
            .get(&lower)
            .and_then(|canonical| self.pak_index.get(canonical))
        {
            return Some(MemoryAssetHit::Pak(*chunk_idx, meta));
        }
        None
    }

    fn locate(&self, norm: &str) -> Option<MemoryAssetHit<'_>> {
        for cand in self.expand_candidates(norm) {
            if let Some(hit) = self.locate_candidate(&cand) {
                return Some(hit);
            }
        }
        None
    }

    fn lookup_media_uri(&self, cand: &str) -> Option<&str> {
        if let Some(uri) = self.media_uris.get(cand) {
            return Some(uri.as_str());
        }
        let lower = cand.to_ascii_lowercase();
        self.media_uris_lower
            .get(&lower)
            .and_then(|canonical| self.media_uris.get(canonical))
            .map(String::as_str)
    }

    pub fn refresh_virtual_roots_from_project_json(&mut self) {
        let raw_bytes = match self.locate_candidate("project.json") {
            Some(MemoryAssetHit::Loose(bytes)) => Some(bytes.to_vec()),
            Some(MemoryAssetHit::Pak(chunk_idx, meta)) => self
                .chunks
                .get(chunk_idx)
                .and_then(|chunk| chunk.read_entry_meta(meta).ok()),
            None => None,
        };
        if let Some(bytes) = raw_bytes {
            let text = String::from_utf8_lossy(&bytes);
            if let Ok(pj) = serde_json::from_str::<ProjectJson>(&text) {
                self.virtual_roots = sanitize_virtual_roots(&pj.extra_asset_roots);
            }
        }
    }

    pub fn add_sakipak_chunk(&mut self, bytes: Vec<u8>) -> Result<usize> {
        let archive = SakipakMemArchive::from_bytes(bytes)?;
        let chunk_idx = self.chunks.len();
        let count = archive.entries.len();
        let mut saw_project_json = false;
        for (lower, canonical) in &archive.entries_lower {
            self.pak_index_lower
                .entry(lower.clone())
                .or_insert_with(|| canonical.clone());
        }
        for (norm, meta) in &archive.entries {
            if norm.eq_ignore_ascii_case("project.json") {
                saw_project_json = true;
            }
            self.pak_index
                .entry(norm.clone())
                .or_insert_with(|| (chunk_idx, meta.clone()));
        }
        self.chunks.push(archive);
        if saw_project_json {
            self.refresh_virtual_roots_from_project_json();
        }
        Ok(count)
    }

    pub fn insert_bytes(&mut self, logical_path: &str, bytes: Vec<u8>) -> Result<()> {
        let norm = normalize_asset_path(logical_path)?;
        if !norm.is_empty() {
            let is_project_json = norm.eq_ignore_ascii_case("project.json");
            let lower = norm.to_ascii_lowercase();
            self.loose.insert(norm.clone(), bytes);
            self.loose_lower.insert(lower, norm);
            if is_project_json {
                self.refresh_virtual_roots_from_project_json();
            }
        }
        Ok(())
    }

    pub fn register_media_uri(&mut self, logical_path: &str, uri: String) -> Result<()> {
        let norm = normalize_asset_path(logical_path)?;
        if !norm.is_empty() {
            let lower = norm.to_ascii_lowercase();
            self.media_uris.insert(norm.clone(), uri);
            self.media_uris_lower.insert(lower, norm);
        }
        Ok(())
    }
}

impl AssetStore for MemoryAssetStore {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        match self.locate(&norm) {
            Some(MemoryAssetHit::Loose(bytes)) => Ok(bytes.to_vec()),
            Some(MemoryAssetHit::Pak(chunk_idx, meta)) => {
                if let Some(chunk) = self.chunks.get(chunk_idx) {
                    chunk.read_entry_meta(meta)
                } else {
                    Err(AssetError::NotFound(norm))
                }
            }
            None => Err(AssetError::NotFound(norm)),
        }
    }

    fn exists(&self, logical_path: &str) -> bool {
        let Ok(norm) = normalize_asset_path(logical_path) else {
            return false;
        };
        self.locate(&norm).is_some()
    }

    fn list_files(&self) -> Vec<String> {
        let mut seen = BTreeMap::<String, ()>::new();
        for k in self.loose.keys() {
            seen.insert(k.clone(), ());
        }
        for k in self.pak_index.keys() {
            seen.insert(k.clone(), ());
        }
        project_virtual_root_aliases(&mut seen, &self.virtual_roots);
        seen.into_keys().collect()
    }

    fn byte_len(&self, logical_path: &str) -> Option<u64> {
        let norm = normalize_asset_path(logical_path).ok()?;
        match self.locate(&norm) {
            Some(MemoryAssetHit::Loose(bytes)) => Some(bytes.len() as u64),
            Some(MemoryAssetHit::Pak(_, meta)) => Some(meta.raw_len),
            None => None,
        }
    }

    fn resolve_disk_path(&self, logical_path: &str) -> Option<PathBuf> {
        let norm = normalize_asset_path(logical_path).ok()?;
        for cand in self.expand_candidates(&norm) {
            if let Some(uri) = self.lookup_media_uri(&cand) {
                return Some(PathBuf::from(uri));
            }
        }
        None
    }
}

/// 内存存档变更日志（供 Web/WASM 宿主把同步 `SaveStorage` 写入异步刷入 IndexedDB）。
#[derive(Debug, Clone)]
pub enum SaveMutation {
    Write { name: String, data: Vec<u8> },
    Delete { name: String },
}

/// 内存持久化存档后端（启动时由 IndexedDB 预水合，运行时零阻塞读写并记录变更队列）。
#[derive(Default)]
pub struct MemorySaveStorage {
    files: std::sync::RwLock<BTreeMap<String, Vec<u8>>>,
    mutations: std::sync::Mutex<Vec<SaveMutation>>,
}

impl MemorySaveStorage {
    pub fn new(initial: BTreeMap<String, Vec<u8>>) -> Self {
        let mut clean = BTreeMap::new();
        for (k, v) in initial {
            if let Ok(norm) = normalize_asset_path(&k) {
                if !norm.is_empty() {
                    clean.insert(norm, v);
                }
            }
        }
        Self {
            files: std::sync::RwLock::new(clean),
            mutations: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn take_mutations(&self) -> Vec<SaveMutation> {
        self.mutations
            .lock()
            .map(|mut m| std::mem::take(&mut *m))
            .unwrap_or_default()
    }
}

impl SaveStorage for MemorySaveStorage {
    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(name)?;
        let guard = self
            .files
            .read()
            .map_err(|_| AssetError::Archive("save lock poisoned".into()))?;
        guard
            .get(&norm)
            .cloned()
            .ok_or_else(|| AssetError::NotFound(norm))
    }

    fn write_file(&self, name: &str, data: &[u8]) -> Result<()> {
        let norm = normalize_asset_path(name)?;
        if let Ok(mut guard) = self.files.write() {
            guard.insert(norm.clone(), data.to_vec());
        }
        if let Ok(mut muts) = self.mutations.lock() {
            muts.push(SaveMutation::Write {
                name: norm,
                data: data.to_vec(),
            });
        }
        Ok(())
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        let norm = normalize_asset_path(name)?;
        if let Ok(mut guard) = self.files.write() {
            guard.remove(&norm);
        }
        if let Ok(mut muts) = self.mutations.lock() {
            muts.push(SaveMutation::Delete { name: norm });
        }
        Ok(())
    }

    fn exists(&self, name: &str) -> bool {
        let Ok(norm) = normalize_asset_path(name) else {
            return false;
        };
        self.files
            .read()
            .map(|g| g.contains_key(&norm))
            .unwrap_or(false)
    }

    fn list_files(&self) -> Result<Vec<String>> {
        let guard = self
            .files
            .read()
            .map_err(|_| AssetError::Archive("save lock poisoned".into()))?;
        Ok(guard.keys().cloned().collect())
    }
}

/// SHARED_SAVE_STORAGE_WRAPPER: 允许外部宿主在把 `MemorySaveStorage` 交给 `GameVm` 后依然能取出变更队列。
pub struct SharedMemorySaveStorage(pub std::sync::Arc<MemorySaveStorage>);

impl SaveStorage for SharedMemorySaveStorage {
    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        self.0.read_file(name)
    }
    fn write_file(&self, name: &str, data: &[u8]) -> Result<()> {
        self.0.write_file(name, data)
    }
    fn delete_file(&self, name: &str) -> Result<()> {
        self.0.delete_file(name)
    }
    fn exists(&self, name: &str) -> bool {
        self.0.exists(name)
    }
    fn list_files(&self) -> Result<Vec<String>> {
        self.0.list_files()
    }
}

/// 跨平台存档与持久化存储抽象（桌面写文件系统，WASM 写 IndexedDB/OPFS，主机写存档槽）。
pub trait SaveStorage: Send + Sync {
    fn read_file(&self, name: &str) -> Result<Vec<u8>>;
    fn write_file(&self, name: &str, data: &[u8]) -> Result<()>;
    fn delete_file(&self, name: &str) -> Result<()>;
    fn exists(&self, name: &str) -> bool;
    fn list_files(&self) -> Result<Vec<String>>;
    fn root_dir(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Debug, Clone)]
struct RpaEntry {
    archive_path: PathBuf,
    offset: u64,
    length: u64,
    prefix: Vec<u8>,
}

#[derive(Debug, Clone)]
struct PakEntry {
    archive_path: PathBuf,
    xor_key: u64,
    meta: SakipakEntryMeta,
}

/// 本地目录 + 多搜索根 + 可选 `.sakipak` / `.rpa` 归档资源存储（散文件优先于封包）。
pub struct LocalAssetStore {
    roots: Vec<PathBuf>,
    pak_entries: HashMap<String, PakEntry>,
    pak_entries_lower: HashMap<String, String>,
    rpa_entries: HashMap<String, RpaEntry>,
    rpa_entries_lower: HashMap<String, String>,
    virtual_roots: Vec<String>,
}

enum LocalAssetHit<'a> {
    Disk(PathBuf),
    Pak(&'a PakEntry),
    Rpa(&'a RpaEntry),
}

fn resolve_disk_file_case_insensitive(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() || !root.is_dir() {
        return None;
    }
    let mut cur = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        let direct = cur.join(seg);
        if direct.exists() {
            cur = direct;
            continue;
        }
        let Ok(rd) = fs::read_dir(&cur) else {
            return None;
        };
        let mut best_match: Option<(std::ffi::OsString, PathBuf)> = None;
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name
                .to_str()
                .map(|s| s.eq_ignore_ascii_case(seg))
                .unwrap_or(false)
            {
                let path = entry.path();
                let replace = match &best_match {
                    None => true,
                    Some((prev_name, _)) => name < *prev_name,
                };
                if replace {
                    best_match = Some((name, path));
                }
            }
        }
        let (_, matched_path) = best_match?;
        cur = matched_path;
    }
    if cur.is_file() { Some(cur) } else { None }
}

impl LocalAssetStore {
    pub fn new(game_dir: impl Into<PathBuf>) -> Self {
        Self::with_roots(vec![game_dir.into()])
    }

    pub fn with_roots(roots: Vec<PathBuf>) -> Self {
        Self::with_roots_and_paks(roots, Vec::new())
    }

    pub fn with_roots_and_paks(roots: Vec<PathBuf>, extra_paks: Vec<PathBuf>) -> Self {
        let mut store = Self {
            roots,
            pak_entries: HashMap::new(),
            pak_entries_lower: HashMap::new(),
            rpa_entries: HashMap::new(),
            rpa_entries_lower: HashMap::new(),
            virtual_roots: Vec::new(),
        };
        store.scan_sakipak_archives();
        for pak in extra_paks {
            if pak.is_file() {
                let _ = store.index_sakipak(&pak);
            }
        }
        store.scan_rpa_archives();
        store
    }

    pub fn set_virtual_roots(&mut self, roots: Vec<String>) {
        self.virtual_roots = sanitize_virtual_roots(&roots);
    }

    pub fn virtual_roots(&self) -> &[String] {
        &self.virtual_roots
    }

    /// 读取当前 store 根目录的 `project.json`，将 `extra_asset_roots` 作为虚拟前缀根加载。
    /// 若已配置非空 `virtual_roots`、找不到 `project.json` 或解析失败，则静默保持现状。
    pub fn load_virtual_roots_from_project_json(&mut self) {
        if !self.virtual_roots.is_empty() {
            return;
        }
        if let Ok(raw) = self.read_text("project.json") {
            if let Ok(pj) = serde_json::from_str::<ProjectJson>(&raw) {
                self.virtual_roots = sanitize_virtual_roots(&pj.extra_asset_roots);
            }
        }
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn has_pak_entries(&self) -> bool {
        !self.pak_entries.is_empty()
    }

    pub fn primary_root(&self) -> Option<&Path> {
        self.roots.first().map(PathBuf::as_path)
    }

    /// 如果项目根目录带有 `media_parts/*.parts.json` 分卷清单，按需自动拼接完整媒体。
    pub fn join_media_parts(project_root: &Path) -> Result<usize> {
        let parts_dir = project_root.join("media_parts");
        if !parts_dir.is_dir() {
            return Ok(0);
        }
        let mut joined = 0usize;
        for entry in fs::read_dir(&parts_dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let raw = fs::read_to_string(&path)?;
            let manifest: MediaPartsManifest = match serde_json::from_str(&raw) {
                Ok(m) => m,
                Err(_) => continue,
            };
            let target_rel = normalize_asset_path(&manifest.target)?;
            let target_path = project_root.join(&target_rel);
            if target_path.is_file() {
                if let Ok(meta) = fs::metadata(&target_path) {
                    if meta.len() == manifest.size {
                        continue;
                    }
                }
            }
            if let Some(parent) = target_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let tmp_path = target_path.with_extension("joining.tmp");
            let mut hasher = Sha256::new();
            let mut out = fs::File::create(&tmp_path)?;
            let mut total = 0u64;
            let mut all_present = true;
            for part_name in &manifest.parts {
                let part_path = parts_dir.join(part_name);
                if !part_path.is_file() {
                    all_present = false;
                    break;
                }
                let data = fs::read(&part_path)?;
                hasher.update(&data);
                std::io::Write::write_all(&mut out, &data)?;
                total += data.len() as u64;
            }
            drop(out);
            if !all_present {
                let _ = fs::remove_file(&tmp_path);
                continue;
            }
            let digest = hex::encode(hasher.finalize());
            if total != manifest.size
                || (!manifest.sha256.is_empty() && digest != manifest.sha256.to_lowercase())
            {
                let _ = fs::remove_file(&tmp_path);
                return Err(AssetError::Archive(format!(
                    "media_parts 校验失败: {} (期望 size={}, sha256={})",
                    target_rel, manifest.size, manifest.sha256
                )));
            }
            fs::rename(&tmp_path, &target_path)?;
            joined += 1;
        }
        Ok(joined)
    }

    fn scan_sakipak_archives(&mut self) {
        for root in self.roots.clone() {
            let Ok(entries) = fs::read_dir(&root) else {
                continue;
            };
            let mut paks: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("sakipak"))
                .collect();
            paks.sort();
            for path in paks {
                let _ = self.index_sakipak(&path);
            }
        }
    }

    fn index_sakipak(&mut self, path: &Path) -> Result<()> {
        let archive = SakipakArchive::open(path)?;
        let archive_path = archive.path;
        let xor_key = archive.xor_key;
        for (lower, canonical) in archive.entries_lower {
            self.pak_entries_lower.entry(lower).or_insert(canonical);
        }
        for (norm, meta) in archive.entries {
            self.pak_entries.entry(norm).or_insert(PakEntry {
                archive_path: archive_path.clone(),
                xor_key,
                meta,
            });
        }
        Ok(())
    }

    fn scan_rpa_archives(&mut self) {
        for root in self.roots.clone() {
            let Ok(entries) = fs::read_dir(&root) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("rpa") {
                    let _ = self.index_rpa(&path);
                }
            }
        }
    }

    fn index_rpa(&mut self, path: &Path) -> Result<()> {
        let mut file = fs::File::open(path)?;
        let mut header_buf = [0u8; 64];
        let n = file.read(&mut header_buf)?;
        let header_line = header_buf[..n]
            .split(|&b| b == b'\n')
            .next()
            .unwrap_or(&[]);
        let header = String::from_utf8_lossy(header_line);
        let parts: Vec<&str> = header.trim().split_whitespace().collect();
        if parts.is_empty() {
            return Ok(());
        }
        let (offset, key) = match parts[0] {
            "RPA-3.0" if parts.len() >= 3 => (
                u64::from_str_radix(parts[1], 16).unwrap_or(0),
                u64::from_str_radix(parts[2], 16).unwrap_or(0),
            ),
            "RPA-2.0" if parts.len() >= 2 => {
                (u64::from_str_radix(parts[1], 16).unwrap_or(0), 0u64)
            }
            _ => return Ok(()),
        };
        if offset == 0 {
            return Ok(());
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut compressed = Vec::new();
        file.read_to_end(&mut compressed)?;
        let mut dec = ZlibDecoder::new(&compressed[..]);
        let mut pickled = Vec::new();
        if dec.read_to_end(&mut pickled).is_err() {
            return Ok(());
        }
        // 解析极简 RPA 索引（{ "path": [(offset ^ key, len ^ key, prefix)] }）
        for (name, raw_offset, raw_len, prefix) in parse_rpa_index(&pickled) {
            if let Ok(norm) = normalize_asset_path(&name) {
                let lower = norm.to_ascii_lowercase();
                self.rpa_entries.insert(
                    norm.clone(),
                    RpaEntry {
                        archive_path: path.to_path_buf(),
                        offset: raw_offset ^ key,
                        length: raw_len ^ key,
                        prefix,
                    },
                );
                self.rpa_entries_lower.insert(lower, norm);
            }
        }
        Ok(())
    }

    /// 从已枚举的文件列表中筛选指定目录下的背景图，避免重复递归遍历磁盘。
    pub fn discover_auto_backgrounds_from_files(
        all_files: &[String],
        prefix: &str,
    ) -> Vec<(String, String)> {
        let norm_prefix = normalize_asset_path(prefix).unwrap_or_default();
        let norm_prefix = if norm_prefix.ends_with('/') || norm_prefix.is_empty() {
            norm_prefix
        } else {
            format!("{norm_prefix}/")
        };
        let mut result = Vec::new();
        for rel in all_files {
            if !rel.starts_with(&norm_prefix) {
                continue;
            }
            let lower = rel.to_ascii_lowercase();
            if !(lower.ends_with(".png")
                || lower.ends_with(".jpg")
                || lower.ends_with(".jpeg")
                || lower.ends_with(".webp"))
            {
                continue;
            }
            let sub = &rel[norm_prefix.len()..];
            let stem = match sub.rfind('.') {
                Some(idx) => &sub[..idx],
                None => sub,
            };
            let tokens: Vec<&str> = stem.split('/').filter(|s| !s.is_empty()).collect();
            if tokens.is_empty() {
                continue;
            }
            let image_name = format!("bg {}", tokens.join(" "));
            result.push((image_name, rel.clone()));
        }
        result
    }

    /// 扫描指定目录下的背景图，返回 `(image_name, logical_path)` 列表（对应原 `auto_backgrounds.rpy`）。
    pub fn discover_auto_backgrounds(&self, prefix: &str) -> Vec<(String, String)> {
        let files = self.list_files();
        Self::discover_auto_backgrounds_from_files(&files, prefix)
    }

    fn locate_disk_exact(&self, cand: &str) -> Option<PathBuf> {
        for root in &self.roots {
            let full = root.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
        None
    }

    fn locate_disk_case_insensitive(&self, cand: &str) -> Option<PathBuf> {
        for root in &self.roots {
            if let Some(full) = resolve_disk_file_case_insensitive(root, cand) {
                return Some(full);
            }
        }
        None
    }

    fn locate(&self, norm: &str) -> Option<LocalAssetHit<'_>> {
        for cand in expand_virtual_root_candidates(norm, &self.virtual_roots) {
            // 散文件最高优先级，方便开发覆盖封包内资源
            if let Some(full) = self.locate_disk_exact(&cand) {
                return Some(LocalAssetHit::Disk(full));
            }
            if let Some(entry) = self.pak_entries.get(&cand) {
                return Some(LocalAssetHit::Pak(entry));
            }
            if let Some(entry) = self.rpa_entries.get(&cand) {
                return Some(LocalAssetHit::Rpa(entry));
            }
            // 区分大小写文件系统与归档索引的 ASCII 大小写不敏感回退（保持散文件 > sakipak > rpa 优先级）
            if let Some(full) = self.locate_disk_case_insensitive(&cand) {
                return Some(LocalAssetHit::Disk(full));
            }
            let lower = cand.to_ascii_lowercase();
            if let Some(entry) = self
                .pak_entries_lower
                .get(&lower)
                .and_then(|canonical| self.pak_entries.get(canonical))
            {
                return Some(LocalAssetHit::Pak(entry));
            }
            if let Some(entry) = self
                .rpa_entries_lower
                .get(&lower)
                .and_then(|canonical| self.rpa_entries.get(canonical))
            {
                return Some(LocalAssetHit::Rpa(entry));
            }
        }
        None
    }
}

impl AssetStore for LocalAssetStore {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        match self.locate(&norm) {
            Some(LocalAssetHit::Disk(full)) => Ok(fs::read(full)?),
            Some(LocalAssetHit::Pak(entry)) => sakipak::read_sakipak_entry_from_disk(
                &entry.archive_path,
                entry.xor_key,
                &entry.meta,
            ),
            Some(LocalAssetHit::Rpa(entry)) => {
                let mut f = fs::File::open(&entry.archive_path)?;
                f.seek(SeekFrom::Start(entry.offset))?;
                let mut body = vec![0u8; entry.length as usize];
                f.read_exact(&mut body)?;
                let mut out = Vec::with_capacity(entry.prefix.len() + body.len());
                out.extend_from_slice(&entry.prefix);
                out.extend_from_slice(&body);
                Ok(out)
            }
            None => Err(AssetError::NotFound(norm)),
        }
    }

    fn exists(&self, logical_path: &str) -> bool {
        let Ok(norm) = normalize_asset_path(logical_path) else {
            return false;
        };
        self.locate(&norm).is_some()
    }

    fn list_files(&self) -> Vec<String> {
        let mut seen = BTreeMap::<String, ()>::new();
        for root in &self.roots {
            walk_dir_recursive(root, root, &mut seen);
        }
        for key in self.pak_entries.keys() {
            seen.insert(key.clone(), ());
        }
        for key in self.rpa_entries.keys() {
            seen.insert(key.clone(), ());
        }
        project_virtual_root_aliases(&mut seen, &self.virtual_roots);
        seen.into_keys().collect()
    }

    fn byte_len(&self, logical_path: &str) -> Option<u64> {
        let norm = normalize_asset_path(logical_path).ok()?;
        match self.locate(&norm) {
            Some(LocalAssetHit::Disk(full)) => fs::metadata(full).ok().map(|m| m.len()),
            Some(LocalAssetHit::Pak(entry)) => Some(entry.meta.raw_len),
            Some(LocalAssetHit::Rpa(entry)) => {
                Some(entry.length.saturating_add(entry.prefix.len() as u64))
            }
            None => None,
        }
    }

    fn resolve_disk_path(&self, logical_path: &str) -> Option<PathBuf> {
        let norm = normalize_asset_path(logical_path).ok()?;
        for cand in expand_virtual_root_candidates(&norm, &self.virtual_roots) {
            if let Some(full) = self.locate_disk_exact(&cand) {
                return Some(full);
            }
            if let Some(full) = self.locate_disk_case_insensitive(&cand) {
                return Some(full);
            }
        }
        None
    }

    fn open_stream(&self, logical_path: &str) -> Result<AssetStream> {
        let norm = normalize_asset_path(logical_path)?;
        match self.locate(&norm) {
            // 1. 散文件直接打开 std::fs::File（零整文件堆拷贝）
            Some(LocalAssetHit::Disk(full)) => AssetStream::open_file(full),
            // 2. .sakipak 条目：未压缩条目（compression == 0）直接打开底层包文件切片视图（支持流式 XOR 还原），
            //    仅当确实经过 zlib 压缩时才回退到内存缓冲。
            Some(LocalAssetHit::Pak(entry)) => {
                if entry.meta.compression == 0 && entry.meta.stored_len == entry.meta.raw_len {
                    let obfuscated = (entry.meta.entry_flags & 1) != 0;
                    return AssetStream::open_sakipak_stream(
                        &entry.archive_path,
                        entry.meta.offset,
                        entry.meta.raw_len,
                        entry.xor_key,
                        obfuscated,
                        entry.meta.offset,
                    );
                }
                let bytes = sakipak::read_sakipak_entry_from_disk(
                    &entry.archive_path,
                    entry.xor_key,
                    &entry.meta,
                )?;
                Ok(AssetStream::from_bytes(bytes))
            }
            // 3. .rpa 条目：无 prefix 时直接切片读，含 prefix 时回退内存缓冲
            Some(LocalAssetHit::Rpa(entry)) => {
                if entry.prefix.is_empty() {
                    return AssetStream::open_bounded_file(
                        &entry.archive_path,
                        entry.offset,
                        entry.length,
                    );
                }
                let mut f = fs::File::open(&entry.archive_path)?;
                f.seek(SeekFrom::Start(entry.offset))?;
                let mut body = vec![0u8; entry.length as usize];
                f.read_exact(&mut body)?;
                let mut out = Vec::with_capacity(entry.prefix.len() + body.len());
                out.extend_from_slice(&entry.prefix);
                out.extend_from_slice(&body);
                Ok(AssetStream::from_bytes(out))
            }
            None => Err(AssetError::NotFound(norm)),
        }
    }
}

fn walk_dir_recursive(root: &Path, dir: &Path, out: &mut BTreeMap<String, ()>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        if path.is_dir() {
            walk_dir_recursive(root, &path, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let s = rel.to_string_lossy().replace('\\', "/");
                out.insert(s, ());
            }
        }
    }
}

/// 极简只读 RPA 索引 pickle 提取器（覆盖 Ren'Py RPA-2.0 / RPA-3.0 协议）。
fn parse_rpa_index(data: &[u8]) -> Vec<(String, u64, u64, Vec<u8>)> {
    // RPA 索引格式严格固定为 dict<str, list<tuple(int, int, bytes)>>。
    // 这里做安全的最小栈解析，不执行任何代码。
    #[derive(Clone)]
    enum Val {
        Mark,
        Str(String),
        Bytes(Vec<u8>),
        Int(u64),
        Tuple(Vec<Val>),
        List(Vec<Val>),
        Dict(Vec<(Val, Val)>),
        Other,
    }
    let mut stack: Vec<Val> = Vec::new();
    let mut memo: HashMap<u32, Val> = HashMap::new();
    let mut pos = 0usize;
    let len = data.len();

    while pos < len {
        let op = data[pos];
        pos += 1;
        match op {
            0x80 => pos += 1,                // PROTO
            0x95 => pos += 8,                // FRAME
            b'.' => break,                   // STOP
            b'(' => stack.push(Val::Mark),   // MARK
            b'}' => stack.push(Val::Dict(Vec::new())),
            b']' => stack.push(Val::List(Vec::new())),
            b'N' => stack.push(Val::Other),
            b'K' if pos < len => {
                stack.push(Val::Int(data[pos] as u64));
                pos += 1;
            }
            b'M' if pos + 2 <= len => {
                let v = u16::from_le_bytes([data[pos], data[pos + 1]]) as u64;
                pos += 2;
                stack.push(Val::Int(v));
            }
            b'J' if pos + 4 <= len => {
                let v = i32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as u64;
                pos += 4;
                stack.push(Val::Int(v));
            }
            0x8a if pos < len => {
                // LONG1
                let n = data[pos] as usize;
                pos += 1;
                if pos + n > len {
                    break;
                }
                let mut v = 0u64;
                for i in 0..n.min(8) {
                    v |= (data[pos + i] as u64) << (i * 8);
                }
                pos += n;
                stack.push(Val::Int(v));
            }
            0x8c if pos < len => {
                // SHORT_BINUNICODE
                let n = data[pos] as usize;
                pos += 1;
                if pos + n > len {
                    break;
                }
                let s = String::from_utf8_lossy(&data[pos..pos + n]).into_owned();
                pos += n;
                stack.push(Val::Str(s));
            }
            b'X' if pos + 4 <= len => {
                let n = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if pos + n > len {
                    break;
                }
                let s = String::from_utf8_lossy(&data[pos..pos + n]).into_owned();
                pos += n;
                stack.push(Val::Str(s));
            }
            b'C' if pos < len => {
                let n = data[pos] as usize;
                pos += 1;
                if pos + n > len {
                    break;
                }
                stack.push(Val::Bytes(data[pos..pos + n].to_vec()));
                pos += n;
            }
            b'B' if pos + 4 <= len => {
                let n = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                if pos + n > len {
                    break;
                }
                stack.push(Val::Bytes(data[pos..pos + n].to_vec()));
                pos += n;
            }
            0x85 => {
                let a = stack.pop().unwrap_or(Val::Other);
                stack.push(Val::Tuple(vec![a]));
            }
            0x86 => {
                let b = stack.pop().unwrap_or(Val::Other);
                let a = stack.pop().unwrap_or(Val::Other);
                stack.push(Val::Tuple(vec![a, b]));
            }
            0x87 => {
                let c = stack.pop().unwrap_or(Val::Other);
                let b = stack.pop().unwrap_or(Val::Other);
                let a = stack.pop().unwrap_or(Val::Other);
                stack.push(Val::Tuple(vec![a, b, c]));
            }
            b't' => {
                let mut items = Vec::new();
                while let Some(v) = stack.pop() {
                    if matches!(v, Val::Mark) {
                        break;
                    }
                    items.push(v);
                }
                items.reverse();
                stack.push(Val::Tuple(items));
            }
            b'a' => {
                let v = stack.pop().unwrap_or(Val::Other);
                if let Some(Val::List(list)) = stack.last_mut() {
                    list.push(v);
                }
            }
            b'e' => {
                let mut items = Vec::new();
                while let Some(v) = stack.pop() {
                    if matches!(v, Val::Mark) {
                        break;
                    }
                    items.push(v);
                }
                items.reverse();
                if let Some(Val::List(list)) = stack.last_mut() {
                    list.extend(items);
                }
            }
            b's' => {
                let val = stack.pop().unwrap_or(Val::Other);
                let key = stack.pop().unwrap_or(Val::Other);
                if let Some(Val::Dict(d)) = stack.last_mut() {
                    d.push((key, val));
                }
            }
            b'u' => {
                let mut items = Vec::new();
                while let Some(v) = stack.pop() {
                    if matches!(v, Val::Mark) {
                        break;
                    }
                    items.push(v);
                }
                items.reverse();
                if let Some(Val::Dict(d)) = stack.last_mut() {
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        d.push((k, v));
                    }
                }
            }
            b'q' if pos < len => {
                let idx = data[pos] as u32;
                pos += 1;
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            b'r' if pos + 4 <= len => {
                let idx = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                pos += 4;
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            0x94 => {
                let idx = memo.len() as u32;
                if let Some(top) = stack.last().cloned() {
                    memo.insert(idx, top);
                }
            }
            b'h' if pos < len => {
                let idx = data[pos] as u32;
                pos += 1;
                stack.push(memo.get(&idx).cloned().unwrap_or(Val::Other));
            }
            b'j' if pos + 4 <= len => {
                let idx = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
                pos += 4;
                stack.push(memo.get(&idx).cloned().unwrap_or(Val::Other));
            }
            _ => break,
        }
    }

    let mut out = Vec::new();
    if let Some(Val::Dict(entries)) = stack.pop() {
        for (k, v) in entries {
            let Val::Str(path) = k else { continue };
            let Val::List(locs) = v else { continue };
            if let Some(Val::Tuple(t)) = locs.first() {
                if t.len() >= 2 {
                    let off = match t[0] {
                        Val::Int(x) => x,
                        _ => continue,
                    };
                    let length = match t[1] {
                        Val::Int(x) => x,
                        _ => continue,
                    };
                    let prefix = match t.get(2) {
                        Some(Val::Bytes(b)) => b.clone(),
                        Some(Val::Str(s)) => s.as_bytes().to_vec(),
                        _ => Vec::new(),
                    };
                    out.push((path, off, length, prefix));
                }
            }
        }
    }
    out
}

/// 桌面本地存档存储。
pub struct LocalSaveStorage {
    dir: PathBuf,
}

impl LocalSaveStorage {
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self { dir })
    }

    fn safe_path(&self, name: &str) -> Result<PathBuf> {
        let norm = normalize_asset_path(name)?;
        Ok(self.dir.join(norm))
    }
}

impl SaveStorage for LocalSaveStorage {
    fn read_file(&self, name: &str) -> Result<Vec<u8>> {
        let path = self.safe_path(name)?;
        if !path.is_file() {
            return Err(AssetError::NotFound(name.to_string()));
        }
        Ok(fs::read(path)?)
    }

    fn write_file(&self, name: &str, data: &[u8]) -> Result<()> {
        let path = self.safe_path(name)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        fs::write(&tmp, data)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    fn delete_file(&self, name: &str) -> Result<()> {
        let path = self.safe_path(name)?;
        if path.is_file() {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn exists(&self, name: &str) -> bool {
        self.safe_path(name).map(|p| p.is_file()).unwrap_or(false)
    }

    fn list_files(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        if !self.dir.is_dir() {
            return Ok(out);
        }
        for entry in fs::read_dir(&self.dir)? {
            let entry = entry?;
            if entry.path().is_file() {
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        out.sort();
        Ok(out)
    }

    fn root_dir(&self) -> Option<PathBuf> {
        Some(self.dir.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaPartsManifest {
    pub target: String,
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    pub parts: Vec<String>,
}

/// 项目配置文件 `game/saki.config.json`（兼容既有启动器配置规范）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default = "default_config_version")]
    pub version: u32,
    #[serde(default)]
    pub gallery: GalleryConfig,
    #[serde(default)]
    pub auto_backgrounds: Option<AutoBackgroundsConfig>,
    #[serde(default)]
    pub auto_lighting: Option<AutoLightingConfig>,
    /// VM 启动时自动注入的自定义全局常量（如项目构建开关或特性标志）。
    #[serde(default)]
    pub defines: BTreeMap<String, serde_json::Value>,
    /// 开场工作室 Logo 配置（未配置时仍支持通用约定路径探测）。
    #[serde(default)]
    pub splash: Option<SplashConfig>,
    /// 开场/片尾影片与后期叠层视频滤镜配置。
    #[serde(default)]
    pub videos: VideosConfig,
    /// 角色服饰/特写条配置表（key 为面板 ID，例如 `"base"`、`"base2"`）。
    #[serde(default)]
    pub outfit_panels: BTreeMap<String, OutfitPanelConfig>,
    /// 自定义剧本命令别名映射（`旧命令名 -> 通用内置命令名`，支持 `character_panel_show:<panel_id>`）。
    #[serde(default)]
    pub command_aliases: BTreeMap<String, String>,
    /// 自定义转场别名映射（`旧转场名 -> 通用内置转场名`）。
    #[serde(default)]
    pub transition_aliases: BTreeMap<String, String>,
    /// 鉴赏档案与主菜单主题解锁门控配置（未配置 `unlock_flag` 时默认全解锁）。
    #[serde(default)]
    pub gallery_unlock: GalleryUnlockConfig,
    /// 章节接力配置规则（通关上一章且尚未进入下一章时，「继续游戏」无缝衔接至下一章入口）。
    #[serde(default)]
    pub chapter_continuations: Vec<ChapterContinuationRule>,
    /// 旧存档兼容迁移配置（旧 CG 标签列表、旧变量别名映射）。
    #[serde(default)]
    pub legacy_save: LegacySaveConfig,
    /// 项目级音频配置（主菜单 BGM、UI 音效、角色语音试听与别名）。
    #[serde(default)]
    pub audio: AudioProjectConfig,
    /// 主菜单版权文本（未配置时不显示默认商业版权）。
    #[serde(default)]
    pub copyright: Option<String>,
    /// 对话说话人样式配置（key 为 `speaker_id` 小写或说话人显示名）。
    #[serde(default)]
    pub dialogue_speaker_styles: BTreeMap<String, DialogueSpeakerStyleConfig>,
    /// 角色特定姿势附加图层规则（key 为角色资源 ID 小写）。
    #[serde(default)]
    pub character_pose_overlays: BTreeMap<String, Vec<PoseOverlayConfig>>,
    /// 界面预设标识（如 `"pixel_pip"` 表示像素画中画原生界面；`None` 表示引擎默认界面）。
    #[serde(default)]
    pub ui_profile: Option<String>,
    /// 存档时间戳格式（如 `"ymd_hm"` 表示 `YYYY/MM/DD HH:MM`；`None` 表示引擎默认格式）。
    #[serde(default)]
    pub save_timestamp_format: Option<String>,
    /// 存读档界面每页显示的存档槽位数量（`1..=30`；`None` 表示按项目类型回退默认：SKS 24 / 其他 6）。
    #[serde(default)]
    pub save_slots_per_page: Option<usize>,
    /// 虚拟逻辑画布尺寸 `[width, height]`（缺省 `None` 等价 `[1280, 720]`）。
    #[serde(default)]
    pub canvas_size: Option<[u32; 2]>,
    /// 可选画中画舞台视口 `[x, y, w, h]`（虚拟逻辑画布坐标）。
    #[serde(default)]
    pub stage_viewport: Option<[f32; 4]>,
    /// 主画布清屏底色 `[r, g, b, a]`（归一化 `0.0..=1.0`；缺省 `None` 等价纯黑）。
    #[serde(default)]
    pub clear_color: Option<[f32; 4]>,
    /// 全局像素风最近邻采样开关（同时禁用 mipmap）。
    #[serde(default)]
    pub nearest_sampling: bool,
    /// 启用无边框自定义标题栏窗口外观。
    #[serde(default)]
    pub borderless_chrome: bool,
    /// 启用项目自定义鼠标指针。
    #[serde(default)]
    pub custom_cursor: bool,
    /// 强制锁定浅色主题模式。
    #[serde(default)]
    pub lock_light_mode: bool,
    /// 项目默认场景转场类型（如 `"pixel"` / `"fade"` / `"diss"`）。
    #[serde(default)]
    pub default_scene_transition: Option<String>,
    /// 同 CG 切换差分时的非阻塞局部溶解时长（秒；缺省 `0.45`，设 `0.0` 可禁用局部溶图）。
    #[serde(default)]
    pub cg_diff_dissolve_duration: Option<f32>,
    /// 原生 UI 切屏转场风格（如 `"matrix_wipe"` 启用 20×12 方块矩阵波浪擦除；缺省 `None` 保持既有转场）。
    #[serde(default)]
    pub ui_transition: Option<String>,
    /// 项目首次启动默认 BGM 音量（`0.0..=1.0`，例如 `0.5`）。
    #[serde(default)]
    pub default_bgm_volume: Option<f32>,
    /// 存档缩略图截图是否包含游戏 UI 层。
    #[serde(default)]
    pub save_thumbnail_include_ui: bool,
    /// 项目全局字体回退链（支持逻辑资源路径或字体家族名）。
    #[serde(default)]
    pub font_fallbacks: Vec<String>,
    /// 像素画中画界面外观、字体、主菜单、加载页、CRT 与关于页配置。
    #[serde(default)]
    pub pixel_ui: PixelUiConfig,
    /// 场景 HUD（剩余天数、进度模板、地名与时段表）配置。
    #[serde(default)]
    pub hud: HudConfig,
    /// 对话扩展配置（主角表情、行中切表情、角色动态头像、名牌与预览文案）。
    #[serde(default)]
    pub dialogue_ext: DialogueExtConfig,
    /// 脚本扩展配置（API 命名空间别名、统计变量前缀、弹窗拦截、已选话题过滤与自定义画布）。
    #[serde(default)]
    pub script_extensions: ScriptExtensionsConfig,
    /// 可选声明式剧情流程图配置（未配置或为空时自动回退脚本静态分析）。
    #[serde(default)]
    pub flowchart: Option<FlowchartConfig>,
    /// 设置页打字机实时预览自定义示例台词（供 `custom.typewriter_preview` 使用）。
    #[serde(default)]
    pub preview_samples: Vec<String>,
    /// 隐藏 UI 时是否启用舞台缩放与拖拽查看（默认开启）。
    #[serde(default = "default_true")]
    pub hidden_ui_scene_zoom: bool,
    /// 隐藏 UI 时舞台查看的最大缩放倍率（默认 `3.0`，运行时钳制 `>= 1.0`）。
    #[serde(default = "default_hidden_ui_scene_max_zoom")]
    pub hidden_ui_scene_max_zoom: f32,
    /// 项目级编辑器（Studio / 舞台调试器）JSON 扩展配置（也可通过同目录 `saki.editor.json` 独立覆盖/补充）。
    #[serde(default)]
    pub editor: EditorConfig,
    #[serde(default)]
    pub custom: serde_json::Map<String, serde_json::Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// 声明式剧情流程图配置（`saki.config.json` 中可选 `flowchart` 字段）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FlowchartConfig {
    #[serde(default)]
    pub chapters: Vec<FlowchartChapterConfig>,
    #[serde(default)]
    pub nodes: Vec<FlowchartNodeConfig>,
    #[serde(default)]
    pub edges: Vec<FlowchartEdgeConfig>,
}

impl FlowchartConfig {
    pub fn is_empty(&self) -> bool {
        self.chapters.is_empty() && self.nodes.is_empty() && self.edges.is_empty()
    }
}

/// 声明式剧情流程图章节定义。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowchartChapterConfig {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub always_visible: bool,
    #[serde(default)]
    pub order: i32,
    /// 章节展示布局：`"graph"`（默认）| `"cards_row"` | `"cards_grid"`。
    #[serde(default)]
    pub layout: Option<String>,
    /// 章节顶部滑移宏标签（如 `"prologue"` / `"part_01"`）。
    #[serde(default)]
    pub macro_tag: Option<String>,
    /// 是否默认处于锁定态。
    #[serde(default)]
    pub locked: bool,
    /// 访问到任意指定 label 时自动解锁该章。
    #[serde(default)]
    pub unlock_on_labels: Vec<String>,
    /// 锁定态展示标题（默认 `"？？"`）。
    #[serde(default)]
    pub locked_label: Option<String>,
    /// 即使未解锁也在顶栏以锁定标签形式展示（点击弹提示不切章）。
    #[serde(default)]
    pub show_when_locked: bool,
}

/// 声明式剧情流程图节点定义。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct FlowchartNodeConfig {
    pub id: String,
    pub chapter: String,
    #[serde(default = "default_flowchart_node_kind")]
    pub kind: String,
    pub label: String,
    #[serde(default)]
    pub target_label: Option<String>,
    #[serde(default)]
    pub unlock_on_labels: Vec<String>,
    #[serde(default)]
    pub always_unlocked: bool,
    #[serde(default)]
    pub show_locked_placeholder: bool,
    #[serde(default)]
    pub x: Option<f32>,
    #[serde(default)]
    pub y: Option<f32>,
    /// 卡片编号（如 `"00-1"` / `"01"`）。
    #[serde(default)]
    pub code: Option<String>,
    /// 卡片眉标（如 `"PROLOGUE :: 01"` / `"CHAPTER 01"`）。
    #[serde(default)]
    pub kicker: Option<String>,
    /// 剧透安全一行简介（未解锁绝不下发）。
    #[serde(default)]
    pub recap: Option<String>,
    /// 节点技术标识（如 `"NODE_00_1"`）。
    #[serde(default)]
    pub node_tag: Option<String>,
    /// 卡片预览类型：`"image"` | `"terminal"` | `"badge"`。
    #[serde(default)]
    pub preview_kind: Option<String>,
    /// 资产图片 stem 或路径（未解锁绝不下发）。
    #[serde(default)]
    pub preview_image: Option<String>,
    /// 终端预览文本行（未解锁绝不下发）。
    #[serde(default)]
    pub preview_lines: Vec<String>,
    /// 徽章预览大字（如 `"00:00:00"`，未解锁绝不下发）。
    #[serde(default)]
    pub preview_badge: Option<String>,
}

fn default_flowchart_node_kind() -> String {
    "branch".into()
}

/// 声明式剧情流程图有向边定义。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct FlowchartEdgeConfig {
    pub from: String,
    pub to: String,
}

fn default_config_version() -> u32 {
    1
}

fn default_hidden_ui_scene_max_zoom() -> f32 {
    3.0
}

impl ProjectConfig {
    /// 获取钳制后的隐藏 UI 舞台最大缩放倍率（始终 `>= 1.0`）。
    pub fn effective_hidden_ui_scene_max_zoom(&self) -> f32 {
        if self.hidden_ui_scene_max_zoom.is_finite() {
            self.hidden_ui_scene_max_zoom.max(1.0)
        } else {
            default_hidden_ui_scene_max_zoom()
        }
    }
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            version: 1,
            gallery: GalleryConfig::default(),
            auto_backgrounds: None,
            auto_lighting: None,
            defines: BTreeMap::new(),
            splash: None,
            videos: VideosConfig::default(),
            outfit_panels: BTreeMap::new(),
            command_aliases: BTreeMap::new(),
            transition_aliases: BTreeMap::new(),
            gallery_unlock: GalleryUnlockConfig::default(),
            chapter_continuations: Vec::new(),
            legacy_save: LegacySaveConfig::default(),
            audio: AudioProjectConfig::default(),
            copyright: None,
            dialogue_speaker_styles: BTreeMap::new(),
            character_pose_overlays: BTreeMap::new(),
            ui_profile: None,
            save_timestamp_format: None,
            save_slots_per_page: None,
            canvas_size: None,
            stage_viewport: None,
            clear_color: None,
            nearest_sampling: false,
            borderless_chrome: false,
            custom_cursor: false,
            lock_light_mode: false,
            default_scene_transition: None,
            cg_diff_dissolve_duration: None,
            ui_transition: None,
            default_bgm_volume: None,
            save_thumbnail_include_ui: false,
            font_fallbacks: Vec::new(),
            pixel_ui: PixelUiConfig::default(),
            hud: HudConfig::default(),
            dialogue_ext: DialogueExtConfig::default(),
            script_extensions: ScriptExtensionsConfig::default(),
            flowchart: None,
            preview_samples: Vec::new(),
            hidden_ui_scene_zoom: true,
            hidden_ui_scene_max_zoom: default_hidden_ui_scene_max_zoom(),
            editor: EditorConfig::default(),
            custom: serde_json::Map::new(),
            extra: serde_json::Map::new(),
        }
    }
}

/// 开场工作室 Logo 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SplashConfig {
    #[serde(default)]
    pub logo: Option<String>,
    #[serde(default = "default_splash_show_secs")]
    pub show_secs: f32,
    #[serde(default = "default_splash_fade_secs")]
    pub fade_secs: f32,
    #[serde(default = "default_splash_leave_secs")]
    pub leave_secs: f32,
    #[serde(default = "default_true")]
    pub skip_double_click: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_splash_show_secs() -> f32 {
    3.0
}

fn default_splash_fade_secs() -> f32 {
    0.7
}

fn default_splash_leave_secs() -> f32 {
    0.5
}

impl Default for SplashConfig {
    fn default() -> Self {
        Self {
            logo: None,
            show_secs: default_splash_show_secs(),
            fade_secs: default_splash_fade_secs(),
            leave_secs: default_splash_leave_secs(),
            skip_double_click: true,
            enabled: true,
        }
    }
}

/// 视频与后期叠层视频滤镜配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VideosConfig {
    #[serde(default)]
    pub opening: Option<String>,
    #[serde(default)]
    pub ending: Option<String>,
    #[serde(default)]
    pub cinematic_clips: BTreeMap<String, CinematicClipConfig>,
}

/// 单条后期叠层视频滤镜配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CinematicClipConfig {
    pub path: String,
    #[serde(default = "default_cinematic_preset")]
    pub preset: String,
    #[serde(default)]
    pub opacity: Option<f32>,
}

fn default_cinematic_preset() -> String {
    "noise_dark".to_string()
}

/// 角色服饰/特写条配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutfitPanelConfig {
    #[serde(default)]
    pub background: String,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default = "default_outfit_panel_top")]
    pub top: f32,
    #[serde(default = "default_outfit_panel_height")]
    pub height: f32,
    #[serde(default = "default_outfit_panel_char_width")]
    pub character_width: f32,
    #[serde(default)]
    pub default_point: Option<String>,
    #[serde(default)]
    pub points: BTreeMap<String, f32>,
}

fn default_outfit_panel_top() -> f32 {
    155.0
}

fn default_outfit_panel_height() -> f32 {
    381.0
}

fn default_outfit_panel_char_width() -> f32 {
    1480.0
}

impl Default for OutfitPanelConfig {
    fn default() -> Self {
        Self {
            background: String::new(),
            layers: Vec::new(),
            top: default_outfit_panel_top(),
            height: default_outfit_panel_height(),
            character_width: default_outfit_panel_char_width(),
            default_point: None,
            points: BTreeMap::new(),
        }
    }
}

/// 鉴赏档案与主菜单主题解锁门控配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryUnlockConfig {
    #[serde(default)]
    pub unlock_flag: Option<String>,
    #[serde(default)]
    pub hidden_flag: Option<String>,
    #[serde(default)]
    pub main_menu_theme_key: Option<String>,
    #[serde(default)]
    pub default_theme: Option<String>,
}

/// 旧存档兼容迁移配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LegacySaveConfig {
    #[serde(default)]
    pub legacy_cg_tags: Vec<String>,
    #[serde(default)]
    pub var_aliases: BTreeMap<String, String>,
    /// 通用持久化键到历史旧键列表的别名映射（按列表顺序回退读取）。
    #[serde(default)]
    pub persistent_key_aliases: BTreeMap<String, Vec<String>>,
    /// 读档瞬间在内存中执行的旧场景槽位迁移规则（不改写磁盘存档）。
    #[serde(default)]
    pub scene_slot_migrations: Vec<SceneSlotMigrationConfig>,
}

/// 读档内存场景槽位兼容迁移规则。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SceneSlotMigrationConfig {
    /// 可选背景色匹配条件（如 `"#210A4F"`；`None` 表示不限背景）。
    #[serde(default)]
    pub match_bg_color: Option<String>,
    /// 待合并清理的旧槽位名列表。
    #[serde(default)]
    pub from_slots: Vec<String>,
    /// 迁移目标槽位名。
    #[serde(default)]
    pub to_slot: String,
    /// 迁移后是否清除角色剪影染色。
    #[serde(default)]
    pub clear_silhouette: bool,
}

/// 像素画中画界面外观、字体、主菜单、加载页、CRT 与关于页配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PixelUiConfig {
    /// 多语种窗口标题（按 `zh_cn` / `zh_tw` / `ja` / `en` / `default` 配置）。
    #[serde(default)]
    pub window_title: BTreeMap<String, String>,
    /// 项目自定义字体文件及别名/回退注册表。
    #[serde(default)]
    pub fonts: Vec<FontAssetConfig>,
    /// 按用途分类的字体回退栈（如 `dialogue` / `ui` / `hud` / `heading` / `monospace`）。
    #[serde(default)]
    pub font_stacks: BTreeMap<String, Vec<String>>,
    /// 可选主题调色板 Hex 覆写表（key 为语义色名，value 为 `#RRGGBB` 或 `#AARRGGBB`）。
    #[serde(default)]
    pub palette: BTreeMap<String, String>,
    /// 画中画舞台外围铺底图路径。
    #[serde(default)]
    pub stage_backdrop: Option<String>,
    /// 像素主菜单视频、淡入时间窗与版权图配置。
    #[serde(default)]
    pub main_menu: MainMenuPixelConfig,
    /// 像素分段加载页配置。
    #[serde(default)]
    pub loading: LoadingPixelConfig,
    /// CRT 扫描线静态纹理与动态叠层视频配置。
    #[serde(default)]
    pub crt: CrtOverlayConfig,
    /// 故障视频转场候选路径列表。
    #[serde(default)]
    pub glitch_videos: Vec<String>,
    /// 关于页制作人员、彩蛋与素材鸣谢配置。
    #[serde(default)]
    pub about: AboutConfig,
}

/// 单条自定义字体资产注册配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FontAssetConfig {
    /// 字体逻辑资产路径。
    #[serde(default)]
    pub path: String,
    /// 注册的字体家族别名列表。
    #[serde(default)]
    pub aliases: Vec<String>,
    /// 当目标主字体缺失或需要字符回退时所服务的字体家族名列表。
    #[serde(default)]
    pub fallback_for: Vec<String>,
}

/// 像素主菜单背景视频、开场淡入时间窗与版权角标配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MainMenuPixelConfig {
    #[serde(default)]
    pub bg_video: Option<String>,
    #[serde(default)]
    pub first_frame_image: Option<String>,
    #[serde(default)]
    pub loop_start_secs: f32,
    #[serde(default)]
    pub loop_end_secs: f32,
    #[serde(default)]
    pub buttons_fade_start_secs: f32,
    #[serde(default)]
    pub buttons_fade_end_secs: f32,
    #[serde(default)]
    pub quit_fade_delay_secs: f32,
    #[serde(default)]
    pub copyright_image: Option<String>,
    #[serde(default)]
    pub copyright_size: [f32; 2],
}

/// 像素分段加载页配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LoadingPixelConfig {
    #[serde(default)]
    pub segment_count: usize,
    #[serde(default)]
    pub logo_image: Option<String>,
    #[serde(default)]
    pub logo_size: [f32; 2],
    #[serde(default)]
    pub startup_secs: f32,
    #[serde(default)]
    pub new_game_secs: f32,
    #[serde(default)]
    pub quit_secs: f32,
}

/// CRT 扫描线静态与动态覆层配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CrtOverlayConfig {
    #[serde(default)]
    pub static_texture: Option<String>,
    #[serde(default)]
    pub dynamic_video: Option<String>,
}

/// 关于页制作人员、项目信息、彩蛋与素材鸣谢配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AboutConfig {
    #[serde(default)]
    pub project_title: Option<String>,
    #[serde(default)]
    pub project_subtitle: Option<String>,
    #[serde(default)]
    pub engine_label: Option<String>,
    #[serde(default)]
    pub copyright: Option<String>,
    #[serde(default)]
    pub footer: Option<String>,
    #[serde(default)]
    pub staff: Vec<AboutStaffEntry>,
    #[serde(default)]
    pub credit_groups: Vec<AboutCreditGroup>,
}

/// 关于页单个制作人员条目。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AboutStaffEntry {
    #[serde(default)]
    pub role: String,
    /// 可选多语种职位名称覆写（按 `zh_cn` / `zh_tw` / `ja` / `en` 配置）。
    #[serde(default)]
    pub role_i18n: BTreeMap<String, String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub easter_egg: Option<ClickEasterEggConfig>,
}

/// 连点彩蛋配置（在指定时间窗内连续点击指定次数切换展示别名）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClickEasterEggConfig {
    #[serde(default)]
    pub clicks: usize,
    #[serde(default)]
    pub window_ms: u64,
    #[serde(default)]
    pub aliases: Vec<String>,
}

/// 关于页素材鸣谢分组。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AboutCreditGroup {
    #[serde(default)]
    pub title: String,
    /// 可选多语种分组标题覆写（按 `zh_cn` / `zh_tw` / `ja` / `en` 配置）。
    #[serde(default)]
    pub title_i18n: BTreeMap<String, String>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub items: Vec<String>,
}

/// 场景 HUD（状态文本模板、倒计时模板、地点与时段本地化表）配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HudConfig {
    #[serde(default)]
    pub default_remaining_days: Option<i32>,
    #[serde(default)]
    pub default_progress_percent: Option<i32>,
    /// 多语种状态 HUD 模板（支持 `{days}` 与 `{progress}` 占位符）。
    #[serde(default)]
    pub status_templates: BTreeMap<String, String>,
    /// 多语种倒计时弹窗模板（支持 `{days}` 与 `{progress}` 占位符）。
    #[serde(default)]
    pub countdown_templates: BTreeMap<String, String>,
    /// 地名键到多语种显示名映射（`location_key -> { zh_cn, zh_tw, ja, en }`）。
    #[serde(default)]
    pub locations: BTreeMap<String, BTreeMap<String, String>>,
    /// 时段后缀到多语种显示名映射（`time_key -> { zh_cn, zh_tw, ja, en }`）。
    #[serde(default)]
    pub time_of_day: BTreeMap<String, BTreeMap<String, String>>,
}

/// 对话扩展配置（主角表情、行中切表情、角色动态头像、名牌与打字机预览）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DialogueExtConfig {
    #[serde(default)]
    pub protagonist_speaker_id: Option<String>,
    /// 日志页高亮识别主角用的显示名列表。
    #[serde(default)]
    pub protagonist_display_names: Vec<String>,
    #[serde(default)]
    pub protagonist_default_expression: Option<String>,
    /// 主角表情头像路径模板（使用 `{expr}` 占位符）。
    #[serde(default)]
    pub protagonist_avatar_template: Option<String>,
    #[serde(default)]
    pub narrator_avatar: Option<String>,
    /// 主角表情列表（供可视化调试编辑器与表情校验使用）。
    #[serde(default)]
    pub protagonist_expressions: Vec<ProtagonistExpressionConfig>,
    /// 打字机行中自动切换表情规则。
    #[serde(default)]
    pub midline_expression_switches: Vec<MidlineSwitchConfig>,
    /// 角色动态头像/肖像映射与可选裁剪框。
    #[serde(default)]
    pub portraits: Vec<SpeakerPortraitConfig>,
    /// 角色专属姓名框贴图与文字色映射。
    #[serde(default)]
    pub nameboxes: Vec<SpeakerNameboxConfig>,
    #[serde(default)]
    pub default_namebox: Option<String>,
    /// 多语种设置页打字机实时预览例句列表。
    #[serde(default)]
    pub typewriter_preview_lines: BTreeMap<String, Vec<String>>,
}

/// 单个主角表情项配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProtagonistExpressionConfig {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub label: String,
    /// 可选左右拼合预览表达式对 `[left_expr, right_expr]`。
    #[serde(default)]
    pub split_preview: Option<[String; 2]>,
}

/// 打字机行中跨字符自动切换表情规则。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MidlineSwitchConfig {
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub from_expr: String,
    #[serde(default)]
    pub to_expr: String,
    /// 触发切换表情的边界字符列表。
    #[serde(default)]
    pub trigger_chars: Vec<String>,
}

/// 角色头像资产与裁剪框配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeakerPortraitConfig {
    #[serde(default)]
    pub speakers: Vec<String>,
    #[serde(default)]
    pub asset: String,
    /// 源图空间裁剪框 `[left, top, right, bottom]`。
    #[serde(default)]
    pub crop_ltrb: Option<[f32; 4]>,
}

/// 角色姓名框贴图与文字颜色配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpeakerNameboxConfig {
    #[serde(default)]
    pub speakers: Vec<String>,
    #[serde(default)]
    pub asset: String,
    #[serde(default)]
    pub text_color: Option<String>,
}

/// 脚本扩展配置（API 命名空间别名、统计变量前缀、弹窗拦截、已访问选项过滤与自定义画布）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptExtensionsConfig {
    /// 脚本 API 命名空间别名映射（`旧命名空间 -> 引擎通用命名空间`，如 `"custom" -> "stage"`）。
    #[serde(default)]
    pub api_namespace_aliases: BTreeMap<String, String>,
    /// 数值统计变量前缀（缺省 `"saki"`，可配置为旧项目前缀以保持脚本变量名兼容）。
    #[serde(default)]
    pub stat_var_prefix: Option<String>,
    /// 特殊菜单弹窗拦截规则列表。
    #[serde(default)]
    pub popup_interceptors: Vec<PopupInterceptorConfig>,
    /// 已访问分支话题自动隐藏过滤规则列表。
    #[serde(default)]
    pub visited_choice_filters: Vec<VisitedChoiceFilterConfig>,
    /// 脚本自定义画布预设表（key 为画布 ID）。
    #[serde(default)]
    pub canvases: BTreeMap<String, CanvasPresetConfig>,
}

/// 特殊菜单弹窗拦截规则配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PopupInterceptorConfig {
    /// 弹窗类型：`"countdown"` 或 `"dead_end"`。
    #[serde(default)]
    pub kind: String,
    /// 匹配目标段落标签前缀。
    #[serde(default)]
    pub label_prefix: String,
    /// 可选开场级联回声专用目标段落标签。
    #[serde(default)]
    pub opening_label: Option<String>,
    /// 可选触发音效资产路径。
    #[serde(default)]
    pub sfx: Option<String>,
    /// 开场级联回声弹窗偏移表。
    #[serde(default)]
    pub opening_echoes: Vec<OpeningEchoConfig>,
}

/// 开场级联回声弹窗单个节点配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct OpeningEchoConfig {
    #[serde(default)]
    pub days: i32,
    #[serde(default)]
    pub dx: f32,
    #[serde(default)]
    pub dy: f32,
}

/// 已访问分支选项过滤规则配置（自动隐藏已标记完成的分支话题）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VisitedChoiceFilterConfig {
    #[serde(default)]
    pub label_prefix: String,
    #[serde(default)]
    pub var_prefix: String,
    #[serde(default)]
    pub groups: Vec<String>,
    #[serde(default)]
    pub min_index: u32,
    #[serde(default)]
    pub max_index: u32,
}

/// 脚本自定义画布预设配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CanvasPresetConfig {
    /// 画布渲染器类型：`"pixel_rain"` | `"vignette_veil"` | `"character_pan"`。
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub looping: bool,
    #[serde(default)]
    pub blocking: bool,
    #[serde(default)]
    pub duration_secs: f32,
    /// 叠加渲染的贴图图层资产路径列表。
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default)]
    pub aspect_ratio: Option<f32>,
    #[serde(default)]
    pub height_factor: Option<f32>,
    #[serde(default)]
    pub start_center_y: Option<f32>,
    #[serde(default)]
    pub end_center_y: Option<f32>,
}

/// 项目级编辑器（Studio / 舞台调试器）JSON 扩展配置。
/// 可写在 `saki.config.json` 的 `"editor"` 字段，或项目根目录独立的 `saki.editor.json` 中。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EditorConfig {
    /// 角色特定姿势的差分选择与渲染规则。
    /// key 为角色资源 ID 或角色别名（大小写不敏感，如 `"shioke"` / `"xk"`）。
    #[serde(default)]
    pub character_pose_rules: BTreeMap<String, Vec<EditorCharacterPoseRule>>,
    /// 项目自定义扩展 Tab 列表（按 `insert_after` / 声明顺序插入到调试器 Tab 栏）。
    #[serde(default)]
    pub custom_tabs: Vec<EditorCustomTabConfig>,
}

impl EditorConfig {
    /// 将独立的 `saki.editor.json` 配置合并覆盖到当前 `EditorConfig`。
    pub fn merge_from(&mut self, other: EditorConfig) {
        for (char_key, rules) in other.character_pose_rules {
            let entry = self.character_pose_rules.entry(char_key).or_default();
            entry.extend(rules);
        }
        for tab in other.custom_tabs {
            let tab_id = tab.id.trim();
            if let Some(existing) = self
                .custom_tabs
                .iter_mut()
                .find(|t| !tab_id.is_empty() && t.id.trim().eq_ignore_ascii_case(tab_id))
            {
                *existing = tab;
            } else {
                self.custom_tabs.push(tab);
            }
        }
    }

    /// 按候选角色键（如 `[char_id, resource_id, aliases...]`）与当前姿势查找首条匹配的姿势规则。
    pub fn match_pose_rule<'a>(
        &'a self,
        candidate_keys: &[&str],
        pose: Option<&str>,
    ) -> Option<&'a EditorCharacterPoseRule> {
        let pose_clean = pose.map(str::trim).filter(|s| !s.is_empty());
        for cand in candidate_keys {
            let cand_clean = cand.trim();
            if cand_clean.is_empty() {
                continue;
            }
            for (rule_key, rules) in &self.character_pose_rules {
                if !rule_key.trim().eq_ignore_ascii_case(cand_clean) {
                    continue;
                }
                for rule in rules {
                    if rule.matches_pose(pose_clean) {
                        return Some(rule);
                    }
                }
            }
        }
        None
    }
}

/// 单个角色特定姿势的差分约束规则（同时服务于编辑器「差分」面板与运行时图层解析）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EditorCharacterPoseRule {
    /// 适用的姿势名称列表（大小写不敏感，如 `["pose4"]`；为空时表示适用于该角色全部姿势）。
    #[serde(default)]
    pub poses: Vec<String>,
    /// 该姿势是否自带固定头部/表情，无需选择第一层表情。
    #[serde(default)]
    pub no_expression: bool,
    /// 在 `no_expression = true` 时是否仍允许选择第二层叠加差分（`--overlay`），默认 `false`。
    #[serde(default)]
    pub allow_overlays: bool,
    /// 可选：当 `no_expression = true` 时，写入剧本/预览时显式发出的占位表情名（例如 `"empty"`）；
    /// 留空时直接省略第一层表情（如 `show xk pose4 at cp2center`）。
    #[serde(default)]
    pub emit_expression: Option<String>,
    /// 可选：该姿势仅允许使用的第一层表情白名单（为空表示不限制）。
    #[serde(default)]
    pub allowed_expressions: Vec<String>,
    /// 可选：该姿势需隐藏/排除的第一层表情黑名单（如 `["empty"]`）。
    #[serde(default)]
    pub excluded_expressions: Vec<String>,
    /// 可选：切换到该姿势时默认选中的第一层表情。
    #[serde(default)]
    pub default_expression: Option<String>,
    /// 可选：面板内展示的简短说明（如 `"pose4 已切换头部角度，无需选择表情"`）。
    #[serde(default)]
    pub note: Option<String>,
}

impl EditorCharacterPoseRule {
    /// 判断该规则是否匹配指定姿势名（`poses` 为空时匹配任意姿势）。
    pub fn matches_pose(&self, pose: Option<&str>) -> bool {
        if self.poses.is_empty() {
            return true;
        }
        let Some(p) = pose.map(str::trim).filter(|s| !s.is_empty()) else {
            return false;
        };
        self.poses
            .iter()
            .any(|cand| cand.trim().eq_ignore_ascii_case(p))
    }

    /// 判断某个第一层表情名称在当前规则下是否可选。
    pub fn allows_expression(&self, expr_name: &str) -> bool {
        if self.no_expression {
            return false;
        }
        let clean = expr_name.trim();
        if !self.allowed_expressions.is_empty()
            && !self
                .allowed_expressions
                .iter()
                .any(|a| a.trim().eq_ignore_ascii_case(clean))
        {
            return false;
        }
        if self
            .excluded_expressions
            .iter()
            .any(|e| e.trim().eq_ignore_ascii_case(clean))
        {
            return false;
        }
        true
    }
}

/// 项目自定义编辑器扩展 Tab 类型。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EditorCustomTabKind {
    /// 主角对话框头像/差分选择器（单击实时预览当前对话框头像，双击/插入当前行改写对白行尾标签）。
    #[default]
    ProtagonistAvatar,
    /// 通用对白行尾标签选择器（单击实时预览，双击/插入当前行改写对白行尾标签）。
    DialogueTag,
    /// 通用 `.sks` 指令预设卡片面板。
    CommandPresets,
}

/// 项目自定义编辑器扩展 Tab 配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EditorCustomTabConfig {
    /// Tab 唯一标识（如 `"protagonist_avatar"`）。
    pub id: String,
    /// Tab 顶栏显示名称（如 `"主角差分"`）。
    pub title: String,
    /// Tab 类型。
    #[serde(default)]
    pub kind: EditorCustomTabKind,
    /// 可选：插入到某个内置 Tab 之后（`"speaker"` / `"expression"` / `"pose"` / `"background"` / `"music"` / `"canvas"` / `"animation"` / `"logs"`）。
    #[serde(default)]
    pub insert_after: Option<String>,
    /// 可选数据源（如 `"dialogue_ext.protagonist_expressions"`），自动继承并合并其条目与预览图模板。
    #[serde(default)]
    pub source: Option<String>,
    /// 预览图路径模板（支持 `{expr}` 与 `{tag}` 占位符，如 `"Assets/gui/player/{expr}.png"`）。
    #[serde(default)]
    pub preview_template: Option<String>,
    /// 是否显示「清除 / 默认」卡片（点击后移除行尾对应标签）。
    #[serde(default)]
    pub allow_clear: bool,
    /// 「清除 / 默认」卡片文案（默认 `"默认 / 旁白"` 或 `"清除"`）。
    #[serde(default)]
    pub clear_label: Option<String>,
    /// 「清除 / 默认」卡片预览图路径（例如 `"Assets/gui/player/narrator.png"`）。
    #[serde(default)]
    pub clear_preview: Option<String>,
    /// 面板内可选项列表（可独立配置，或作为 `source` 的补充/覆盖）。
    #[serde(default)]
    pub items: Vec<EditorCustomTabItem>,
}

/// 自定义编辑器扩展 Tab 中的单个选项卡片。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct EditorCustomTabItem {
    /// 对应写入的标签或标识（如 `"happy"`、`"fuzu_then_avert"`）。
    pub tag: String,
    /// 卡片显示名称（如 `"开心"`；留空时显示 `tag`）。
    #[serde(default)]
    pub label: String,
    /// 可选独立预览图路径（覆盖 `preview_template`）。
    #[serde(default)]
    pub preview: Option<String>,
    /// 可选双半切分预览（如 `["fuzu", "avert"]`）。
    #[serde(default)]
    pub split_preview: Option<[String; 2]>,
    /// 仅 `CommandPresets` 使用：点击/插入的 `.sks` 命令片段。
    #[serde(default)]
    pub command: Option<String>,
}

/// 项目级音频配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioProjectConfig {
    #[serde(default)]
    pub main_menu_bgm: Option<String>,
    #[serde(default)]
    pub ui_sounds: BTreeMap<String, String>,
    #[serde(default)]
    pub character_voice_previews: BTreeMap<String, String>,
    #[serde(default)]
    pub character_voice_aliases: BTreeMap<String, Vec<String>>,
}

/// 对话说话人条件样式覆盖规则（按声明顺序首条命中生效）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DialogueSpeakerStyleRule {
    /// 要求全部满足的脚本布尔变量条件（变量名 -> 期望布尔值，未定义视为 false）
    #[serde(default)]
    pub when_vars: BTreeMap<String, bool>,
    /// 命中任意一个当前 label 精确名或前缀即满足（空表示不限制）
    #[serde(default)]
    pub when_label_prefixes: Vec<String>,
    /// 命中任意一个当前 label 精确名或前缀即排除本规则
    #[serde(default)]
    pub exclude_label_prefixes: Vec<String>,
    #[serde(default)]
    pub binary_tag: Option<String>,
    #[serde(default)]
    pub use_default_arrow: Option<bool>,
}

/// 对话说话人样式配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct DialogueSpeakerStyleConfig {
    #[serde(default)]
    pub binary_tag: Option<String>,
    #[serde(default)]
    pub use_default_arrow: Option<bool>,
    #[serde(default)]
    pub rules: Vec<DialogueSpeakerStyleRule>,
}

/// 角色特定姿势附加图层规则。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PoseOverlayConfig {
    #[serde(default)]
    pub poses: Vec<String>,
    #[serde(default)]
    pub overlay_suffix: String,
    #[serde(default)]
    pub overlay_path: Option<String>,
    #[serde(default)]
    pub y_offset: f32,
}

/// 章节接力规则（通关上一章且尚未开始下一章时，主菜单「继续游戏」自动衔接至下一章入口）。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChapterContinuationRule {
    #[serde(default)]
    pub completed_flags: Vec<String>,
    #[serde(default)]
    pub completed_flowchart_nodes: Vec<String>,
    #[serde(default)]
    pub completed_save_prefixes: Vec<String>,
    pub start_label: String,
    pub started_flag: String,
    #[serde(default)]
    pub next_label_prefixes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryConfig {
    #[serde(default)]
    pub only_seen: bool,
    #[serde(default)]
    pub character_titles: BTreeMap<String, String>,
    #[serde(default)]
    pub exclude_characters: Vec<String>,
    #[serde(default)]
    pub music: BTreeMap<String, MusicConfigEntry>,
    #[serde(default)]
    pub cgs: BTreeMap<String, CgConfigEntry>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MusicConfigEntry {
    #[serde(default)]
    pub title: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CgConfigEntry {
    #[serde(default)]
    pub title: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoBackgroundsConfig {
    #[serde(default = "default_bg_root")]
    pub root: String,
    #[serde(default = "default_virtual_size")]
    pub size: [u32; 2],
}

fn default_bg_root() -> String {
    "assets/images/bg/".to_string()
}

fn default_virtual_size() -> [u32; 2] {
    [1280, 720]
}

fn default_lighting_scale_one() -> f32 {
    1.0
}

/// 单个时间段的立绘自动光照滤镜参数（支持 `#RRGGBB` / `#RRGGBBAA` 或归一化 RGBA `tint` + 明亮/对比/饱和度）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoLightingFilterSpec {
    #[serde(default)]
    pub hex: Option<String>,
    #[serde(default)]
    pub tint: Option<[f32; 4]>,
    #[serde(default)]
    pub brightness: f32,
    #[serde(default = "default_lighting_scale_one")]
    pub contrast: f32,
    #[serde(default = "default_lighting_scale_one")]
    pub saturation: f32,
}

impl Default for AutoLightingFilterSpec {
    fn default() -> Self {
        Self {
            hex: None,
            tint: None,
            brightness: 0.0,
            contrast: 1.0,
            saturation: 1.0,
        }
    }
}

impl AutoLightingFilterSpec {
    /// 解析 `#RRGGBB` 或 `#RRGGBBAA` 十六进制颜色为归一化 sRGB `[r, g, b, a]`。
    pub fn parse_hex_rgba(s: &str) -> Option<[f32; 4]> {
        let raw = s.trim();
        let hex = raw.strip_prefix('#').unwrap_or(raw);
        match hex.len() {
            6 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                Some([r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0])
            }
            8 => {
                let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                let a = u8::from_str_radix(&hex[6..8], 16).ok()?;
                Some([
                    r as f32 / 255.0,
                    g as f32 / 255.0,
                    b as f32 / 255.0,
                    a as f32 / 255.0,
                ])
            }
            _ => None,
        }
    }

    /// 返回生效的乘法色彩因子（优先使用合法 `hex`，其次 `tint`，默认 `[1.0; 4]`）。
    pub fn resolved_tint(&self) -> [f32; 4] {
        if let Some(hex) = self.hex.as_deref() {
            if let Some(rgba) = Self::parse_hex_rgba(hex) {
                return rgba;
            }
        }
        self.tint.unwrap_or([1.0, 1.0, 1.0, 1.0])
    }
}

/// 项目级「背景时段自动检测与立绘环境滤镜」配置（`saki.config.json -> auto_lighting`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AutoLightingConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub apply_matrix_filter: bool,
    #[serde(default)]
    pub target_tags: Vec<String>,
    #[serde(default)]
    pub exclude_tags: Vec<String>,
    #[serde(default)]
    pub dusk_keywords: Vec<String>,
    #[serde(default)]
    pub night_keywords: Vec<String>,
    #[serde(default)]
    pub custom_keywords: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub exact_backgrounds: BTreeMap<String, String>,
    #[serde(default)]
    pub filters: BTreeMap<String, AutoLightingFilterSpec>,
}

impl Default for AutoLightingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            apply_matrix_filter: true,
            target_tags: Vec::new(),
            exclude_tags: Vec::new(),
            dusk_keywords: Vec::new(),
            night_keywords: Vec::new(),
            custom_keywords: BTreeMap::new(),
            exact_backgrounds: BTreeMap::new(),
            filters: BTreeMap::new(),
        }
    }
}

impl ProjectConfig {
    pub fn load_from_store(store: &dyn AssetStore) -> Result<Self> {
        let mut cfg = if store.exists("saki.config.json") {
            let text = store.read_text("saki.config.json")?;
            serde_json::from_str::<Self>(&text)?
        } else {
            Self::default()
        };
        if store.exists("saki.editor.json") {
            let text = store.read_text("saki.editor.json")?;
            let editor_cfg: EditorConfig = serde_json::from_str(&text)?;
            cfg.editor.merge_from(editor_cfg);
        }
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_from_file(path: &Path) -> Result<Self> {
        let mut cfg = if path.is_file() {
            let text = fs::read_to_string(path)?;
            serde_json::from_str::<Self>(&text)?
        } else {
            Self::default()
        };
        if let Some(parent) = path.parent() {
            let editor_path = parent.join("saki.editor.json");
            if editor_path.is_file() {
                let text = fs::read_to_string(&editor_path)?;
                let editor_cfg: EditorConfig = serde_json::from_str(&text)?;
                cfg.editor.merge_from(editor_cfg);
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// 按游戏目录加载 `saki.config.json` 并自动合并同目录可选的 `saki.editor.json`。
    pub fn load_for_game_dir(game_dir: &Path) -> Result<Self> {
        Self::load_from_file(&game_dir.join("saki.config.json"))
    }

    pub fn save_atomic(&self, path: &Path) -> Result<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)?;
        fs::rename(tmp, path)?;
        Ok(())
    }

    /// 判断项目是否启用像素画中画界面预设（`ui_profile == Some("pixel_pip")`）。
    pub fn uses_pixel_ui(&self) -> bool {
        self.ui_profile.as_deref() == Some("pixel_pip")
    }

    /// 返回生效的虚拟画布尺寸 `(width, height)`；未配置或非法时回退默认 `(1280.0, 720.0)`。
    pub fn virtual_canvas_size(&self) -> (f32, f32) {
        match self.canvas_size {
            Some([w, h]) if w > 0 && h > 0 => (w as f32, h as f32),
            _ => (1280.0, 720.0),
        }
    }

    /// 返回生效的主画布清屏底色（未配置时默认纯黑 `[0.0, 0.0, 0.0, 1.0]`）。
    pub fn effective_clear_color(&self) -> [f32; 4] {
        self.clear_color.unwrap_or([0.0, 0.0, 0.0, 1.0])
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(per_page) = self.save_slots_per_page {
            if !(1..=30).contains(&per_page) {
                return Err(AssetError::InvalidConfig(format!(
                    "save_slots_per_page 必须在 1..=30 之间: {per_page}"
                )));
            }
        }
        if let Some([w, h]) = self.canvas_size {
            if w == 0 || h == 0 {
                return Err(AssetError::InvalidConfig(format!(
                    "canvas_size 宽高必须大于 0: [{w}, {h}]"
                )));
            }
        }
        if let Some([x, y, w, h]) = self.stage_viewport {
            if !x.is_finite()
                || !y.is_finite()
                || !w.is_finite()
                || !h.is_finite()
                || w <= 0.0
                || h <= 0.0
            {
                return Err(AssetError::InvalidConfig(format!(
                    "stage_viewport 非法（宽高须为正有限值）: [{x}, {y}, {w}, {h}]"
                )));
            }
        }
        if let Some(vol) = self.default_bgm_volume {
            if !vol.is_finite() || !(0.0..=1.0).contains(&vol) {
                return Err(AssetError::InvalidConfig(format!(
                    "default_bgm_volume 必须在 0.0..=1.0 之间: {vol}"
                )));
            }
        }
        for (name, v) in [
            ("pixel_ui.loading.startup_secs", self.pixel_ui.loading.startup_secs),
            ("pixel_ui.loading.new_game_secs", self.pixel_ui.loading.new_game_secs),
            ("pixel_ui.loading.quit_secs", self.pixel_ui.loading.quit_secs),
        ] {
            if !v.is_finite() || v < 0.0 {
                return Err(AssetError::InvalidConfig(format!(
                    "{name} 必须为非负有限值: {v}"
                )));
            }
        }
        for filter in &self.script_extensions.visited_choice_filters {
            if filter.min_index > filter.max_index {
                return Err(AssetError::InvalidConfig(format!(
                    "visited_choice_filters 索引范围非法: min={} > max={}",
                    filter.min_index, filter.max_index
                )));
            }
        }
        for (id, canvas) in &self.script_extensions.canvases {
            if !canvas.duration_secs.is_finite() || canvas.duration_secs < 0.0 {
                return Err(AssetError::InvalidConfig(format!(
                    "script_extensions.canvases[{id}].duration_secs 必须为非负有限值: {}",
                    canvas.duration_secs
                )));
            }
        }
        for (k, v) in &self.gallery.music {
            if v.title.contains('\n') || v.title.contains('\r') || v.title.chars().count() > 160 {
                return Err(AssetError::InvalidConfig(format!(
                    "音乐展示名称非法（需单行且 <=160 字）: {k}"
                )));
            }
        }
        for (k, v) in &self.gallery.cgs {
            if v.title.contains('\n') || v.title.contains('\r') || v.title.chars().count() > 160 {
                return Err(AssetError::InvalidConfig(format!(
                    "CG 展示名称非法（需单行且 <=160 字）: {k}"
                )));
            }
        }
        if let Some(al) = &self.auto_lighting {
            for (period, spec) in &al.filters {
                if let Some(hex) = &spec.hex {
                    if AutoLightingFilterSpec::parse_hex_rgba(hex).is_none() {
                        return Err(AssetError::InvalidConfig(format!(
                            "auto_lighting.filters[{period}].hex 必须为合法 #RRGGBB 或 #RRGGBBAA: {hex}"
                        )));
                    }
                }
                if !spec.brightness.is_finite()
                    || !spec.contrast.is_finite()
                    || !spec.saturation.is_finite()
                {
                    return Err(AssetError::InvalidConfig(format!(
                        "auto_lighting.filters[{period}] 的 brightness/contrast/saturation 必须为有限值"
                    )));
                }
            }
        }
        if let Some(fc) = &self.flowchart {
            for ch in &fc.chapters {
                if ch.id.trim().is_empty() {
                    return Err(AssetError::InvalidConfig(
                        "flowchart.chapters 中存在空的章节 id".into(),
                    ));
                }
                if let Some(layout) = &ch.layout {
                    let layout_lower = layout.trim().to_ascii_lowercase();
                    if !matches!(layout_lower.as_str(), "graph" | "cards_row" | "cards_grid") {
                        return Err(AssetError::InvalidConfig(format!(
                            "flowchart.chapters[{}].layout 非法（允许 graph|cards_row|cards_grid）: {}",
                            ch.id, layout
                        )));
                    }
                }
            }
            for node in &fc.nodes {
                if node.id.trim().is_empty() || node.chapter.trim().is_empty() {
                    return Err(AssetError::InvalidConfig(format!(
                        "flowchart.nodes 中存在空的节点 id 或 chapter: id='{}', chapter='{}'",
                        node.id, node.chapter
                    )));
                }
                let kind_lower = node.kind.trim().to_ascii_lowercase();
                if !matches!(
                    kind_lower.as_str(),
                    "chapter" | "branch" | "option" | "merge" | "ending"
                ) {
                    return Err(AssetError::InvalidConfig(format!(
                        "flowchart.nodes[{}].kind 非法（允许 chapter|branch|option|merge|ending）: {}",
                        node.id, node.kind
                    )));
                }
                if let Some(pk) = &node.preview_kind {
                    let pk_lower = pk.trim().to_ascii_lowercase();
                    if !matches!(pk_lower.as_str(), "image" | "terminal" | "badge") {
                        return Err(AssetError::InvalidConfig(format!(
                            "flowchart.nodes[{}].preview_kind 非法（允许 image|terminal|badge）: {}",
                            node.id, pk
                        )));
                    }
                }
                if let Some(x) = node.x {
                    if !x.is_finite() {
                        return Err(AssetError::InvalidConfig(format!(
                            "flowchart.nodes[{}].x 必须为有限值: {x}",
                            node.id
                        )));
                    }
                }
                if let Some(y) = node.y {
                    if !y.is_finite() {
                        return Err(AssetError::InvalidConfig(format!(
                            "flowchart.nodes[{}].y 必须为有限值: {y}",
                            node.id
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

/// 项目元信息（供启动器扫描项目列表与运行时读取）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectMeta {
    pub name: String,
    pub display_name: String,
    pub path: PathBuf,
    pub game_dir: PathBuf,
    pub ui_src_dir: PathBuf,
    pub ui_baked_dir: PathBuf,
    pub steam_app_id: Option<String>,
    pub extra_asset_roots: Vec<PathBuf>,
    pub start_label: Option<String>,
    #[serde(default)]
    pub legacy_saki1_names: Vec<String>,
    #[serde(default)]
    pub legacy_app_ids: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectJson {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub extra_asset_roots: Vec<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub start_label: Option<String>,
    #[serde(default)]
    pub legacy_saki1_names: Vec<String>,
    #[serde(default)]
    pub legacy_app_ids: Vec<String>,
}

fn push_unique_non_empty(out: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if !out.iter().any(|existing| existing == trimmed) {
        out.push(trimmed.to_string());
    }
}

fn looks_like_app_id(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || !s.contains('.') || s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.starts_with('.') || s.ends_with('.') || s.contains("..") {
        return false;
    }
    true
}

/// 解析 SakiEngine 一代 `game_config.txt`：
/// - 第 1 行非空文本视为一代项目名
/// - 第 2 行非空文本若像反向域名 / Bundle ID（含 `.` 且不含空白），视为 App/Bundle ID
pub fn parse_saki1_game_config(text: &str) -> (Option<String>, Option<String>) {
    let cleaned = text.trim_start_matches('\u{feff}');
    let mut non_empty = cleaned
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let name = non_empty.next().map(str::to_string);
    let app_id = non_empty
        .next()
        .filter(|line| looks_like_app_id(line))
        .map(str::to_string);
    (name, app_id)
}

/// 解析 SakiEngine 一代 `default_game.txt`（首行非空文本视为一代项目名）。
pub fn parse_saki1_default_game(text: &str) -> Option<String> {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dirs.iter().any(|d| d == &dir) {
        dirs.push(dir);
    }
}

fn detect_legacy_saki1_metadata(
    project_dir: &Path,
    game_dir: &Path,
    legacy_names: &mut Vec<String>,
    legacy_app_ids: &mut Vec<String>,
) {
    let mut search_dirs = Vec::new();
    push_unique_dir(&mut search_dirs, project_dir.to_path_buf());
    push_unique_dir(&mut search_dirs, game_dir.to_path_buf());
    push_unique_dir(&mut search_dirs, project_dir.join("Assets"));
    push_unique_dir(&mut search_dirs, game_dir.join("Assets"));

    // 若 `Assets` 或 `GameScript` 是指向一代工程子目录的符号链接，也顺带探测其真实父目录中的一代配置
    for sub in [
        project_dir.join("Assets"),
        project_dir.join("GameScript"),
        game_dir.join("Assets"),
        game_dir.join("GameScript"),
    ] {
        let is_symlink = fs::symlink_metadata(&sub)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if is_symlink {
            if let Ok(resolved) = fs::canonicalize(&sub) {
                if let Some(parent) = resolved.parent() {
                    push_unique_dir(&mut search_dirs, parent.to_path_buf());
                }
            }
        }
    }

    for dir in search_dirs {
        let game_config_path = dir.join("game_config.txt");
        if game_config_path.is_file() {
            if let Ok(text) = fs::read_to_string(&game_config_path) {
                let (name, app_id) = parse_saki1_game_config(&text);
                if let Some(n) = name {
                    push_unique_non_empty(legacy_names, &n);
                }
                if let Some(id) = app_id {
                    push_unique_non_empty(legacy_app_ids, &id);
                }
            }
        }
        let default_game_path = dir.join("default_game.txt");
        if default_game_path.is_file() {
            if let Ok(text) = fs::read_to_string(&default_game_path) {
                if let Some(n) = parse_saki1_default_game(&text) {
                    push_unique_non_empty(legacy_names, &n);
                }
            }
        }
    }
}

impl ProjectMeta {
    fn from_dir_parts(
        project_dir: &Path,
        folder_name: String,
        game_dir: PathBuf,
        auto_attach_assets_dir: bool,
    ) -> Self {
        let pj: ProjectJson = fs::read_to_string(project_dir.join("project.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let display_name = pj
            .display_name
            .filter(|s| !s.trim().is_empty())
            .or_else(|| pj.name.clone().filter(|s| !s.trim().is_empty()))
            .unwrap_or_else(|| folder_name.clone());
        let steam_app_id = fs::read_to_string(game_dir.join("steam_appid.txt"))
            .or_else(|_| fs::read_to_string(project_dir.join("steam_appid.txt")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut extra_asset_roots: Vec<PathBuf> = Vec::new();
        for rel in pj.extra_asset_roots {
            let trimmed = rel.trim();
            if trimmed.is_empty() {
                continue;
            }
            let p = PathBuf::from(trimmed);
            let resolved = if p.is_absolute() {
                p
            } else {
                project_dir.join(p)
            };
            push_unique_dir(&mut extra_asset_roots, resolved);
        }
        // 原版 SakiEngine 工程结构：`GameScript/` + `Assets/`（或兜底加载时存在 `Assets/`），自动把 `Assets/` 加入资源搜索根
        let saki_assets_dir = project_dir.join("Assets");
        if auto_attach_assets_dir && saki_assets_dir.is_dir() {
            push_unique_dir(&mut extra_asset_roots, saki_assets_dir);
        }
        let mut legacy_saki1_names = Vec::new();
        for n in &pj.legacy_saki1_names {
            push_unique_non_empty(&mut legacy_saki1_names, n);
        }
        let mut legacy_app_ids = Vec::new();
        for id in &pj.legacy_app_ids {
            push_unique_non_empty(&mut legacy_app_ids, id);
        }
        detect_legacy_saki1_metadata(
            project_dir,
            &game_dir,
            &mut legacy_saki1_names,
            &mut legacy_app_ids,
        );
        Self {
            name: folder_name,
            display_name,
            path: project_dir.to_path_buf(),
            ui_src_dir: project_dir.join("ui_src"),
            ui_baked_dir: game_dir.join("ui_baked"),
            game_dir,
            steam_app_id,
            extra_asset_roots,
            start_label: pj.start_label.filter(|s| !s.trim().is_empty()),
            legacy_saki1_names,
            legacy_app_ids,
        }
    }

    pub fn load(project_dir: &Path) -> Option<Self> {
        let has_game_dir = project_dir.join("game").is_dir();
        let has_sks_dir = project_dir.join("GameScript").is_dir();
        if !has_game_dir && !has_sks_dir {
            return None;
        }
        let game_dir = if has_game_dir {
            project_dir.join("game")
        } else {
            project_dir.to_path_buf()
        };
        let folder_name = project_dir.file_name()?.to_string_lossy().into_owned();
        Some(Self::from_dir_parts(
            project_dir,
            folder_name,
            game_dir,
            has_sks_dir,
        ))
    }

    pub fn load_or_default(project_dir: &Path) -> Self {
        Self::load(project_dir).unwrap_or_else(|| {
            let name = project_dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Untitled".into());
            let game_dir = if project_dir.join("game").is_dir() {
                project_dir.join("game")
            } else if project_dir.join("GameScript").is_dir() {
                project_dir.to_path_buf()
            } else {
                project_dir.join("game")
            };
            Self::from_dir_parts(project_dir, name, game_dir, true)
        })
    }

    /// 汇总去重后的 SakiEngine 一代候选游戏目录名（顺序：`legacy_saki1_names`、`name`、项目根目录名，排除空白）。
    pub fn saki1_candidate_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        for legacy in &self.legacy_saki1_names {
            push_unique_non_empty(&mut out, legacy);
        }
        push_unique_non_empty(&mut out, &self.name);
        if let Some(dir_name) = self.path.file_name() {
            let dir_str = dir_name.to_string_lossy();
            push_unique_non_empty(&mut out, &dir_str);
        }
        out
    }

    pub fn build_asset_store(&self) -> LocalAssetStore {
        let mut roots = vec![self.game_dir.clone()];
        if !self.game_dir.is_dir() && self.path.is_dir() {
            push_unique_dir(&mut roots, self.path.clone());
        }
        for extra in &self.extra_asset_roots {
            push_unique_dir(&mut roots, extra.clone());
        }
        let mut store = LocalAssetStore::with_roots(roots);
        store.load_virtual_roots_from_project_json();
        if store.virtual_roots().is_empty() {
            if let Ok(raw) = fs::read_to_string(self.path.join("project.json")) {
                if let Ok(pj) = serde_json::from_str::<ProjectJson>(&raw) {
                    store.set_virtual_roots(pj.extra_asset_roots);
                }
            }
        }
        store
    }

    pub fn discover_in(dirs: &[PathBuf]) -> Vec<Self> {
        let mut out = Vec::new();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(meta) = Self::load(&path) {
                        out.push(meta);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }
}

/// 动画单帧 RGBA8 数据（宽高、直通 Alpha 像素与帧延迟毫秒）。
#[derive(Debug, Clone)]
pub struct AnimatedRgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub delay_ms: u32,
}

/// 多帧动图解码结果（逻辑画布尺寸、全部合成后帧序列与总循环周期）。
#[derive(Debug, Clone)]
pub struct AnimatedRgbaFrames {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<AnimatedRgbaFrame>,
    pub total_duration_ms: u64,
}

fn compute_scaled_dims(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    if max_dim == 0 || w.max(h) <= max_dim {
        return (w, h);
    }
    let long_side = w.max(h) as f64;
    let new_w = ((w as f64) * (max_dim as f64) / long_side)
        .round()
        .clamp(1.0, max_dim as f64) as u32;
    let new_h = ((h as f64) * (max_dim as f64) / long_side)
        .round()
        .clamp(1.0, max_dim as f64) as u32;
    (new_w.max(1), new_h.max(1))
}

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn srgb_u8_to_linear_lut() -> &'static [f32; 256] {
    static LUT: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    LUT.get_or_init(|| {
        let mut lut = [0.0f32; 256];
        for (i, slot) in lut.iter_mut().enumerate() {
            let s = i as f32 / 255.0;
            *slot = if s <= 0.04045 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            };
        }
        lut
    })
}

#[inline]
fn linear_to_srgb_u8(c: f32) -> u8 {
    let x = c.clamp(0.0, 1.0);
    let s = if x <= 0.0031308 {
        x * 12.92
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}

#[inline]
fn xyz_near(a: [f32; 3], b: [f32; 3], tol: f32) -> bool {
    (a[0] - b[0]).abs() <= tol && (a[1] - b[1]).abs() <= tol && (a[2] - b[2]).abs() <= tol
}

fn parse_icc_xyz_tag(icc: &[u8], offset: usize, size: usize) -> Option<[f32; 3]> {
    if size < 20 {
        return None;
    }
    let end = offset.checked_add(20)?;
    if end > icc.len() {
        return None;
    }
    let tag = &icc[offset..end];
    if &tag[0..4] != b"XYZ " {
        return None;
    }
    let x = i32::from_be_bytes([tag[8], tag[9], tag[10], tag[11]]) as f32 / 65536.0;
    let y = i32::from_be_bytes([tag[12], tag[13], tag[14], tag[15]]) as f32 / 65536.0;
    let z = i32::from_be_bytes([tag[16], tag[17], tag[18], tag[19]]) as f32 / 65536.0;
    Some([x, y, z])
}

/// 解析 ICC 配置文件头部与 `rXYZ`/`gXYZ`/`bXYZ`（D50 PCS 三原色），判断是否为 Display P3。
fn icc_profile_is_display_p3(icc: &[u8]) -> bool {
    if icc.len() < 132 {
        return false;
    }
    // 标准 ICC RGB 色彩空间标识 + `acsp` 文件签名
    if &icc[16..20] != b"RGB " || &icc[36..40] != b"acsp" {
        return false;
    }
    let tag_count = u32::from_be_bytes([icc[128], icc[129], icc[130], icc[131]]) as usize;
    let max_entries = (icc.len() - 132) / 12;
    let count = tag_count.min(max_entries);

    let mut r_xyz: Option<[f32; 3]> = None;
    let mut g_xyz: Option<[f32; 3]> = None;
    let mut b_xyz: Option<[f32; 3]> = None;

    for i in 0..count {
        let base = 132 + i * 12;
        let sig = &icc[base..base + 4];
        let offset =
            u32::from_be_bytes([icc[base + 4], icc[base + 5], icc[base + 6], icc[base + 7]])
                as usize;
        let size =
            u32::from_be_bytes([icc[base + 8], icc[base + 9], icc[base + 10], icc[base + 11]])
                as usize;
        match sig {
            b"rXYZ" => r_xyz = parse_icc_xyz_tag(icc, offset, size),
            b"gXYZ" => g_xyz = parse_icc_xyz_tag(icc, offset, size),
            b"bXYZ" => b_xyz = parse_icc_xyz_tag(icc, offset, size),
            _ => {}
        }
        if r_xyz.is_some() && g_xyz.is_some() && b_xyz.is_some() {
            break;
        }
    }

    let (Some(r), Some(g), Some(b)) = (r_xyz, g_xyz, b_xyz) else {
        return false;
    };
    const DISPLAY_P3_R_D50: [f32; 3] = [0.5151, 0.2412, -0.0011];
    const DISPLAY_P3_G_D50: [f32; 3] = [0.2920, 0.6922, 0.0419];
    const DISPLAY_P3_B_D50: [f32; 3] = [0.1571, 0.0666, 0.7841];
    const TOL: f32 = 0.02;

    xyz_near(r, DISPLAY_P3_R_D50, TOL)
        && xyz_near(g, DISPLAY_P3_G_D50, TOL)
        && xyz_near(b, DISPLAY_P3_B_D50, TOL)
}

/// 扫描 PNG 头部 chunks（仅扫描到首个 `IDAT` 之前），提取 `iCCP` 并判断是否为 Display P3。
fn png_has_display_p3_icc(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || &bytes[0..8] != PNG_SIGNATURE {
        return false;
    }
    let mut pos = 8usize;
    while pos + 12 <= bytes.len() {
        let len = u32::from_be_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
            as usize;
        let chunk_type = &bytes[pos + 4..pos + 8];
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(len) else {
            return false;
        };
        let Some(next_pos) = data_end.checked_add(4) else {
            return false;
        };
        if next_pos > bytes.len() {
            return false;
        }
        match chunk_type {
            b"IDAT" | b"IEND" | b"sRGB" => return false,
            b"iCCP" => {
                let data = &bytes[data_start..data_end];
                let Some(nul_idx) = data.iter().position(|&b| b == 0) else {
                    return false;
                };
                if nul_idx + 2 > data.len() || data[nul_idx + 1] != 0 {
                    return false;
                }
                let compressed = &data[nul_idx + 2..];
                let mut dec = ZlibDecoder::new(compressed).take(256 * 1024);
                let mut icc = Vec::new();
                if dec.read_to_end(&mut icc).is_err() {
                    return false;
                }
                return icc_profile_is_display_p3(&icc);
            }
            _ => {}
        }
        pos = next_pos;
    }
    false
}

/// 将 RGBA8 图像原地从 Display P3 色域线性矩阵转换至 sRGB 色域（跳过全透明与中性灰像素）。
fn convert_display_p3_rgba8_to_srgb_in_place(rgba: &mut [u8]) {
    let lut = srgb_u8_to_linear_lut();
    for px in rgba.chunks_exact_mut(4) {
        if px[3] == 0 || (px[0] == px[1] && px[1] == px[2]) {
            continue;
        }
        let lr = lut[px[0] as usize];
        let lg = lut[px[1] as usize];
        let lb = lut[px[2] as usize];

        let sr = 1.2249401 * lr - 0.2249402 * lg;
        let sg = -0.0420569 * lr + 1.0420571 * lg;
        let sb = -0.0196376 * lr - 0.0786361 * lg + 1.0982735 * lb;

        px[0] = linear_to_srgb_u8(sr);
        px[1] = linear_to_srgb_u8(sg);
        px[2] = linear_to_srgb_u8(sb);
    }
}

/// 解码图像为 RGBA8（100% 纯 Rust：PNG / JPEG / WebP / GIF）。
pub fn decode_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    decode_rgba8_max_dim(bytes, 0)
}

/// 解码图像为 RGBA8 并在解码阶段按最大长边 `max_dim` 等比降采样（`max_dim == 0` 表示保留原始尺寸）。
/// 若 PNG 内嵌 Display P3 `iCCP` 配置文件，则自动转换为 sRGB 色域。
pub fn decode_rgba8_max_dim(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>)> {
    let is_display_p3 = png_has_display_p3_icc(bytes);
    let img = image::load_from_memory(bytes)?.to_rgba8();
    let (w, h) = img.dimensions();
    let (out_w, out_h, mut rgba) = if max_dim > 0 && w.max(h) > max_dim {
        let (new_w, new_h) = compute_scaled_dims(w, h, max_dim);
        let resized = image::imageops::resize(
            &img,
            new_w,
            new_h,
            image::imageops::FilterType::Triangle,
        );
        (new_w, new_h, resized.into_raw())
    } else {
        (w, h, img.into_raw())
    };
    if is_display_p3 {
        convert_display_p3_rgba8_to_srgb_in_place(&mut rgba);
    }
    Ok((out_w, out_h, rgba))
}

/// 解码多帧动图并按 `max_dim` 在拼装帧缓冲前等比降采样（`max_dim == 0` 表示保留原始尺寸）。
/// 支持多帧 GIF 与动图 WebP；若为单帧静态图或非动图格式则返回 `Ok(None)`。
pub fn decode_animated_rgba8_max_dim(
    bytes: &[u8],
    max_dim: u32,
) -> Result<Option<AnimatedRgbaFrames>> {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        let decoder = image::codecs::gif::GifDecoder::new(std::io::Cursor::new(bytes))?;
        return decode_animation_frames(decoder, max_dim);
    }

    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes))?;
        if !decoder.has_animation() {
            return Ok(None);
        }
        return decode_animation_frames(decoder, max_dim);
    }

    Ok(None)
}

/// 解码多帧动图（覆盖多帧 GIF 与动图 WebP；`AnimationDecoder::into_frames()` 自动按逻辑画布合成处置模式）。
/// 若为单帧静态图或非动图格式则返回 `Ok(None)`，由调用方继续走零开销静态单帧路径。
pub fn decode_animated_rgba8(bytes: &[u8]) -> Result<Option<AnimatedRgbaFrames>> {
    decode_animated_rgba8_max_dim(bytes, 0)
}

fn decode_animation_frames<'a, D>(decoder: D, max_dim: u32) -> Result<Option<AnimatedRgbaFrames>>
where
    D: image::AnimationDecoder<'a>,
{
    const MAX_ANIM_FRAMES: usize = 512;
    const MAX_ANIM_RGBA_BYTES: usize = 256 * 1024 * 1024;

    let mut frames = Vec::new();
    let mut total_bytes = 0usize;
    let mut total_duration_ms = 0u64;

    for frame_res in decoder.into_frames() {
        let frame = frame_res?;
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms = if den == 0 || num == 0 {
            100
        } else {
            ((num as f64 / den as f64).round() as u32).clamp(16, 10_000)
        };
        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        if w == 0 || h == 0 {
            continue;
        }
        let (out_w, out_h, rgba) = if max_dim > 0 && w.max(h) > max_dim {
            let (new_w, new_h) = compute_scaled_dims(w, h, max_dim);
            let resized = image::imageops::resize(
                &buf,
                new_w,
                new_h,
                image::imageops::FilterType::Triangle,
            );
            (new_w, new_h, resized.into_raw())
        } else {
            (w, h, buf.into_raw())
        };
        if total_bytes.saturating_add(rgba.len()) > MAX_ANIM_RGBA_BYTES
            || frames.len() >= MAX_ANIM_FRAMES
        {
            break;
        }
        total_bytes = total_bytes.saturating_add(rgba.len());
        total_duration_ms = total_duration_ms.saturating_add(delay_ms as u64);
        frames.push(AnimatedRgbaFrame {
            width: out_w,
            height: out_h,
            rgba,
            delay_ms,
        });
    }

    if frames.len() <= 1 {
        return Ok(None);
    }

    let width = frames[0].width;
    let height = frames[0].height;
    Ok(Some(AnimatedRgbaFrames {
        width,
        height,
        frames,
        total_duration_ms: total_duration_ms.max(16),
    }))
}

const STREAMING_MAX_ANIM_FRAMES: usize = 512;

#[derive(Clone)]
struct ArcBytes(std::sync::Arc<Vec<u8>>);

impl AsRef<[u8]> for ArcBytes {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// 动画容器类型（流式解码器支持多帧 GIF 与动图 WebP）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnimationFormat {
    Gif,
    WebP,
}

/// 零像素解压快速探测得到的多帧动图元数据（逻辑画布尺寸、每帧延迟与总时长）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationMeta {
    pub format: AnimationFormat,
    /// 按 `max_dim` 等比缩放后的输出宽度。
    pub width: u32,
    /// 按 `max_dim` 等比缩放后的输出高度。
    pub height: u32,
    /// 每一帧延迟（毫秒，范围 16..=10_000，与 `decode_animated_rgba8` 保持完全一致）。
    pub frame_delays_ms: Vec<u32>,
    /// 所有帧累计总循环周期（毫秒，>= 16）。
    pub total_duration_ms: u64,
}

/// 将直通 Alpha RGBA8 像素原地预乘（与渲染器上传规则保持完全一致的整数四舍五入）。
pub fn premultiply_rgba_in_place(rgba: &mut [u8]) {
    for px in rgba.chunks_exact_mut(4) {
        let a = px[3] as u16;
        if a == 255 {
            continue;
        }
        if a == 0 {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
        } else {
            px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
            px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
            px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
        }
    }
}

#[inline]
fn normalize_delay_ms(num: u32, den: u32) -> u32 {
    if den == 0 || num == 0 {
        100
    } else {
        ((num as f64 / den as f64).round() as u32).clamp(16, 10_000)
    }
}

fn skip_gif_sub_blocks(bytes: &[u8], mut pos: usize) -> Option<usize> {
    while pos < bytes.len() {
        let len = bytes[pos] as usize;
        pos += 1;
        if len == 0 {
            return Some(pos);
        }
        pos = pos.checked_add(len)?;
        if pos > bytes.len() {
            return None;
        }
    }
    None
}

/// 零 LZW 解压快速扫描 GIF87a/GIF89a 逻辑尺寸与所有帧延迟（百帧 GIF 仅耗时 < 0.1ms）。
fn probe_gif_meta(bytes: &[u8], max_dim: u32) -> Option<AnimationMeta> {
    if bytes.len() < 13 || !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let raw_w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let raw_h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    if raw_w == 0 || raw_h == 0 {
        return None;
    }
    let packed = bytes[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_len = 3usize << ((packed & 0x07) + 1);
        pos = pos.checked_add(gct_len)?;
        if pos > bytes.len() {
            return None;
        }
    }

    let mut frame_delays_ms = Vec::new();
    let mut pending_delay_ms: Option<u32> = None;

    while pos < bytes.len() {
        match bytes[pos] {
            0x3B => break, // GIF Trailer
            0x21 => {
                // Extension Introducer
                if pos + 2 > bytes.len() {
                    break;
                }
                let label = bytes[pos + 1];
                pos += 2;
                if label == 0xF9 {
                    // Graphic Control Extension
                    if pos >= bytes.len() {
                        break;
                    }
                    let block_size = bytes[pos] as usize;
                    if block_size >= 4 && pos + 1 + block_size <= bytes.len() {
                        let delay_cs =
                            u16::from_le_bytes([bytes[pos + 2], bytes[pos + 3]]) as u32;
                        pending_delay_ms = Some(normalize_delay_ms(delay_cs * 10, 1));
                    }
                }
                let Some(next) = skip_gif_sub_blocks(bytes, pos) else {
                    break;
                };
                pos = next;
            }
            0x2C => {
                // Image Descriptor (10 bytes including 0x2C)
                if pos + 10 > bytes.len() {
                    break;
                }
                let img_w = u16::from_le_bytes([bytes[pos + 5], bytes[pos + 6]]) as u32;
                let img_h = u16::from_le_bytes([bytes[pos + 7], bytes[pos + 8]]) as u32;
                let img_packed = bytes[pos + 9];
                pos += 10;
                if (img_packed & 0x80) != 0 {
                    let lct_len = 3usize << ((img_packed & 0x07) + 1);
                    let Some(next) = pos.checked_add(lct_len) else {
                        break;
                    };
                    if next > bytes.len() {
                        break;
                    }
                    pos = next;
                }
                // LZW minimum code size
                if pos >= bytes.len() {
                    break;
                }
                pos += 1;
                let Some(next) = skip_gif_sub_blocks(bytes, pos) else {
                    break;
                };
                pos = next;
                let delay = pending_delay_ms.take().unwrap_or(100);
                if img_w > 0 && img_h > 0 && frame_delays_ms.len() < STREAMING_MAX_ANIM_FRAMES {
                    frame_delays_ms.push(delay);
                }
            }
            0x00 => {
                // 部分非标准 GIF 在块间存在零填充字节
                pos += 1;
            }
            _ => break,
        }
    }

    if frame_delays_ms.len() <= 1 {
        return None;
    }
    let (width, height) = compute_scaled_dims(raw_w, raw_h, max_dim);
    let total_duration_ms: u64 = frame_delays_ms
        .iter()
        .map(|&d| d as u64)
        .sum::<u64>()
        .max(16);
    Some(AnimationMeta {
        format: AnimationFormat::Gif,
        width,
        height,
        frame_delays_ms,
        total_duration_ms,
    })
}

/// 零像素解压快速扫描 RIFF/WEBP 动图 `VP8X` 与所有 `ANMF` 帧延迟。
fn probe_webp_meta(bytes: &[u8], max_dim: u32) -> Option<AnimationMeta> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    let mut pos = 12usize;
    let mut has_anim = false;
    let mut raw_w = 0u32;
    let mut raw_h = 0u32;
    let mut frame_delays_ms = Vec::new();

    while pos + 8 <= bytes.len() {
        let fourcc = &bytes[pos..pos + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let data_start = pos + 8;
        let Some(data_end) = data_start.checked_add(chunk_len) else {
            break;
        };
        if data_end > bytes.len() {
            break;
        }
        let payload = &bytes[data_start..data_end];
        match fourcc {
            b"VP8X" if payload.len() >= 10 => {
                has_anim = (payload[0] & 0x02) != 0;
                raw_w = (payload[4] as u32
                    | ((payload[5] as u32) << 8)
                    | ((payload[6] as u32) << 16))
                    + 1;
                raw_h = (payload[7] as u32
                    | ((payload[8] as u32) << 8)
                    | ((payload[9] as u32) << 16))
                    + 1;
            }
            b"ANMF" if payload.len() >= 16 => {
                let dur = payload[12] as u32
                    | ((payload[13] as u32) << 8)
                    | ((payload[14] as u32) << 16);
                let delay_ms = normalize_delay_ms(dur, 1);
                if frame_delays_ms.len() < STREAMING_MAX_ANIM_FRAMES {
                    frame_delays_ms.push(delay_ms);
                }
            }
            _ => {}
        }
        let padded = chunk_len.saturating_add(chunk_len & 1);
        let Some(next) = data_start.checked_add(padded) else {
            break;
        };
        pos = next;
    }

    if !has_anim || raw_w == 0 || raw_h == 0 || frame_delays_ms.len() <= 1 {
        return None;
    }
    let (width, height) = compute_scaled_dims(raw_w, raw_h, max_dim);
    let total_duration_ms: u64 = frame_delays_ms
        .iter()
        .map(|&d| d as u64)
        .sum::<u64>()
        .max(16);
    Some(AnimationMeta {
        format: AnimationFormat::WebP,
        width,
        height,
        frame_delays_ms,
        total_duration_ms,
    })
}

/// 快速探测字节流是否为多帧动图（GIF / WebP）并返回逻辑尺寸与帧延迟表，完全不解压像素。
pub fn probe_animation_meta(bytes: &[u8], max_dim: u32) -> Option<AnimationMeta> {
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return probe_gif_meta(bytes, max_dim);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return probe_webp_meta(bytes, max_dim);
    }
    None
}

/// 逐帧流式动图解码器（覆盖多帧 GIF 与动图 WebP）。
///
/// 仅常驻一份原始压缩字节 `Arc<Vec<u8>>` 与解码器单画布工作缓冲（1–2 帧 RGBA8），
/// 彻底避免将 120 帧动图一次性展开为数百 MB 内存。
/// 内部完整复用 `image::AnimationDecoder::into_frames()` 惰性合成器，
/// 100% 精确处理 GIF 全部 `DisposalMethod`（`Keep` / `Background` / `Previous`）、
/// 局部帧偏移/宽高、透明色、每帧精确延迟与无缝循环播放。
pub struct StreamingAnimationDecoder {
    bytes: std::sync::Arc<Vec<u8>>,
    format: AnimationFormat,
    max_dim: u32,
    width: u32,
    height: u32,
    frame_delays_ms: Vec<u32>,
    total_duration_ms: u64,
    frames: image::Frames<'static>,
    /// 最近一次成功产出帧的 0-based 索引；刚 reset 尚未拉取第 0 帧时为 `None`。
    current_frame_index: Option<usize>,
}

impl StreamingAnimationDecoder {
    fn build_frames(
        bytes: &std::sync::Arc<Vec<u8>>,
        format: AnimationFormat,
    ) -> Result<image::Frames<'static>> {
        use image::AnimationDecoder;
        let cursor = std::io::Cursor::new(ArcBytes(std::sync::Arc::clone(bytes)));
        match format {
            AnimationFormat::Gif => {
                let dec = image::codecs::gif::GifDecoder::new(cursor)?;
                Ok(dec.into_frames())
            }
            AnimationFormat::WebP => {
                let dec = image::codecs::webp::WebPDecoder::new(cursor)?;
                Ok(dec.into_frames())
            }
        }
    }

    fn convert_frame(&self, frame: image::Frame) -> Option<AnimatedRgbaFrame> {
        let (num, den) = frame.delay().numer_denom_ms();
        let delay_ms = normalize_delay_ms(num, den);
        let buf = frame.into_buffer();
        let (w, h) = buf.dimensions();
        if w == 0 || h == 0 {
            return None;
        }
        let (out_w, out_h, rgba) = if self.max_dim > 0 && w.max(h) > self.max_dim {
            let (new_w, new_h) = compute_scaled_dims(w, h, self.max_dim);
            let resized = image::imageops::resize(
                &buf,
                new_w,
                new_h,
                image::imageops::FilterType::Triangle,
            );
            (new_w, new_h, resized.into_raw())
        } else {
            (w, h, buf.into_raw())
        };
        Some(AnimatedRgbaFrame {
            width: out_w,
            height: out_h,
            rgba,
            delay_ms,
        })
    }

    /// 打开流式动图解码器并**仅解码第 0 帧**（若为单帧静态图或非动图则返回 `Ok(None)`）。
    pub fn open(
        bytes: std::sync::Arc<Vec<u8>>,
        max_dim: u32,
    ) -> Result<Option<(Self, AnimatedRgbaFrame)>> {
        let Some(meta) = probe_animation_meta(&bytes, max_dim) else {
            return Ok(None);
        };
        let frames = Self::build_frames(&bytes, meta.format)?;
        let mut decoder = Self {
            bytes,
            format: meta.format,
            max_dim,
            width: meta.width,
            height: meta.height,
            frame_delays_ms: meta.frame_delays_ms,
            total_duration_ms: meta.total_duration_ms,
            frames,
            current_frame_index: None,
        };
        let first = decoder.next_frame_internal()?;
        decoder.width = first.width;
        decoder.height = first.height;
        Ok(Some((decoder, first)))
    }

    /// 以已知元数据打开流式解码器，停在“第 0 帧之前”状态（不预先解码像素，常用于后台工作线程接管）。
    pub fn from_bytes_reset(
        bytes: std::sync::Arc<Vec<u8>>,
        max_dim: u32,
    ) -> Result<Option<Self>> {
        let Some(meta) = probe_animation_meta(&bytes, max_dim) else {
            return Ok(None);
        };
        let frames = Self::build_frames(&bytes, meta.format)?;
        Ok(Some(Self {
            bytes,
            format: meta.format,
            max_dim,
            width: meta.width,
            height: meta.height,
            frame_delays_ms: meta.frame_delays_ms,
            total_duration_ms: meta.total_duration_ms,
            frames,
            current_frame_index: None,
        }))
    }

    pub fn format(&self) -> AnimationFormat {
        self.format
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn frame_count(&self) -> usize {
        self.frame_delays_ms.len()
    }

    pub fn frame_delays_ms(&self) -> &[u32] {
        &self.frame_delays_ms
    }

    pub fn total_duration_ms(&self) -> u64 {
        self.total_duration_ms
    }

    pub fn current_frame_index(&self) -> Option<usize> {
        self.current_frame_index
    }

    pub fn compressed_bytes_len(&self) -> usize {
        self.bytes.len()
    }

    /// 估算解码器常驻 CPU 内存字节数（压缩字节 + 内部单张合成画布缓冲）。
    pub fn estimated_working_bytes(&self) -> u64 {
        let canvas_bytes = (self.width as u64)
            .saturating_mul(self.height as u64)
            .saturating_mul(4);
        (self.bytes.len() as u64).saturating_add(canvas_bytes)
    }

    /// 重置解码器回到第 0 帧之前（下一次 `next_frame()` 将产出第 0 帧）。
    pub fn reset(&mut self) -> Result<()> {
        self.frames = Self::build_frames(&self.bytes, self.format)?;
        self.current_frame_index = None;
        Ok(())
    }

    fn next_frame_internal(&mut self) -> Result<AnimatedRgbaFrame> {
        // 如果已达最大帧上限，则无缝回绕到第 0 帧
        if let Some(cur) = self.current_frame_index {
            if cur + 1 >= STREAMING_MAX_ANIM_FRAMES {
                self.reset()?;
            }
        }
        for attempt in 0..2 {
            while let Some(frame_res) = self.frames.next() {
                let frame = frame_res?;
                if let Some(out) = self.convert_frame(frame) {
                    let next_idx = match self.current_frame_index {
                        None => 0,
                        Some(idx) => idx + 1,
                    };
                    self.current_frame_index = Some(next_idx);
                    return Ok(out);
                }
            }
            if attempt == 0 {
                // 到达末尾：无缝重启并循环回到第 0 帧
                self.reset()?;
            }
        }
        Err(AssetError::Archive("动图流中未解码到有效帧".to_string()))
    }

    /// 按需逐帧解码下一帧（直通 Alpha RGBA8）；到达末帧后自动循环回到第 0 帧。
    pub fn next_frame(&mut self) -> Result<AnimatedRgbaFrame> {
        self.next_frame_internal()
    }

    /// 按需逐帧解码下一帧并原地完成 Alpha 预乘；到达末帧后自动循环回到第 0 帧。
    pub fn next_frame_premultiplied(&mut self) -> Result<AnimatedRgbaFrame> {
        let mut frame = self.next_frame_internal()?;
        premultiply_rgba_in_place(&mut frame.rgba);
        Ok(frame)
    }

    /// 流式步进到指定帧号 `target_idx`（自动按 `frame_count` 取模）。
    /// - 若 `target_idx` 为下一帧，仅解码 1 帧；
    /// - 若 `target_idx` 位于当前帧之后，流式跳过中间帧合成到目标帧；
    /// - 若 `target_idx` 位于当前帧之前（含循环回绕或重播），重置解码器并步进到 `target_idx`。
    pub fn seek_to_frame(&mut self, target_idx: usize) -> Result<AnimatedRgbaFrame> {
        let count = self.frame_delays_ms.len().max(1);
        let target = target_idx % count;
        let need_reset = match self.current_frame_index {
            None => false,
            Some(cur) => target <= cur,
        };
        if need_reset {
            self.reset()?;
        }
        let mut steps = 0usize;
        loop {
            let frame = self.next_frame_internal()?;
            if self.current_frame_index == Some(target) {
                return Ok(frame);
            }
            steps += 1;
            // 防御：若真实解码帧数少于快速扫描帧数，最多扫描一轮避免死循环
            if steps >= count {
                return Ok(frame);
            }
        }
    }

    /// 流式步进到指定帧号并原地完成 Alpha 预乘。
    pub fn seek_to_frame_premultiplied(&mut self, target_idx: usize) -> Result<AnimatedRgbaFrame> {
        let mut frame = self.seek_to_frame(target_idx)?;
        premultiply_rgba_in_place(&mut frame.rgba);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_rejects_traversal() {
        assert_eq!(
            normalize_asset_path("assets\\images//bg/room.png").unwrap(),
            "assets/images/bg/room.png"
        );
        assert!(normalize_asset_path("../secret.txt").is_err());
    }

    #[test]
    fn project_config_roundtrip() {
        let mut cfg = ProjectConfig::default();
        cfg.gallery.music.insert(
            "assets/music/theme.mp3".into(),
            MusicConfigEntry {
                title: "Demo Theme".into(),
                enabled: true,
                extra: Default::default(),
            },
        );
        cfg.defines
            .insert("config.demo_flag".into(), serde_json::json!(false));
        cfg.command_aliases
            .insert("custom_op".into(), "opening_film_play".into());
        cfg.transition_aliases
            .insert("custom_squint".into(), "squint".into());
        cfg.copyright = Some("© 2026 Example Studio".into());
        cfg.validate().unwrap();
        let json = serde_json::to_string(&cfg).unwrap();
        let back: ProjectConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.gallery.music["assets/music/theme.mp3"].title,
            "Demo Theme"
        );
        assert_eq!(
            back.command_aliases.get("custom_op").map(String::as_str),
            Some("opening_film_play")
        );
        assert_eq!(back.copyright.as_deref(), Some("© 2026 Example Studio"));
    }

    #[test]
    fn sakipak_pack_read_and_loose_override() {
        let base = std::env::temp_dir().join(format!(
            "sakipak_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let run = base.join("run");
        fs::create_dir_all(src.join("codes")).unwrap();
        fs::create_dir_all(src.join("assets/images")).unwrap();
        fs::create_dir_all(&run).unwrap();

        let script_txt = "label start:\n    \"测试中文剧本封包与 zlib 压缩重复内容重复内容重复内容重复内容\"\n    return\n";
        let fake_png: Vec<u8> = (0u8..=255).cycle().take(512).collect();
        fs::write(src.join("codes/script.rpy"), script_txt).unwrap();
        fs::write(src.join("assets/images/bg.png"), &fake_png).unwrap();

        let pak_path = run.join("game.sakipak");
        let stats = pack_directory_to_sakipak(&src, &pak_path, &SakipakOptions::default()).unwrap();
        assert_eq!(stats.file_count, 2);
        assert!(pak_path.is_file());

        // 通过 LocalAssetStore 自动发现同目录 game.sakipak 并回读
        let store = LocalAssetStore::new(&run);
        assert!(store.has_pak_entries());
        assert!(store.exists("codes/script.rpy"));
        assert!(store.exists("assets/images/bg.png"));
        assert_eq!(store.read_text("codes/script.rpy").unwrap(), script_txt);
        assert_eq!(store.read_bytes("assets/images/bg.png").unwrap(), fake_png);

        let files = store.list_files();
        assert!(files.contains(&"codes/script.rpy".to_string()));
        assert!(files.contains(&"assets/images/bg.png".to_string()));

        // 同名散文件覆盖封包条目
        fs::create_dir_all(run.join("codes")).unwrap();
        fs::write(run.join("codes/script.rpy"), "label start:\n    \"散文件覆盖\"\n").unwrap();
        assert_eq!(
            store.read_text("codes/script.rpy").unwrap(),
            "label start:\n    \"散文件覆盖\"\n"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn decode_real_project_gif_sticker() {
        let Ok(root) = std::env::var("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let stickers_dir = Path::new(&root).join("Assets/stickers");
        if !stickers_dir.is_dir() {
            return;
        }
        let mut gifs: Vec<PathBuf> = fs::read_dir(&stickers_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("gif"))
            })
            .collect();
        gifs.sort();
        if let Some(gif_path) = gifs.first() {
            let bytes = fs::read(gif_path).expect("read sample gif");
            let (w, h, rgba) = decode_rgba8(&bytes).expect("decode gif to rgba8");
            assert!(w > 0 && h > 0);
            assert_eq!(rgba.len(), (w as usize) * (h as usize) * 4);
        }
        for gif_path in gifs.iter().take(12) {
            let bytes = fs::read(gif_path).expect("read sample gif");
            if let Some(anim) = decode_animated_rgba8(&bytes).expect("decode animated gif") {
                assert!(anim.frames.len() > 1);
                assert!(anim.total_duration_ms > 0);
                for f in &anim.frames {
                    assert_eq!(f.width, anim.width);
                    assert_eq!(f.height, anim.height);
                    assert_eq!(f.rgba.len(), (f.width as usize) * (f.height as usize) * 4);
                }
                break;
            }
        }
    }

    #[test]
    fn decode_animated_rgba8_distinguishes_static_and_animated_gif() {
        // 1. 非 GIF 返回 None
        let mut png_bytes = Vec::new();
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        assert!(decode_animated_rgba8(&png_bytes).unwrap().is_none());

        // 2. 单帧 GIF 返回 None
        let mut single_gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut single_gif);
            let f1 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(100, 1),
            );
            enc.encode_frame(f1).unwrap();
        }
        assert!(decode_animated_rgba8(&single_gif).unwrap().is_none());

        // 3. 多帧 GIF 返回全部帧与总周期
        let mut anim_gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut anim_gif);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
            let f1 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 0, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(60, 1),
            );
            let f2 = image::Frame::from_parts(
                image::RgbaImage::from_pixel(4, 4, image::Rgba([0, 255, 0, 255])),
                0,
                0,
                image::Delay::from_numer_denom_ms(90, 1),
            );
            enc.encode_frame(f1).unwrap();
            enc.encode_frame(f2).unwrap();
        }
        let anim = decode_animated_rgba8(&anim_gif)
            .unwrap()
            .expect("2-frame GIF should decode as animated");
        assert_eq!((anim.width, anim.height), (4, 4));
        assert_eq!(anim.frames.len(), 2);
        assert_eq!(anim.frames[0].delay_ms, 60);
        assert_eq!(anim.frames[1].delay_ms, 90);
        assert_eq!(anim.total_duration_ms, 150);
    }

    #[test]
    fn decode_animated_rgba8_supports_animated_and_static_webp() {
        // 1. 静态 WebP 返回 None
        let mut static_webp = Vec::new();
        let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([30, 120, 210, 255]));
        img.write_to(
            &mut std::io::Cursor::new(&mut static_webp),
            image::ImageFormat::WebP,
        )
        .unwrap();
        assert!(decode_animated_rgba8(&static_webp).unwrap().is_none());

        // 2. 若设置了外部测试工程路径，额外验证真实动图 WebP 资产
        if let Ok(root) = std::env::var("SAKI_TEST_SKS_PROJECT") {
            let cg_dir = Path::new(&root).join("Assets/images/cg");
            if cg_dir.is_dir() {
                let mut stack = vec![cg_dir];
                while let Some(dir) = stack.pop() {
                    if let Ok(rd) = fs::read_dir(&dir) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_dir() {
                                stack.push(p);
                            } else if p
                                .extension()
                                .and_then(|e| e.to_str())
                                .is_some_and(|e| e.eq_ignore_ascii_case("webp"))
                            {
                                let bytes = fs::read(&p).expect("read webp");
                                if let Some(anim) =
                                    decode_animated_rgba8(&bytes).expect("decode animated webp")
                                {
                                    assert!(anim.frames.len() > 1);
                                    assert!(anim.total_duration_ms > 0);
                                    for f in &anim.frames {
                                        assert_eq!(f.width, anim.width);
                                        assert_eq!(f.height, anim.height);
                                        assert_eq!(
                                            f.rgba.len(),
                                            (f.width as usize) * (f.height as usize) * 4
                                        );
                                    }
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn decode_animated_rgba8_max_dim_downsamples_webp_and_gif_preserving_frames() {
        // 1. 合成超大尺寸多帧 GIF 验证 max_dim = 256 降采样且完整保留所有帧
        let mut big_gif = Vec::new();
        {
            let mut enc = image::codecs::gif::GifEncoder::new(&mut big_gif);
            enc.set_repeat(image::codecs::gif::Repeat::Infinite).unwrap();
            for c in [
                image::Rgba([255, 0, 0, 255]),
                image::Rgba([0, 255, 0, 255]),
                image::Rgba([0, 0, 255, 255]),
            ] {
                let frame = image::Frame::from_parts(
                    image::RgbaImage::from_pixel(512, 320, c),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(70, 1),
                );
                enc.encode_frame(frame).unwrap();
            }
        }
        let gif_down = decode_animated_rgba8_max_dim(&big_gif, 256)
            .expect("decode downsampled gif")
            .expect("multi-frame gif");
        assert_eq!(gif_down.frames.len(), 3);
        assert_eq!((gif_down.width, gif_down.height), (256, 160));
        for f in &gif_down.frames {
            assert!(f.width <= 256 && f.height <= 256);
            assert!(f.width >= 1 && f.height >= 1);
            assert_eq!(f.rgba.len(), (f.width as usize) * (f.height as usize) * 4);
        }

        // 2. 静态图降采样 decode_rgba8_max_dim
        let mut png_bytes = Vec::new();
        image::RgbaImage::from_pixel(640, 320, image::Rgba([10, 20, 30, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .unwrap();
        let (sw, sh, srgba) = decode_rgba8_max_dim(&png_bytes, 160).unwrap();
        assert_eq!((sw, sh), (160, 80));
        assert_eq!(srgba.len(), 160 * 80 * 4);
    }

    #[test]
    fn project_json_backward_compat_and_legacy_fields() {
        let old_json = r#"{
            "name": "DemoGame",
            "display_name": "示例作品",
            "engine": "saki2"
        }"#;
        let old: ProjectJson = serde_json::from_str(old_json).unwrap();
        assert_eq!(old.name.as_deref(), Some("DemoGame"));
        assert!(old.legacy_saki1_names.is_empty());
        assert!(old.legacy_app_ids.is_empty());

        let new_json = r#"{
            "name": "DemoGame",
            "legacy_saki1_names": ["DemoGame", "DemoGameTrial"],
            "legacy_app_ids": ["com.example.demo"]
        }"#;
        let new: ProjectJson = serde_json::from_str(new_json).unwrap();
        assert_eq!(new.legacy_saki1_names, vec!["DemoGame", "DemoGameTrial"]);
        assert_eq!(new.legacy_app_ids, vec!["com.example.demo"]);
    }

    #[test]
    fn parse_saki1_game_config_and_default_game_cases() {
        let (name, app_id) = parse_saki1_game_config("\u{feff}\n  DemoGame  \n\n  com.example.demo \n");
        assert_eq!(name.as_deref(), Some("DemoGame"));
        assert_eq!(app_id.as_deref(), Some("com.example.demo"));

        // 第 2 行不是合法 Bundle ID（无点号或含空格）时应忽略
        let (name2, app_id2) = parse_saki1_game_config("MyGame\nNotABundleId\n");
        assert_eq!(name2.as_deref(), Some("MyGame"));
        assert_eq!(app_id2, None);

        let (name3, app_id3) = parse_saki1_game_config("MyGame\ncom.example.my game\n");
        assert_eq!(name3.as_deref(), Some("MyGame"));
        assert_eq!(app_id3, None);

        let (name4, app_id4) = parse_saki1_game_config("MyGame\n.leading.dot\n");
        assert_eq!(name4.as_deref(), Some("MyGame"));
        assert_eq!(app_id4, None);

        assert_eq!(
            parse_saki1_default_game("\u{feff}\n  LegacyGame \nOtherLine\n").as_deref(),
            Some("LegacyGame")
        );
        assert_eq!(parse_saki1_default_game("   \n\t\n"), None);
    }

    #[test]
    fn project_meta_auto_detects_legacy_saki1_files() {
        let base = std::env::temp_dir().join(format!(
            "saki_meta_legacy_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let project_dir = base.join("DemoGame2");
        fs::create_dir_all(project_dir.join("game")).unwrap();
        fs::create_dir_all(project_dir.join("Assets")).unwrap();

        fs::write(
            project_dir.join("project.json"),
            r#"{
                "display_name": "示例作品2",
                "legacy_saki1_names": ["ExplicitLegacy", " "],
                "legacy_app_ids": ["com.example.explicit", "com.example.explicit"]
            }"#,
        )
        .unwrap();
        // game_dir 下放置 game_config.txt
        fs::write(
            project_dir.join("game/game_config.txt"),
            "DemoGame\ncom.example.demo\n",
        )
        .unwrap();
        // Assets 下放置另一个 game_config.txt（含重复与新值）和 default_game.txt
        fs::write(
            project_dir.join("Assets/game_config.txt"),
            "DemoGame\ncom.example.demo.alt\n",
        )
        .unwrap();
        fs::write(project_dir.join("default_game.txt"), "DemoGameClassic\n").unwrap();

        let meta = ProjectMeta::load(&project_dir).expect("should load project meta");
        // 不污染 meta.name
        assert_eq!(meta.name, "DemoGame2");
        assert_eq!(meta.display_name, "示例作品2");
        assert_eq!(
            meta.legacy_saki1_names,
            vec!["ExplicitLegacy", "DemoGameClassic", "DemoGame"]
        );
        assert_eq!(
            meta.legacy_app_ids,
            vec![
                "com.example.explicit",
                "com.example.demo",
                "com.example.demo.alt",
            ]
        );
        assert_eq!(
            meta.saki1_candidate_names(),
            vec!["ExplicitLegacy", "DemoGameClassic", "DemoGame", "DemoGame2"]
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn project_meta_saki1_candidate_names_order_and_dedup() {
        let meta = ProjectMeta {
            name: "GameName".into(),
            display_name: "显示名".into(),
            path: PathBuf::from("/tmp/workspace/RootDirName"),
            game_dir: PathBuf::from("/tmp/workspace/RootDirName/game"),
            ui_src_dir: PathBuf::from("/tmp/workspace/RootDirName/ui_src"),
            ui_baked_dir: PathBuf::from("/tmp/workspace/RootDirName/game/ui_baked"),
            steam_app_id: None,
            extra_asset_roots: Vec::new(),
            start_label: None,
            legacy_saki1_names: vec![
                "  ".into(),
                "LegacyA".into(),
                "GameName".into(),
                "LegacyA".into(),
                "LegacyB".into(),
            ],
            legacy_app_ids: Vec::new(),
        };

        // 顺序：legacy_saki1_names -> name（已去重）-> project_root 目录名
        assert_eq!(
            meta.saki1_candidate_names(),
            vec!["LegacyA", "GameName", "LegacyB", "RootDirName"]
        );

        // 当 name 与目录名不同且 legacy_saki1_names 为空时，依次返回 name 与目录名
        let mut meta2 = meta.clone();
        meta2.legacy_saki1_names.clear();
        assert_eq!(
            meta2.saki1_candidate_names(),
            vec!["GameName", "RootDirName"]
        );

        // 当 name 与目录名相同时自动去重
        let mut meta3 = meta2.clone();
        meta3.name = "RootDirName".into();
        assert_eq!(meta3.saki1_candidate_names(), vec!["RootDirName"]);
    }

    #[test]
    fn project_config_data_driven_schema_defaults_and_roundtrip() {
        // 1. 旧版最小 JSON 100% 向后兼容
        let legacy: ProjectConfig = serde_json::from_str(r#"{"version": 1}"#).unwrap();
        legacy.validate().unwrap();
        assert_eq!(legacy.virtual_canvas_size(), (1280.0, 720.0));
        assert_eq!(legacy.effective_clear_color(), [0.0, 0.0, 0.0, 1.0]);
        assert!(legacy.ui_profile.is_none());
        assert!(!legacy.uses_pixel_ui());
        assert!(legacy.save_timestamp_format.is_none());
        assert!(legacy.stage_viewport.is_none());
        assert!(!legacy.nearest_sampling);
        assert!(!legacy.borderless_chrome);
        assert!(!legacy.custom_cursor);
        assert!(!legacy.lock_light_mode);
        assert!(legacy.default_scene_transition.is_none());
        assert!(legacy.default_bgm_volume.is_none());
        assert!(!legacy.save_thumbnail_include_ui);
        assert!(legacy.font_fallbacks.is_empty());
        assert!(legacy.pixel_ui.fonts.is_empty());
        assert!(legacy.hud.locations.is_empty());
        assert!(legacy.dialogue_ext.portraits.is_empty());
        assert!(legacy.script_extensions.canvases.is_empty());
        assert!(legacy.legacy_save.persistent_key_aliases.is_empty());
        assert!(legacy.legacy_save.scene_slot_migrations.is_empty());

        // 2. 完整数据驱动配置节序列化往返与校验
        let mut cfg = ProjectConfig::default();
        cfg.ui_profile = Some("pixel_pip".into());
        cfg.save_timestamp_format = Some("ymd_hm".into());
        cfg.canvas_size = Some([1920, 1080]);
        cfg.stage_viewport = Some([80.0, 90.0, 1760.0, 620.0]);
        cfg.clear_color = Some([0.05, 0.02, 0.2, 1.0]);
        cfg.nearest_sampling = true;
        cfg.borderless_chrome = true;
        cfg.custom_cursor = true;
        cfg.lock_light_mode = true;
        cfg.default_scene_transition = Some("pixel".into());
        cfg.default_bgm_volume = Some(0.5);
        cfg.save_thumbnail_include_ui = true;
        cfg.font_fallbacks = vec!["Assets/fonts/pixel_body.ttf".into()];

        // pixel_ui
        cfg.pixel_ui
            .window_title
            .insert("zh_cn".into(), "示例视觉小说".into());
        cfg.pixel_ui
            .window_title
            .insert("default".into(), "Example Visual Novel".into());
        cfg.pixel_ui.fonts.push(FontAssetConfig {
            path: "Assets/fonts/pixel_body.ttf".into(),
            aliases: vec!["PixelBody".into(), "PixelBodyAlt".into()],
            fallback_for: vec!["PixelHeading".into()],
        });
        cfg.pixel_ui
            .font_stacks
            .insert("dialogue".into(), vec!["PixelBody".into()]);
        cfg.pixel_ui
            .palette
            .insert("accent".into(), "#FFFF00AA".into());
        cfg.pixel_ui.stage_backdrop = Some("Assets/gui/backdrop.png".into());
        cfg.pixel_ui.main_menu = MainMenuPixelConfig {
            bg_video: Some("Assets/gui/title_bg.mp4".into()),
            first_frame_image: Some("Assets/gui/title_first_frame.png".into()),
            loop_start_secs: 8.5,
            loop_end_secs: 24.0,
            buttons_fade_start_secs: 3.0,
            buttons_fade_end_secs: 5.0,
            quit_fade_delay_secs: 0.4,
            copyright_image: Some("Assets/gui/copyright.png".into()),
            copyright_size: [400.0, 28.0],
        };
        cfg.pixel_ui.loading = LoadingPixelConfig {
            segment_count: 32,
            logo_image: Some("Assets/gui/logo.gif".into()),
            logo_size: [300.0, 150.0],
            startup_secs: 2.0,
            new_game_secs: 3.5,
            quit_secs: 1.5,
        };
        cfg.pixel_ui.crt = CrtOverlayConfig {
            static_texture: Some("Assets/gui/scanline_static.png".into()),
            dynamic_video: Some("Assets/movies/scanline_dynamic.mp4".into()),
        };
        cfg.pixel_ui.glitch_videos = vec![
            "Assets/gui/glitch_a.webm".into(),
            "Assets/gui/glitch_b.webm".into(),
        ];
        cfg.pixel_ui.about = AboutConfig {
            project_title: Some("ExampleProject".into()),
            project_subtitle: Some("Example Subtitle".into()),
            engine_label: Some("SakiEngine / 2.0".into()),
            copyright: Some("© 2026 Example Studio".into()),
            footer: Some("THANK YOU FOR PLAYING.".into()),
            staff: vec![AboutStaffEntry {
                role: "Program".into(),
                role_i18n: BTreeMap::from([
                    ("zh_cn".into(), "程序开发".into()),
                    ("en".into(), "Programming".into()),
                ]),
                name: "Dev One".into(),
                easter_egg: Some(ClickEasterEggConfig {
                    clicks: 5,
                    window_ms: 1500,
                    aliases: vec!["Dev One".into(), "Alias A".into(), "Alias B".into()],
                }),
            }],
            credit_groups: vec![AboutCreditGroup {
                title: "Music".into(),
                title_i18n: BTreeMap::from([("zh_cn".into(), "音乐素材".into())]),
                subtitle: Some("Library".into()),
                items: vec!["Composer A".into(), "Composer B".into()],
            }],
        };

        // hud
        cfg.hud.default_remaining_days = Some(30);
        cfg.hud.default_progress_percent = Some(0);
        cfg.hud
            .status_templates
            .insert("zh_cn".into(), "剩余{days}天 进度：{progress}%".into());
        cfg.hud
            .countdown_templates
            .insert("en".into(), "Days: {days}\nProgress: {progress}%".into());
        cfg.hud.locations.insert(
            "plaza".into(),
            BTreeMap::from([
                ("zh_cn".into(), "中央广场".into()),
                ("en".into(), "Central Plaza".into()),
            ]),
        );
        cfg.hud.time_of_day.insert(
            "night".into(),
            BTreeMap::from([
                ("zh_cn".into(), "夜晚".into()),
                ("en".into(), "Night".into()),
            ]),
        );

        // dialogue_ext
        cfg.dialogue_ext.protagonist_speaker_id = Some("hero".into());
        cfg.dialogue_ext.protagonist_display_names = vec!["我".into(), "I".into()];
        cfg.dialogue_ext.protagonist_default_expression = Some("normal".into());
        cfg.dialogue_ext.protagonist_avatar_template =
            Some("Assets/gui/player/{expr}.png".into());
        cfg.dialogue_ext.narrator_avatar = Some("Assets/gui/player/narrator.png".into());
        cfg.dialogue_ext.protagonist_expressions = vec![
            ProtagonistExpressionConfig {
                tag: "normal".into(),
                label: "平常".into(),
                split_preview: None,
            },
            ProtagonistExpressionConfig {
                tag: "normal_then_shy".into(),
                label: "平常→害羞".into(),
                split_preview: Some(["normal".into(), "shy".into()]),
            },
        ];
        cfg.dialogue_ext.midline_expression_switches = vec![MidlineSwitchConfig {
            tag: "normal_then_shy".into(),
            from_expr: "normal".into(),
            to_expr: "shy".into(),
            trigger_chars: vec!["啊".into(), "あ".into()],
        }];
        cfg.dialogue_ext.portraits = vec![SpeakerPortraitConfig {
            speakers: vec!["char_a".into(), "char_a_alt".into()],
            asset: "Assets/gui/player/portrait_a.gif".into(),
            crop_ltrb: Some([10.0, 20.0, 990.0, 980.0]),
        }];
        cfg.dialogue_ext.nameboxes = vec![SpeakerNameboxConfig {
            speakers: vec!["char_a".into()],
            asset: "Assets/gui/say/namebox_a.png".into(),
            text_color: Some("#FFFFFFFF".into()),
        }];
        cfg.dialogue_ext.default_namebox = Some("Assets/gui/say/namebox.png".into());
        cfg.dialogue_ext.typewriter_preview_lines.insert(
            "zh_cn".into(),
            vec!["第一句预览文本。".into(), "第二句预览文本。".into()],
        );

        // script_extensions
        cfg.script_extensions
            .api_namespace_aliases
            .insert("legacy_ns".into(), "stage".into());
        cfg.script_extensions.stat_var_prefix = Some("game_stat".into());
        cfg.script_extensions.popup_interceptors = vec![PopupInterceptorConfig {
            kind: "countdown".into(),
            label_prefix: "status_popup_".into(),
            opening_label: Some("status_popup_opening_1".into()),
            sfx: Some("Assets/sound/alert.wav".into()),
            opening_echoes: vec![OpeningEchoConfig {
                days: 100,
                dx: -0.2,
                dy: 0.15,
            }],
        }];
        cfg.script_extensions.visited_choice_filters = vec![VisitedChoiceFilterConfig {
            label_prefix: "route_".into(),
            var_prefix: "visited_".into(),
            groups: vec!["alpha".into(), "beta".into()],
            min_index: 1,
            max_index: 6,
        }];
        cfg.script_extensions.canvases.insert(
            "rain_fx".into(),
            CanvasPresetConfig {
                kind: "pixel_rain".into(),
                looping: true,
                blocking: false,
                duration_secs: 4.0,
                layers: Vec::new(),
                aspect_ratio: None,
                height_factor: None,
                start_center_y: None,
                end_center_y: None,
            },
        );
        cfg.script_extensions.canvases.insert(
            "intro_pan".into(),
            CanvasPresetConfig {
                kind: "character_pan".into(),
                looping: false,
                blocking: true,
                duration_secs: 4.5,
                layers: vec!["Assets/images/pose.png".into(), "Assets/images/face.png".into()],
                aspect_ratio: Some(0.4),
                height_factor: Some(2.5),
                start_center_y: Some(0.2),
                end_center_y: Some(1.4),
            },
        );

        // legacy_save additions
        cfg.legacy_save.persistent_key_aliases.insert(
            "saki.transition.speed".into(),
            vec!["legacy.transition.speed".into()],
        );
        cfg.legacy_save
            .scene_slot_migrations
            .push(SceneSlotMigrationConfig {
                match_bg_color: Some("#210A4F".into()),
                from_slots: vec!["shadow_1".into(), "shadow_2".into()],
                to_slot: "actor_main".into(),
                clear_silhouette: false,
            });

        cfg.validate().unwrap();
        assert!(cfg.uses_pixel_ui());
        assert_eq!(cfg.virtual_canvas_size(), (1920.0, 1080.0));

        let roundtrip: ProjectConfig =
            serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        roundtrip.validate().unwrap();
        assert!(roundtrip.uses_pixel_ui());
        assert_eq!(roundtrip.ui_profile.as_deref(), Some("pixel_pip"));
        assert_eq!(roundtrip.save_timestamp_format.as_deref(), Some("ymd_hm"));
        assert_eq!(roundtrip.canvas_size, Some([1920, 1080]));
        assert_eq!(roundtrip.stage_viewport, Some([80.0, 90.0, 1760.0, 620.0]));
        assert_eq!(roundtrip.pixel_ui, cfg.pixel_ui);
        assert_eq!(roundtrip.hud, cfg.hud);
        assert_eq!(roundtrip.dialogue_ext, cfg.dialogue_ext);
        assert_eq!(roundtrip.script_extensions, cfg.script_extensions);
        assert_eq!(roundtrip.legacy_save, cfg.legacy_save);

        // 3. 校验拦截非法值
        let mut bad = ProjectConfig::default();
        bad.canvas_size = Some([0, 720]);
        assert!(bad.validate().is_err());

        let mut bad_vol = ProjectConfig::default();
        bad_vol.default_bgm_volume = Some(1.5);
        assert!(bad_vol.validate().is_err());

        let mut bad_filter = ProjectConfig::default();
        bad_filter
            .script_extensions
            .visited_choice_filters
            .push(VisitedChoiceFilterConfig {
                label_prefix: "p_".into(),
                var_prefix: "v_".into(),
                groups: vec!["g".into()],
                min_index: 6,
                max_index: 1,
            });
        assert!(bad_filter.validate().is_err());

        let mut bad_canvas = ProjectConfig::default();
        bad_canvas.script_extensions.canvases.insert(
            "bad".into(),
            CanvasPresetConfig {
                duration_secs: -1.0,
                ..Default::default()
            },
        );
        assert!(bad_canvas.validate().is_err());
    }

    #[test]
    fn workspace_example_project_configs_deserialize_and_validate() {
        let examples_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Examples");
        if !examples_dir.is_dir() {
            return;
        }
        let config_paths: Vec<PathBuf> = fs::read_dir(&examples_dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path().join("saki.config.json"))
            .filter(|cfg_path| cfg_path.is_file())
            .collect();
        if config_paths.is_empty() {
            return;
        }
        for cfg_path in config_paths {
            let cfg = ProjectConfig::load_from_file(&cfg_path)
                .unwrap_or_else(|e| panic!("failed to load {}: {e}", cfg_path.display()));
            cfg.validate()
                .unwrap_or_else(|e| panic!("failed to validate {}: {e}", cfg_path.display()));
        }
    }

    #[test]
    fn auto_lighting_config_parses_nightboat_filters_and_rejects_bad_hex() {
        let json = r##"{
            "auto_lighting": {
                "enabled": true,
                "apply_matrix_filter": true,
                "exclude_tags": ["bookitem", "book"],
                "dusk_keywords": ["yuu", "sunset", "黄昏"],
                "night_keywords": ["yoru", "night"],
                "exact_backgrounds": { "shiokegate17": "dusk", "bl": "none" },
                "filters": {
                    "dusk": { "hex": "#F9DCD2", "brightness": 0.0, "contrast": 1.0, "saturation": 1.0 },
                    "night": { "hex": "#C7CFE7" }
                }
            }
        }"##;
        let cfg: ProjectConfig = serde_json::from_str(json).expect("deserialize");
        cfg.validate().expect("valid auto_lighting config");
        let al = cfg.auto_lighting.as_ref().expect("auto_lighting present");
        assert!(al.enabled);
        assert!(al.apply_matrix_filter);
        assert_eq!(al.exact_backgrounds.get("shiokegate17").map(String::as_str), Some("dusk"));
        let dusk_tint = al.filters["dusk"].resolved_tint();
        assert!((dusk_tint[0] - 249.0 / 255.0).abs() < 1e-5);
        assert!((dusk_tint[1] - 220.0 / 255.0).abs() < 1e-5);
        assert!((dusk_tint[2] - 210.0 / 255.0).abs() < 1e-5);
        let night_tint = al.filters["night"].resolved_tint();
        assert!((night_tint[0] - 199.0 / 255.0).abs() < 1e-5);
        assert!((night_tint[1] - 207.0 / 255.0).abs() < 1e-5);
        assert!((night_tint[2] - 231.0 / 255.0).abs() < 1e-5);

        let bad_json = r##"{
            "auto_lighting": {
                "filters": {
                    "dusk": { "hex": "#ZZZZZZ" }
                }
            }
        }"##;
        let bad_cfg: ProjectConfig = serde_json::from_str(bad_json).expect("deserialize");
        assert!(bad_cfg.validate().is_err());
    }

    fn png_crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &byte in data {
            crc ^= byte as u32;
            for _ in 0..8 {
                if crc & 1 != 0 {
                    crc = (crc >> 1) ^ 0xEDB8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    fn build_minimal_rgb_icc(r_xyz: [f32; 3], g_xyz: [f32; 3], b_xyz: [f32; 3]) -> Vec<u8> {
        let header_len = 128usize;
        let tag_table_len = 4 + 3 * 12;
        let tag_data_start = header_len + tag_table_len;
        let total_len = tag_data_start + 3 * 20;
        let mut icc = vec![0u8; total_len];
        icc[0..4].copy_from_slice(&(total_len as u32).to_be_bytes());
        icc[16..20].copy_from_slice(b"RGB ");
        icc[20..24].copy_from_slice(b"XYZ ");
        icc[36..40].copy_from_slice(b"acsp");
        icc[128..132].copy_from_slice(&3u32.to_be_bytes());

        let tags: [(&[u8; 4], [f32; 3]); 3] = [
            (b"rXYZ", r_xyz),
            (b"gXYZ", g_xyz),
            (b"bXYZ", b_xyz),
        ];
        for (idx, (sig, xyz)) in tags.iter().enumerate() {
            let entry = 132 + idx * 12;
            let data_off = tag_data_start + idx * 20;
            icc[entry..entry + 4].copy_from_slice(*sig);
            icc[entry + 4..entry + 8].copy_from_slice(&(data_off as u32).to_be_bytes());
            icc[entry + 8..entry + 12].copy_from_slice(&20u32.to_be_bytes());

            icc[data_off..data_off + 4].copy_from_slice(b"XYZ ");
            for (c, &val) in xyz.iter().enumerate() {
                let fixed = (val * 65536.0).round() as i32;
                let off = data_off + 8 + c * 4;
                icc[off..off + 4].copy_from_slice(&fixed.to_be_bytes());
            }
        }
        icc
    }

    fn inject_iccp_into_png(png: &[u8], profile_name: &str, icc: &[u8]) -> Vec<u8> {
        use std::io::Write;
        // 跳过 8 字节签名 + IHDR chunk (4 len + 4 type + 13 data + 4 crc = 25 bytes)
        let insert_at = 8 + 25;
        assert_eq!(&png[12..16], b"IHDR");

        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(icc).unwrap();
        let compressed = encoder.finish().unwrap();

        let mut chunk_data = Vec::new();
        chunk_data.extend_from_slice(profile_name.as_bytes());
        chunk_data.push(0); // NUL terminator
        chunk_data.push(0); // zlib compression method
        chunk_data.extend_from_slice(&compressed);

        let mut crc_input = Vec::with_capacity(4 + chunk_data.len());
        crc_input.extend_from_slice(b"iCCP");
        crc_input.extend_from_slice(&chunk_data);
        let crc = png_crc32(&crc_input);

        let mut out = Vec::with_capacity(png.len() + 12 + chunk_data.len());
        out.extend_from_slice(&png[..insert_at]);
        out.extend_from_slice(&(chunk_data.len() as u32).to_be_bytes());
        out.extend_from_slice(b"iCCP");
        out.extend_from_slice(&chunk_data);
        out.extend_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&png[insert_at..]);
        out
    }

    #[test]
    fn decode_rgba8_converts_display_p3_png_and_preserves_srgb_png() {
        // 2x2 测试图：高饱和红紫、纯中性灰、全透明像素、高饱和绿
        let mut img = image::RgbaImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgba([200, 100, 180, 255]));
        img.put_pixel(1, 0, image::Rgba([128, 128, 128, 255]));
        img.put_pixel(0, 1, image::Rgba([200, 100, 180, 0]));
        img.put_pixel(1, 1, image::Rgba([80, 210, 90, 255]));

        let mut plain_png = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut plain_png), image::ImageFormat::Png)
            .unwrap();

        // 1) 无 iCCP 普通 PNG：像素 100% 不变
        assert!(!png_has_display_p3_icc(&plain_png));
        let (_, _, plain_rgba) = decode_rgba8(&plain_png).unwrap();
        assert_eq!(&plain_rgba[0..4], &[200, 100, 180, 255]);
        assert_eq!(&plain_rgba[4..8], &[128, 128, 128, 255]);
        assert_eq!(&plain_rgba[8..12], &[200, 100, 180, 0]);
        assert_eq!(&plain_rgba[12..16], &[80, 210, 90, 255]);

        // 2) 内嵌 sRGB iCCP 的 PNG：像素 100% 不变
        let srgb_icc = build_minimal_rgb_icc(
            [0.4361, 0.2225, 0.0139],
            [0.3851, 0.7169, 0.0971],
            [0.1431, 0.0606, 0.7141],
        );
        let srgb_png = inject_iccp_into_png(&plain_png, "sRGB IEC61966-2.1", &srgb_icc);
        assert!(!png_has_display_p3_icc(&srgb_png));
        let (_, _, srgb_rgba) = decode_rgba8(&srgb_png).unwrap();
        assert_eq!(srgb_rgba, plain_rgba);

        // 3) 内嵌 Display P3 iCCP 的 PNG：高饱和像素转换到 sRGB，中性灰与全透明像素精确保持不变
        let p3_icc = build_minimal_rgb_icc(
            [0.5151, 0.2412, -0.0011],
            [0.2920, 0.6922, 0.0419],
            [0.1571, 0.0666, 0.7841],
        );
        let p3_png = inject_iccp_into_png(&plain_png, "Display P3", &p3_icc);
        assert!(png_has_display_p3_icc(&p3_png));
        let (_, _, p3_rgba) = decode_rgba8(&p3_png).unwrap();

        // Display P3 (200, 100, 180) 转换到 sRGB 后：R 提升、G 微降、B 提升
        assert!(
            p3_rgba[0] > 210 && p3_rgba[1] < 100 && p3_rgba[2] > 180 && p3_rgba[3] == 255,
            "Display P3 (200,100,180) 应转换为更鲜艳的 sRGB 坐标，实际={:?}",
            &p3_rgba[0..4]
        );
        // 中性灰保持精确一致
        assert_eq!(&p3_rgba[4..8], &[128, 128, 128, 255]);
        // 全透明像素跳过转换保持原值
        assert_eq!(&p3_rgba[8..12], &[200, 100, 180, 0]);
        // Display P3 亮绿 (80, 210, 90) 转换到 sRGB 后：R 应显著降低、G 提升
        assert!(
            p3_rgba[12] < 50 && p3_rgba[13] > 210 && p3_rgba[15] == 255,
            "Display P3 亮绿 (80,210,90) 应正确转换到 sRGB，实际={:?}",
            &p3_rgba[12..16]
        );
    }

    #[test]
    fn virtual_roots_sanitize_expand_and_project_aliases() {
        let cleaned = sanitize_virtual_roots(&[
            "".into(),
            "  ".into(),
            "/abs/unix".into(),
            "\\abs\\win".into(),
            "C:\\Windows\\Assets".into(),
            "../SharedAssets".into(),
            "Assets/".into(),
            "./PackA/".into(),
            "Assets".into(),
            "PackB\\Sub".into(),
        ]);
        assert_eq!(cleaned, vec!["Assets", "PackA", "PackB/Sub"]);

        let vroots = vec!["Assets".to_string(), "PackA".to_string(), "PackB".to_string()];
        // 无前缀：根目录 > Assets > PackA > PackB
        assert_eq!(
            expand_virtual_root_candidates("images/bg.png", &vroots),
            vec![
                "images/bg.png",
                "Assets/images/bg.png",
                "PackA/images/bg.png",
                "PackB/images/bg.png",
            ]
        );
        // 精确命中前缀：原串优先，剥离前缀作为最低优先级兜底
        assert_eq!(
            expand_virtual_root_candidates("Assets/images/bg.png", &vroots),
            vec![
                "Assets/images/bg.png",
                "PackA/Assets/images/bg.png",
                "PackB/Assets/images/bg.png",
                "images/bg.png",
            ]
        );
        // 忽略大小写命中前缀：原串 -> 规范化前缀 -> 其他前缀 -> 剥离前缀兜底
        assert_eq!(
            expand_virtual_root_candidates("assets/images/bg.png", &vroots),
            vec![
                "assets/images/bg.png",
                "Assets/images/bg.png",
                "PackA/assets/images/bg.png",
                "PackB/assets/images/bg.png",
                "images/bg.png",
            ]
        );

        let mut seen = BTreeMap::new();
        seen.insert("Assets/images/room.png".to_string(), ());
        seen.insert("PackA/audio/bgm.ogg".to_string(), ());
        seen.insert("project.json".to_string(), ());
        project_virtual_root_aliases(&mut seen, &vroots);
        assert!(seen.contains_key("Assets/images/room.png"));
        assert!(seen.contains_key("images/room.png"));
        assert!(seen.contains_key("PackA/audio/bgm.ogg"));
        assert!(seen.contains_key("audio/bgm.ogg"));
        assert!(seen.contains_key("project.json"));
    }

    #[test]
    fn local_and_memory_asset_store_virtual_roots_resolution_and_priority() {
        let base = std::env::temp_dir().join(format!(
            "saki_assets_virtual_roots_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let run = base.join("run");
        let media = run.join("media");
        fs::create_dir_all(media.join("Assets/videos")).unwrap();
        fs::write(media.join("Assets/videos/op.webm"), b"VIDEO_BYTES").unwrap();

        let pak_path = run.join("game.sakipak");
        let pj = ProjectJson {
            name: Some("VRootDemo".into()),
            display_name: Some("虚拟根测试".into()),
            extra_asset_roots: vec!["Assets".into(), "PackA".into(), "PackB".into()],
            ..Default::default()
        };
        let pj_bytes = serde_json::to_vec(&pj).unwrap();
        {
            let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default()).unwrap();
            writer.add_bytes("project.json", &pj_bytes).unwrap();
            writer.add_bytes("Assets/images/hero.png", b"HERO_PNG").unwrap();
            writer.add_bytes("shared.txt", b"FROM_ROOT").unwrap();
            writer.add_bytes("PackA/shared.txt", b"FROM_PACK_A").unwrap();
            writer.add_bytes("PackB/shared.txt", b"FROM_PACK_B").unwrap();
            writer.add_bytes("PackA/only_ab.txt", b"AB_FROM_PACK_A").unwrap();
            writer.add_bytes("PackB/only_ab.txt", b"AB_FROM_PACK_B").unwrap();
            writer.add_bytes("PackB/only_b.txt", b"ONLY_B").unwrap();
            writer.finish().unwrap();
        }

        // 1. LocalAssetStore 从 project.json 加载 virtual_roots
        let mut local = LocalAssetStore::with_roots(vec![media.clone(), run.clone()]);
        local.load_virtual_roots_from_project_json();
        assert_eq!(local.virtual_roots(), &["Assets", "PackA", "PackB"]);

        for q in ["Assets/images/hero.png", "images/hero.png", "assets/images/hero.png"] {
            assert!(local.exists(q), "local exists({q})");
            assert_eq!(local.read_bytes(q).unwrap(), b"HERO_PNG");
            assert_eq!(local.byte_len(q), Some(8));
        }
        let expected_video_canon = fs::canonicalize(media.join("Assets/videos/op.webm")).unwrap();
        for q in ["Assets/videos/op.webm", "videos/op.webm", "assets/videos/op.webm"] {
            assert!(local.exists(q), "local video exists({q})");
            assert_eq!(local.read_bytes(q).unwrap(), b"VIDEO_BYTES");
            assert_eq!(local.byte_len(q), Some(11));
            let resolved = local
                .resolve_disk_path(q)
                .unwrap_or_else(|| panic!("resolve_disk_path({q}) should succeed"));
            assert_eq!(
                fs::canonicalize(&resolved).unwrap(),
                expected_video_canon,
                "resolve_disk_path({q}) should point to Assets/videos/op.webm"
            );
        }
        // 优先级：根目录 > PackA > PackB
        assert_eq!(local.read_bytes("shared.txt").unwrap(), b"FROM_ROOT");
        assert_eq!(local.read_bytes("PackA/shared.txt").unwrap(), b"FROM_PACK_A");
        assert_eq!(local.read_bytes("PackB/shared.txt").unwrap(), b"FROM_PACK_B");
        assert_eq!(local.read_bytes("only_ab.txt").unwrap(), b"AB_FROM_PACK_A");
        assert_eq!(local.read_bytes("only_b.txt").unwrap(), b"ONLY_B");

        let local_files = local.list_files();
        assert!(local_files.contains(&"Assets/images/hero.png".to_string()));
        assert!(local_files.contains(&"images/hero.png".to_string()));
        assert!(local_files.contains(&"only_b.txt".to_string()));

        // 2. MemoryAssetStore 自动从 sakipak 中的 project.json 刷新 virtual_roots
        let mut mem = MemoryAssetStore::new();
        mem.add_sakipak_chunk(fs::read(&pak_path).unwrap()).unwrap();
        mem.register_media_uri("Assets/videos/op.webm", "media/Assets/videos/op.webm".into())
            .unwrap();
        assert_eq!(mem.virtual_roots(), &["Assets", "PackA", "PackB"]);

        for q in ["Assets/images/hero.png", "images/hero.png", "assets/images/hero.png"] {
            assert!(mem.exists(q), "mem exists({q})");
            assert_eq!(mem.read_bytes(q).unwrap(), b"HERO_PNG");
            assert_eq!(mem.byte_len(q), Some(8));
        }
        for q in ["Assets/videos/op.webm", "videos/op.webm", "assets/videos/op.webm"] {
            assert_eq!(
                mem.resolve_disk_path(q),
                Some(PathBuf::from("media/Assets/videos/op.webm"))
            );
        }
        assert_eq!(mem.read_bytes("shared.txt").unwrap(), b"FROM_ROOT");
        assert_eq!(mem.read_bytes("only_ab.txt").unwrap(), b"AB_FROM_PACK_A");
        assert_eq!(mem.read_bytes("only_b.txt").unwrap(), b"ONLY_B");

        let mem_files = mem.list_files();
        assert!(mem_files.contains(&"Assets/images/hero.png".to_string()));
        assert!(mem_files.contains(&"images/hero.png".to_string()));
        assert!(mem_files.contains(&"only_b.txt".to_string()));

        // insert_bytes 覆盖 project.json 时自动刷新 virtual_roots
        mem.insert_bytes(
            "project.json",
            br#"{"extra_asset_roots":["PackB"]}"#.to_vec(),
        )
        .unwrap();
        assert_eq!(mem.virtual_roots(), &["PackB"]);
        assert_eq!(mem.read_bytes("only_ab.txt").unwrap(), b"AB_FROM_PACK_B");

        let _ = fs::remove_dir_all(&base);
    }

    /// 构造标准 GIF89a 字节流（支持自定义每帧局部偏移/尺寸、透明色索引、延迟与全部 DisposalMethod）。
    fn build_custom_gif89a(
        canvas_w: u16,
        canvas_h: u16,
        frames: &[(u16, u16, u16, u16, u8, u16, Option<u8>, Vec<u8>)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"GIF89a");
        // Logical Screen Descriptor: GCT=1, 4 colors (packed = 0x80 | 0x01 = 0x81)
        out.extend_from_slice(&canvas_w.to_le_bytes());
        out.extend_from_slice(&canvas_h.to_le_bytes());
        out.push(0x81); // GCT flag + size 1 => 4 colors
        out.push(0); // bg color index
        out.push(0); // pixel aspect ratio
        // Global Color Table (4 RGB entries)
        out.extend_from_slice(&[
            0, 0, 0, // 0: transparent / black
            220, 40, 40, // 1: red
            40, 210, 60, // 2: green
            40, 80, 230, // 3: blue
        ]);
        // NETSCAPE2.0 infinite loop extension
        out.extend_from_slice(&[
            0x21, 0xFF, 0x0B, b'N', b'E', b'T', b'S', b'C', b'A', b'P', b'E', b'2', b'.', b'0',
            0x03, 0x01, 0x00, 0x00, 0x00,
        ]);

        for (left, top, w, h, disposal, delay_cs, transparent_idx, pixels) in frames {
            assert_eq!(pixels.len(), (*w as usize) * (*h as usize));
            // Graphic Control Extension
            let gce_packed = ((disposal & 0x07) << 2) | u8::from(transparent_idx.is_some());
            out.extend_from_slice(&[0x21, 0xF9, 0x04, gce_packed]);
            out.extend_from_slice(&delay_cs.to_le_bytes());
            out.push(transparent_idx.unwrap_or(0));
            out.push(0x00);

            // Image Descriptor
            out.push(0x2C);
            out.extend_from_slice(&left.to_le_bytes());
            out.extend_from_slice(&top.to_le_bytes());
            out.extend_from_slice(&w.to_le_bytes());
            out.extend_from_slice(&h.to_le_bytes());
            out.push(0x00); // no LCT, not interlaced

            // LZW stream with min_code_size = 2 (Clear=4, EOI=5), emit Clear before each pixel
            // so the table never grows past 3-bit codes.
            out.push(2);
            let mut lzw_bytes = Vec::new();
            let mut bit_buf: u32 = 0;
            let mut bit_count: u32 = 0;
            let mut push_code = |code: u32| {
                bit_buf |= code << bit_count;
                bit_count += 3;
                while bit_count >= 8 {
                    lzw_bytes.push((bit_buf & 0xFF) as u8);
                    bit_buf >>= 8;
                    bit_count -= 8;
                }
            };
            for &px in pixels {
                push_code(4); // Clear
                push_code((px & 0x03) as u32);
            }
            push_code(5); // EOI
            if bit_count > 0 {
                lzw_bytes.push((bit_buf & 0xFF) as u8);
            }
            for chunk in lzw_bytes.chunks(255) {
                out.push(chunk.len() as u8);
                out.extend_from_slice(chunk);
            }
            out.push(0x00); // block terminator
        }
        out.push(0x3B); // Trailer
        out
    }

    #[test]
    fn streaming_gif_matches_full_decode_across_all_disposal_methods_and_loops() {
        // 4x4 画布，4 帧全面覆盖：
        // - Frame 0: 全画布红底 + Keep (disposal=1), delay=5cs (50ms)
        // - Frame 1: 局部 (1,1,2,2) 含透明索引0与绿色2 + Previous (disposal=3), delay=12cs (120ms)
        // - Frame 2: 局部 (0,0,2,2) 蓝色3 + Background (disposal=2), delay=0cs (默认 100ms)
        // - Frame 3: 局部 (2,2,2,2) 绿色2 + Keep (disposal=1), delay=1cs (钳位 16ms)
        let gif_bytes = build_custom_gif89a(
            4,
            4,
            &[
                (0, 0, 4, 4, 1, 5, Some(0), vec![1; 16]),
                (1, 1, 2, 2, 3, 12, Some(0), vec![2, 0, 0, 2]),
                (0, 0, 2, 2, 2, 0, Some(0), vec![3, 3, 3, 3]),
                (2, 2, 2, 2, 1, 1, Some(0), vec![2, 0, 2, 2]),
            ],
        );

        let full = decode_animated_rgba8(&gif_bytes)
            .expect("full decode gif")
            .expect("must be multi-frame gif");
        assert_eq!(full.frames.len(), 4);
        assert_eq!(full.frames[0].delay_ms, 50);
        assert_eq!(full.frames[1].delay_ms, 120);
        assert_eq!(full.frames[2].delay_ms, 100);
        assert_eq!(full.frames[3].delay_ms, 16);

        let meta = probe_animation_meta(&gif_bytes, 0).expect("probe gif meta");
        assert_eq!(meta.format, AnimationFormat::Gif);
        assert_eq!((meta.width, meta.height), (full.width, full.height));
        assert_eq!(meta.frame_delays_ms, vec![50, 120, 100, 16]);
        assert_eq!(meta.total_duration_ms, full.total_duration_ms);

        let shared = std::sync::Arc::new(gif_bytes.clone());
        let (mut dec, first) = StreamingAnimationDecoder::open(std::sync::Arc::clone(&shared), 0)
            .expect("open streaming gif")
            .expect("multi-frame streaming gif");
        assert_eq!(dec.frame_count(), 4);
        assert_eq!(dec.current_frame_index(), Some(0));
        assert_eq!(first.rgba, full.frames[0].rgba);
        assert_eq!(first.delay_ms, full.frames[0].delay_ms);

        // 完整走完 2 个循环周期（第 1..7 帧），逐像素与全帧解码 100% 对齐
        for step in 1..(full.frames.len() * 2) {
            let expected_idx = step % full.frames.len();
            let f = dec.next_frame().expect("next streaming frame");
            assert_eq!(dec.current_frame_index(), Some(expected_idx));
            assert_eq!(
                (f.width, f.height, f.delay_ms),
                (
                    full.frames[expected_idx].width,
                    full.frames[expected_idx].height,
                    full.frames[expected_idx].delay_ms
                )
            );
            assert_eq!(
                f.rgba, full.frames[expected_idx].rgba,
                "第 {step} 步（帧 {expected_idx}）像素与全帧解码不一致"
            );
        }

        // seek_to_frame 向前/向后/跨循环跳转验证 + 预乘一致性
        for target in [2usize, 0, 3, 1, 3, 2] {
            let mut expected = full.frames[target].rgba.clone();
            premultiply_rgba_in_place(&mut expected);
            let got = dec
                .seek_to_frame_premultiplied(target)
                .expect("seek frame");
            assert_eq!(dec.current_frame_index(), Some(target));
            assert_eq!(got.rgba, expected, "seek_to_frame({target}) 预乘像素不一致");
        }

        // max_dim 降采样一致性
        let big_gif = build_custom_gif89a(
            16,
            8,
            &[
                (0, 0, 16, 8, 1, 8, None, vec![1; 128]),
                (4, 2, 8, 4, 2, 8, Some(0), vec![2; 32]),
            ],
        );
        let full_down = decode_animated_rgba8_max_dim(&big_gif, 8)
            .unwrap()
            .unwrap();
        let (mut dec_down, f0) =
            StreamingAnimationDecoder::open(std::sync::Arc::new(big_gif), 8)
                .unwrap()
                .unwrap();
        let f1 = dec_down.next_frame().unwrap();
        assert_eq!((f0.width, f0.height), (8, 4));
        assert_eq!(f0.rgba, full_down.frames[0].rgba);
        assert_eq!(f1.rgba, full_down.frames[1].rgba);

        // 单帧 GIF 返回 None
        let single_gif = build_custom_gif89a(4, 4, &[(0, 0, 4, 4, 1, 10, None, vec![1; 16])]);
        assert!(probe_animation_meta(&single_gif, 0).is_none());
        assert!(
            StreamingAnimationDecoder::open(std::sync::Arc::new(single_gif), 0)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn open_stream_direct_reads_loose_and_sakipak_stored_entries_with_xor_and_seek() {
        let dir = std::env::temp_dir().join(format!(
            "saki_assets_open_stream_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("audio")).unwrap();

        // 1. 散文件（验证直读 File，非内存回退）
        let loose_payload: Vec<u8> = (0..4096u32).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
        fs::write(dir.join("audio/loose.mp3"), &loose_payload).unwrap();

        // 2. .sakipak 封包：同时包含未压缩音频（带 XOR 混淆）与 zlib 压缩文本
        let pak_path = dir.join("game.sakipak");
        let audio_payload: Vec<u8> = (0..13_579u32)
            .map(|i| ((i.wrapping_mul(131) ^ (i >> 3)) & 0xFF) as u8)
            .collect();
        let text_payload = "hello world! ".repeat(500).into_bytes();

        let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default()).unwrap();
        writer.add_bytes("audio/bgm_xor.mp3", &audio_payload).unwrap();
        writer.add_bytes("scripts/story.txt", &text_payload).unwrap();
        writer.finish().unwrap();

        // 3. 无 XOR 封包
        let pak_plain = dir.join("plain.sakipak");
        let plain_opts = SakipakOptions {
            compress: true,
            obfuscate: false,
            xor_key: 0,
        };
        let mut w2 = SakipakWriter::create(&pak_plain, plain_opts).unwrap();
        w2.add_bytes("audio/bgm_plain.ogg", &audio_payload).unwrap();
        w2.finish().unwrap();

        let store = LocalAssetStore::new(&dir);

        // 验证散文件
        let mut s_loose = store.open_stream("audio/loose.mp3").unwrap();
        assert!(!s_loose.is_memory_backed());
        assert_eq!(s_loose.byte_len(), Some(loose_payload.len() as u64));
        let mut got_loose = Vec::new();
        s_loose.read_to_end(&mut got_loose).unwrap();
        assert_eq!(got_loose, loose_payload);

        // 验证 .sakipak 未压缩带 XOR 条目：非内存直读 + 非对齐分块读 + 随机前/后/尾部 seek
        let mut s_xor = store.open_stream("audio/bgm_xor.mp3").unwrap();
        assert!(!s_xor.is_memory_backed(), "未压缩音频条目应直接切片流式读取，不整包入堆");
        assert_eq!(s_xor.byte_len(), Some(audio_payload.len() as u64));
        let mut got_xor = Vec::new();
        let mut chunk = [0u8; 37];
        loop {
            let n = s_xor.read(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            got_xor.extend_from_slice(&chunk[..n]);
        }
        assert_eq!(got_xor, audio_payload);

        // 随机 seek 验证（跨越 8 字节块边界）
        for &(pos, len) in &[(0usize, 13usize), (5, 29), (4093, 128), (13_500, 79), (1, 7), (8192, 64)] {
            assert_eq!(s_xor.seek(SeekFrom::Start(pos as u64)).unwrap(), pos as u64);
            let mut slice = vec![0u8; len];
            s_xor.read_exact(&mut slice).unwrap();
            assert_eq!(slice, &audio_payload[pos..pos + len], "seek pos={pos}, len={len}");
        }
        // SeekFrom::End + SeekFrom::Current 验证
        assert_eq!(
            s_xor.seek(SeekFrom::End(-16)).unwrap(),
            (audio_payload.len() - 16) as u64
        );
        let mut tail = [0u8; 16];
        s_xor.read_exact(&mut tail).unwrap();
        assert_eq!(&tail[..], &audio_payload[audio_payload.len() - 16..]);

        // 验证 reopen_handle 独立打开无偏移冲突
        let handle = s_xor.reopen_handle();
        assert!(!handle.is_memory_backed());
        let mut reopened = handle.open().unwrap();
        let mut head = [0u8; 24];
        reopened.read_exact(&mut head).unwrap();
        assert_eq!(&head[..], &audio_payload[..24]);

        // 验证无 XOR 封包直读
        let mut s_plain = store.open_stream("audio/bgm_plain.ogg").unwrap();
        assert!(!s_plain.is_memory_backed());
        let mut got_plain = Vec::new();
        s_plain.read_to_end(&mut got_plain).unwrap();
        assert_eq!(got_plain, audio_payload);

        // 验证 zlib 压缩条目自动回退内存缓冲
        let mut s_comp = store.open_stream("scripts/story.txt").unwrap();
        assert!(s_comp.is_memory_backed());
        let mut got_comp = Vec::new();
        s_comp.read_to_end(&mut got_comp).unwrap();
        assert_eq!(got_comp, text_payload);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_config_declarative_flowchart_deserializes_and_validates() {
        let raw = r#"{
            "version": 1,
            "flowchart": {
                "chapters": [
                    { "id": "prologue", "label": "第0章 · 序幕", "always_visible": true, "order": 0 },
                    { "id": "chapter1", "label": "第1章", "always_visible": false, "order": 1 }
                ],
                "nodes": [
                    {
                        "id": "n0",
                        "chapter": "prologue",
                        "kind": "chapter",
                        "label": "开场节点",
                        "target_label": "prologue",
                        "always_unlocked": true,
                        "x": 0.0,
                        "y": 0.0
                    },
                    {
                        "id": "n1",
                        "chapter": "prologue",
                        "kind": "branch",
                        "label": "后续节点",
                        "target_label": "scene_01",
                        "unlock_on_labels": ["scene_01"],
                        "show_locked_placeholder": true
                    }
                ],
                "edges": [
                    { "from": "n0", "to": "n1" }
                ]
            }
        }"#;
        let cfg: ProjectConfig = serde_json::from_str(raw).expect("parse flowchart config");
        cfg.validate().expect("valid flowchart config");
        let fc = cfg.flowchart.as_ref().expect("flowchart should be Some");
        assert!(!fc.is_empty());
        assert_eq!(fc.chapters.len(), 2);
        assert!(fc.chapters[0].always_visible);
        assert!(!fc.chapters[1].always_visible);
        assert_eq!(fc.nodes.len(), 2);
        assert_eq!(fc.nodes[0].x, Some(0.0));
        assert_eq!(fc.nodes[1].x, None);
        assert!(fc.nodes[1].show_locked_placeholder);
        assert_eq!(fc.edges.len(), 1);

        // 非法 kind 应被拒绝
        let bad = r#"{
            "version": 1,
            "flowchart": {
                "nodes": [
                    { "id": "bad0", "chapter": "prologue", "kind": "unknown_kind", "label": "坏节点" }
                ]
            }
        }"#;
        let bad_cfg: ProjectConfig = serde_json::from_str(bad).unwrap();
        assert!(bad_cfg.validate().is_err());
    }

    #[test]
    fn project_config_save_slots_per_page_validates() {
        let default_cfg = ProjectConfig::default();
        assert_eq!(default_cfg.save_slots_per_page, None);
        default_cfg.validate().expect("default config should be valid");

        for valid in [1usize, 6, 24, 30] {
            let cfg: ProjectConfig =
                serde_json::from_str(&format!(r#"{{"version": 1, "save_slots_per_page": {valid}}}"#))
                    .expect("parse valid save_slots_per_page");
            assert_eq!(cfg.save_slots_per_page, Some(valid));
            cfg.validate().expect("valid save_slots_per_page should pass");
        }

        for invalid in [0usize, 31, 100] {
            let cfg: ProjectConfig =
                serde_json::from_str(&format!(r#"{{"version": 1, "save_slots_per_page": {invalid}}}"#))
                    .expect("parse invalid save_slots_per_page");
            assert!(
                cfg.validate().is_err(),
                "save_slots_per_page={invalid} 应校验失败"
            );
        }
    }

    #[test]
    fn project_config_card_flowchart_and_preview_samples_deserialize_and_validate() {
        let json = r#"{
            "version": 1,
            "preview_samples": ["第一句示例台词。", "第二句示例台词。"],
            "flowchart": {
                "chapters": [
                    {
                        "id": "prologue",
                        "label": "序章",
                        "always_visible": true,
                        "order": 0,
                        "layout": "cards_row",
                        "macro_tag": "prologue"
                    },
                    {
                        "id": "part_02",
                        "label": "第二篇",
                        "order": 2,
                        "layout": "cards_grid",
                        "macro_tag": "part_02",
                        "locked": true,
                        "unlock_on_labels": ["p2_start"],
                        "locked_label": "？？",
                        "show_when_locked": true
                    }
                ],
                "nodes": [
                    {
                        "id": "p1",
                        "chapter": "prologue",
                        "kind": "chapter",
                        "label": "系统自检",
                        "target_label": "start",
                        "always_unlocked": true,
                        "code": "00-1",
                        "kicker": "PROLOGUE :: 01",
                        "recap": "终端从休眠状态唤醒。",
                        "node_tag": "NODE_00_1",
                        "preview_kind": "terminal",
                        "preview_lines": ["[0.00] boot", "[0.12] init", "[0.48] ok"]
                    },
                    {
                        "id": "p3",
                        "chapter": "prologue",
                        "kind": "branch",
                        "label": "零点切换",
                        "target_label": "midnight",
                        "code": "00-3",
                        "preview_kind": "badge",
                        "preview_badge": "00:00:00"
                    }
                ]
            }
        }"#;
        let cfg: ProjectConfig = serde_json::from_str(json).expect("parse card flowchart config");
        cfg.validate().expect("valid card flowchart config should pass");
        assert_eq!(cfg.preview_samples.len(), 2);
        let fc = cfg.flowchart.as_ref().unwrap();
        assert_eq!(fc.chapters[0].layout.as_deref(), Some("cards_row"));
        assert_eq!(fc.chapters[1].locked, true);
        assert_eq!(fc.chapters[1].show_when_locked, true);
        assert_eq!(fc.chapters[1].locked_label.as_deref(), Some("？？"));
        assert_eq!(fc.chapters[1].unlock_on_labels, vec!["p2_start".to_string()]);
        assert_eq!(fc.nodes[0].code.as_deref(), Some("00-1"));
        assert_eq!(fc.nodes[0].preview_kind.as_deref(), Some("terminal"));
        assert_eq!(fc.nodes[0].preview_lines.len(), 3);
        assert_eq!(fc.nodes[1].preview_badge.as_deref(), Some("00:00:00"));

        // 非法 layout / preview_kind 应校验失败
        let bad_layout: ProjectConfig = serde_json::from_str(
            r#"{"version": 1, "flowchart": {"chapters": [{"id": "c1", "label": "C1", "layout": "invalid"}]}}"#,
        )
        .unwrap();
        assert!(bad_layout.validate().is_err());

        let bad_preview: ProjectConfig = serde_json::from_str(
            r#"{"version": 1, "flowchart": {"nodes": [{"id": "n1", "chapter": "c1", "label": "N1", "preview_kind": "video"}]}}"#,
        )
        .unwrap();
        assert!(bad_preview.validate().is_err());
    }

    #[test]
    fn project_config_hidden_ui_scene_zoom_defaults_and_clamps() {
        let minimal: ProjectConfig = serde_json::from_str(r#"{"version": 1}"#).unwrap();
        assert!(minimal.hidden_ui_scene_zoom);
        assert!((minimal.hidden_ui_scene_max_zoom - 3.0).abs() < 1e-6);
        assert!((minimal.effective_hidden_ui_scene_max_zoom() - 3.0).abs() < 1e-6);

        let clamped: ProjectConfig = serde_json::from_str(
            r#"{"version": 1, "hidden_ui_scene_zoom": false, "hidden_ui_scene_max_zoom": 0.4}"#,
        )
        .unwrap();
        assert!(!clamped.hidden_ui_scene_zoom);
        assert!((clamped.effective_hidden_ui_scene_max_zoom() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn dialogue_speaker_style_rules_backward_compat_and_roundtrip() {
        let legacy_json = r#"{
            "version": 1,
            "dialogue_speaker_styles": {
                "guide": {
                    "binary_tag": "ai",
                    "use_default_arrow": false
                }
            }
        }"#;
        let legacy: ProjectConfig =
            serde_json::from_str(legacy_json).expect("legacy static speaker style should parse");
        let guide = legacy.dialogue_speaker_styles.get("guide").unwrap();
        assert_eq!(guide.binary_tag.as_deref(), Some("ai"));
        assert_eq!(guide.use_default_arrow, Some(false));
        assert!(guide.rules.is_empty());

        let with_rules_json = r#"{
            "version": 1,
            "dialogue_speaker_styles": {
                "guide": {
                    "binary_tag": "ai",
                    "use_default_arrow": false,
                    "rules": [
                        {
                            "when_vars": { "flag_reveal": true },
                            "binary_tag": "admin",
                            "use_default_arrow": true
                        },
                        {
                            "when_label_prefixes": ["arc2_"],
                            "exclude_label_prefixes": ["arc2_flashback"],
                            "binary_tag": "admin",
                            "use_default_arrow": true
                        }
                    ]
                }
            }
        }"#;
        let parsed: ProjectConfig =
            serde_json::from_str(with_rules_json).expect("conditional speaker style should parse");
        let roundtrip: ProjectConfig =
            serde_json::from_str(&serde_json::to_string(&parsed).unwrap()).unwrap();
        assert_eq!(
            parsed.dialogue_speaker_styles,
            roundtrip.dialogue_speaker_styles
        );
        let rules = &roundtrip.dialogue_speaker_styles["guide"].rules;
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].when_vars.get("flag_reveal"), Some(&true));
        assert_eq!(rules[1].when_label_prefixes, vec!["arc2_".to_string()]);
        assert_eq!(
            rules[1].exclude_label_prefixes,
            vec!["arc2_flashback".to_string()]
        );
    }

    #[test]
    fn normalize_logical_asset_path_and_strip_assets_root_prefix_cases() {
        assert_eq!(normalize_logical_asset_path(""), "");
        assert_eq!(normalize_logical_asset_path("   "), "");
        assert_eq!(normalize_logical_asset_path("./"), "");
        assert_eq!(normalize_logical_asset_path("/././"), "");
        assert_eq!(
            normalize_logical_asset_path("  \\./Assets\\\\Images///BG_01.PNG  "),
            "Assets/Images/BG_01.PNG"
        );
        assert_eq!(
            normalize_logical_asset_path("././sound/./bgm.ogg"),
            "sound/bgm.ogg"
        );
        assert_eq!(
            normalize_logical_asset_path("///assets/fonts/Main Font.ttf/"),
            "assets/fonts/Main Font.ttf"
        );
        assert_eq!(
            normalize_logical_asset_path("../secret/file.txt"),
            "../secret/file.txt"
        );

        assert_eq!(
            strip_assets_root_prefix("Assets/images/bg.png"),
            "images/bg.png"
        );
        assert_eq!(
            strip_assets_root_prefix("assets/images/bg.png"),
            "images/bg.png"
        );
        assert_eq!(
            strip_assets_root_prefix("ASSETS/UI/Logo.PNG"),
            "UI/Logo.PNG"
        );
        assert_eq!(
            strip_assets_root_prefix("assets_extra/images/bg.png"),
            "assets_extra/images/bg.png"
        );
        assert_eq!(strip_assets_root_prefix("images/bg.png"), "images/bg.png");
        assert_eq!(
            strip_assets_root_prefix("Assets/Assets/bg.png"),
            "Assets/bg.png"
        );
    }

    #[test]
    fn expand_asset_path_candidates_priority_dedup_and_sub_prefixes() {
        assert!(expand_asset_path_candidates("   ./  ", &["sound"]).is_empty());

        // 1. 无前缀路径
        assert_eq!(
            expand_asset_path_candidates("images/bg.png", &[]),
            vec!["images/bg.png", "Assets/images/bg.png", "assets/images/bg.png"]
        );

        // 2. Assets/ 前缀路径：保留原规范路径优先，随后 stripped 与 assets/
        assert_eq!(
            expand_asset_path_candidates("./Assets\\images//bg.png", &[]),
            vec!["Assets/images/bg.png", "images/bg.png", "assets/images/bg.png"]
        );

        // 3. assets/ 前缀路径
        assert_eq!(
            expand_asset_path_candidates("assets/images/bg.png", &[]),
            vec!["assets/images/bg.png", "images/bg.png", "Assets/images/bg.png"]
        );

        // 4. 带子前缀展开与去重（已带相同子前缀时不重复拼接）
        assert_eq!(
            expand_asset_path_candidates("bgm.ogg", &["/sound/", "music"]),
            vec![
                "bgm.ogg",
                "Assets/bgm.ogg",
                "assets/bgm.ogg",
                "sound/bgm.ogg",
                "Assets/sound/bgm.ogg",
                "assets/sound/bgm.ogg",
                "music/bgm.ogg",
                "Assets/music/bgm.ogg",
                "assets/music/bgm.ogg",
            ]
        );
        assert_eq!(
            expand_asset_path_candidates("Assets/sound/bgm.ogg", &["sound", "Assets"]),
            vec![
                "Assets/sound/bgm.ogg",
                "sound/bgm.ogg",
                "assets/sound/bgm.ogg",
            ]
        );
        assert_eq!(
            expand_asset_path_candidates("menu.html", &["Assets/web_overlay"]),
            vec![
                "menu.html",
                "Assets/menu.html",
                "assets/menu.html",
                "Assets/web_overlay/menu.html",
                "web_overlay/menu.html",
                "assets/web_overlay/menu.html",
            ]
        );
    }

    #[test]
    fn resolve_asset_audio_and_video_paths_in_store_cases() {
        let mut store = MemoryAssetStore::new();
        store
            .insert_bytes("Assets/fonts/Story.ttf", b"TTF_DATA".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/music/theme.flac", b"FLAC".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/music/theme.ogg", b"OGG".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/sound/click.opus", b"OPUS".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/sound/ep1.2.wav", b"WAV".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/movies/op.webm", b"WEBM".to_vec())
            .unwrap();
        store
            .insert_bytes("Assets/movies/op.mp4", b"MP4".to_vec())
            .unwrap();
        store
            .register_media_uri("assets/videos/ed.mkv", "media/ed.mkv".into())
            .unwrap();

        // 通用解析与读取
        let font_path = resolve_asset_path_in_store(&store, "Story.ttf", &["fonts"]).unwrap();
        assert_eq!(font_path, "fonts/Story.ttf");
        let (resolved_key, font_bytes) =
            read_asset_bytes_resolved(&store, "./Story.ttf", &["fonts"]).unwrap();
        assert_eq!(resolved_key, "fonts/Story.ttf");
        assert_eq!(font_bytes, b"TTF_DATA");

        // 音频优先级：ogg > flac > wav > mp3 > m4a > opus
        let bgm = resolve_audio_path_in_store(&store, "theme", &["music", "sound"]).unwrap();
        assert!(bgm.ends_with("music/theme.ogg"), "got {bgm}");
        assert_eq!(store.read_bytes(&bgm).unwrap(), b"OGG");

        let sfx = resolve_audio_path_in_store(&store, "click", &["sound"]).unwrap();
        assert!(sfx.ends_with("sound/click.opus"), "got {sfx}");

        // 文件名含版本号小数点但无音频扩展名，仍能正确试探扩展名
        let ep = resolve_audio_path_in_store(&store, "ep1.2", &["sound"]).unwrap();
        assert!(ep.ends_with("sound/ep1.2.wav"), "got {ep}");

        // 明确指定缺失音频扩展名时不再拼接额外扩展名
        assert_eq!(
            resolve_audio_path_in_store(&store, "theme.mp3", &["music"]),
            None
        );

        // 视频优先级：mp4 > webm > mkv > mov，且兼容仅登记 media_uris 的流式视频
        let op = resolve_video_path_in_store(&store, "op").unwrap();
        assert!(op.ends_with("movies/op.mp4"), "got {op}");
        let ed = resolve_video_path_in_store(&store, "ed").unwrap();
        assert!(ed.ends_with("videos/ed.mkv"), "got {ed}");
        assert_eq!(
            store.resolve_disk_path(&ed),
            Some(PathBuf::from("media/ed.mkv"))
        );
    }

    #[test]
    fn memory_and_local_asset_store_case_insensitive_fallback_and_consistency() {
        let base = std::env::temp_dir().join(format!(
            "saki_assets_ci_consistency_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("Assets/Images")).unwrap();
        fs::write(base.join("Assets/Images/DiskHero.PNG"), b"DISK_HERO").unwrap();

        let pak_path = base.join("game.sakipak");
        {
            let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default()).unwrap();
            writer
                .add_bytes("Assets/Sound/MainTheme.OGG", b"PAK_THEME")
                .unwrap();
            writer
                .add_bytes("Assets/Images/DiskHero.PNG", b"OLD_PAK_HERO")
                .unwrap();
            writer.finish().unwrap();
        }

        // 1. MemoryAssetStore（即使未配置 virtual_roots）：
        //    read_bytes / exists / byte_len / resolve_disk_path 行为完全一致，且支持 ASCII 大小写回退
        let mut mem = MemoryAssetStore::new();
        mem.add_sakipak_chunk(fs::read(&pak_path).unwrap()).unwrap();
        mem.insert_bytes("assets/Images/LooseCard.PNG", b"LOOSE_CARD".to_vec())
            .unwrap();
        mem.insert_bytes("Assets/Images/DiskHero.PNG", b"LOOSE_HERO".to_vec())
            .unwrap();
        mem.register_media_uri("assets/Videos/Intro.WEBM", "media/Intro.WEBM".into())
            .unwrap();

        for q in [
            "assets/Images/LooseCard.PNG",
            "Assets/images/loosecard.png",
            "images/loosecard.png",
            "IMAGES/LOOSECARD.PNG",
        ] {
            assert!(mem.exists(q), "mem.exists({q})");
            assert_eq!(mem.read_bytes(q).unwrap(), b"LOOSE_CARD");
            assert_eq!(mem.byte_len(q), Some(10));
        }
        // loose 覆盖 pak（含大小写不敏感查询）
        assert_eq!(mem.read_bytes("images/diskhero.png").unwrap(), b"LOOSE_HERO");
        assert_eq!(mem.byte_len("assets/IMAGES/diskhero.PNG"), Some(10));
        // pak 条目大小写回退
        for q in [
            "Assets/Sound/MainTheme.OGG",
            "assets/sound/maintheme.ogg",
            "sound/maintheme.ogg",
        ] {
            assert!(mem.exists(q), "mem pak exists({q})");
            assert_eq!(mem.read_bytes(q).unwrap(), b"PAK_THEME");
            assert_eq!(mem.byte_len(q), Some(9));
        }
        // media_uri 与其他方法共享相同候选和大小写回退
        for q in [
            "assets/Videos/Intro.WEBM",
            "Assets/videos/intro.webm",
            "videos/intro.webm",
            "VIDEOS/INTRO.WEBM",
        ] {
            assert_eq!(
                mem.resolve_disk_path(q),
                Some(PathBuf::from("media/Intro.WEBM"))
            );
        }

        // 2. LocalAssetStore：.sakipak 大小写回退、散文件优先覆盖、resolve_disk_file_case_insensitive
        let mut local = LocalAssetStore::new(&base);
        local.set_virtual_roots(vec!["Assets".into()]);
        for q in [
            "Assets/Sound/MainTheme.OGG",
            "assets/sound/maintheme.ogg",
            "sound/maintheme.ogg",
        ] {
            assert!(local.exists(q), "local pak exists({q})");
            assert_eq!(local.read_bytes(q).unwrap(), b"PAK_THEME");
            assert_eq!(local.byte_len(q), Some(9));
            let mut stream = local.open_stream(q).unwrap();
            let mut streamed = Vec::new();
            std::io::Read::read_to_end(&mut stream, &mut streamed).unwrap();
            assert_eq!(streamed, b"PAK_THEME");
        }
        // 散文件在大小写回退时依然优先于 .sakipak
        assert_eq!(local.read_bytes("images/diskhero.png").unwrap(), b"DISK_HERO");
        let resolved_ci = resolve_disk_file_case_insensitive(&base, "assets/images/diskhero.png")
            .expect("case-insensitive disk resolver should locate DiskHero.PNG");
        assert_eq!(
            fs::canonicalize(&resolved_ci).unwrap(),
            fs::canonicalize(base.join("Assets/Images/DiskHero.PNG")).unwrap()
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn project_meta_load_or_default_preserves_fields_and_build_asset_store_loads_virtual_roots() {
        let base = std::env::temp_dir().join(format!(
            "saki_project_meta_vroot_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);

        // 1. 无 game/ 也无 GameScript/（触发 load_or_default 回退路径），但有 project.json + Assets/ + ExtraPack/ + game.sakipak
        let standalone = base.join("StandaloneProject");
        fs::create_dir_all(standalone.join("Assets/images")).unwrap();
        fs::create_dir_all(standalone.join("ExtraPack")).unwrap();
        fs::write(
            standalone.join("project.json"),
            r#"{
                "name": "StandaloneRaw",
                "display_name": "独立封包工程",
                "extra_asset_roots": ["ExtraPack", "Assets"],
                "start_label": "prologue_entry",
                "legacy_saki1_names": ["LegacyStandalone"],
                "legacy_app_ids": ["com.example.standalone"]
            }"#,
        )
        .unwrap();
        fs::write(standalone.join("steam_appid.txt"), "480\n").unwrap();
        {
            let mut writer = SakipakWriter::create(
                &standalone.join("game.sakipak"),
                SakipakOptions::default(),
            )
            .unwrap();
            writer
                .add_bytes("ExtraPack/ui/banner.png", b"BANNER_BYTES")
                .unwrap();
            writer
                .add_bytes("Assets/images/title.png", b"TITLE_BYTES")
                .unwrap();
            writer.finish().unwrap();
        }

        assert!(ProjectMeta::load(&standalone).is_none());
        let meta = ProjectMeta::load_or_default(&standalone);
        assert_eq!(meta.name, "StandaloneProject");
        assert_eq!(meta.display_name, "独立封包工程");
        assert_eq!(meta.start_label.as_deref(), Some("prologue_entry"));
        assert_eq!(meta.steam_app_id.as_deref(), Some("480"));
        assert_eq!(
            meta.extra_asset_roots,
            vec![standalone.join("ExtraPack"), standalone.join("Assets")]
        );
        assert_eq!(meta.legacy_saki1_names, vec!["LegacyStandalone"]);
        assert_eq!(meta.legacy_app_ids, vec!["com.example.standalone"]);

        let store = meta.build_asset_store();
        assert_eq!(store.virtual_roots(), &["ExtraPack", "Assets"]);
        assert_eq!(store.read_bytes("ui/banner.png").unwrap(), b"BANNER_BYTES");
        assert_eq!(store.read_bytes("images/title.png").unwrap(), b"TITLE_BYTES");

        // 2. 标准 game/ 子目录布局：project.json 位于项目根目录，game.sakipak 位于 game/
        let with_game = base.join("GameDirProject");
        fs::create_dir_all(with_game.join("game")).unwrap();
        fs::write(
            with_game.join("project.json"),
            r#"{
                "display_name": "标准工程",
                "extra_asset_roots": ["Assets", "PackA"],
                "start_label": "start"
            }"#,
        )
        .unwrap();
        {
            let mut writer = SakipakWriter::create(
                &with_game.join("game/game.sakipak"),
                SakipakOptions::default(),
            )
            .unwrap();
            writer
                .add_bytes("PackA/audio/bgm.ogg", b"PACK_A_BGM")
                .unwrap();
            writer.finish().unwrap();
        }
        let game_meta = ProjectMeta::load(&with_game).expect("should load game/ project");
        let game_store = game_meta.build_asset_store();
        assert_eq!(game_store.virtual_roots(), &["Assets", "PackA"]);
        assert_eq!(
            game_store.read_bytes("audio/bgm.ogg").unwrap(),
            b"PACK_A_BGM"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn editor_config_json_load_and_saki_editor_json_merge() {
        let dir = std::env::temp_dir().join(format!(
            "saki_assets_editor_cfg_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        fs::write(
            dir.join("saki.config.json"),
            r#"{
              "version": 1,
              "editor": {
                "character_pose_rules": {
                  "shioke": [
                    {
                      "poses": ["pose4"],
                      "no_expression": true,
                      "allow_overlays": false,
                      "note": "pose4 切换了头部角度"
                    },
                    {
                      "poses": ["pose1", "pose2", "pose3"],
                      "excluded_expressions": ["empty"]
                    }
                  ]
                },
                "custom_tabs": [
                  {
                    "id": "protagonist_avatar",
                    "title": "主角差分",
                    "kind": "protagonist_avatar",
                    "insert_after": "expression",
                    "source": "dialogue_ext.protagonist_expressions",
                    "allow_clear": true
                  }
                ]
              }
            }"#,
        )
        .unwrap();

        fs::write(
            dir.join("saki.editor.json"),
            r#"{
              "custom_tabs": [
                {
                  "id": "protagonist_avatar",
                  "title": "主角头像",
                  "kind": "protagonist_avatar",
                  "insert_after": "expression",
                  "source": "dialogue_ext.protagonist_expressions",
                  "allow_clear": true
                },
                {
                  "id": "quick_cmds",
                  "title": "演出预设",
                  "kind": "command_presets",
                  "items": [
                    { "tag": "shake_light", "label": "轻震", "command": "shake duration 0.25 intensity 6 target all" }
                  ]
                }
              ]
            }"#,
        )
        .unwrap();

        let cfg = ProjectConfig::load_for_game_dir(&dir).unwrap();
        let p4 = cfg
            .editor
            .match_pose_rule(&["xk", "shioke"], Some("pose4"))
            .expect("should match shioke pose4");
        assert!(p4.no_expression);
        assert!(!p4.allow_overlays);
        assert!(!p4.allows_expression("happy"));

        let p1 = cfg
            .editor
            .match_pose_rule(&["shioke"], Some("pose1"))
            .expect("should match shioke pose1");
        assert!(!p1.no_expression);
        assert!(!p1.allows_expression("empty"));
        assert!(p1.allows_expression("happy"));

        assert_eq!(cfg.editor.custom_tabs.len(), 2);
        assert_eq!(cfg.editor.custom_tabs[0].id, "protagonist_avatar");
        assert_eq!(cfg.editor.custom_tabs[0].title, "主角头像");
        assert_eq!(cfg.editor.custom_tabs[1].id, "quick_cmds");
        assert_eq!(
            cfg.editor.custom_tabs[1].kind,
            EditorCustomTabKind::CommandPresets
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
