//! 像素画中画界面 4 语种（`zh_CN` / `zh_TW` / `ja` / `en`）本地化词典与配置驱动字体/模板解析。

use std::collections::BTreeMap;

use saki_assets::{AboutStaffEntry, DialogueExtConfig, HudConfig, PixelUiConfig};
use saki_vm::GraphicsBackendChoice;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiLang {
    ZhCn,
    ZhTw,
    Ja,
    En,
}

impl UiLang {
    /// 从引擎 `SettingsState.script_language`（`zhs` / `zhc` / `jp` / `en` 等）解析语种。
    pub fn from_script_lang(raw: &str) -> Self {
        let low = raw.trim().to_ascii_lowercase();
        match low.as_str() {
            "zhc" | "zh_tw" | "zh-tw" | "zh-hant" | "zh_hant" | "tw" | "hk" => Self::ZhTw,
            "jp" | "ja" | "ja_jp" | "ja-jp" => Self::Ja,
            "en" | "en_us" | "en-us" | "en_gb" | "en-gb" => Self::En,
            _ => Self::ZhCn,
        }
    }

    pub fn script_code(self) -> &'static str {
        match self {
            Self::ZhCn => "zhs",
            Self::ZhTw => "zhc",
            Self::Ja => "jp",
            Self::En => "en",
        }
    }

    pub fn bcp47(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-Hans-CN",
            Self::ZhTw => "zh-Hant-TW",
            Self::Ja => "ja-JP",
            Self::En => "en-US",
        }
    }

    pub fn is_chinese(self) -> bool {
        matches!(self, Self::ZhCn | Self::ZhTw)
    }

    /// 在 `saki.config.json` 多语种字典中按优先级查找的候选键顺序。
    pub fn config_keys(self) -> &'static [&'static str] {
        match self {
            Self::ZhCn => &["zh_cn", "zhs", "zh-cn", "zh", "default", "en"],
            Self::ZhTw => &["zh_tw", "zhc", "zh-tw", "zh_hk", "default", "zh_cn", "zhs", "en"],
            Self::Ja => &["ja", "jp", "ja_jp", "default", "en", "zh_cn", "zhs"],
            Self::En => &["en", "en_us", "default", "zh_cn", "zhs"],
        }
    }
}

/// 从 `BTreeMap<String, String>` 多语种映射表中按语种优先级查找非空文案。
pub fn lookup_i18n_str<'a>(map: &'a BTreeMap<String, String>, lang: UiLang) -> Option<&'a str> {
    if map.is_empty() {
        return None;
    }
    for &key in lang.config_keys() {
        if let Some(val) = map.get(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(val.as_str());
            }
        }
    }
    map.values()
        .find(|v| !v.trim().is_empty())
        .map(String::as_str)
}

/// 从 `PixelUiConfig.font_stacks` 解析带语言感知（`{base_key}_non_cjk`）的字体栈字符串。
pub fn resolve_font_stack(cfg: &PixelUiConfig, base_key: &str, lang: UiLang) -> String {
    if !lang.is_chinese() {
        let non_cjk = format!("{base_key}_non_cjk");
        if let Some(list) = cfg.font_stacks.get(&non_cjk).filter(|v| !v.is_empty()) {
            return list.join(", ");
        }
    }
    resolve_font_stack_exact(cfg, base_key)
}

/// 从 `PixelUiConfig.font_stacks` 精确按键名解析字体栈（缺省回退 `"ui"` → `"fallback"` → 空串）。
pub fn resolve_font_stack_exact(cfg: &PixelUiConfig, key: &str) -> String {
    for cand in [key, "ui", "fallback"] {
        if let Some(list) = cfg.font_stacks.get(cand).filter(|v| !v.is_empty()) {
            return list.join(", ");
        }
    }
    String::new()
}

/// 播控状态指示器 4 帧波浪点动画（每 `160ms` 切换）。
pub const STATUS_WAVE_DOTS: [&str; 4] = ["··..··", "·..··.", "..··..", ".··..·"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TooltipKey {
    ShowDialogue,
    HideDialogue,
    FastForward,
    NextChoice,
    AutoPlay,
    Lock,
    Unlock,
    Review,
    QuickSave,
    QuickLoad,
    Load,
    Save,
    Settings,
    Delete,
}

pub fn tooltip(key: TooltipKey, lang: UiLang) -> &'static str {
    use TooltipKey::*;
    use UiLang::*;
    match (key, lang) {
        (ShowDialogue, ZhCn) => "显示对话栏",
        (ShowDialogue, ZhTw) => "顯示對話欄",
        (ShowDialogue, En) => "Show dialogue",
        (ShowDialogue, Ja) => "会話欄を表示",

        (HideDialogue, ZhCn) => "隐藏对话栏",
        (HideDialogue, ZhTw) => "隱藏對話欄",
        (HideDialogue, En) => "Hide dialogue",
        (HideDialogue, Ja) => "会話欄を非表示",

        (FastForward, ZhCn) => "快进",
        (FastForward, ZhTw) => "快進",
        (FastForward, En) => "Fast forward",
        (FastForward, Ja) => "早送り",

        (NextChoice, ZhCn) => "下一个选项",
        (NextChoice, ZhTw) => "下一個選項",
        (NextChoice, En) => "Next choice",
        (NextChoice, Ja) => "次の選択肢へ",

        (AutoPlay, ZhCn) => "自动播放",
        (AutoPlay, ZhTw) => "自動播放",
        (AutoPlay, En) => "Auto play",
        (AutoPlay, Ja) => "オート再生",

        (Lock, ZhCn) => "锁定",
        (Lock, ZhTw) => "鎖定",
        (Lock, En) => "Lock",
        (Lock, Ja) => "ロック",

        (Unlock, ZhCn) => "解除锁定",
        (Unlock, ZhTw) => "解除鎖定",
        (Unlock, En) => "Unlock",
        (Unlock, Ja) => "ロック解除",

        (Review, ZhCn) => "回顾",
        (Review, ZhTw) => "回顧",
        (Review, En) => "History",
        (Review, Ja) => "バックログ",

        (QuickSave, ZhCn) => "快速存档",
        (QuickSave, ZhTw) => "快速存檔",
        (QuickSave, En) => "Quick save",
        (QuickSave, Ja) => "クイックセーブ",

        (QuickLoad, ZhCn) => "快速读档",
        (QuickLoad, ZhTw) => "快速讀檔",
        (QuickLoad, En) => "Quick load",
        (QuickLoad, Ja) => "クイックロード",

        (Load, ZhCn) => "读取",
        (Load, ZhTw) => "讀取",
        (Load, En) => "Load",
        (Load, Ja) => "ロード",

        (Save, ZhCn) => "保存",
        (Save, ZhTw) => "儲存",
        (Save, En) => "Save",
        (Save, Ja) => "セーブ",

        (Settings, ZhCn) => "设置",
        (Settings, ZhTw) => "設定",
        (Settings, En) => "Settings",
        (Settings, Ja) => "設定",

        (Delete, ZhCn) => "删除",
        (Delete, ZhTw) => "刪除",
        (Delete, En) => "Delete",
        (Delete, Ja) => "削除",
    }
}

/// 顶栏窗口标题（从 `PixelUiConfig.window_title` 解析，缺省回退 `"Visual Novel"`）。
pub fn window_title(cfg: &PixelUiConfig, lang: UiLang) -> String {
    lookup_i18n_str(&cfg.window_title, lang)
        .unwrap_or("Visual Novel")
        .to_string()
}

/// 已读徽标文本。
pub fn read_tag_label(lang: UiLang) -> &'static str {
    match lang {
        UiLang::ZhCn => "已读",
        UiLang::ZhTw => "已讀",
        UiLang::Ja => "既読",
        UiLang::En => "READ",
    }
}

/// 播控状态指示器文本（不含波浪点）。
pub fn status_indicator_label(kind: &str, lang: UiLang) -> &'static str {
    use UiLang::*;
    match (kind, lang) {
        ("fast_forward", ZhCn) => "快进",
        ("fast_forward", ZhTw) => "快進",
        ("fast_forward", Ja) => "早送り",
        ("fast_forward", En) => "SKIP",

        ("auto_play", ZhCn) => "自动播放",
        ("auto_play", ZhTw) => "自動播放",
        ("auto_play", Ja) => "オート再生",
        ("auto_play", En) => "AUTO",

        ("pause", ZhCn) => "暂停",
        ("pause", ZhTw) => "暫停",
        ("pause", Ja) => "一時停止",
        ("pause", En) => "PAUSE",

        ("next_choice", ZhCn) => "下一选项",
        ("next_choice", ZhTw) => "下一選項",
        ("next_choice", Ja) => "次の選択肢",
        ("next_choice", En) => "NEXT CHOICE",

        _ => "",
    }
}

/// 格式化场景右上角状态文本（读取 `HudConfig.status_templates` 及默认天数/进度，缺省回退通用模板）。
pub fn format_top_right_status(
    hud: &HudConfig,
    days: Option<i32>,
    progress: Option<i32>,
    lang: UiLang,
) -> String {
    let eff_days = days.or(hud.default_remaining_days);
    let eff_progress = progress.or(hud.default_progress_percent);
    if eff_days.is_none() && eff_progress.is_none() && hud.status_templates.is_empty() {
        return String::new();
    }
    let d = format!("{:03}", eff_days.unwrap_or(0).clamp(0, 999));
    let p = format!("{:03}", eff_progress.unwrap_or(0).clamp(0, 999));
    if let Some(tpl) = lookup_i18n_str(&hud.status_templates, lang) {
        return tpl.replace("{days}", &d).replace("{progress}", &p);
    }
    match lang {
        UiLang::ZhCn => format!("剩余时间{d} 天 现有进度：{p}%"),
        UiLang::ZhTw => format!("剩餘時間{d}天 現有進度：{p}%"),
        UiLang::Ja => format!("あと{d} 日 進行状況：{p}%"),
        UiLang::En => format!("{d} Days Left {p}% Complete"),
    }
}

/// 格式化倒计时状态弹窗两行文案（读取 `HudConfig.countdown_templates`，缺省回退通用模板）。
pub fn format_countdown_content(hud: &HudConfig, days: i32, progress: i32, lang: UiLang) -> String {
    let d = days.max(0).to_string();
    let p = progress.clamp(0, 999).to_string();
    if let Some(tpl) = lookup_i18n_str(&hud.countdown_templates, lang) {
        return tpl.replace("{days}", &d).replace("{progress}", &p);
    }
    match lang {
        UiLang::ZhCn => format!("剩余：{d}天\n进度：{p}%"),
        UiLang::ZhTw => format!("剩餘：{d}天\n進度：{p}%"),
        UiLang::Ja => format!("あと{d}日\n進行状況：{p}%"),
        UiLang::En => format!("Days left: {d}\nProgress: {p}%"),
    }
}

/// 读取设置页打字机实时预览例句列表（从 `DialogueExtConfig.typewriter_preview_lines` 解析，缺省提供中性演示双句）。
pub fn typewriter_preview_lines(cfg: &DialogueExtConfig, lang: UiLang) -> Vec<String> {
    if !cfg.typewriter_preview_lines.is_empty() {
        for &key in lang.config_keys() {
            if let Some(lines) = cfg.typewriter_preview_lines.get(key) {
                let non_empty: Vec<String> = lines
                    .iter()
                    .filter(|s| !s.trim().is_empty())
                    .cloned()
                    .collect();
                if !non_empty.is_empty() {
                    return non_empty;
                }
            }
        }
        if let Some(lines) = cfg
            .typewriter_preview_lines
            .values()
            .find(|v| v.iter().any(|s| !s.trim().is_empty()))
        {
            return lines
                .iter()
                .filter(|s| !s.trim().is_empty())
                .cloned()
                .collect();
        }
    }
    match lang {
        UiLang::ZhCn => vec![
            "清晨的风穿过长廊，新的一天正静静展开。".into(),
            "调整速度即可在此实时预览文字显示效果。".into(),
        ],
        UiLang::ZhTw => vec![
            "清晨的風穿過長廊，新的一天正靜靜展開。".into(),
            "調整速度即可在此即時預覽文字顯示效果。".into(),
        ],
        UiLang::Ja => vec![
            "朝の風が廊下を抜け、新しい一日が静かに始まる。".into(),
            "速度を調整するとここで表示をリアルタイム確認できます。".into(),
        ],
        UiLang::En => vec![
            "A morning breeze drifts down the hallway as a new day begins.".into(),
            "Adjust the speed to preview text reveal timing in real time.".into(),
        ],
    }
}

/// 根据关于页制作人员条目的彩蛋配置动态解析当前阶段显示名。
pub fn resolve_staff_alias(entry: &AboutStaffEntry, stage: u8) -> &str {
    if let Some(egg) = &entry.easter_egg {
        if !egg.aliases.is_empty() {
            return egg.aliases[(stage as usize) % egg.aliases.len()].as_str();
        }
    }
    entry.name.as_str()
}

/// UI 常用文案键（覆盖设置页、确认弹窗、日志、关于页通用词条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiTextKey {
    ConfirmReturnMainMenu,
    ConfirmLogJump,
    ConfirmExitWithProgress,
    ConfirmExitSimple,
    DialogConfirm,
    DialogCancel,
    NoLogYet,
    // 设置分区标题
    SettingsVideo,
    SettingsLanguage,
    SettingsText,
    SettingsAudio,
    SettingsDeveloper,
    // 设置项标签
    MenuDisplayTitle,
    MenuDisplayWindow,
    MenuDisplayFill,
    FullscreenTitle,
    FullscreenOff,
    FullscreenOn,
    AspectRatioTitle,
    DialogOpacityTitle,
    MouseParallaxTitle,
    GraphicsBackendTitle,
    GraphicsBackendAuto,
    ToggleOn,
    ToggleOff,
    TypewriterSpeedTitle,
    TypewriterSpeedInstant,
    TypewriterPreviewTitle,
    PunctuationPauseTitle,
    FastForwardTitle,
    FastForwardRead,
    FastForwardForce,
    MouseRollbackTitle,
    MouseRollbackRewind,
    MouseRollbackHistory,
    MusicEnabledTitle,
    MusicVolumeTitle,
    SoundVolumeTitle,
    TransitionSpeedTitle,
    FpsOverlayTitle,
    LiveLogTitle,
    StaticScanlineTitle,
    AnimatedScanlineTitle,
    FrameRateLimitTitle,
    FrameRateUnlimited,
    // 关于页通用标签
    AboutStaffSubtitle,
    AboutProjectSubtitle,
    AboutProjectName,
    AboutGameEngine,
    AboutFooter,
}

pub fn ui_text(key: UiTextKey, lang: UiLang) -> &'static str {
    use UiLang::*;
    use UiTextKey::*;
    match (key, lang) {
        (ConfirmReturnMainMenu, ZhCn) => "确定要返回主菜单吗？未保存的游戏进度将会丢失。",
        (ConfirmReturnMainMenu, ZhTw) => "確定要返回主選單嗎？未保存的遊戲進度將會丟失。",
        (ConfirmReturnMainMenu, Ja) => "メインメニューに戻りますか？未保存の進行状況は失われます。",
        (ConfirmReturnMainMenu, En) => "Return to main menu? Unsaved progress will be lost.",

        (ConfirmLogJump, ZhCn) => "确定要跳转到这句对话吗？",
        (ConfirmLogJump, ZhTw) => "確定要跳轉到這句對話嗎？",
        (ConfirmLogJump, Ja) => "この台詞へジャンプしますか？",
        (ConfirmLogJump, En) => "Jump to this dialogue entry?",

        (ConfirmExitWithProgress, ZhCn) => "确定要退出游戏吗？未保存的游戏进度将会丢失。",
        (ConfirmExitWithProgress, ZhTw) => "確定要離開遊戲嗎？未保存的遊戲進度將會遺失。",
        (ConfirmExitWithProgress, Ja) => "ゲームを終了しますか？未保存の進行状況は失われます。",
        (ConfirmExitWithProgress, En) => "Are you sure you want to exit? Unsaved progress will be lost.",

        (ConfirmExitSimple, ZhCn) => "确定要退出游戏吗？",
        (ConfirmExitSimple, ZhTw) => "確定要離開遊戲嗎？",
        (ConfirmExitSimple, Ja) => "ゲームを終了してもよろしいですか？",
        (ConfirmExitSimple, En) => "Are you sure you want to exit?",

        (DialogConfirm, ZhCn) => "确定",
        (DialogConfirm, ZhTw) => "確定",
        (DialogConfirm, Ja) => "確認",
        (DialogConfirm, En) => "Confirm",

        (DialogCancel, ZhCn | ZhTw) => "取消",
        (DialogCancel, Ja) => "キャンセル",
        (DialogCancel, En) => "Cancel",

        (NoLogYet, _) => "NO LOG YET",

        (SettingsVideo, ZhCn) => "画面设置",
        (SettingsVideo, ZhTw) => "畫面設定",
        (SettingsVideo, Ja) => "画面設定",
        (SettingsVideo, En) => "Graphics",

        (SettingsLanguage, ZhCn) => "界面语言",
        (SettingsLanguage, ZhTw) => "介面語言",
        (SettingsLanguage, Ja) => "表示言語",
        (SettingsLanguage, En) => "Interface Language",

        (SettingsText, ZhCn) => "文字设置",
        (SettingsText, ZhTw) => "文字設定",
        (SettingsText, Ja) => "文字設定",
        (SettingsText, En) => "Text Settings",

        (SettingsAudio, ZhCn) => "音频设置",
        (SettingsAudio, ZhTw) => "音訊設定",
        (SettingsAudio, Ja) => "音声設定",
        (SettingsAudio, En) => "Audio",

        (SettingsDeveloper, ZhCn) => "开发者设置",
        (SettingsDeveloper, ZhTw) => "開發者設定",
        (SettingsDeveloper, Ja) => "開発者設定",
        (SettingsDeveloper, En) => "Developer Settings",

        (MenuDisplayTitle, ZhCn) => "菜单页面显示",
        (MenuDisplayTitle, ZhTw) => "選單顯示模式",
        (MenuDisplayTitle, Ja) => "メニュー表示モード",
        (MenuDisplayTitle, En) => "Menu Display",

        (MenuDisplayWindow, ZhCn) => "窗口",
        (MenuDisplayWindow, ZhTw) => "視窗",
        (MenuDisplayWindow, Ja) => "ウィンドウ",
        (MenuDisplayWindow, En) => "Window",

        (MenuDisplayFill, ZhCn) => "铺满",
        (MenuDisplayFill, ZhTw) => "鋪滿",
        (MenuDisplayFill, Ja) => "全面",
        (MenuDisplayFill, En) => "Fill",

        (FullscreenTitle, ZhCn) => "全屏模式",
        (FullscreenTitle, ZhTw) => "全螢幕模式",
        (FullscreenTitle, Ja) => "フルスクリーンモード",
        (FullscreenTitle, En) => "Fullscreen Mode",

        (FullscreenOff, ZhCn) => "窗口",
        (FullscreenOff, ZhTw) => "視窗",
        (FullscreenOff, Ja) => "ウィンドウ",
        (FullscreenOff, En) => "Windowed",

        (FullscreenOn, ZhCn) => "全屏",
        (FullscreenOn, ZhTw) => "全螢幕",
        (FullscreenOn, Ja) => "フルスクリーン",
        (FullscreenOn, En) => "Fullscreen",

        (AspectRatioTitle, ZhCn) => "画面比例",
        (AspectRatioTitle, ZhTw) => "畫面比例",
        (AspectRatioTitle, Ja) => "画面比率",
        (AspectRatioTitle, En) => "Aspect Ratio",

        (DialogOpacityTitle, ZhCn) => "对话框不透明度",
        (DialogOpacityTitle, ZhTw) => "對話框不透明度",
        (DialogOpacityTitle, Ja) => "ダイアログ不透明度",
        (DialogOpacityTitle, En) => "Dialogue Opacity",

        (MouseParallaxTitle, ZhCn) => "鼠标视差效果",
        (MouseParallaxTitle, ZhTw) => "滑鼠視差效果",
        (MouseParallaxTitle, Ja) => "マウス視差効果",
        (MouseParallaxTitle, En) => "Mouse Parallax Effect",

        (GraphicsBackendTitle, ZhCn) => "渲染后端",
        (GraphicsBackendTitle, ZhTw) => "渲染後端",
        (GraphicsBackendTitle, Ja) => "レンダリングバックエンド",
        (GraphicsBackendTitle, En) => "Render Backend",

        (GraphicsBackendAuto, ZhCn) => "自动",
        (GraphicsBackendAuto, ZhTw | Ja) => "自動",
        (GraphicsBackendAuto, En) => "Auto",

        (ToggleOn, ZhCn) => "开启",
        (ToggleOn, ZhTw) => "開啟",
        (ToggleOn, Ja) => "オン",
        (ToggleOn, En) => "On",

        (ToggleOff, ZhCn) => "关闭",
        (ToggleOff, ZhTw) => "關閉",
        (ToggleOff, Ja) => "オフ",
        (ToggleOff, En) => "Off",

        (TypewriterSpeedTitle, ZhCn) => "文字显示速度",
        (TypewriterSpeedTitle, ZhTw) => "文字顯示速度",
        (TypewriterSpeedTitle, Ja) => "文字表示速度",
        (TypewriterSpeedTitle, En) => "Text Reveal Speed",

        (TypewriterSpeedInstant, ZhCn) => "瞬间",
        (TypewriterSpeedInstant, ZhTw | Ja) => "瞬間",
        (TypewriterSpeedInstant, En) => "Instant",

        (TypewriterPreviewTitle, ZhCn) => "实时预览",
        (TypewriterPreviewTitle, ZhTw) => "即時預覽",
        (TypewriterPreviewTitle, Ja) => "ライブプレビュー",
        (TypewriterPreviewTitle, En) => "Live Preview",

        (PunctuationPauseTitle, ZhCn) => "标点符号停顿",
        (PunctuationPauseTitle, ZhTw) => "標點停頓",
        (PunctuationPauseTitle, Ja) => "句読点ポーズ",
        (PunctuationPauseTitle, En) => "Punctuation Pause",

        (FastForwardTitle, ZhCn) => "快进按钮模式",
        (FastForwardTitle, ZhTw) => "快轉按鈕模式",
        (FastForwardTitle, Ja) => "早送りボタンモード",
        (FastForwardTitle, En) => "Fast-Forward Mode",

        (FastForwardRead, ZhCn) => "已读",
        (FastForwardRead, ZhTw) => "已讀",
        (FastForwardRead, Ja) => "既読",
        (FastForwardRead, En) => "Read",

        (FastForwardForce, ZhCn) => "强制",
        (FastForwardForce, ZhTw | Ja) => "強制",
        (FastForwardForce, En) => "Force",

        (MouseRollbackTitle, ZhCn) => "鼠标回退行为",
        (MouseRollbackTitle, ZhTw) => "滑鼠回退行為",
        (MouseRollbackTitle, Ja) => "マウスロールバック操作",
        (MouseRollbackTitle, En) => "Mouse Scroll Back Action",

        (MouseRollbackRewind, ZhCn) => "回退剧情",
        (MouseRollbackRewind, ZhTw) => "回退劇情",
        (MouseRollbackRewind, Ja) => "シーンを巻き戻す",
        (MouseRollbackRewind, En) => "Rewind Story",

        (MouseRollbackHistory, ZhCn) => "打开观看记录",
        (MouseRollbackHistory, ZhTw) => "開啟觀看記錄",
        (MouseRollbackHistory, Ja) => "既読履歴を開く",
        (MouseRollbackHistory, En) => "Open History Log",

        (MusicEnabledTitle, ZhCn) => "背景音乐",
        (MusicEnabledTitle, ZhTw) => "背景音樂",
        (MusicEnabledTitle, Ja) => "BGM",
        (MusicEnabledTitle, En) => "Background Music",

        (MusicVolumeTitle, ZhCn) => "音乐音量",
        (MusicVolumeTitle, ZhTw) => "音樂音量",
        (MusicVolumeTitle, Ja) => "音楽音量",
        (MusicVolumeTitle, En) => "Music Volume",

        (SoundVolumeTitle, ZhCn) => "音效音量",
        (SoundVolumeTitle, ZhTw) => "音效音量",
        (SoundVolumeTitle, Ja) => "効果音音量",
        (SoundVolumeTitle, En) => "Sound Effects Volume",

        (TransitionSpeedTitle, ZhCn) => "转场速度",
        (TransitionSpeedTitle, ZhTw) => "轉場速度",
        (TransitionSpeedTitle, Ja) => "トランジション速度",
        (TransitionSpeedTitle, En) => "Transition Speed",

        (FpsOverlayTitle, ZhCn) => "FPS 显示",
        (FpsOverlayTitle, ZhTw) => "FPS 顯示",
        (FpsOverlayTitle, Ja) => "FPS 表示",
        (FpsOverlayTitle, En) => "FPS Overlay",

        (LiveLogTitle, ZhCn) => "实时写入下载目录日志",
        (LiveLogTitle, ZhTw) => "即時寫入下載目錄日誌",
        (LiveLogTitle, Ja) => "ダウンロードへリアルタイムログ出力",
        (LiveLogTitle, En) => "Live Log to Downloads",

        (StaticScanlineTitle, ZhCn) => "静态扫描线透明度",
        (StaticScanlineTitle, ZhTw) => "靜態掃描線透明度",
        (StaticScanlineTitle, Ja) => "静的走査線の不透明度",
        (StaticScanlineTitle, En) => "Static Scanline Opacity",

        (AnimatedScanlineTitle, ZhCn) => "动态扫描线透明度",
        (AnimatedScanlineTitle, ZhTw) => "動態掃描線透明度",
        (AnimatedScanlineTitle, Ja) => "動的走査線の不透明度",
        (AnimatedScanlineTitle, En) => "Animated Scanline Opacity",

        (FrameRateLimitTitle, ZhCn) => "帧率限制",
        (FrameRateLimitTitle, ZhTw) => "幀率限制",
        (FrameRateLimitTitle, Ja) => "フレームレート制限",
        (FrameRateLimitTitle, En) => "Frame Rate Limit",

        (FrameRateUnlimited, ZhCn) => "跑满",
        (FrameRateUnlimited, ZhTw) => "跑滿",
        (FrameRateUnlimited, Ja) => "無制限",
        (FrameRateUnlimited, En) => "Unlimited",

        (AboutStaffSubtitle, ZhCn) => "制作人员与素材鸣谢",
        (AboutStaffSubtitle, ZhTw) => "製作人員與素材鳴謝",
        (AboutStaffSubtitle, Ja) => "スタッフ・素材クレジット",
        (AboutStaffSubtitle, En) => "Development & asset credits",

        (AboutProjectSubtitle, ZhCn) => "项目与引擎信息",
        (AboutProjectSubtitle, ZhTw) => "專案與引擎資訊",
        (AboutProjectSubtitle, Ja) => "プロジェクト・エンジン情報",
        (AboutProjectSubtitle, En) => "Project & engine information",

        (AboutProjectName, ZhCn) => "项目名称",
        (AboutProjectName, ZhTw) => "專案名稱",
        (AboutProjectName, Ja) => "プロジェクト名",
        (AboutProjectName, En) => "Project name",

        (AboutGameEngine, ZhCn) => "游戏引擎",
        (AboutGameEngine, ZhTw) => "遊戲引擎",
        (AboutGameEngine, Ja) => "ゲームエンジン",
        (AboutGameEngine, En) => "Game engine",

        (AboutFooter, _) => "THANK YOU FOR PLAYING.",
    }
}

/// 格式化删除存档确认文案。
pub fn format_delete_save_confirm(slot_id: &str, lang: UiLang) -> String {
    match lang {
        UiLang::ZhCn => format!("确定要删除档位 {slot_id} 的存档吗？\n此操作不可撤销。"),
        UiLang::ZhTw => format!("確定要刪除檔位 {slot_id} 的存檔嗎？\n此操作無法撤銷。"),
        UiLang::Ja => format!("スロット {slot_id} のセーブデータを削除しますか？\nこの操作は取り消せません。"),
        UiLang::En => format!("Are you sure you want to delete the save in slot {slot_id}?\nThis action cannot be undone."),
    }
}

/// 格式化打字速度标签（`>= 200` 或 `<= 0` 显示「瞬间」）。
pub fn format_typewriter_speed(cps: f32, lang: UiLang) -> String {
    let v = cps.round() as i32;
    if v <= 0 || v >= 200 {
        return ui_text(UiTextKey::TypewriterSpeedInstant, lang).to_string();
    }
    match lang {
        UiLang::ZhCn | UiLang::ZhTw => format!("{v} 字/秒"),
        UiLang::Ja => format!("{v} 文字/秒"),
        UiLang::En => format!("{v} CPS"),
    }
}

/// 格式化转场速度档位标签。
pub fn format_transition_speed(speed: &str, lang: UiLang) -> String {
    let (zh, tw, ja, en, ms) = match speed {
        "medium" => ("中", "中", "標準", "Medium", 300),
        "slow" => ("慢", "慢", "遅い", "Slow", 500),
        _ => ("快", "快", "速い", "Fast", 150),
    };
    match lang {
        UiLang::ZhCn => format!("{zh}（{ms} ms）"),
        UiLang::ZhTw => format!("{tw}（{ms} ms）"),
        UiLang::Ja => format!("{ja}（{ms} ms）"),
        UiLang::En => format!("{en} ({ms} ms)"),
    }
}

/// 格式化帧率限制档位标签。
pub fn format_fps_limit(limit: u32, lang: UiLang) -> String {
    if limit == 0 {
        return ui_text(UiTextKey::FrameRateUnlimited, lang).to_string();
    }
    match lang {
        UiLang::En => format!("{limit} FPS"),
        _ => format!("{limit}"),
    }
}

/// 将底层 `wgpu::Backend` 名称（如 `"Dx12"` / `"Gl"`）规范化为面向玩家的展示名。
pub fn normalize_active_backend_name(raw: &str) -> &str {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "dx12" | "d3d12" | "directx 12" | "directx12" => "DirectX 12",
        "vulkan" | "vk" => "Vulkan",
        "metal" => "Metal",
        "gl" | "opengl" => "OpenGL",
        "browserwebgpu" | "webgpu" => "WebGPU",
        _ => trimmed,
    }
}

/// 格式化图形渲染后端选项名（`Auto` 走 4 语种本地化，其余为通用图形 API 名称）。
pub fn format_graphics_backend_name(choice: GraphicsBackendChoice, lang: UiLang) -> &'static str {
    match choice {
        GraphicsBackendChoice::Auto => ui_text(UiTextKey::GraphicsBackendAuto, lang),
        GraphicsBackendChoice::Metal => "Metal",
        GraphicsBackendChoice::Vulkan => "Vulkan",
        GraphicsBackendChoice::Dx12 => "DirectX 12",
        GraphicsBackendChoice::Opengl => "OpenGL",
    }
}

/// 格式化“自动”渲染后端选项标签；当前处于自动模式且已知实际激活后端时附带当前后端状态。
pub fn format_graphics_backend_auto_label(
    selected_is_auto: bool,
    active_backend_name: &str,
    lang: UiLang,
) -> String {
    let auto_label = ui_text(UiTextKey::GraphicsBackendAuto, lang);
    let active = normalize_active_backend_name(active_backend_name);
    if !selected_is_auto || active.is_empty() {
        return auto_label.to_string();
    }
    match lang {
        UiLang::En => format!("{auto_label} ({active})"),
        _ => format!("{auto_label}（{active}）"),
    }
}

/// 格式化切换渲染后端的二次确认文案（重启生效，局内额外提示未保存进度将丢失）。
pub fn format_switch_backend_confirm(
    choice: GraphicsBackendChoice,
    in_game: bool,
    lang: UiLang,
) -> String {
    let name = format_graphics_backend_name(choice, lang);
    match (lang, in_game) {
        (UiLang::ZhCn, true) => {
            format!("确定切换为 {name} 吗？\n游戏将立即重启，未保存的进度将会丢失。")
        }
        (UiLang::ZhCn, false) => format!("确定切换为 {name} 吗？\n游戏将立即重启以生效。"),
        (UiLang::ZhTw, true) => {
            format!("確定切換為 {name} 嗎？\n遊戲將立即重啟，未保存的進度將會遺失。")
        }
        (UiLang::ZhTw, false) => format!("確定切換為 {name} 嗎？\n遊戲將立即重啟以生效。"),
        (UiLang::Ja, true) => {
            format!("{name} に切り替えますか？\n再起動され、未保存の進行状況は失われます。")
        }
        (UiLang::Ja, false) => format!("{name} に切り替えますか？\n反映のためゲームを再起動します。"),
        (UiLang::En, true) => {
            format!("Switch render backend to {name}?\nThe game will restart and unsaved progress will be lost.")
        }
        (UiLang::En, false) => {
            format!("Switch render backend to {name}?\nThe game will restart to apply changes.")
        }
    }
}
