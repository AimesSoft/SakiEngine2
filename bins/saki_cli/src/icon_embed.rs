//! 跨平台项目图标解析、编码与原生可执行文件图标注入（零外部工具依赖）：
//! - macOS：优先复用项目 `icon.icns`，次选从 `icon-macos.png` / `icon.png` 合成 `.icns`（macOS 用 `sips+iconutil`，其它平台走纯 Rust PNG-in-ICNS）；
//! - Windows：优先复用项目 `icon.ico`，次选从 `icon.png` 编码多尺寸 PNG-in-ICO，并通过纯 Rust PE32/PE32+ `.rsrc` 注入 `RT_ICON` + `RT_GROUP_ICON`；
//! - Linux / Web：导出标准 PNG 图标（`icon.png` / `.desktop` / `favicon.png`）。

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use image::imageops::FilterType;
use saki_assets::ProjectMeta;

/// 按项目优先级收集图标搜索目录（与启动器 `find_project_icon_path` 保持一致）：
/// `project_dir` -> `game_dir` -> 各 `extra_asset_roots` -> 各 `extra_asset_roots.parent()`。
pub fn collect_icon_search_dirs(project_dir: &Path, meta: &ProjectMeta) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !dirs.iter().any(|d: &PathBuf| d == &p) {
            dirs.push(p);
        }
    };
    push_unique(project_dir.to_path_buf());
    push_unique(meta.game_dir.clone());
    for extra in &meta.extra_asset_roots {
        push_unique(extra.clone());
        if let Some(parent) = extra.parent() {
            push_unique(parent.to_path_buf());
        }
    }
    dirs
}

/// 查找项目位图图标（优先 `icon.png` -> `icon.webp` -> `icon.jpg` -> `icon-macos.png`）。
pub fn find_project_icon_image(project_dir: &Path, meta: &ProjectMeta) -> Option<PathBuf> {
    const NAMES: &[&str] = &["icon.png", "icon.webp", "icon.jpg", "icon-macos.png"];
    let dirs = collect_icon_search_dirs(project_dir, meta);
    for name in NAMES {
        for dir in &dirs {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 查找项目已有 `.icns`（支持项目根、`game/`、`extra_asset_roots` 及其父目录）。
pub fn find_project_icns(project_dir: &Path, meta: &ProjectMeta) -> Option<PathBuf> {
    for dir in collect_icon_search_dirs(project_dir, meta) {
        let cand = dir.join("icon.icns");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// 查找项目已有 `.ico`（支持项目根、`game/`、`extra_asset_roots` 及其父目录）。
pub fn find_project_ico(project_dir: &Path, meta: &ProjectMeta) -> Option<PathBuf> {
    for dir in collect_icon_search_dirs(project_dir, meta) {
        let cand = dir.join("icon.ico");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// 查找 macOS 优先源图（优先 `icon-macos.png`，次选 `icon.png` / `icon.webp` / `icon.jpg`）。
pub fn find_macos_icon_image(project_dir: &Path, meta: &ProjectMeta) -> Option<PathBuf> {
    const NAMES: &[&str] = &["icon-macos.png", "icon.png", "icon.webp", "icon.jpg"];
    let dirs = collect_icon_search_dirs(project_dir, meta);
    for name in NAMES {
        for dir in &dirs {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// 读取并规范化项目图标为标准 PNG 字节（若指定 `max_dim` 且原图更大则等比缩放）。
pub fn load_project_icon_png(
    project_dir: &Path,
    meta: &ProjectMeta,
    max_dim: Option<u32>,
) -> Result<Option<Vec<u8>>> {
    let Some(src) = find_project_icon_image(project_dir, meta) else {
        return Ok(None);
    };
    let is_png = src
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if is_png && max_dim.is_none() {
        return Ok(Some(fs::read(&src)?));
    }
    let img = image::open(&src)
        .with_context(|| format!("解码项目图标失败: {}", src.display()))?
        .to_rgba8();
    let final_img = if let Some(limit) = max_dim {
        if img.width() > limit || img.height() > limit {
            image::imageops::resize(&img, limit, limit, FilterType::Lanczos3)
        } else {
            img
        }
    } else {
        img
    };
    let mut out = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(final_img).write_to(&mut out, image::ImageFormat::Png)?;
    Ok(Some(out.into_inner()))
}

/// 纯 Rust 将任意位图编码为标准苹果 `.icns`（内含 `ic07`/`ic08`/`ic09`/`ic10` PNG 帧，跨平台通用）。
pub fn encode_image_to_icns(src: &Path) -> Result<Vec<u8>> {
    let img = image::open(src)
        .with_context(|| format!("解码 macOS 图标源图失败: {}", src.display()))?
        .to_rgba8();
    let specs: &[(&[u8; 4], u32)] = &[
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic09", 512),
        (b"ic10", 1024),
    ];
    let mut chunks = Vec::new();
    for &(ostype, size) in specs {
        let resized = if img.width() == size && img.height() == size {
            img.clone()
        } else {
            image::imageops::resize(&img, size, size, FilterType::Lanczos3)
        };
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(resized).write_to(&mut png, image::ImageFormat::Png)?;
        let png_bytes = png.into_inner();
        chunks.push((*ostype, png_bytes));
    }
    let total_len: usize = 8 + chunks.iter().map(|(_, b)| 8 + b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&(total_len as u32).to_be_bytes());
    for (ostype, data) in chunks {
        out.extend_from_slice(&ostype);
        out.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
        out.extend_from_slice(&data);
    }
    Ok(out)
}

/// 纯 Rust 将任意位图编码为多尺寸 Windows `.ico`（PNG-in-ICO，兼容 Vista/Win7/Win10/Win11）。
pub fn encode_image_to_ico(src: &Path) -> Result<Vec<u8>> {
    let img = image::open(src)
        .with_context(|| format!("解码 Windows 图标源图失败: {}", src.display()))?
        .to_rgba8();
    let sizes: &[u32] = &[16, 24, 32, 48, 64, 128, 256];
    let mut frames: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());
    for &sz in sizes {
        let resized = if img.width() == sz && img.height() == sz {
            img.clone()
        } else {
            image::imageops::resize(&img, sz, sz, FilterType::Lanczos3)
        };
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(resized).write_to(&mut png, image::ImageFormat::Png)?;
        frames.push((sz, png.into_inner()));
    }

    let count = frames.len() as u16;
    let header_len = 6 + frames.len() * 16;
    let total_len = header_len + frames.iter().map(|(_, b)| b.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total_len);
    // ICONDIR
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type = 1 (ICO)
    out.extend_from_slice(&count.to_le_bytes());

    let mut offset = header_len as u32;
    for (sz, data) in &frames {
        let dim = if *sz >= 256 { 0u8 } else { *sz as u8 };
        out.push(dim); // bWidth
        out.push(dim); // bHeight
        out.push(0); // bColorCount
        out.push(0); // bReserved
        out.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        out.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // dwBytesInRes
        out.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset = offset
            .checked_add(data.len() as u32)
            .ok_or_else(|| anyhow!("ICO 文件体积溢出"))?;
    }
    for (_, data) in frames {
        out.extend_from_slice(&data);
    }
    Ok(out)
}

/// 获取项目的 Windows `.ico` 字节（优先复用 `icon.ico`，次选从项目位图生成）。
pub fn resolve_project_ico_bytes(project_dir: &Path, meta: &ProjectMeta) -> Result<Option<Vec<u8>>> {
    if let Some(ico_path) = find_project_ico(project_dir, meta) {
        return Ok(Some(fs::read(&ico_path)?));
    }
    if let Some(img_path) = find_project_icon_image(project_dir, meta) {
        return Ok(Some(encode_image_to_ico(&img_path)?));
    }
    Ok(None)
}

struct ParsedIcoFrame<'a> {
    group_entry_12: [u8; 12],
    payload: &'a [u8],
}

fn parse_ico_frames(ico: &[u8]) -> Result<Vec<ParsedIcoFrame<'_>>> {
    if ico.len() < 6 {
        return Err(anyhow!("ICO 文件过短"));
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err(anyhow!("非法 ICO 文件头 (type={ico_type}, count={count})"));
    }
    let dir_end = 6 + count * 16;
    if ico.len() < dir_end {
        return Err(anyhow!("ICO 目录表截断"));
    }
    let mut frames = Vec::with_capacity(count);
    for i in 0..count {
        let base = 6 + i * 16;
        let mut group_entry_12 = [0u8; 12];
        group_entry_12.copy_from_slice(&ico[base..base + 12]);
        let size = u32::from_le_bytes(ico[base + 8..base + 12].try_into().unwrap()) as usize;
        let off = u32::from_le_bytes(ico[base + 12..base + 16].try_into().unwrap()) as usize;
        let end = off
            .checked_add(size)
            .ok_or_else(|| anyhow!("ICO 帧偏移溢出"))?;
        if size == 0 || end > ico.len() {
            return Err(anyhow!("ICO 帧 #{i} 越界 (off={off}, size={size})"));
        }
        frames.push(ParsedIcoFrame {
            group_entry_12,
            payload: &ico[off..end],
        });
    }
    Ok(frames)
}

fn align_up(value: u32, align: u32) -> u32 {
    if align <= 1 {
        return value;
    }
    let rem = value % align;
    if rem == 0 { value } else { value + (align - rem) }
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16> {
    let slice = buf
        .get(off..off + 2)
        .ok_or_else(|| anyhow!("PE 读取越界 u16 @{off}"))?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32> {
    let slice = buf
        .get(off..off + 4)
        .ok_or_else(|| anyhow!("PE 读取越界 u32 @{off}"))?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

/// 从既有 PE 的 `.rsrc` 资源目录中提取 `RT_MANIFEST (24)` 的原始字节（若存在）。
/// 这样在重写 `.rsrc` 嵌入项目图标时可无损保留 `PerMonitorV2` 等应用清单，避免 DPI 感知丢失。
fn extract_existing_rt_manifest(pe_bytes: &[u8]) -> Option<Vec<u8>> {
    const RT_MANIFEST: u32 = 24;
    const DIR_BIT: u32 = 0x8000_0000;

    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return None;
    }
    let pe_off = read_u32_le(pe_bytes, 0x3C).ok()? as usize;
    if pe_bytes.get(pe_off..pe_off + 4) != Some(b"PE\0\0") {
        return None;
    }
    let coff_off = pe_off + 4;
    let num_sections = read_u16_le(pe_bytes, coff_off + 2).ok()? as usize;
    let opt_size = read_u16_le(pe_bytes, coff_off + 16).ok()? as usize;
    let opt_off = coff_off + 20;
    let magic = read_u16_le(pe_bytes, opt_off).ok()?;
    let dd_rel = match magic {
        0x020B => 112usize,
        0x010B => 96usize,
        _ => return None,
    };
    let num_rva_and_sizes = read_u32_le(pe_bytes, opt_off + dd_rel - 4).ok()?;
    if num_rva_and_sizes <= 2 {
        return None;
    }
    let rsrc_dd_off = opt_off + dd_rel + 2 * 8;
    let rsrc_rva = read_u32_le(pe_bytes, rsrc_dd_off).ok()?;
    let rsrc_size = read_u32_le(pe_bytes, rsrc_dd_off + 4).ok()?;
    if rsrc_rva == 0 || rsrc_size == 0 {
        return None;
    }

    let sec_table_off = opt_off + opt_size;
    let rva_to_file_off = |rva: u32| -> Option<usize> {
        for i in 0..num_sections {
            let sh = sec_table_off + i * 40;
            let vsize = read_u32_le(pe_bytes, sh + 8).ok()?;
            let vaddr = read_u32_le(pe_bytes, sh + 12).ok()?;
            let raw_size = read_u32_le(pe_bytes, sh + 16).ok()?;
            let raw_ptr = read_u32_le(pe_bytes, sh + 20).ok()?;
            let span = vsize.max(raw_size);
            if rva >= vaddr && rva < vaddr.saturating_add(span) {
                let delta = rva - vaddr;
                if delta < raw_size {
                    return Some((raw_ptr + delta) as usize);
                }
            }
        }
        None
    };

    let rsrc_base = rva_to_file_off(rsrc_rva)?;
    let read_dir_entries = |dir_rel: u32| -> Option<Vec<(u32, u32)>> {
        let dir_off = rsrc_base.checked_add(dir_rel as usize)?;
        let named = read_u16_le(pe_bytes, dir_off + 12).ok()? as usize;
        let by_id = read_u16_le(pe_bytes, dir_off + 14).ok()? as usize;
        let mut out = Vec::with_capacity(by_id);
        let start = dir_off + 16 + named * 8;
        for i in 0..by_id {
            let e = start + i * 8;
            let id = read_u32_le(pe_bytes, e).ok()?;
            let off = read_u32_le(pe_bytes, e + 4).ok()?;
            out.push((id, off));
        }
        Some(out)
    };

    // Level 1: 找到 RT_MANIFEST (24)
    let l1 = read_dir_entries(0)?;
    let (_, manifest_l2_off) = l1.into_iter().find(|&(id, _)| id == RT_MANIFEST)?;
    if manifest_l2_off & DIR_BIT == 0 {
        return None;
    }
    // Level 2: 优先取 ID=1，否则取第一个条目
    let l2 = read_dir_entries(manifest_l2_off & !DIR_BIT)?;
    let (_, manifest_l3_off) = l2
        .iter()
        .copied()
        .find(|&(id, _)| id == 1)
        .or_else(|| l2.into_iter().next())?;
    if manifest_l3_off & DIR_BIT == 0 {
        return None;
    }
    // Level 3: 语言目录 -> IMAGE_RESOURCE_DATA_ENTRY
    let l3 = read_dir_entries(manifest_l3_off & !DIR_BIT)?;
    let (_, data_entry_rel) = l3.into_iter().next()?;
    if data_entry_rel & DIR_BIT != 0 {
        return None;
    }
    let data_entry_off = rsrc_base.checked_add(data_entry_rel as usize)?;
    let data_rva = read_u32_le(pe_bytes, data_entry_off).ok()?;
    let data_len = read_u32_le(pe_bytes, data_entry_off + 4).ok()? as usize;
    if data_len == 0 || data_len > 1024 * 1024 {
        return None;
    }
    let data_file_off = rva_to_file_off(data_rva)?;
    let slice = pe_bytes.get(data_file_off..data_file_off.checked_add(data_len)?)?;
    Some(slice.to_vec())
}

/// 纯 Rust 构造 Windows PE `.rsrc` 资源节（包含 `RT_ICON (3)`、`RT_GROUP_ICON (14)` 与可选的 `RT_MANIFEST (24)`）。
fn build_rsrc_section_bytes(
    rsrc_rva: u32,
    frames: &[ParsedIcoFrame<'_>],
    manifest_payload: Option<&[u8]>,
) -> Vec<u8> {
    const RT_ICON: u32 = 3;
    const RT_GROUP_ICON: u32 = 14;
    const RT_MANIFEST: u32 = 24;
    const LANG_EN_US: u32 = 0x0409;
    const DIR_BIT: u32 = 0x8000_0000;

    let n = frames.len();
    let has_manifest = manifest_payload.is_some();
    let root_entries = if has_manifest { 3u32 } else { 2u32 };

    // 构造 GRPICONDIR + N * GRPICONDIRENTRY (14 字节)
    let mut group_blob = Vec::with_capacity(6 + n * 14);
    group_blob.extend_from_slice(&0u16.to_le_bytes());
    group_blob.extend_from_slice(&1u16.to_le_bytes());
    group_blob.extend_from_slice(&(n as u16).to_le_bytes());
    for (i, f) in frames.iter().enumerate() {
        group_blob.extend_from_slice(&f.group_entry_12);
        group_blob.extend_from_slice(&((i + 1) as u16).to_le_bytes());
    }

    // 精确预计算各目录与数据项在 `.rsrc` 节内的偏移
    let root_dir_off = 0u32;
    let rt_icon_dir_off = root_dir_off + 16 + root_entries * 8;
    let rt_group_dir_off = rt_icon_dir_off + 16 + (n as u32) * 8;
    let rt_manifest_dir_off = rt_group_dir_off + 16 + 8;
    let icon_lang_dirs_off = if has_manifest {
        rt_manifest_dir_off + 16 + 8
    } else {
        rt_manifest_dir_off
    };
    let group_lang_dir_off = icon_lang_dirs_off + (n as u32) * 24;
    let manifest_lang_dir_off = group_lang_dir_off + 24;
    let icon_data_entries_off = if has_manifest {
        manifest_lang_dir_off + 24
    } else {
        manifest_lang_dir_off
    };
    let group_data_entry_off = icon_data_entries_off + (n as u32) * 16;
    let manifest_data_entry_off = group_data_entry_off + 16;
    let mut cursor = align_up(
        if has_manifest {
            manifest_data_entry_off + 16
        } else {
            manifest_data_entry_off
        },
        4,
    );

    let mut icon_payload_offs = Vec::with_capacity(n);
    for f in frames {
        icon_payload_offs.push(cursor);
        cursor = align_up(cursor + f.payload.len() as u32, 4);
    }
    let group_payload_off = cursor;
    cursor = align_up(group_payload_off + group_blob.len() as u32, 4);
    let manifest_payload_off = cursor;
    let total_size = if let Some(m) = manifest_payload {
        align_up(manifest_payload_off + m.len() as u32, 4)
    } else {
        cursor
    };

    let mut buf = Vec::with_capacity(total_size as usize);
    let push_dir = |buf: &mut Vec<u8>, id_entries: &[(u32, u32)]| {
        // IMAGE_RESOURCE_DIRECTORY (16 bytes)
        buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
        buf.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
        buf.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
        buf.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
        buf.extend_from_slice(&0u16.to_le_bytes()); // NumberOfNamedEntries
        buf.extend_from_slice(&(id_entries.len() as u16).to_le_bytes()); // NumberOfIdEntries
        for &(id, off) in id_entries {
            buf.extend_from_slice(&id.to_le_bytes());
            buf.extend_from_slice(&off.to_le_bytes());
        }
    };

    // Level 1: Root (ID 升序: 3=RT_ICON, 14=RT_GROUP_ICON, 可选 24=RT_MANIFEST)
    debug_assert_eq!(buf.len() as u32, root_dir_off);
    if has_manifest {
        push_dir(
            &mut buf,
            &[
                (RT_ICON, DIR_BIT | rt_icon_dir_off),
                (RT_GROUP_ICON, DIR_BIT | rt_group_dir_off),
                (RT_MANIFEST, DIR_BIT | rt_manifest_dir_off),
            ],
        );
    } else {
        push_dir(
            &mut buf,
            &[
                (RT_ICON, DIR_BIT | rt_icon_dir_off),
                (RT_GROUP_ICON, DIR_BIT | rt_group_dir_off),
            ],
        );
    }

    // Level 2a: RT_ICON -> IDs 1..=N
    debug_assert_eq!(buf.len() as u32, rt_icon_dir_off);
    let icon_l2: Vec<(u32, u32)> = (0..n)
        .map(|i| ((i + 1) as u32, DIR_BIT | (icon_lang_dirs_off + (i as u32) * 24)))
        .collect();
    push_dir(&mut buf, &icon_l2);

    // Level 2b: RT_GROUP_ICON -> ID 1
    debug_assert_eq!(buf.len() as u32, rt_group_dir_off);
    push_dir(&mut buf, &[(1, DIR_BIT | group_lang_dir_off)]);

    // Level 2c (optional): RT_MANIFEST -> ID 1
    if has_manifest {
        debug_assert_eq!(buf.len() as u32, rt_manifest_dir_off);
        push_dir(&mut buf, &[(1, DIR_BIT | manifest_lang_dir_off)]);
    }

    // Level 3a: N * Icon Lang Dir -> Icon Data Entry
    debug_assert_eq!(buf.len() as u32, icon_lang_dirs_off);
    for i in 0..n {
        push_dir(
            &mut buf,
            &[(LANG_EN_US, icon_data_entries_off + (i as u32) * 16)],
        );
    }

    // Level 3b: Group Lang Dir -> Group Data Entry
    debug_assert_eq!(buf.len() as u32, group_lang_dir_off);
    push_dir(&mut buf, &[(LANG_EN_US, group_data_entry_off)]);

    // Level 3c (optional): Manifest Lang Dir -> Manifest Data Entry
    if has_manifest {
        debug_assert_eq!(buf.len() as u32, manifest_lang_dir_off);
        push_dir(&mut buf, &[(LANG_EN_US, manifest_data_entry_off)]);
    }

    // Data Entries (注意: OffsetToData 为相对于映像基址的 RVA！)
    debug_assert_eq!(buf.len() as u32, icon_data_entries_off);
    for (i, f) in frames.iter().enumerate() {
        buf.extend_from_slice(&(rsrc_rva + icon_payload_offs[i]).to_le_bytes());
        buf.extend_from_slice(&(f.payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // CodePage
        buf.extend_from_slice(&0u32.to_le_bytes()); // Reserved
    }
    debug_assert_eq!(buf.len() as u32, group_data_entry_off);
    buf.extend_from_slice(&(rsrc_rva + group_payload_off).to_le_bytes());
    buf.extend_from_slice(&(group_blob.len() as u32).to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());

    if let Some(m) = manifest_payload {
        debug_assert_eq!(buf.len() as u32, manifest_data_entry_off);
        buf.extend_from_slice(&(rsrc_rva + manifest_payload_off).to_le_bytes());
        buf.extend_from_slice(&(m.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
    }

    // Payloads (4 字节对齐)
    for (i, f) in frames.iter().enumerate() {
        while (buf.len() as u32) < icon_payload_offs[i] {
            buf.push(0);
        }
        buf.extend_from_slice(f.payload);
    }
    while (buf.len() as u32) < group_payload_off {
        buf.push(0);
    }
    buf.extend_from_slice(&group_blob);
    if let Some(m) = manifest_payload {
        while (buf.len() as u32) < manifest_payload_off {
            buf.push(0);
        }
        buf.extend_from_slice(m);
    }
    while (buf.len() as u32) < total_size {
        buf.push(0);
    }
    buf
}

/// 纯 Rust 向 Windows PE32 / PE32+ 可执行文件嵌入 `.ico` 图标资源（无需 `rcedit` / Wine）。
pub fn embed_ico_into_pe(pe_bytes: &[u8], ico_bytes: &[u8]) -> Result<Vec<u8>> {
    let frames = parse_ico_frames(ico_bytes)?;
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Err(anyhow!("目标文件不是有效的 Windows PE 可执行文件（缺少 MZ 头）"));
    }
    let pe_off = read_u32_le(pe_bytes, 0x3C)? as usize;
    if pe_bytes.get(pe_off..pe_off + 4) != Some(b"PE\0\0") {
        return Err(anyhow!("目标文件缺少 PE\\0\\0 签名"));
    }

    let coff_off = pe_off + 4;
    let num_sections = read_u16_le(pe_bytes, coff_off + 2)? as usize;
    let opt_size = read_u16_le(pe_bytes, coff_off + 16)? as usize;
    let opt_off = coff_off + 20;
    let magic = read_u16_le(pe_bytes, opt_off)?;
    let dd_rel = match magic {
        0x020B => 112usize, // PE32+ (64-bit)
        0x010B => 96usize,  // PE32 (32-bit)
        _ => return Err(anyhow!("不支持的 PE OptionalHeader magic: 0x{magic:04x}")),
    };
    let section_align = read_u32_le(pe_bytes, opt_off + 32)?;
    let file_align = read_u32_le(pe_bytes, opt_off + 36)?;
    let size_of_headers = read_u32_le(pe_bytes, opt_off + 60)? as usize;
    let num_rva_and_sizes = read_u32_le(pe_bytes, opt_off + dd_rel - 4)?;
    if num_rva_and_sizes <= 2 {
        return Err(anyhow!("PE DataDirectory 缺少 Resource Table 槽位"));
    }
    let rsrc_dd_off = opt_off + dd_rel + 2 * 8;
    let sec_table_off = opt_off + opt_size;

    // 若最后一个节已经是 `.rsrc`，直接原地替换（幂等）；否则追加新的 `.rsrc` 节
    let mut replace_last = false;
    if num_sections > 0 {
        let last_off = sec_table_off + (num_sections - 1) * 40;
        if pe_bytes.get(last_off..last_off + 8) == Some(b".rsrc\0\0\0") {
            replace_last = true;
        }
    }

    let kept_sections = if replace_last {
        num_sections - 1
    } else {
        num_sections
    };
    let target_sec_hdr_off = sec_table_off + kept_sections * 40;
    if target_sec_hdr_off + 40 > size_of_headers {
        return Err(anyhow!(
            "PE 节表头空间不足（需要 {}, SizeOfHeaders={}），无法追加 .rsrc 节",
            target_sec_hdr_off + 40,
            size_of_headers
        ));
    }

    let mut max_va_end = size_of_headers as u32;
    let mut max_raw_end = size_of_headers as u32;
    for i in 0..kept_sections {
        let sh = sec_table_off + i * 40;
        let vsize = read_u32_le(pe_bytes, sh + 8)?;
        let vaddr = read_u32_le(pe_bytes, sh + 12)?;
        let raw_size = read_u32_le(pe_bytes, sh + 16)?;
        let raw_ptr = read_u32_le(pe_bytes, sh + 20)?;
        let va_span = vsize.max(raw_size);
        max_va_end = max_va_end.max(vaddr.saturating_add(va_span));
        if raw_ptr > 0 {
            max_raw_end = max_raw_end.max(raw_ptr.saturating_add(raw_size));
        }
    }

    let rsrc_rva = align_up(max_va_end, section_align);
    let base_file_len = if replace_last {
        max_raw_end as usize
    } else {
        pe_bytes.len().max(max_raw_end as usize)
    };
    let rsrc_raw_off = align_up(base_file_len as u32, file_align);

    let existing_manifest = extract_existing_rt_manifest(pe_bytes);
    let mut rsrc_blob = build_rsrc_section_bytes(rsrc_rva, &frames, existing_manifest.as_deref());
    let rsrc_vsize = rsrc_blob.len() as u32;
    let rsrc_raw_size = align_up(rsrc_vsize, file_align);
    rsrc_blob.resize(rsrc_raw_size as usize, 0);

    let mut out = if replace_last {
        pe_bytes[..base_file_len.min(pe_bytes.len())].to_vec()
    } else {
        pe_bytes.to_vec()
    };
    out.resize(rsrc_raw_off as usize, 0);
    out.extend_from_slice(&rsrc_blob);

    // 写入 `.rsrc` 节表头（40 字节）
    let mut sec_hdr = [0u8; 40];
    sec_hdr[0..8].copy_from_slice(b".rsrc\0\0\0");
    sec_hdr[8..12].copy_from_slice(&rsrc_vsize.to_le_bytes());
    sec_hdr[12..16].copy_from_slice(&rsrc_rva.to_le_bytes());
    sec_hdr[16..20].copy_from_slice(&rsrc_raw_size.to_le_bytes());
    sec_hdr[20..24].copy_from_slice(&rsrc_raw_off.to_le_bytes());
    // IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
    sec_hdr[36..40].copy_from_slice(&0x4000_0040u32.to_le_bytes());
    out[target_sec_hdr_off..target_sec_hdr_off + 40].copy_from_slice(&sec_hdr);

    // 更新 NumberOfSections / SizeOfImage / CheckSum / DataDirectory[2]
    let final_sections = (kept_sections + 1) as u16;
    write_u16_le(&mut out, coff_off + 2, final_sections);
    let new_size_of_image = align_up(rsrc_rva + rsrc_vsize, section_align);
    write_u32_le(&mut out, opt_off + 56, new_size_of_image);
    write_u32_le(&mut out, opt_off + 64, 0); // CheckSum 置零
    write_u32_le(&mut out, rsrc_dd_off, rsrc_rva);
    write_u32_le(&mut out, rsrc_dd_off + 4, rsrc_vsize);

    Ok(out)
}

/// 就地为磁盘上的 Windows `.exe` 注入项目图标。
pub fn embed_project_icon_into_exe(
    project_dir: &Path,
    meta: &ProjectMeta,
    exe_path: &Path,
) -> Result<bool> {
    let Some(ico_bytes) = resolve_project_ico_bytes(project_dir, meta)? else {
        return Ok(false);
    };
    let pe_bytes = fs::read(exe_path)?;
    // 测试占位脚本并非真实 PE 时友好跳过，不破坏单测
    if pe_bytes.len() < 0x40 || &pe_bytes[0..2] != b"MZ" {
        return Ok(false);
    }
    let patched = embed_ico_into_pe(&pe_bytes, &ico_bytes)?;
    fs::write(exe_path, patched)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_minimal_pe64() -> Vec<u8> {
        let mut pe = vec![0u8; 0x600];
        pe[0..2].copy_from_slice(b"MZ");
        write_u32_le(&mut pe, 0x3C, 0x80);
        let pe_off = 0x80;
        pe[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");
        let coff = pe_off + 4;
        write_u16_le(&mut pe, coff, 0x8664); // AMD64
        write_u16_le(&mut pe, coff + 2, 1); // NumberOfSections = 1
        write_u16_le(&mut pe, coff + 16, 240); // SizeOfOptionalHeader (PE32+)
        let opt = coff + 20;
        write_u16_le(&mut pe, opt, 0x020B); // PE32+
        write_u32_le(&mut pe, opt + 32, 0x1000); // SectionAlignment
        write_u32_le(&mut pe, opt + 36, 0x200); // FileAlignment
        write_u32_le(&mut pe, opt + 56, 0x2000); // SizeOfImage
        write_u32_le(&mut pe, opt + 60, 0x400); // SizeOfHeaders
        write_u32_le(&mut pe, opt + 108, 16); // NumberOfRvaAndSizes
        // Section 0: .text
        let sec0 = opt + 240;
        pe[sec0..sec0 + 8].copy_from_slice(b".text\0\0\0");
        write_u32_le(&mut pe, sec0 + 8, 0x100);
        write_u32_le(&mut pe, sec0 + 12, 0x1000);
        write_u32_le(&mut pe, sec0 + 16, 0x200);
        write_u32_le(&mut pe, sec0 + 20, 0x400);
        write_u32_le(&mut pe, sec0 + 36, 0x6000_0020);
        pe
    }

    #[test]
    fn encode_ico_icns_and_embed_into_pe64_roundtrip() {
        let tmp = std::env::temp_dir().join(format!("saki_icon_embed_{}.png", std::process::id()));
        let mut img = image::RgbaImage::new(128, 128);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 2) as u8, (y * 2) as u8, 220, 255]);
        }
        img.save(&tmp).unwrap();

        let icns = encode_image_to_icns(&tmp).unwrap();
        assert_eq!(&icns[0..4], b"icns");
        assert_eq!(u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize, icns.len());

        let ico = encode_image_to_ico(&tmp).unwrap();
        let frames = parse_ico_frames(&ico).unwrap();
        assert_eq!(frames.len(), 7);
        assert!(frames[0].payload.starts_with(b"\x89PNG"));

        let pe = make_minimal_pe64();
        let patched = embed_ico_into_pe(&pe, &ico).unwrap();
        // 二次嵌入应幂等替换最后 `.rsrc` 节而不无限增长
        let patched2 = embed_ico_into_pe(&patched, &ico).unwrap();
        assert_eq!(patched.len(), patched2.len());

        // 校验 PE Header 节数、Resource DataDirectory 与 `.rsrc` 内容
        let pe_off = read_u32_le(&patched, 0x3C).unwrap() as usize;
        let coff = pe_off + 4;
        assert_eq!(read_u16_le(&patched, coff + 2).unwrap(), 2);
        let opt = coff + 20;
        let rsrc_rva = read_u32_le(&patched, opt + 112 + 16).unwrap();
        let rsrc_size = read_u32_le(&patched, opt + 112 + 20).unwrap();
        assert_eq!(rsrc_rva, 0x2000);
        assert!(rsrc_size > 100);
        let sec1 = opt + 240 + 40;
        assert_eq!(&patched[sec1..sec1 + 8], b".rsrc\0\0\0");
        let raw_off = read_u32_le(&patched, sec1 + 20).unwrap() as usize;
        // Root Dir 应有 2 个 ID 项：3 (RT_ICON) 与 14 (RT_GROUP_ICON)
        assert_eq!(read_u16_le(&patched, raw_off + 14).unwrap(), 2);
        assert_eq!(read_u32_le(&patched, raw_off + 16).unwrap(), 3);
        assert_eq!(read_u32_le(&patched, raw_off + 24).unwrap(), 14);

        // 校验带 RT_MANIFEST 的 PE 经 embed_ico_into_pe 后能无损保留清单
        let manifest_xml = br#"<?xml version="1.0" encoding="UTF-8"?><assembly><dpiAwareness>PerMonitorV2</dpiAwareness></assembly>"#;
        let rsrc_with_manifest = build_rsrc_section_bytes(0x2000, &frames, Some(manifest_xml));
        let mut pe_with_manifest = make_minimal_pe64();
        let raw_off_m = 0x600u32;
        let vsize_m = rsrc_with_manifest.len() as u32;
        let raw_size_m = align_up(vsize_m, 0x200);
        let mut padded_m = rsrc_with_manifest;
        padded_m.resize(raw_size_m as usize, 0);
        pe_with_manifest.extend_from_slice(&padded_m);
        let sec1_m = 0x80 + 4 + 20 + 240 + 40;
        pe_with_manifest[sec1_m..sec1_m + 8].copy_from_slice(b".rsrc\0\0\0");
        write_u32_le(&mut pe_with_manifest, sec1_m + 8, vsize_m);
        write_u32_le(&mut pe_with_manifest, sec1_m + 12, 0x2000);
        write_u32_le(&mut pe_with_manifest, sec1_m + 16, raw_size_m);
        write_u32_le(&mut pe_with_manifest, sec1_m + 20, raw_off_m);
        write_u32_le(&mut pe_with_manifest, sec1_m + 36, 0x4000_0040);
        write_u16_le(&mut pe_with_manifest, 0x80 + 4 + 2, 2);
        write_u32_le(&mut pe_with_manifest, 0x80 + 4 + 20 + 56, align_up(0x2000 + vsize_m, 0x1000));
        write_u32_le(&mut pe_with_manifest, 0x80 + 4 + 20 + 112 + 16, 0x2000);
        write_u32_le(&mut pe_with_manifest, 0x80 + 4 + 20 + 112 + 20, vsize_m);

        let patched_m = embed_ico_into_pe(&pe_with_manifest, &ico).unwrap();
        assert_eq!(
            extract_existing_rt_manifest(&patched_m).as_deref(),
            Some(manifest_xml.as_slice())
        );

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn project_icon_is_resolved_for_cross_platform_and_macos() {
        let project_dir = std::env::temp_dir().join(format!(
            "saki_cli_icon_resolve_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&project_dir);
        fs::create_dir_all(&project_dir).unwrap();
        let expected = project_dir.join("icon.png");
        let img_in = image::RgbaImage::from_pixel(1024, 1024, image::Rgba([64, 128, 220, 255]));
        img_in.save(&expected).unwrap();

        let meta = ProjectMeta::load_or_default(&project_dir);
        assert_eq!(find_project_icon_image(&project_dir, &meta).as_deref(), Some(expected.as_path()));
        assert_eq!(find_macos_icon_image(&project_dir, &meta).as_deref(), Some(expected.as_path()));

        let png = load_project_icon_png(&project_dir, &meta, None)
            .expect("load_project_icon_png")
            .expect("project icon png bytes");
        let img = image::load_from_memory(&png).expect("decode project icon");
        assert_eq!(img.width(), 1024);
        assert_eq!(img.height(), 1024);

        let _ = fs::remove_dir_all(&project_dir);
    }
}
