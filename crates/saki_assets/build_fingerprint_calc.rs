// 共享编译期引擎源码指纹计算脚本（零外部依赖，供叶 crate 的 build.rs 通过 `include!` 复用）。
//
// 计算 64-bit FNV-1a 摘要（16 位小写十六进制）：
// - 输入集合：
//   1. 仓库根 `Cargo.toml`、`Cargo.lock`；
//   2. `crates/` 下除 `saki_code_editor` 外所有子目录中的 `*.rs` 和 `Cargo.toml`；
//   3. `bins/saki_runtime/` 下的 `*.rs` 和 `Cargo.toml`；
//   4. `crates/saki_assets/build_fingerprint_calc.rs` 自身。
// - 刻意排除：`bins/saki_launcher/`、`crates/saki_code_editor/`、`launcher_ui_src/`、`scripts/`、文档及 `target/` 等，
//   避免 `package_macos_app.sh` 烘焙 `generated_ui.rs` 导致跨平台运行时模板误失效。
// - 跨平台一致：统一 `/` 相对路径按字典序排序，读取文件内容时剔除 `\r`（统一 LF）。

#[allow(dead_code)]
mod saki_build_fingerprint_calc {
    use std::collections::{BTreeMap, BTreeSet};
    use std::env;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const FNV1A_64_PRIME: u64 = 0x00000100000001b3;

    pub fn emit() {
        let workspace_root = find_workspace_root();
        let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut watched_dirs: BTreeSet<PathBuf> = BTreeSet::new();

        // 1. 仓库根 Cargo.toml / Cargo.lock
        for root_file in ["Cargo.toml", "Cargo.lock"] {
            let path = workspace_root.join(root_file);
            if path.is_file() {
                insert_file(&workspace_root, &path, &mut files);
            }
        }

        // 2. crates/ 下除 saki_code_editor 外所有子目录的 *.rs 和 Cargo.toml
        let crates_dir = workspace_root.join("crates");
        if crates_dir.is_dir() {
            watched_dirs.insert(crates_dir.clone());
            if let Ok(rd) = fs::read_dir(&crates_dir) {
                let mut subdirs: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect();
                subdirs.sort();
                for sub in subdirs {
                    let Some(name) = sub.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if name.starts_with('.') || name == "saki_code_editor" {
                        continue;
                    }
                    collect_rust_and_manifest_files(
                        &workspace_root,
                        &sub,
                        &mut files,
                        &mut watched_dirs,
                    );
                }
            }
        }

        // 3. bins/saki_runtime/ 下的 *.rs 和 Cargo.toml
        let runtime_dir = workspace_root.join("bins/saki_runtime");
        if runtime_dir.is_dir() {
            collect_rust_and_manifest_files(
                &workspace_root,
                &runtime_dir,
                &mut files,
                &mut watched_dirs,
            );
        }

        // 4. crates/saki_assets/build_fingerprint_calc.rs 自身（确保始终纳入）
        let self_script = workspace_root.join("crates/saki_assets/build_fingerprint_calc.rs");
        if self_script.is_file() {
            insert_file(&workspace_root, &self_script, &mut files);
        }

        // 计算 64-bit FNV-1a 摘要
        let mut hash = FNV1A_64_OFFSET_BASIS;
        for (rel, path) in &files {
            fnv1a_update(&mut hash, rel.as_bytes());
            fnv1a_update(&mut hash, &[0u8]);
            if let Ok(bytes) = fs::read(path) {
                for &b in &bytes {
                    if b != b'\r' {
                        hash ^= u64::from(b);
                        hash = hash.wrapping_mul(FNV1A_64_PRIME);
                    }
                }
            }
            fnv1a_update(&mut hash, &[0xffu8]);
        }

        let src_hash = format!("{hash:016x}");
        let git_rev = detect_git_rev(&workspace_root);

        // 输出精确 cargo:rerun-if-changed
        for dir in &watched_dirs {
            println!("cargo:rerun-if-changed={}", dir.display());
        }
        for path in files.values() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
        emit_git_rerun_hints(&workspace_root);

        println!("cargo:rustc-env=SAKI_ENGINE_SRC_HASH={src_hash}");
        println!("cargo:rustc-env=SAKI_ENGINE_GIT_REV={git_rev}");
    }

    fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *hash ^= u64::from(b);
            *hash = hash.wrapping_mul(FNV1A_64_PRIME);
        }
    }

    fn find_workspace_root() -> PathBuf {
        let manifest_dir = env::var("CARGO_MANIFEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        for ancestor in manifest_dir.ancestors() {
            if ancestor
                .join("crates/saki_assets/build_fingerprint_calc.rs")
                .is_file()
                && ancestor.join("Cargo.toml").is_file()
            {
                return ancestor.to_path_buf();
            }
        }
        manifest_dir
    }

    fn insert_file(workspace_root: &Path, path: &Path, files: &mut BTreeMap<String, PathBuf>) {
        let rel = path
            .strip_prefix(workspace_root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        files.entry(rel).or_insert_with(|| path.to_path_buf());
    }

    fn collect_rust_and_manifest_files(
        workspace_root: &Path,
        dir: &Path,
        files: &mut BTreeMap<String, PathBuf>,
        watched_dirs: &mut BTreeSet<PathBuf>,
    ) {
        watched_dirs.insert(dir.to_path_buf());
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if path.is_dir() {
                if matches!(name, "target" | "pkg" | "node_modules" | "dist") {
                    continue;
                }
                collect_rust_and_manifest_files(workspace_root, &path, files, watched_dirs);
            } else if path.is_file() {
                let is_target_file = name == "Cargo.toml"
                    || path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"));
                if is_target_file {
                    insert_file(workspace_root, &path, files);
                }
            }
        }
    }

    fn resolve_git_dir(workspace_root: &Path) -> Option<PathBuf> {
        let dot_git = workspace_root.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            if let Ok(raw) = fs::read_to_string(&dot_git) {
                if let Some(rest) = raw.trim().strip_prefix("gitdir:") {
                    let p = PathBuf::from(rest.trim());
                    return Some(if p.is_absolute() {
                        p
                    } else {
                        workspace_root.join(p)
                    });
                }
            }
        }
        None
    }

    fn emit_git_rerun_hints(workspace_root: &Path) {
        let Some(git_dir) = resolve_git_dir(workspace_root) else {
            return;
        };
        let head_path = git_dir.join("HEAD");
        if head_path.is_file() {
            println!("cargo:rerun-if-changed={}", head_path.display());
            if let Ok(head_content) = fs::read_to_string(&head_path) {
                if let Some(ref_rel) = head_content.trim().strip_prefix("ref:") {
                    let ref_path = git_dir.join(ref_rel.trim());
                    if ref_path.is_file() {
                        println!("cargo:rerun-if-changed={}", ref_path.display());
                    }
                }
            }
        }
        let packed_refs = git_dir.join("packed-refs");
        if packed_refs.is_file() {
            println!("cargo:rerun-if-changed={}", packed_refs.display());
        }
    }

    fn detect_git_rev(workspace_root: &Path) -> String {
        let rev_out = match Command::new("git")
            .arg("-C")
            .arg(workspace_root)
            .args(["rev-parse", "--short=12", "HEAD"])
            .output()
        {
            Ok(out) if out.status.success() => out,
            _ => return "nogit".to_string(),
        };
        let short_sha = String::from_utf8_lossy(&rev_out.stdout).trim().to_string();
        if short_sha.is_empty() {
            return "nogit".to_string();
        }
        let is_dirty = Command::new("git")
            .arg("-C")
            .arg(workspace_root)
            .args(["status", "--porcelain", "--untracked-files=no"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| !o.stdout.iter().all(|b| b.is_ascii_whitespace()));
        if is_dirty {
            format!("{short_sha}-dirty")
        } else {
            short_sha
        }
    }
}

fn emit_saki_engine_build_fingerprint() {
    saki_build_fingerprint_calc::emit();
}
