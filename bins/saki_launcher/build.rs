use std::env;
use std::fs;
use std::path::{Path, PathBuf};

const ENV_VARS: &[&str] = &[
    "SAKI_BRAND_NAME",
    "SAKI_BRAND_STUDIO_NAME",
    "SAKI_BRAND_BUNDLE_ID",
    "SAKI_BRAND_VERSION",
    "SAKI_BRAND_ABOUT",
    "SAKI_BRAND_ICON",
];

fn read_non_empty_env(key: &str) -> Option<String> {
    env::var(key).ok().and_then(|raw| {
        let cleaned = raw.replace(['\r', '\n'], " ");
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

fn resolve_icon_path(manifest_dir: &Path, workspace_root: &Path) -> PathBuf {
    if let Some(raw) = read_non_empty_env("SAKI_BRAND_ICON") {
        let req = PathBuf::from(&raw);
        let resolved = if req.is_absolute() {
            req
        } else {
            let ws_cand = workspace_root.join(&req);
            if ws_cand.is_file() {
                ws_cand
            } else {
                let mf_cand = manifest_dir.join(&req);
                if mf_cand.is_file() {
                    mf_cand
                } else {
                    ws_cand
                }
            }
        };
        if !resolved.is_file() {
            panic!(
                "SAKI_BRAND_ICON 指向的图标文件不存在: {} (原始值: {})",
                resolved.display(),
                raw
            );
        }
        let is_png_ext = resolved
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("png"));
        if !is_png_ext {
            panic!(
                "SAKI_BRAND_ICON 必须指向 .png 文件: {}",
                resolved.display()
            );
        }
        resolved
    } else {
        let default_icon = manifest_dir.join("../../launcher_ui_src/icon.png");
        if !default_icon.is_file() {
            panic!(
                "默认启动器图标不存在: {}",
                default_icon.display()
            );
        }
        default_icon
    }
}

fn main() {
    for key in ENV_VARS {
        println!("cargo:rerun-if-env-changed={key}");
    }

    let manifest_dir = PathBuf::from(
        env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let workspace_root = manifest_dir
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| manifest_dir.join("../.."));

    let icon_path = resolve_icon_path(&manifest_dir, &workspace_root);
    let icon_path = icon_path.canonicalize().unwrap_or(icon_path);
    println!("cargo:rerun-if-changed={}", icon_path.display());

    let icon_bytes = fs::read(&icon_path).unwrap_or_else(|e| {
        panic!("读取品牌图标失败 ({}): {e}", icon_path.display());
    });
    if !icon_bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        panic!(
            "品牌图标不是有效的 PNG 文件: {}",
            icon_path.display()
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"));
    let dst_icon = out_dir.join("brand_icon.png");
    let need_write = fs::read(&dst_icon).ok().as_deref() != Some(icon_bytes.as_slice());
    if need_write {
        fs::write(&dst_icon, &icon_bytes).unwrap_or_else(|e| {
            panic!("写出 OUT_DIR/brand_icon.png 失败 ({}): {e}", dst_icon.display());
        });
    }

    let brand_name = read_non_empty_env("SAKI_BRAND_NAME").unwrap_or_else(|| "SakiEngine2".into());
    let studio_name = read_non_empty_env("SAKI_BRAND_STUDIO_NAME")
        .unwrap_or_else(|| format!("{brand_name} Studio"));
    let bundle_id = read_non_empty_env("SAKI_BRAND_BUNDLE_ID")
        .unwrap_or_else(|| "com.aimessoft.sakiengine2".into());
    let brand_version = read_non_empty_env("SAKI_BRAND_VERSION")
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".into()));
    let brand_about = read_non_empty_env("SAKI_BRAND_ABOUT").unwrap_or_default();

    println!("cargo:rustc-env=SAKI_RESOLVED_BRAND_NAME={brand_name}");
    println!("cargo:rustc-env=SAKI_RESOLVED_BRAND_STUDIO_NAME={studio_name}");
    println!("cargo:rustc-env=SAKI_RESOLVED_BRAND_BUNDLE_ID={bundle_id}");
    println!("cargo:rustc-env=SAKI_RESOLVED_BRAND_VERSION={brand_version}");
    println!("cargo:rustc-env=SAKI_RESOLVED_BRAND_ABOUT={brand_about}");
}
