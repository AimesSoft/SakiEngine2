//! SakiEngine2 启动器（Hub 项目中心 + Studio 创作工作台）主题与深浅色模式系统。
//!
//! 支持：
//! - 外观模式：`System`（跟随系统）、`Light`（浅色）、`Dark`（深色）；
//! - 两套设计主题：
//!   1. `Classic`（经典）：暖纸 + 矿物青浅色版 / 深暖墨石纸 + 矿物青深色版；
//!   2. `Misarin`（黑白灰）：极简纯中性黑白灰设计语言（零彩色 chrome，高对比反色激活态，1px 硬切线）；
//! - 跨平台用户配置持久化（`launcher_prefs.json`）；
//! - 面向 `NativeUiRuntime` 的精准上下文分离色表重映射（`CustomColorRemap`），以及自绘面板调色板生成。

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use saki_ui_native::CustomColorRemap;
use serde::{Deserialize, Serialize};

use crate::asset_browser::AssetBrowserPalette;
use crate::localization_panel::LocalizationPalette;
use crate::menu_bar_ui::MenuBarPalette;

/// 启动器设计主题预设。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherThemePreset {
    /// 经典：暖纸 + 矿物青（浅色）/ 深暖墨石纸 + 矿物青（深色）。
    #[default]
    Classic,
    /// 黑白灰（Misarin）：零彩色 chrome、纯中性黑白灰、1px 硬切线与高对比反色激活态。
    Misarin,
}

impl LauncherThemePreset {
    pub const ALL: [Self; 2] = [Self::Classic, Self::Misarin];

    pub fn next(self) -> Self {
        match self {
            Self::Classic => Self::Misarin,
            Self::Misarin => Self::Classic,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Classic => "classic",
            Self::Misarin => "misarin",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::Classic => "经典",
            Self::Misarin => "黑白灰",
        }
    }

    pub fn from_str_lossy(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "classic" | "warm" | "经典" => Some(Self::Classic),
            "misarin" | "mono" | "monochrome" | "黑白灰" => Some(Self::Misarin),
            _ => None,
        }
    }
}

/// 启动器外观深浅色模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppearanceMode {
    /// 跟随操作系统当前深浅色外观并响应实时切换。
    #[default]
    System,
    /// 强制浅色。
    Light,
    /// 强制深色。
    Dark,
}

impl AppearanceMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::System => "系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }

    pub fn from_str_lossy(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "system" | "auto" | "系统" | "跟随系统" => Some(Self::System),
            "light" | "浅色" => Some(Self::Light),
            "dark" | "深色" => Some(Self::Dark),
            _ => None,
        }
    }
}

/// 持久化到用户配置目录的启动器偏好设置（`launcher_prefs.json`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LauncherPrefs {
    #[serde(default)]
    pub theme_preset: LauncherThemePreset,
    #[serde(default)]
    pub appearance_mode: AppearanceMode,
}

impl LauncherPrefs {
    /// 返回跨平台用户配置目录中的 `launcher_prefs.json` 绝对路径：
    /// - macOS：`~/Library/Application Support/SakiEngine2/launcher_prefs.json`
    /// - Windows：`%APPDATA%\SakiEngine2\launcher_prefs.json`
    /// - Linux：`$XDG_CONFIG_HOME/saki_engine2/launcher_prefs.json` 或 `~/.config/saki_engine2/launcher_prefs.json`
    pub fn prefs_path() -> Option<PathBuf> {
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var_os("HOME")?;
            Some(
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("SakiEngine2")
                    .join("launcher_prefs.json"),
            )
        }
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("USERPROFILE")
                        .map(|p| PathBuf::from(p).join("AppData").join("Roaming"))
                })?;
            Some(base.join("SakiEngine2").join("launcher_prefs.json"))
        }
        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
            Some(base.join("saki_engine2").join("launcher_prefs.json"))
        }
    }

    /// 从默认用户配置路径加载偏好（文件不存在或损坏时安全回退默认值）。
    pub fn load() -> Self {
        Self::prefs_path()
            .map(|p| Self::load_from(&p))
            .unwrap_or_default()
    }

    /// 从指定路径加载偏好（文件不存在或解析失败时返回默认值）。
    pub fn load_from(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str::<Self>(&s).ok())
            .unwrap_or_default()
    }

    /// 保存偏好到默认用户配置路径（自动创建父目录）。
    pub fn save(&self) -> Result<()> {
        let Some(path) = Self::prefs_path() else {
            return Ok(());
        };
        self.save_to(&path)
    }

    /// 保存偏好到指定路径（自动创建父目录）。
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    /// 结合当前操作系统深浅色状态，解析出最终生效主题。
    pub fn resolve(&self, system_is_dark: bool) -> ResolvedLauncherTheme {
        let is_dark = match self.appearance_mode {
            AppearanceMode::System => system_is_dark,
            AppearanceMode::Light => false,
            AppearanceMode::Dark => true,
        };
        ResolvedLauncherTheme {
            preset: self.theme_preset,
            is_dark,
        }
    }
}

/// 已结合系统深浅色状态解析出的最终生效主题（4 种组合之一）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedLauncherTheme {
    pub preset: LauncherThemePreset,
    pub is_dark: bool,
}

impl Default for ResolvedLauncherTheme {
    fn default() -> Self {
        Self {
            preset: LauncherThemePreset::Classic,
            is_dark: false,
        }
    }
}

/// 启动器全量语义调色板（供主渲染器、自绘面板与声明式 UI 色表映射共享）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LauncherPalette {
    /// 窗口 wgpu 清屏背景色（RGBA 0..1）。
    pub clear_color: [f32; 4],
    /// 主工作区底色。
    pub bg: [f32; 4],
    /// 左侧窄轨 / 顶栏底色。
    pub rail: [f32; 4],
    /// 次级面板底色（状态条 / 侧栏底 / 徽章 / 凹槽面板）。
    pub panel: [f32; 4],
    /// 表面 / 卡片 / 输入框 / 弹出菜单底色。
    pub surface: [f32; 4],
    /// 次填充 / 凹槽底色（检查器底槽 / 舞台槽 / 次按钮底）。
    pub recess: [f32; 4],
    /// 悬停填充底色。
    pub hover: [f32; 4],
    /// 选中/激活项柔和填充底色（用于自绘面板激活卡片/行）。
    pub active_fill: [f32; 4],
    /// 柔和分隔线与常规控件边框色。
    pub border: [f32; 4],
    /// 强结构线与面板硬切缝边框色。
    pub border_strong: [f32; 4],
    /// 强交互外框（主按钮外框 / 悬停加深边框）。
    pub border_focus: [f32; 4],
    /// 主强调色（4px 左侧条 / 选中下划线 / 聚焦边框）。
    pub accent: [f32; 4],
    /// 主强调按钮底色与强调文字色。
    pub accent_strong: [f32; 4],
    /// 强调色文字（深色下可较底块略亮以提升可读性）。
    pub accent_text: [f32; 4],
    /// 主强调按钮悬停底色。
    pub accent_hover: [f32; 4],
    /// 位于主强调底块及标签底块上的反色文字。
    pub on_accent: [f32; 4],
    /// 暖沙/中性副标签底色与次装饰条（需与 `on_accent` 保持高对比）。
    pub sand_accent: [f32; 4],
    /// 主文字色（标题 / 正文 / 激活项）。
    pub text: [f32; 4],
    /// 次文字色（导航默认 / 说明 / 变量值）。
    pub text_secondary: [f32; 4],
    /// 弱文字色（路径 / 元数据 / 占位符）。
    pub text_muted: [f32; 4],
    /// 危险操作按钮底色。
    pub danger_bg: [f32; 4],
    /// 危险操作按钮悬停底色。
    pub danger_hover_bg: [f32; 4],
    /// 危险操作文字与边框色。
    pub danger_fg: [f32; 4],
    /// 危险操作悬停文字与边框色。
    pub danger_hover_fg: [f32; 4],
    /// 窗口关闭按钮悬停底色。
    pub close_hover_bg: [f32; 4],
    /// 窗口关闭按钮悬停前景色。
    pub close_hover_fg: [f32; 4],
    /// 警告/未保存状态点色。
    pub warn: [f32; 4],
    /// 输入选区高亮背景色（带透明）。
    pub selection_bg: [f32; 4],
    /// IME 组合输入背景色（带透明）。
    pub ime_bg: [f32; 4],
    /// 滚动条滑块实色。
    pub scroll_thumb: [f32; 4],
    /// 滚动条滑块半透明色（用于无轨道极细指示条）。
    pub scroll_thumb_soft: [f32; 4],
}

impl LauncherPalette {
    pub fn clear_color_wgpu(&self) -> wgpu::Color {
        wgpu::Color {
            r: self.clear_color[0] as f64,
            g: self.clear_color[1] as f64,
            b: self.clear_color[2] as f64,
            a: self.clear_color[3] as f64,
        }
    }

    pub fn to_menu_bar_palette(&self) -> MenuBarPalette {
        MenuBarPalette {
            bar: self.rail,
            popup: self.surface,
            hover: self.hover,
            close_hover: self.close_hover_bg,
            close_hover_fg: self.close_hover_fg,
            border: self.border,
            popup_border: self.border_strong,
            text: self.text_secondary,
            title: self.text,
            bright: self.accent_text,
            muted: self.text_muted,
        }
    }

    pub fn to_asset_browser_palette(&self) -> AssetBrowserPalette {
        AssetBrowserPalette {
            bg: self.surface,
            bar: self.rail,
            card: self.surface,
            card_hover: self.hover,
            card_selected: self.active_fill,
            thumb_bg: self.recess,
            border: self.border,
            border_selected: self.accent,
            text: self.text_secondary,
            text_bright: self.text,
            muted: self.text_muted,
            input: self.surface,
            scroll_thumb: self.scroll_thumb_soft,
        }
    }

    pub fn to_localization_palette(&self) -> LocalizationPalette {
        LocalizationPalette {
            bg: self.surface,
            bar: self.rail,
            card: self.surface,
            card_head: self.recess,
            card_exec: self.active_fill,
            hover: self.hover,
            sand: self.recess,
            border: self.border,
            ink: self.border_strong,
            accent: self.accent,
            accent_dark: self.accent_strong,
            accent_hover: self.accent_hover,
            text_bright: self.text,
            text: self.text_secondary,
            muted: self.text_muted,
            surface: self.surface,
            on_accent: self.on_accent,
            err_bg: self.danger_bg,
            err_text: self.danger_fg,
            warn_dot: self.warn,
            sel_bg: self.selection_bg,
            ime_bg: self.ime_bg,
            scroll_thumb: self.scroll_thumb,
        }
    }
}

#[inline]
const fn hex_rgba(rgb: u32, alpha: f32) -> [f32; 4] {
    [
        ((rgb >> 16) & 0xFF) as f32 / 255.0,
        ((rgb >> 8) & 0xFF) as f32 / 255.0,
        (rgb & 0xFF) as f32 / 255.0,
        alpha,
    ]
}

#[inline]
const fn hex_rgb(rgb: u32) -> [f32; 4] {
    hex_rgba(rgb, 1.0)
}

#[inline]
const fn u8_rgb(rgb: u32) -> [u8; 3] {
    [
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    ]
}

// `launcher_ui_src/style.css` 基准（Classic Light）全部 18 个语义源色
const SRC_BG: [u8; 3] = u8_rgb(0xF4F1E8);
const SRC_SURFACE: [u8; 3] = u8_rgb(0xFAF8F2);
const SRC_RECESS_HOVER: [u8; 3] = u8_rgb(0xEFECE2);
const SRC_PANEL_BAR: [u8; 3] = u8_rgb(0xEEE8D8);
const SRC_BORDER: [u8; 3] = u8_rgb(0xD5D0C3);
const SRC_BORDER_STRONG: [u8; 3] = u8_rgb(0x2B453F);
const SRC_INK_TEXT: [u8; 3] = u8_rgb(0x1E3530);
const SRC_TEXT_SECONDARY: [u8; 3] = u8_rgb(0x495E59);
const SRC_TEXT_MUTED: [u8; 3] = u8_rgb(0x7A8782);
const SRC_ACCENT: [u8; 3] = u8_rgb(0x3E92A8);
const SRC_ACCENT_STRONG: [u8; 3] = u8_rgb(0x2C7282);
const SRC_ACCENT_HOVER: [u8; 3] = u8_rgb(0x235C69);
const SRC_SAND_TAG: [u8; 3] = u8_rgb(0x6E634D);
const SRC_SCROLL_THUMB: [u8; 3] = u8_rgb(0xB8B09C);
const SRC_DANGER_BG: [u8; 3] = u8_rgb(0xF6EBE8);
const SRC_DANGER_HOVER_BG: [u8; 3] = u8_rgb(0xEEDAD5);
const SRC_DANGER_FG: [u8; 3] = u8_rgb(0x8A3A35);
const SRC_DANGER_HOVER_FG: [u8; 3] = u8_rgb(0x6E2A26);
// `saki_ui_native/geom.rs` 无边框滚动条默认回退色
const SRC_FALLBACK_SCROLL: [u8; 3] = [217, 224, 255];

impl ResolvedLauncherTheme {
    /// 获取当前主题完整语义调色板。
    pub fn palette(&self) -> LauncherPalette {
        match (self.preset, self.is_dark) {
            // 1. Classic Light：暖纸 + 矿物青
            (LauncherThemePreset::Classic, false) => LauncherPalette {
                clear_color: hex_rgb(0xF4F1E8),
                bg: hex_rgb(0xF4F1E8),
                rail: hex_rgb(0xF4F1E8),
                panel: hex_rgb(0xEEE8D8),
                surface: hex_rgb(0xFAF8F2),
                recess: hex_rgb(0xEFECE2),
                hover: hex_rgb(0xE6EEED),
                active_fill: hex_rgb(0xE2EFF1),
                border: hex_rgb(0xD5D0C3),
                border_strong: hex_rgb(0x2B453F),
                border_focus: hex_rgb(0x1E3530),
                accent: hex_rgb(0x3E92A8),
                accent_strong: hex_rgb(0x2C7282),
                accent_text: hex_rgb(0x2C7282),
                accent_hover: hex_rgb(0x235C69),
                on_accent: hex_rgb(0xFAF8F2),
                sand_accent: hex_rgb(0x6E634D),
                text: hex_rgb(0x1E3530),
                text_secondary: hex_rgb(0x495E59),
                text_muted: hex_rgb(0x7A8782),
                danger_bg: hex_rgb(0xF6EBE8),
                danger_hover_bg: hex_rgb(0xEEDAD5),
                danger_fg: hex_rgb(0x8A3A35),
                danger_hover_fg: hex_rgb(0x6E2A26),
                close_hover_bg: hex_rgb(0xB84A4A),
                close_hover_fg: hex_rgb(0xFAF8F2),
                warn: hex_rgb(0xC27B38),
                selection_bg: hex_rgba(0x3E92A8, 0.24),
                ime_bg: hex_rgba(0x3E92A8, 0.16),
                scroll_thumb: hex_rgb(0xB8B09C),
                scroll_thumb_soft: hex_rgba(0x2B453F, 0.24),
            },

            // 2. Classic Dark：深暖墨石纸 + 矿物青
            (LauncherThemePreset::Classic, true) => LauncherPalette {
                clear_color: hex_rgb(0x1A201E),
                bg: hex_rgb(0x1A201E),
                rail: hex_rgb(0x161B1A),
                panel: hex_rgb(0x161B1A),
                surface: hex_rgb(0x222927),
                recess: hex_rgb(0x2A3532),
                hover: hex_rgb(0x2C3835),
                active_fill: hex_rgb(0x23383C),
                border: hex_rgb(0x2D3D39),
                border_strong: hex_rgb(0x344742),
                border_focus: hex_rgb(0x4D6861),
                accent: hex_rgb(0x4DA8BF),
                accent_strong: hex_rgb(0x4DA8BF),
                accent_text: hex_rgb(0x64BDD4),
                accent_hover: hex_rgb(0x5EB8CE),
                on_accent: hex_rgb(0x0F1716),
                sand_accent: hex_rgb(0xA89C84),
                text: hex_rgb(0xE8EFEA),
                text_secondary: hex_rgb(0xB4C4BE),
                text_muted: hex_rgb(0x839690),
                danger_bg: hex_rgb(0x3A1E1E),
                danger_hover_bg: hex_rgb(0x4C2525),
                danger_fg: hex_rgb(0xE67E78),
                danger_hover_fg: hex_rgb(0xF29A95),
                close_hover_bg: hex_rgb(0xC44545),
                close_hover_fg: hex_rgb(0xF4F8F6),
                warn: hex_rgb(0xE09F5A),
                selection_bg: hex_rgba(0x4DA8BF, 0.30),
                ime_bg: hex_rgba(0x4DA8BF, 0.20),
                scroll_thumb: hex_rgb(0x485B56),
                scroll_thumb_soft: hex_rgba(0x839690, 0.42),
            },

            // 3. Misarin Light：极简纯中性黑白灰浅色（零彩色 chrome）
            (LauncherThemePreset::Misarin, false) => LauncherPalette {
                clear_color: hex_rgb(0xECECEF),
                bg: hex_rgb(0xECECEF),
                rail: hex_rgb(0xE5E5E9),
                panel: hex_rgb(0xDFDFE5),
                surface: hex_rgb(0xF4F4F6),
                recess: hex_rgb(0xE0E0E6),
                hover: hex_rgb(0xD4D4DC),
                active_fill: hex_rgb(0xDCDCE3),
                border: hex_rgb(0xBCBCC6),
                border_strong: hex_rgb(0x8E8E9A),
                border_focus: hex_rgb(0x18181C),
                accent: hex_rgb(0x18181C),
                accent_strong: hex_rgb(0x18181C),
                accent_text: hex_rgb(0x18181C),
                accent_hover: hex_rgb(0x2E2E36),
                on_accent: hex_rgb(0xF8F8FA),
                sand_accent: hex_rgb(0x46464E),
                text: hex_rgb(0x141418),
                text_secondary: hex_rgb(0x52525C),
                text_muted: hex_rgb(0x747480),
                danger_bg: hex_rgb(0xFEE2E2),
                danger_hover_bg: hex_rgb(0xFECACA),
                danger_fg: hex_rgb(0xDC2626),
                danger_hover_fg: hex_rgb(0xB91C1C),
                close_hover_bg: hex_rgb(0xDC2626),
                close_hover_fg: hex_rgb(0xF8F8FA),
                warn: hex_rgb(0x52525C),
                selection_bg: hex_rgba(0x18181C, 0.16),
                ime_bg: hex_rgba(0x18181C, 0.10),
                scroll_thumb: hex_rgb(0xA8A8B2),
                scroll_thumb_soft: hex_rgba(0x52525C, 0.34),
            },

            // 4. Misarin Dark（方案 B 纯中性 R=G=B 护眼中深灰，零彩色 chrome）
            (LauncherThemePreset::Misarin, true) => LauncherPalette {
                clear_color: hex_rgb(0x282828),
                bg: hex_rgb(0x282828),
                rail: hex_rgb(0x262626),
                panel: hex_rgb(0x323232),
                surface: hex_rgb(0x3A3A3A),
                recess: hex_rgb(0x464646),
                hover: hex_rgb(0x4E4E4E),
                active_fill: hex_rgb(0x464646),
                border: hex_rgb(0x484848),
                border_strong: hex_rgb(0x565656),
                border_focus: hex_rgb(0x787878),
                accent: hex_rgb(0xEAEAEA),
                accent_strong: hex_rgb(0xEAEAEA),
                accent_text: hex_rgb(0xEAEAEA),
                accent_hover: hex_rgb(0xD6D6D6),
                on_accent: hex_rgb(0x1E1E1E),
                sand_accent: hex_rgb(0xC8C8C8),
                text: hex_rgb(0xECECEC),
                text_secondary: hex_rgb(0xBCBCBC),
                text_muted: hex_rgb(0x969696),
                danger_bg: hex_rgb(0x5C1B1B),
                danger_hover_bg: hex_rgb(0x702222),
                danger_fg: hex_rgb(0xF87171),
                danger_hover_fg: hex_rgb(0xFCA5A5),
                close_hover_bg: hex_rgb(0xB91C1C),
                close_hover_fg: hex_rgb(0xECECEC),
                warn: hex_rgb(0xBCBCBC),
                selection_bg: hex_rgba(0xEAEAEA, 0.24),
                ime_bg: hex_rgba(0xEAEAEA, 0.14),
                scroll_thumb: hex_rgb(0x686868),
                scroll_thumb_soft: hex_rgba(0xBCBCBC, 0.36),
            },
        }
    }

    /// 构造传给 `NativeUiRuntime::set_custom_color_remap(...)` 的精准语义重映射表。
    ///
    /// - `Classic Light` 与 `launcher_ui_src/style.css` 原样一致，直接返回 `None`（零开销）；
    /// - 其余三套返回区分 `surface` / `border` / `text` 的全覆盖重映射表。
    pub fn ui_color_remap(&self) -> Option<CustomColorRemap> {
        match (self.preset, self.is_dark) {
            (LauncherThemePreset::Classic, false) => None,

            (LauncherThemePreset::Classic, true) => Some(CustomColorRemap {
                surface: vec![
                    (SRC_BG, u8_rgb(0x1A201E)),
                    (SRC_SURFACE, u8_rgb(0x222927)),
                    (SRC_RECESS_HOVER, u8_rgb(0x2A3532)),
                    (SRC_PANEL_BAR, u8_rgb(0x161B1A)),
                    (SRC_BORDER, u8_rgb(0x2D3D39)),
                    (SRC_BORDER_STRONG, u8_rgb(0x344742)),
                    (SRC_INK_TEXT, u8_rgb(0x7E9A93)), // 滚动条滑块继承文本色时的深色提亮
                    (SRC_ACCENT, u8_rgb(0x4DA8BF)),
                    (SRC_ACCENT_STRONG, u8_rgb(0x4DA8BF)),
                    (SRC_ACCENT_HOVER, u8_rgb(0x5EB8CE)),
                    (SRC_SAND_TAG, u8_rgb(0xA89C84)),
                    (SRC_SCROLL_THUMB, u8_rgb(0x485B56)),
                    (SRC_DANGER_BG, u8_rgb(0x3A1E1E)),
                    (SRC_DANGER_HOVER_BG, u8_rgb(0x4C2525)),
                    (SRC_FALLBACK_SCROLL, u8_rgb(0x526A64)),
                ],
                border: vec![
                    (SRC_BORDER, u8_rgb(0x2D3D39)),
                    (SRC_BORDER_STRONG, u8_rgb(0x344742)),
                    (SRC_INK_TEXT, u8_rgb(0x4D6861)),
                    (SRC_ACCENT, u8_rgb(0x4DA8BF)),
                    (SRC_DANGER_FG, u8_rgb(0xE67E78)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xF29A95)),
                ],
                text: vec![
                    (SRC_INK_TEXT, u8_rgb(0xE8EFEA)),
                    (SRC_TEXT_SECONDARY, u8_rgb(0xB4C4BE)),
                    (SRC_TEXT_MUTED, u8_rgb(0x839690)),
                    (SRC_ACCENT_STRONG, u8_rgb(0x64BDD4)),
                    (SRC_ACCENT, u8_rgb(0x64BDD4)),
                    (SRC_SURFACE, u8_rgb(0x0F1716)), // 强调按钮与暖沙标签上的反色文字
                    (SRC_DANGER_FG, u8_rgb(0xE67E78)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xF29A95)),
                ],
            }),

            (LauncherThemePreset::Misarin, false) => Some(CustomColorRemap {
                surface: vec![
                    (SRC_BG, u8_rgb(0xECECEF)),
                    (SRC_SURFACE, u8_rgb(0xF4F4F6)),
                    (SRC_RECESS_HOVER, u8_rgb(0xE0E0E6)),
                    (SRC_PANEL_BAR, u8_rgb(0xDFDFE5)),
                    (SRC_BORDER, u8_rgb(0xBCBCC6)),
                    (SRC_BORDER_STRONG, u8_rgb(0x8E8E9A)),
                    (SRC_INK_TEXT, u8_rgb(0x747480)),
                    (SRC_ACCENT, u8_rgb(0x18181C)),
                    (SRC_ACCENT_STRONG, u8_rgb(0x18181C)),
                    (SRC_ACCENT_HOVER, u8_rgb(0x2E2E36)),
                    (SRC_SAND_TAG, u8_rgb(0x46464E)),
                    (SRC_SCROLL_THUMB, u8_rgb(0xA8A8B2)),
                    (SRC_DANGER_BG, u8_rgb(0xFEE2E2)),
                    (SRC_DANGER_HOVER_BG, u8_rgb(0xFECACA)),
                    (SRC_FALLBACK_SCROLL, u8_rgb(0x9A9AA6)),
                ],
                border: vec![
                    (SRC_BORDER, u8_rgb(0xBCBCC6)),
                    (SRC_BORDER_STRONG, u8_rgb(0x8E8E9A)),
                    (SRC_INK_TEXT, u8_rgb(0x18181C)),
                    (SRC_ACCENT, u8_rgb(0x18181C)),
                    (SRC_DANGER_FG, u8_rgb(0xDC2626)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xB91C1C)),
                ],
                text: vec![
                    (SRC_INK_TEXT, u8_rgb(0x141418)),
                    (SRC_TEXT_SECONDARY, u8_rgb(0x52525C)),
                    (SRC_TEXT_MUTED, u8_rgb(0x747480)),
                    (SRC_ACCENT_STRONG, u8_rgb(0x18181C)),
                    (SRC_ACCENT, u8_rgb(0x18181C)),
                    (SRC_SURFACE, u8_rgb(0xF8F8FA)), // 主按钮与反色标签文字
                    (SRC_DANGER_FG, u8_rgb(0xDC2626)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xB91C1C)),
                ],
            }),

            (LauncherThemePreset::Misarin, true) => Some(CustomColorRemap {
                surface: vec![
                    (SRC_BG, u8_rgb(0x282828)),
                    (SRC_SURFACE, u8_rgb(0x3A3A3A)),
                    (SRC_RECESS_HOVER, u8_rgb(0x464646)),
                    (SRC_PANEL_BAR, u8_rgb(0x232323)),
                    (SRC_BORDER, u8_rgb(0x484848)),
                    (SRC_BORDER_STRONG, u8_rgb(0x565656)),
                    (SRC_INK_TEXT, u8_rgb(0x969696)),
                    (SRC_ACCENT, u8_rgb(0xEAEAEA)),
                    (SRC_ACCENT_STRONG, u8_rgb(0xEAEAEA)),
                    (SRC_ACCENT_HOVER, u8_rgb(0xD6D6D6)),
                    (SRC_SAND_TAG, u8_rgb(0xC8C8C8)),
                    (SRC_SCROLL_THUMB, u8_rgb(0x686868)),
                    (SRC_DANGER_BG, u8_rgb(0x5C1B1B)),
                    (SRC_DANGER_HOVER_BG, u8_rgb(0x702222)),
                    (SRC_FALLBACK_SCROLL, u8_rgb(0x7A7A7A)),
                ],
                border: vec![
                    (SRC_BORDER, u8_rgb(0x484848)),
                    (SRC_BORDER_STRONG, u8_rgb(0x565656)),
                    (SRC_INK_TEXT, u8_rgb(0x787878)),
                    (SRC_ACCENT, u8_rgb(0xEAEAEA)),
                    (SRC_DANGER_FG, u8_rgb(0xF87171)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xFCA5A5)),
                ],
                text: vec![
                    (SRC_INK_TEXT, u8_rgb(0xECECEC)),
                    (SRC_TEXT_SECONDARY, u8_rgb(0xBCBCBC)),
                    (SRC_TEXT_MUTED, u8_rgb(0x969696)),
                    (SRC_ACCENT_STRONG, u8_rgb(0xEAEAEA)),
                    (SRC_ACCENT, u8_rgb(0xEAEAEA)),
                    (SRC_SURFACE, u8_rgb(0x1E1E1E)), // 高对比反色字
                    (SRC_DANGER_FG, u8_rgb(0xF87171)),
                    (SRC_DANGER_HOVER_FG, u8_rgb(0xFCA5A5)),
                ],
            }),
        }
    }

    pub fn menu_bar_palette(&self) -> MenuBarPalette {
        self.palette().to_menu_bar_palette()
    }

    pub fn asset_browser_palette(&self) -> AssetBrowserPalette {
        self.palette().to_asset_browser_palette()
    }

    pub fn localization_palette(&self) -> LocalizationPalette {
        self.palette().to_localization_palette()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn srgb_to_linear(c: f32) -> f32 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    }

    fn relative_luminance(rgba: [f32; 4]) -> f32 {
        0.2126 * srgb_to_linear(rgba[0])
            + 0.7152 * srgb_to_linear(rgba[1])
            + 0.0722 * srgb_to_linear(rgba[2])
    }

    fn contrast_ratio(a: [f32; 4], b: [f32; 4]) -> f32 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    fn rgb_u8_to_rgba(c: [u8; 3]) -> [f32; 4] {
        [
            c[0] as f32 / 255.0,
            c[1] as f32 / 255.0,
            c[2] as f32 / 255.0,
            1.0,
        ]
    }

    #[test]
    fn prefs_roundtrip_and_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "saki_launcher_prefs_test_{}",
            std::process::id()
        ));
        let path = dir.join("nested").join("launcher_prefs.json");
        let _ = fs::remove_dir_all(&dir);

        // 不存在时安全返回默认 Classic + System
        assert_eq!(LauncherPrefs::load_from(&path), LauncherPrefs::default());

        let prefs = LauncherPrefs {
            theme_preset: LauncherThemePreset::Misarin,
            appearance_mode: AppearanceMode::Dark,
        };
        prefs.save_to(&path).expect("save prefs");
        let loaded = LauncherPrefs::load_from(&path);
        assert_eq!(loaded, prefs);

        // 损坏 JSON 时安全回退默认
        fs::write(&path, "{ invalid json").expect("write broken");
        assert_eq!(LauncherPrefs::load_from(&path), LauncherPrefs::default());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_system_light_dark_modes() {
        let sys = LauncherPrefs {
            theme_preset: LauncherThemePreset::Classic,
            appearance_mode: AppearanceMode::System,
        };
        assert!(!sys.resolve(false).is_dark);
        assert!(sys.resolve(true).is_dark);

        let light = LauncherPrefs {
            theme_preset: LauncherThemePreset::Misarin,
            appearance_mode: AppearanceMode::Light,
        };
        assert!(!light.resolve(true).is_dark);

        let dark = LauncherPrefs {
            theme_preset: LauncherThemePreset::Misarin,
            appearance_mode: AppearanceMode::Dark,
        };
        assert!(dark.resolve(false).is_dark);
    }

    #[test]
    fn all_four_themes_meet_wcag_contrast_and_polarity() {
        let cases = [
            (LauncherThemePreset::Classic, false),
            (LauncherThemePreset::Classic, true),
            (LauncherThemePreset::Misarin, false),
            (LauncherThemePreset::Misarin, true),
        ];

        for (preset, is_dark) in cases {
            let theme = ResolvedLauncherTheme { preset, is_dark };
            let pal = theme.palette();

            // 主文字在主底与卡片面上必须 >= 7:1（AAA 级）
            let c_bg = contrast_ratio(pal.text, pal.bg);
            let c_surf = contrast_ratio(pal.text, pal.surface);
            assert!(
                c_bg >= 7.0 && c_surf >= 7.0,
                "{preset:?} dark={is_dark}: primary text contrast too low (bg={c_bg:.2}, surface={c_surf:.2})"
            );

            // 次文字在卡片面上 >= 4.5:1（AA 级）
            let c_sec = contrast_ratio(pal.text_secondary, pal.surface);
            assert!(
                c_sec >= 4.5,
                "{preset:?} dark={is_dark}: secondary text contrast too low ({c_sec:.2})"
            );

            // 主强调按钮与副标签上的反色文字 >= 4.5:1
            let c_cta = contrast_ratio(pal.on_accent, pal.accent_strong);
            let c_tag = contrast_ratio(pal.on_accent, pal.sand_accent);
            assert!(
                c_cta >= 4.5 && c_tag >= 4.5,
                "{preset:?} dark={is_dark}: inverse accent contrast too low (cta={c_cta:.2}, tag={c_tag:.2})"
            );

            // 危险按钮文字与底色 >= 3.8:1（满足 UI 控件 3:1 标准，保留 Misarin Light 指定的 #FEE2E2 / #DC2626 实测 3.95:1）
            let c_danger = contrast_ratio(pal.danger_fg, pal.danger_bg);
            assert!(
                c_danger >= 3.8,
                "{preset:?} dark={is_dark}: danger contrast too low ({c_danger:.2})"
            );

            // 强调文字在卡片面上 >= 4.5:1
            let c_acc_txt = contrast_ratio(pal.accent_text, pal.surface);
            assert!(
                c_acc_txt >= 4.5,
                "{preset:?} dark={is_dark}: accent_text contrast too low ({c_acc_txt:.2})"
            );

            // 确认深浅极性
            let bg_luma = relative_luminance(pal.bg);
            if is_dark {
                assert!(bg_luma < 0.12, "{preset:?} dark bg too bright: {bg_luma:.3}");
            } else {
                assert!(bg_luma > 0.75, "{preset:?} light bg too dark: {bg_luma:.3}");
            }
        }
    }

    #[test]
    fn misarin_dark_chrome_is_strictly_neutral_rgb() {
        let theme = ResolvedLauncherTheme {
            preset: LauncherThemePreset::Misarin,
            is_dark: true,
        };
        let remap = theme.ui_color_remap().expect("misarin dark remap");
        let danger_srcs = [
            SRC_DANGER_BG,
            SRC_DANGER_HOVER_BG,
            SRC_DANGER_FG,
            SRC_DANGER_HOVER_FG,
        ];
        for (src, dst) in remap
            .surface
            .iter()
            .chain(remap.border.iter())
            .chain(remap.text.iter())
        {
            if danger_srcs.contains(src) {
                continue;
            }
            assert!(
                dst[0] == dst[1] && dst[1] == dst[2],
                "Misarin Dark chrome color for src={src:?} must be strictly R==G==B, got {dst:?}"
            );
        }
    }

    #[test]
    fn ui_color_remap_covers_all_css_pairs_with_high_contrast() {
        assert!(
            ResolvedLauncherTheme {
                preset: LauncherThemePreset::Classic,
                is_dark: false,
            }
            .ui_color_remap()
            .is_none()
        );

        let pairs_to_check = [
            // (surface_src, text_src, min_ratio, label)
            (SRC_BG, SRC_INK_TEXT, 7.0, "bg + primary text"),
            (SRC_SURFACE, SRC_INK_TEXT, 7.0, "card + primary text"),
            (SRC_SURFACE, SRC_TEXT_SECONDARY, 4.5, "card + secondary text"),
            (SRC_PANEL_BAR, SRC_INK_TEXT, 7.0, "panel + primary text"),
            (SRC_ACCENT_STRONG, SRC_SURFACE, 4.5, "primary cta + inverse text"),
            (SRC_ACCENT_HOVER, SRC_SURFACE, 4.5, "primary cta hover + inverse text"),
            (SRC_SAND_TAG, SRC_SURFACE, 4.5, "sand tag + inverse text"),
            (SRC_DANGER_BG, SRC_DANGER_FG, 3.8, "danger btn"),
            (SRC_DANGER_HOVER_BG, SRC_DANGER_HOVER_FG, 3.8, "danger btn hover"),
        ];

        for theme in [
            ResolvedLauncherTheme {
                preset: LauncherThemePreset::Classic,
                is_dark: true,
            },
            ResolvedLauncherTheme {
                preset: LauncherThemePreset::Misarin,
                is_dark: false,
            },
            ResolvedLauncherTheme {
                preset: LauncherThemePreset::Misarin,
                is_dark: true,
            },
        ] {
            let remap = theme.ui_color_remap().expect("non-default remap");
            for (bg_src, fg_src, min_ratio, label) in pairs_to_check {
                let bg = remap.remap_surface(rgb_u8_to_rgba(bg_src));
                let fg = remap.remap_text(rgb_u8_to_rgba(fg_src));
                let ratio = contrast_ratio(bg, fg);
                assert!(
                    ratio >= min_ratio,
                    "{theme:?} [{label}]: contrast {ratio:.2} < {min_ratio:.2} (bg={bg:?}, fg={fg:?})"
                );
            }
        }
    }
}
