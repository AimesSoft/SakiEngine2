//! 编译期白标品牌配置（由 `build.rs` 注入，默认回退为 SakiEngine2）。

pub const BRAND_NAME: &str = env!("SAKI_RESOLVED_BRAND_NAME");
pub const STUDIO_NAME: &str = env!("SAKI_RESOLVED_BRAND_STUDIO_NAME");
pub const BUNDLE_ID: &str = env!("SAKI_RESOLVED_BRAND_BUNDLE_ID");
pub const BRAND_VERSION: &str = env!("SAKI_RESOLVED_BRAND_VERSION");
pub const ABOUT_TEXT: &str = env!("SAKI_RESOLVED_BRAND_ABOUT");

pub const LAUNCHER_ICON_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/brand_icon.png"));

pub fn app_bundle_filename() -> String {
    format!("{BRAND_NAME}.app")
}

pub fn about_display_text() -> String {
    let trimmed = ABOUT_TEXT.trim();
    if !trimmed.is_empty() {
        trimmed.to_string()
    } else {
        format!("{BRAND_NAME} {BRAND_VERSION}")
    }
}
