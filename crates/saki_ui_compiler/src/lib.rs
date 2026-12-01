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
pub use baker::{BakeOptions, bake_ui, find_chrome_binary, parse_css_color};
#[cfg(not(target_arch = "wasm32"))]
pub use checker::{CheckReport, Diagnostic, Severity, ui_check};
#[cfg(not(target_arch = "wasm32"))]
pub use codegen::generate_rust_bindings;
#[cfg(not(target_arch = "wasm32"))]
pub use dev_server::{DevServerStatus, UiDevServerHandle};
pub use manifest::{
    BakedSkinSpec, CompiledNode, CompiledScreen, FontAsset, NodeBinding, NodeVisualStyle,
    SAKI_UI_IR_MAGIC, UI_MANIFEST_COMPACT_FILE, UI_MANIFEST_LEGACY_JSON_FILE, UiManifest,
    decode_manifest_bytes, encode_manifest_compact, is_compact_manifest_bytes,
};
#[cfg(not(target_arch = "wasm32"))]
pub use manifest::{find_manifest_path_in_dir, load_manifest_from_dir, write_manifest_to_dir};
#[cfg(not(target_arch = "wasm32"))]
pub use spec_doc::{build_ai_handoff_prompt, generate_ui_authoring_spec};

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
}
