//! SakiEngine2 HTML+CSS 受控编译器、实时热更新预览服务器、无头 Chrome 2x 烘焙器与 Rust 绑定生成器。

#[cfg(not(target_arch = "wasm32"))]
pub mod baker;
#[cfg(not(target_arch = "wasm32"))]
pub mod checker;
#[cfg(not(target_arch = "wasm32"))]
pub mod codegen;
#[cfg(not(target_arch = "wasm32"))]
pub mod dev_server;
pub mod manifest;
#[cfg(not(target_arch = "wasm32"))]
pub mod spec_doc;

#[cfg(not(target_arch = "wasm32"))]
pub use baker::{
    BakeOptions, bake_ui, find_chrome_binary, has_missing_baked_skins, parse_css_color,
    terminate_active_bake_children,
};
#[cfg(not(target_arch = "wasm32"))]
pub use checker::{CheckReport, Diagnostic, Severity, ui_check};
#[cfg(not(target_arch = "wasm32"))]
pub use codegen::generate_rust_bindings;
#[cfg(not(target_arch = "wasm32"))]
pub use dev_server::{DevServerStatus, UiDevServerHandle};
pub use manifest::{
    BakedSkinSpec, CompiledNode, CompiledScreen, FontAsset, NodeBinding, NodeVisualStyle,
    SAKI_UI_IR_MAGIC, UI_MANIFEST_COMPACT_FILE, UI_MANIFEST_CURRENT_VERSION,
    UI_MANIFEST_LEGACY_JSON_FILE, UiManifest, decode_manifest_bytes, encode_manifest_compact,
    is_compact_manifest_bytes,
};
#[cfg(not(target_arch = "wasm32"))]
pub use manifest::{find_manifest_path_in_dir, load_manifest_from_dir, write_manifest_to_dir};
#[cfg(not(target_arch = "wasm32"))]
pub use spec_doc::{build_ai_handoff_prompt, generate_ui_authoring_spec};

/// 从本地 UI 预览/烘焙 HTTP 请求路径剥离 `/ui/`、`/assets/` 或 `/Assets/`（大小写不敏感）前缀，
/// 返回规范化的逻辑相对路径。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn strip_ui_http_asset_prefix(url_path: &str) -> String {
    let trimmed = url_path.trim();
    let lower = trimmed.to_ascii_lowercase();
    let rel = if lower.starts_with("/ui/") {
        &trimmed[4..]
    } else if lower.starts_with("/assets/") {
        &trimmed[8..]
    } else {
        trimmed.trim_start_matches('/')
    };
    saki_assets::normalize_logical_asset_path(rel)
}

/// 统一静态资源磁盘查找规则（`ui-dev` 与 `bake-ui` 严格共用同一套候选表，补齐 `Assets/` 与 `web_overlay/`）。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn resolve_ui_static_file(
    ui_root: &std::path::Path,
    extra_roots: &[std::path::PathBuf],
    rel: &str,
) -> Option<std::path::PathBuf> {
    let norm = saki_assets::normalize_logical_asset_path(rel);
    if norm.is_empty() || norm.split('/').any(|seg| seg == "..") {
        return None;
    }
    let candidates = saki_assets::expand_asset_path_candidates(&norm, &["web_overlay"]);
    for cand in &candidates {
        let p = ui_root.join(cand);
        if p.is_file() {
            return Some(p);
        }
    }
    for er in extra_roots {
        for cand in &candidates {
            let p = er.join(cand);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_check_rejects_script_and_keyframes_and_accepts_valid_html() {
        let dir = std::env::temp_dir().join("saki_ui_compiler_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. 合法页面应 0 错误通过
        std::fs::write(
            dir.join("screens.saki.html"),
            r#"<section data-saki-screen="main_menu" data-saki-particles="dust">
                 <h1 data-saki-bind="game.title">示例作品</h1>
                 <button data-saki-action="start_game" data-saki-widget="button">开始</button>
               </section>"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("style.css"),
            ".btn { color: #ffffff; background: rgba(20,20,30,0.8); }",
        )
        .unwrap();

        let ok_rep = ui_check(&dir).unwrap();
        assert!(ok_rep.ok, "unexpected errors: {:?}", ok_rep.diagnostics);
        assert_eq!(ok_rep.screens, vec!["main_menu"]);

        // 2. 写入禁止的 <script> 和 @keyframes 必须报错拦截
        std::fs::write(
            dir.join("bad.saki.html"),
            r#"<div data-saki-screen="dialogue" onclick="alert(1)"><script>evil()</script></div>"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("bad.css"),
            "@keyframes spin { from { opacity: 0; } to { opacity: 1; } }",
        )
        .unwrap();

        let bad_rep = ui_check(&dir).unwrap();
        assert!(!bad_rep.ok);
        assert!(bad_rep.error_count() >= 3);

        // 3. 自动生成 AI 规范文档
        let spec = generate_ui_authoring_spec(&dir, "测试项目", "http://127.0.0.1:4318").unwrap();
        assert!(spec.is_file());
        let txt = std::fs::read_to_string(&spec).unwrap();
        assert!(txt.contains("data-saki-action"));
        assert!(txt.contains("http://127.0.0.1:4318"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_dev_server_live_check_and_error_overlay() {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let dir = std::env::temp_dir().join("saki_ui_dev_live_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("screens.saki.html"),
            r#"<section data-saki-screen="main_menu"><h1 data-saki-bind="game.title">测试标题</h1></section>"#,
        )
        .unwrap();

        let mut handle = UiDevServerHandle::start("LiveTest", dir.clone(), vec![], 0).unwrap();
        assert!(handle.spec_path.is_file());
        let port = handle.port;

        let http_get = |path: &str| -> String {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).unwrap();
            let mut out = String::new();
            s.read_to_string(&mut out).unwrap();
            out
        };

        // 合法页面应返回 PASS 预览沙盒
        let body_ok = http_get("/");
        assert!(body_ok.contains("PASS · 0 errors"), "unexpected body: {}", &body_ok[..body_ok.len().min(400)]);

        // 实时写入非法 <script>，端口应立刻返回红屏编译器报错页（E1001）
        std::fs::write(
            dir.join("screens.saki.html"),
            r#"<section data-saki-screen="main_menu"><script>bad()</script></section>"#,
        )
        .unwrap();
        let body_err = http_get("/");
        assert!(body_err.contains("E1001") && body_err.contains("UI 编译校验未通过"));

        // 修正后立即恢复 PASS
        std::fs::write(
            dir.join("screens.saki.html"),
            r#"<section data-saki-screen="main_menu"><button data-saki-action="start_game">开始</button></section>"#,
        )
        .unwrap();
        let body_fixed = http_get("/");
        assert!(body_fixed.contains("PASS · 0 errors"));

        handle.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_dev_and_baker_share_identical_static_asset_resolution_across_assets_and_web_overlay() {
        let dir = std::env::temp_dir().join("saki_ui_compiler_static_resolve_test");
        let _ = std::fs::remove_dir_all(&dir);
        let ui_root = dir.join("ui");
        let extra_upper = dir.join("game_upper");
        let extra_lower = dir.join("game_lower");
        std::fs::create_dir_all(&ui_root).unwrap();
        std::fs::create_dir_all(extra_upper.join("Assets/gui")).unwrap();
        std::fs::create_dir_all(extra_lower.join("assets/gui")).unwrap();
        std::fs::create_dir_all(extra_upper.join("Assets/web_overlay/icons")).unwrap();
        std::fs::create_dir_all(extra_lower.join("web_overlay/icons")).unwrap();

        let f_upper = extra_upper.join("Assets/gui/upper.png");
        let f_lower = extra_lower.join("assets/gui/lower.png");
        let f_web_upper = extra_upper.join("Assets/web_overlay/icons/star.png");
        let f_web_plain = extra_lower.join("web_overlay/icons/moon.png");
        std::fs::write(&f_upper, b"u").unwrap();
        std::fs::write(&f_lower, b"l").unwrap();
        std::fs::write(&f_web_upper, b"wu").unwrap();
        std::fs::write(&f_web_plain, b"wp").unwrap();

        assert_eq!(strip_ui_http_asset_prefix("/Assets/gui/upper.png"), "gui/upper.png");
        assert_eq!(strip_ui_http_asset_prefix("/assets/gui/lower.png"), "gui/lower.png");
        assert_eq!(strip_ui_http_asset_prefix("/ui/style.css"), "style.css");

        let extras = vec![extra_upper.clone(), extra_lower.clone()];
        assert_eq!(
            resolve_ui_static_file(&ui_root, &extras, "gui/upper.png")
                .and_then(|p| p.canonicalize().ok()),
            f_upper.canonicalize().ok()
        );
        assert_eq!(
            resolve_ui_static_file(&ui_root, &extras, "gui/lower.png")
                .and_then(|p| p.canonicalize().ok()),
            f_lower.canonicalize().ok()
        );
        assert_eq!(
            resolve_ui_static_file(&ui_root, &extras, "icons/star.png")
                .and_then(|p| p.canonicalize().ok()),
            f_web_upper.canonicalize().ok()
        );
        assert_eq!(
            resolve_ui_static_file(&ui_root, &extras, "icons/moon.png")
                .and_then(|p| p.canonicalize().ok()),
            f_web_plain.canonicalize().ok()
        );
        // 路径穿越必须被拒绝
        assert_eq!(resolve_ui_static_file(&ui_root, &extras, "../secret.txt"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
