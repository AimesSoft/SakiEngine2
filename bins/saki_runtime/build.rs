include!("../../crates/saki_assets/build_fingerprint_calc.rs");

fn main() {
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_NAME");
    println!("cargo:rerun-if-env-changed=SAKI_BRAND_BUNDLE_ID");
    emit_saki_engine_build_fingerprint();
    embed_windows_dpi_manifest();
}

/// 在 Windows 目标上为 `saki_runtime.exe` 嵌入 `PerMonitorV2` DPI 清单。
/// - MSVC：通过 `/MANIFEST:EMBED` + `/MANIFESTINPUT:...` 由链接器合并嵌入（仅作用于 bin 目标，避免重复清单冲突）；
/// - GNU (MinGW)：使用 `windres` 将 `RT_MANIFEST (24)` 编译为 COFF 资源对象并链接至 bin 目标；
/// - 非 Windows（macOS / Linux / wasm32）：完全跳过，零开销。
fn embed_windows_dpi_manifest() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    let manifest_dir = std::path::PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo"),
    );
    let manifest_path = manifest_dir.join("saki_runtime.manifest");
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    if !manifest_path.is_file() {
        println!(
            "cargo:warning=未找到 Windows DPI manifest: {}",
            manifest_path.display()
        );
        return;
    }

    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
        return;
    }

    if target_env == "gnu" {
        let out_dir = std::path::PathBuf::from(
            std::env::var("OUT_DIR").expect("OUT_DIR must be set by Cargo"),
        );
        let rc_path = out_dir.join("saki_runtime_dpi_manifest.rc");
        let obj_path = out_dir.join("saki_runtime_dpi_manifest.o");

        // `.rc` 中统一使用正斜杠并转义双引号，确保 macOS/Linux 交叉编译与 Windows 原生 MinGW 均可解析
        let escaped_manifest = manifest_path
            .to_string_lossy()
            .replace('\\', "/")
            .replace('"', "\"\"");
        let rc_content = format!("1 24 \"{escaped_manifest}\"\n");
        if std::fs::read_to_string(&rc_path).ok().as_deref() != Some(rc_content.as_str()) {
            if let Err(e) = std::fs::write(&rc_path, &rc_content) {
                println!("cargo:warning=写出 Windows DPI manifest .rc 失败: {e}");
                return;
            }
        }

        let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
        let (prefixed_windres, coff_target) = match target_arch.as_str() {
            "x86_64" => ("x86_64-w64-mingw32-windres", "pe-x86-64"),
            "x86" => ("i686-w64-mingw32-windres", "pe-i386"),
            "aarch64" => ("aarch64-w64-mingw32-windres", "pe-arm64"),
            _ => ("windres", "pe-x86-64"),
        };

        let mut compiled = false;
        for tool in [prefixed_windres, "windres"] {
            let status = std::process::Command::new(tool)
                .arg("-i")
                .arg(&rc_path)
                .arg("-o")
                .arg(&obj_path)
                .arg("-O")
                .arg("coff")
                .arg("--target")
                .arg(coff_target)
                .status();
            if matches!(status, Ok(s) if s.success()) {
                compiled = true;
                break;
            }
        }

        if compiled && obj_path.is_file() {
            println!("cargo:rustc-link-arg-bins={}", obj_path.display());
        } else {
            println!(
                "cargo:warning=未找到可用的 MinGW windres ({prefixed_windres})，跳过嵌入 saki_runtime.manifest"
            );
        }
    }
}
