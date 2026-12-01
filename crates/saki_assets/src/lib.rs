//! 跨平台资源存储（`AssetStore`）、存档存储（`SaveStorage`）、项目配置（`saki.config.json`）
//! 与 `.sakipak` / `.rpa` / `media_parts` 支持。全部采用纯 Rust 实现，便于移植到 WASM 与主机。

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

/// 跨平台只读资源抽象（桌面读本地目录/`.rpa`/`.sakipak`，WASM 走内存分块 `.sakipak` + `media/` URL，主机走 VFS）。
pub trait AssetStore: Send + Sync {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>>;
    fn exists(&self, logical_path: &str) -> bool;
    fn list_files(&self) -> Vec<String>;
    fn byte_len(&self, _logical_path: &str) -> Option<u64> {
        None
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
    loose: HashMap<String, Vec<u8>>,
    media_uris: HashMap<String, String>,
}

impl MemoryAssetStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_sakipak_chunk(&mut self, bytes: Vec<u8>) -> Result<usize> {
        let archive = SakipakMemArchive::from_bytes(bytes)?;
        let chunk_idx = self.chunks.len();
        let count = archive.entries.len();
        for (norm, meta) in &archive.entries {
            self.pak_index
                .entry(norm.clone())
                .or_insert_with(|| (chunk_idx, meta.clone()));
        }
        self.chunks.push(archive);
        Ok(count)
    }

    pub fn insert_bytes(&mut self, logical_path: &str, bytes: Vec<u8>) -> Result<()> {
        let norm = normalize_asset_path(logical_path)?;
        if !norm.is_empty() {
            self.loose.insert(norm, bytes);
        }
        Ok(())
    }

    pub fn register_media_uri(&mut self, logical_path: &str, uri: String) -> Result<()> {
        let norm = normalize_asset_path(logical_path)?;
        if !norm.is_empty() {
            self.media_uris.insert(norm, uri);
        }
        Ok(())
    }
}

impl AssetStore for MemoryAssetStore {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        if let Some(bytes) = self.loose.get(&norm) {
            return Ok(bytes.clone());
        }
        if let Some((chunk_idx, meta)) = self.pak_index.get(&norm) {
            if let Some(chunk) = self.chunks.get(*chunk_idx) {
                return chunk.read_entry_meta(meta);
            }
        }
        Err(AssetError::NotFound(norm))
    }

    fn exists(&self, logical_path: &str) -> bool {
        let Ok(norm) = normalize_asset_path(logical_path) else {
            return false;
        };
        self.loose.contains_key(&norm) || self.pak_index.contains_key(&norm)
    }

    fn list_files(&self) -> Vec<String> {
        let mut seen = BTreeMap::<String, ()>::new();
        for k in self.loose.keys() {
            seen.insert(k.clone(), ());
        }
        for k in self.pak_index.keys() {
            seen.insert(k.clone(), ());
        }
        seen.into_keys().collect()
    }

    fn byte_len(&self, logical_path: &str) -> Option<u64> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some(bytes) = self.loose.get(&norm) {
            return Some(bytes.len() as u64);
        }
        if let Some((_, meta)) = self.pak_index.get(&norm) {
            return Some(meta.raw_len);
        }
        None
    }

    fn resolve_disk_path(&self, logical_path: &str) -> Option<PathBuf> {
        let norm = normalize_asset_path(logical_path).ok()?;
        if let Some(uri) = self.media_uris.get(&norm) {
            return Some(PathBuf::from(uri));
        }
        let alt = format!("assets/{norm}");
        if let Some(uri) = self.media_uris.get(&alt) {
            return Some(PathBuf::from(uri));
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
    rpa_entries: HashMap<String, RpaEntry>,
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
            rpa_entries: HashMap::new(),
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
        for (norm, meta) in archive.entries {
            self.pak_entries.entry(norm).or_insert(PakEntry {
                archive_path: archive.path.clone(),
                xor_key: archive.xor_key,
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
                self.rpa_entries.insert(
                    norm,
                    RpaEntry {
                        archive_path: path.to_path_buf(),
                        offset: raw_offset ^ key,
                        length: raw_len ^ key,
                        prefix,
                    },
                );
            }
        }
        Ok(())
    }

    /// 扫描指定目录下的背景图，返回 `(image_name, logical_path)` 列表（对应原 `auto_backgrounds.rpy`）。
    pub fn discover_auto_backgrounds(&self, prefix: &str) -> Vec<(String, String)> {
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

impl AssetStore for LocalAssetStore {
    fn read_bytes(&self, logical_path: &str) -> Result<Vec<u8>> {
        let norm = normalize_asset_path(logical_path)?;
        // 散文件最高优先级，方便开发覆盖封包内资源
        for root in &self.roots {
            let full = root.join(&norm);
            if full.is_file() {
                return Ok(fs::read(full)?);
            }
        }
        if let Some(entry) = self.pak_entries.get(&norm) {
            return sakipak::read_sakipak_entry_from_disk(
                &entry.archive_path,
                entry.xor_key,
                &entry.meta,
            );
        }
        if let Some(entry) = self.rpa_entries.get(&norm) {
            let mut f = fs::File::open(&entry.archive_path)?;
            f.seek(SeekFrom::Start(entry.offset))?;
            let mut body = vec![0u8; entry.length as usize];
            f.read_exact(&mut body)?;
            let mut out = Vec::with_capacity(entry.prefix.len() + body.len());
            out.extend_from_slice(&entry.prefix);
            out.extend_from_slice(&body);
            return Ok(out);
        }
        Err(AssetError::NotFound(norm))
    }

    fn exists(&self, logical_path: &str) -> bool {
        let Ok(norm) = normalize_asset_path(logical_path) else {
            return false;
        };
        for root in &self.roots {
            if root.join(&norm).is_file() {
                return true;
            }
        }
        self.pak_entries.contains_key(&norm) || self.rpa_entries.contains_key(&norm)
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
        seen.into_keys().collect()
    }

    fn byte_len(&self, logical_path: &str) -> Option<u64> {
        let norm = normalize_asset_path(logical_path).ok()?;
        for root in &self.roots {
            let full = root.join(&norm);
            if full.is_file() {
                return fs::metadata(full).ok().map(|m| m.len());
            }
        }
        if let Some(entry) = self.pak_entries.get(&norm) {
            return Some(entry.meta.raw_len);
        }
        if let Some(entry) = self.rpa_entries.get(&norm) {
            return Some(entry.length.saturating_add(entry.prefix.len() as u64));
        }
        None
    }

    fn resolve_disk_path(&self, logical_path: &str) -> Option<PathBuf> {
        let norm = normalize_asset_path(logical_path).ok()?;
        for root in &self.roots {
            let full = root.join(&norm);
            if full.is_file() {
                return Some(full);
            }
        }
        None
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
    #[serde(default)]
    pub custom: serde_json::Map<String, serde_json::Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn default_config_version() -> u32 {
    1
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
            legacy_save: LegacySaveConfig::default(),
            audio: AudioProjectConfig::default(),
            copyright: None,
            dialogue_speaker_styles: BTreeMap::new(),
            character_pose_overlays: BTreeMap::new(),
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
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LegacySaveConfig {
    #[serde(default)]
    pub legacy_cg_tags: Vec<String>,
    #[serde(default)]
    pub var_aliases: BTreeMap<String, String>,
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

/// 对话说话人样式配置。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DialogueSpeakerStyleConfig {
    #[serde(default)]
    pub binary_tag: Option<String>,
    #[serde(default)]
    pub use_default_arrow: Option<bool>,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GalleryConfig {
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoLightingConfig {
    #[serde(default)]
    pub target_tags: Vec<String>,
    #[serde(default)]
    pub dusk_keywords: Vec<String>,
    #[serde(default)]
    pub night_keywords: Vec<String>,
}

impl ProjectConfig {
    pub fn load_from_store(store: &dyn AssetStore) -> Result<Self> {
        if !store.exists("saki.config.json") {
            return Ok(Self::default());
        }
        let text = store.read_text("saki.config.json")?;
        let cfg: Self = serde_json::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn load_from_file(path: &Path) -> Result<Self> {
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(path)?;
        let cfg: Self = serde_json::from_str(&text)?;
        cfg.validate()?;
        Ok(cfg)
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

    pub fn validate(&self) -> Result<()> {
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
        let pj: ProjectJson = fs::read_to_string(project_dir.join("project.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let display_name = pj
            .display_name
            .or_else(|| pj.name.clone())
            .unwrap_or_else(|| folder_name.clone());
        let steam_app_id = fs::read_to_string(game_dir.join("steam_appid.txt"))
            .or_else(|_| fs::read_to_string(project_dir.join("steam_appid.txt")))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut extra_asset_roots: Vec<PathBuf> = pj
            .extra_asset_roots
            .into_iter()
            .map(|rel| {
                let p = PathBuf::from(&rel);
                if p.is_absolute() {
                    p
                } else {
                    project_dir.join(p)
                }
            })
            .collect();
        // 原版 SakiEngine 工程结构：`GameScript/` + `Assets/`，自动把 `Assets/` 加入资源搜索根
        let saki_assets_dir = project_dir.join("Assets");
        if has_sks_dir && saki_assets_dir.is_dir() && !extra_asset_roots.contains(&saki_assets_dir)
        {
            extra_asset_roots.push(saki_assets_dir);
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
        Some(Self {
            name: folder_name,
            display_name,
            path: project_dir.to_path_buf(),
            ui_src_dir: project_dir.join("ui_src"),
            ui_baked_dir: game_dir.join("ui_baked"),
            game_dir,
            steam_app_id,
            extra_asset_roots,
            start_label: pj.start_label,
            legacy_saki1_names,
            legacy_app_ids,
        })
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
            let pj: ProjectJson = fs::read_to_string(project_dir.join("project.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let mut extra_asset_roots = Vec::new();
            let saki_assets_dir = project_dir.join("Assets");
            if saki_assets_dir.is_dir() {
                extra_asset_roots.push(saki_assets_dir);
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
                display_name: name.clone(),
                name,
                path: project_dir.to_path_buf(),
                ui_src_dir: project_dir.join("ui_src"),
                ui_baked_dir: game_dir.join("ui_baked"),
                game_dir,
                steam_app_id: None,
                extra_asset_roots,
                start_label: None,
                legacy_saki1_names,
                legacy_app_ids,
            }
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
        roots.extend(self.extra_asset_roots.clone());
        LocalAssetStore::with_roots(roots)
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

/// 解码图像为 RGBA8（100% 纯 Rust：PNG / JPEG / WebP / GIF）。
pub fn decode_rgba8(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    decode_rgba8_max_dim(bytes, 0)
}

/// 解码图像为 RGBA8 并在解码阶段按最大长边 `max_dim` 等比降采样（`max_dim == 0` 表示保留原始尺寸）。
pub fn decode_rgba8_max_dim(bytes: &[u8], max_dim: u32) -> Result<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(bytes)?.to_rgba8();
    let (w, h) = img.dimensions();
    if max_dim > 0 && w.max(h) > max_dim {
        let (new_w, new_h) = compute_scaled_dims(w, h, max_dim);
        let resized = image::imageops::resize(
            &img,
            new_w,
            new_h,
            image::imageops::FilterType::Triangle,
        );
        return Ok((new_w, new_h, resized.into_raw()));
    }
    Ok((w, h, img.into_raw()))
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
}
