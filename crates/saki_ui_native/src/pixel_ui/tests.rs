use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use saki_assets::{
    AboutStaffEntry, ClickEasterEggConfig, FontAssetConfig, MidlineSwitchConfig, ProjectConfig,
    SpeakerNameboxConfig,
};
use saki_renderer::UiDrawCommand;
use saki_vm::{ActiveScreen, ChoiceItem, ExtendedUiState, OpeningEchoSpec, UiCommand, UiState};

use crate::pixel_ui::draw_helpers::{PixelThemePalette, palette, parse_hex_rgba};
use crate::pixel_ui::l10n::{
    TooltipKey, UiLang, UiTextKey, format_countdown_content, format_delete_save_confirm,
    format_fps_limit, format_top_right_status, format_transition_speed, format_typewriter_speed,
    read_tag_label, resolve_staff_alias, tooltip, typewriter_preview_lines, ui_text, window_title,
};
use crate::pixel_ui::main_menu::{
    LOADING_TRAIL_LENGTH, compute_loading_bar_pieces, compute_loading_progress,
    compute_main_menu_opacities, loading_piece_trail_alpha,
};
use crate::pixel_ui::stage_dialogue::{
    DialogueLayout1080p, branch_button_asset_and_height, compute_dialogue_max_scroll,
    compute_stage_frame_rect, format_protagonist_avatar_path, resolve_namebox_for_state,
    resolve_protagonist_avatar_expr, split_status_number_runs,
};
use crate::pixel_ui::{
    LoadingKind, LoadingOverlayState, PIXEL_LOGICAL_H, PIXEL_LOGICAL_W, PixelHostAction,
    PixelHostInput, PixelUiRuntime,
};
use crate::text::TextEngine;

fn sample_project_config() -> Arc<ProjectConfig> {
    let mut cfg = ProjectConfig::default();
    cfg.pixel_ui.stage_backdrop = Some("Assets/gui/title_background.png".into());
    cfg.pixel_ui.window_title = BTreeMap::from([
        ("zh_cn".into(), "示例视觉小说".into()),
        ("en".into(), "Sample Visual Novel".into()),
    ]);
    cfg.pixel_ui.font_stacks = BTreeMap::from([
        ("ui".into(), vec!["PixelUI".into()]),
        ("dialogue".into(), vec!["PixelBody".into()]),
        ("hud_number".into(), vec!["PixelNum".into()]),
        ("fallback".into(), vec!["PixelBody".into()]),
    ]);
    cfg.pixel_ui.main_menu.bg_video = Some("Assets/gui/menu_bg.mp4".into());
    cfg.pixel_ui.main_menu.loop_start_secs = 10.01;
    cfg.pixel_ui.main_menu.loop_end_secs = 29.95;
    cfg.pixel_ui.main_menu.buttons_fade_start_secs = 4.833;
    cfg.pixel_ui.main_menu.buttons_fade_end_secs = 6.625;
    cfg.pixel_ui.main_menu.quit_fade_delay_secs = 0.42;
    cfg.pixel_ui.loading.segment_count = 54;
    cfg.pixel_ui.loading.startup_secs = 2.0;
    cfg.pixel_ui.loading.new_game_secs = 4.0;
    cfg.pixel_ui.loading.quit_secs = 2.0;
    cfg.pixel_ui.glitch_videos = vec!["Assets/gui/test_glitch.webm".into()];

    cfg.hud.default_remaining_days = Some(61);
    cfg.hud.default_progress_percent = Some(1);

    cfg.dialogue_ext.default_namebox = Some("gui/say/namebox.png".into());
    cfg.dialogue_ext.protagonist_avatar_template = Some("gui/player/{expr}.png".into());
    cfg.dialogue_ext.protagonist_display_names = vec!["Hero".into(), "Me".into()];
    cfg.dialogue_ext.nameboxes = vec![
        SpeakerNameboxConfig {
            speakers: vec!["heroine_a".into()],
            asset: "gui/say/namebox_a.png".into(),
            text_color: Some("#FFEBD5EA".into()),
        },
        SpeakerNameboxConfig {
            speakers: vec!["heroine_b".into()],
            asset: "gui/say/namebox_b.png".into(),
            text_color: Some("#FFEBD5EA".into()),
        },
    ];
    cfg.dialogue_ext.midline_expression_switches = vec![MidlineSwitchConfig {
        tag: "calm_then_shy".into(),
        from_expr: "calm".into(),
        to_expr: "shy".into(),
        trigger_chars: vec!["啊".into(), "!".into()],
    }];

    Arc::new(cfg)
}

#[test]
fn l10n_four_languages_tooltips_formats_and_config_overrides() {
    let cfg = sample_project_config();

    // 1. 4 语种 Tooltip
    assert_eq!(tooltip(TooltipKey::HideDialogue, UiLang::ZhCn), "隐藏对话栏");
    assert_eq!(tooltip(TooltipKey::HideDialogue, UiLang::ZhTw), "隱藏對話欄");
    assert_eq!(tooltip(TooltipKey::HideDialogue, UiLang::Ja), "会話欄を非表示");
    assert_eq!(tooltip(TooltipKey::HideDialogue, UiLang::En), "Hide dialogue");
    assert_eq!(tooltip(TooltipKey::Review, UiLang::Ja), "バックログ");
    assert_eq!(tooltip(TooltipKey::Delete, UiLang::En), "Delete");

    // 2. 配置驱动顶栏标题与已读徽标
    assert_eq!(window_title(&cfg.pixel_ui, UiLang::ZhCn), "示例视觉小说");
    assert_eq!(window_title(&cfg.pixel_ui, UiLang::En), "Sample Visual Novel");
    assert_eq!(
        window_title(&ProjectConfig::default().pixel_ui, UiLang::En),
        "Visual Novel"
    );
    assert_eq!(read_tag_label(UiLang::ZhCn), "已读");
    assert_eq!(read_tag_label(UiLang::Ja), "既読");
    assert_eq!(read_tag_label(UiLang::En), "READ");

    // 3. 顶部状态与倒计时弹窗
    assert_eq!(
        format_top_right_status(&cfg.hud, Some(62), Some(0), UiLang::ZhCn),
        "剩余时间062 天 现有进度：000%"
    );
    assert_eq!(
        format_top_right_status(&cfg.hud, None, None, UiLang::En),
        "061 Days Left 001% Complete"
    );
    assert_eq!(
        format_countdown_content(&cfg.hud, 62, 0, UiLang::ZhCn),
        "剩余：62天\n进度：0%"
    );
    assert_eq!(
        format_countdown_content(&cfg.hud, 62, 0, UiLang::En),
        "Days left: 62\nProgress: 0%"
    );

    // 4. 设置、打字机预览与配置驱动彩蛋别名
    assert_eq!(format_typewriter_speed(200.0, UiLang::ZhCn), "瞬间");
    assert_eq!(format_typewriter_speed(50.0, UiLang::En), "50 CPS");
    assert_eq!(format_transition_speed("fast", UiLang::ZhCn), "快（150 ms）");
    assert_eq!(format_transition_speed("slow", UiLang::En), "Slow (500 ms)");
    assert_eq!(format_fps_limit(0, UiLang::ZhCn), "跑满");
    assert_eq!(format_fps_limit(60, UiLang::En), "60 FPS");
    assert_eq!(ui_text(UiTextKey::SettingsVideo, UiLang::En), "Graphics");
    assert!(format_delete_save_confirm("1-1", UiLang::ZhCn).contains("1-1"));
    assert_eq!(
        typewriter_preview_lines(&cfg.dialogue_ext, UiLang::ZhCn).len(),
        2
    );

    let staff_entry = AboutStaffEntry {
        role: "Programming".into(),
        role_i18n: Default::default(),
        name: "Lead Dev".into(),
        easter_egg: Some(ClickEasterEggConfig {
            clicks: 5,
            window_ms: 1500,
            aliases: vec!["Lead Dev".into(), "Alias One".into(), "Alias Two".into()],
        }),
    };
    assert_eq!(resolve_staff_alias(&staff_entry, 0), "Lead Dev");
    assert_eq!(resolve_staff_alias(&staff_entry, 1), "Alias One");
    assert_eq!(resolve_staff_alias(&staff_entry, 2), "Alias Two");
}

#[test]
fn main_menu_timeline_fade_skip_and_loop() {
    let cfg = sample_project_config();
    let mm_cfg = &cfg.pixel_ui.main_menu;

    // 4.833s 之前按钮全隐
    let (m0, q0) = compute_main_menu_opacities(mm_cfg, 4.0, false);
    assert_eq!(m0, 0.0);
    assert_eq!(q0, 0.0);

    // 4.833s..6.625s 中点约 0.5，QUIT 仍为 0
    let mid = (mm_cfg.buttons_fade_start_secs + mm_cfg.buttons_fade_end_secs) * 0.5;
    let (mm, qm) = compute_main_menu_opacities(mm_cfg, mid, false);
    assert!((mm - 0.5).abs() < 0.01);
    assert_eq!(qm, 0.0);

    // 6.625s 时主按钮满显，+0.21s 时 QUIT 约 0.5
    let (m1, q1) = compute_main_menu_opacities(mm_cfg, mm_cfg.buttons_fade_end_secs + 0.21, false);
    assert_eq!(m1, 1.0);
    assert!((q1 - 0.5).abs() < 0.01);

    // 全部满显
    let quit_end = mm_cfg.buttons_fade_end_secs + mm_cfg.quit_fade_delay_secs;
    let (m2, q2) = compute_main_menu_opacities(mm_cfg, quit_end + 0.1, false);
    assert_eq!(m2, 1.0);
    assert_eq!(q2, 1.0);

    // 双击跳过后无论视频时间如何均立即满显，且发出 seek(loop_start_secs)
    let (ms, qs) = compute_main_menu_opacities(mm_cfg, 1.0, true);
    assert_eq!((ms, qs), (1.0, 1.0));

    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());
    rt.dismiss_loading_for_test();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;
    state.in_game = false;

    rt.handle_double_click([960.0, 540.0], &state);
    let host = PixelHostInput {
        bg_video_pos_secs: 2.0,
        bg_video_ready: true,
        ..Default::default()
    };
    let out = rt.build_frame(&state, &host);
    assert!(out.want_bg_video);
    assert_eq!(out.want_bg_video_seek, Some(mm_cfg.loop_start_secs));
    assert!(out.sounds.iter().any(|s| s == "ui_click"));

    // 播到尾部 29.96s 时自动无缝循环到 loop_start_secs
    let host_end = PixelHostInput {
        bg_video_pos_secs: 29.96,
        bg_video_ready: true,
        ..Default::default()
    };
    let out_loop = rt.build_frame(&state, &host_end);
    assert_eq!(out_loop.want_bg_video_seek, Some(mm_cfg.loop_start_secs));
}

#[test]
fn loading_bar_54_pieces_trail_and_quit_force_quit() {
    let cfg = sample_project_config();

    // 1. 54 节拼片周期、翻转与居中校验
    let pieces = compute_loading_bar_pieces(54, PIXEL_LOGICAL_W * 0.5, 530.0);
    assert_eq!(pieces.len(), 54);
    assert_eq!((pieces[0].variant, pieces[0].flip_y), (1, false));
    assert_eq!((pieces[1].variant, pieces[1].flip_y), (2, false));
    assert_eq!((pieces[2].variant, pieces[2].flip_y), (3, false));
    assert_eq!((pieces[3].variant, pieces[3].flip_y), (1, true));
    assert_eq!((pieces[4].variant, pieces[4].flip_y), (2, true));
    assert_eq!((pieces[5].variant, pieces[5].flip_y), (3, true));
    // 拼片重叠量验证：bar1(33) - 5 = 28, bar2(39) - 7 = 32, bar3(37) - 4 = 33
    assert!((pieces[1].rect[0] - pieces[0].rect[0] - 28.0).abs() < 0.01);
    assert!((pieces[2].rect[0] - pieces[1].rect[0] - 32.0).abs() < 0.01);
    assert!((pieces[3].rect[0] - pieces[2].rect[0] - 33.0).abs() < 0.01);
    let left_edge = pieces.first().unwrap().rect[0];
    let right_edge = pieces.last().unwrap().rect[0] + pieces.last().unwrap().rect[2];
    assert!(((left_edge + right_edge) * 0.5 - PIXEL_LOGICAL_W * 0.5).abs() < 0.5);

    // 2. 9 节拖尾衰减：offset 0 -> 1.0, offset 8 -> 0.2, offset 9 -> None
    assert_eq!(
        loading_piece_trail_alpha(20, 20, LOADING_TRAIL_LENGTH),
        Some(1.0)
    );
    assert!((loading_piece_trail_alpha(16, 20, LOADING_TRAIL_LENGTH).unwrap() - 0.6).abs() < 1e-4);
    assert!((loading_piece_trail_alpha(12, 20, LOADING_TRAIL_LENGTH).unwrap() - 0.2).abs() < 1e-4);
    assert_eq!(loading_piece_trail_alpha(11, 20, LOADING_TRAIL_LENGTH), None);
    assert_eq!(loading_piece_trail_alpha(21, 20, LOADING_TRAIL_LENGTH), None);

    // 3. 新游戏 4s 受控进度：未进入完成态时最高钳制 0.92，完成态冲到 1.0
    let mut ng = LoadingOverlayState::new_game_from_config(&cfg.pixel_ui.loading);
    ng.elapsed = 4.0;
    assert!((compute_loading_progress(&ng) - 0.92).abs() < 0.001);
    ng.completion_elapsed = Some(0.36);
    assert!((compute_loading_progress(&ng) - 1.0).abs() < 0.001);

    // 4. 退出加载页 2s 完成后自动发出 ForceQuit
    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg);
    rt.start_loading(LoadingKind::Quit);
    let state = UiState::default();
    let mut saw_force_quit = false;
    for _ in 0..25 {
        let host = PixelHostInput {
            dt: 0.1,
            ..Default::default()
        };
        let out = rt.build_frame(&state, &host);
        if out.host_actions.contains(&PixelHostAction::ForceQuit) {
            saw_force_quit = true;
            break;
        }
    }
    assert!(
        saw_force_quit,
        "Quit loading screen must emit PixelHostAction::ForceQuit after 2s"
    );
}

#[test]
fn dialogue_18_elements_exact_1080p_coords_and_stage_frame() {
    let cfg = sample_project_config();
    let rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());

    // 1. 25.5:9 画中画舞台框精确坐标校验（1080p）
    let (stage, u_scale) = compute_stage_frame_rect(PIXEL_LOGICAL_W, PIXEL_LOGICAL_H, true);
    assert!((u_scale - 1.14019).abs() < 0.001);
    assert!((stage[0] - 75.96).abs() < 0.1, "frameLeft={}", stage[0]);
    assert!((stage[1] - 88.94).abs() < 0.1, "frameTop={}", stage[1]);
    assert!((stage[2] - 1768.08).abs() < 0.1, "frameWidth={}", stage[2]);
    assert!((stage[3] - 624.03).abs() < 0.1, "frameHeight={}", stage[3]);

    // 2. 对话框全部 18 个元素精确 1080p 坐标核对
    let l = DialogueLayout1080p::STANDARD;
    assert_eq!(l.background, [438.0, 750.0, 1170.0, 300.0]);
    assert_eq!(l.avatar, [150.0, 750.0, 282.0, 300.0]);
    assert_eq!(l.line, [60.0, 750.0, 1800.0, 300.0]);
    assert!((l.text_viewport_ordinary[0] - 462.0).abs() < 0.01);
    assert!((l.text_viewport_ordinary[1] - 816.0).abs() < 0.01);
    assert!((l.text_viewport_ordinary[2] - 1122.0).abs() < 0.01);
    assert!((l.text_viewport_ordinary[3] - 182.7).abs() < 0.05);
    assert_eq!(l.text_viewport_authored, [462.0, 816.0, 1122.0, 222.0]);
    assert_eq!(l.namebox, [438.0, 750.0, 282.0, 48.0]);
    assert_eq!(l.read_tag, [1512.0, 750.0, 96.0, 48.0]);
    assert_eq!(l.auto, [1608.0, 750.0, 78.0, 126.0]);
    assert_eq!(l.skip, [1692.0, 750.0, 78.0, 126.0]);
    assert_eq!(l.pause, [1608.0, 882.0, 162.0, 120.0]);
    assert_eq!(l.lock, [1608.0, 1008.0, 78.0, 42.0]);
    assert_eq!(l.other, [1692.0, 1008.0, 78.0, 42.0]);
    assert_eq!(l.dontsee, [72.0, 834.0, 54.0, 42.0]);
    assert_eq!(l.quicksave, [66.0, 912.0, 66.0, 66.0]);
    assert_eq!(l.quickload, [66.0, 984.0, 66.0, 66.0]);
    assert_eq!(l.save, [1782.0, 834.0, 72.0, 66.0]);
    assert_eq!(l.load, [1782.0, 906.0, 72.0, 66.0]);
    assert_eq!(l.settings, [1782.0, 978.0, 72.0, 72.0]);
    assert_eq!(l.hidden_line, [66.0, 1044.0, 1722.0, 6.0]);
    assert_eq!(l.hidden_toggle, [72.0, 1008.0, 54.0, 42.0]);

    // 3. 3 行滚动视口计算（单行 60.9px，3 行 182.7px）
    assert_eq!(compute_dialogue_max_scroll(182.7, 182.7), 0.0);
    assert!((compute_dialogue_max_scroll(304.5, 182.7) - 121.8).abs() < 0.05);

    // 4. 配置驱动行中切表情：在触发字 '啊' 之后切换表情，并按模板拼路径
    let tags = vec!["calm_then_shy".to_string()];
    let full = "等等，啊……别看这边。";
    assert_eq!(
        resolve_protagonist_avatar_expr(&cfg.dialogue_ext, &tags, None, full, "等等，", &[])
            .as_deref(),
        Some("calm")
    );
    assert_eq!(
        resolve_protagonist_avatar_expr(&cfg.dialogue_ext, &tags, None, full, "等等，啊", &[])
            .as_deref(),
        Some("shy")
    );
    assert_eq!(
        format_protagonist_avatar_path(&cfg.dialogue_ext, "shy"),
        "gui/player/shy.png"
    );

    // 5. 配置驱动名牌贴图与文字色映射（优先消费 ext.active_namebox，否则查 dialogue_ext.nameboxes）
    let mut state = UiState::default();
    state.dialogue.speaker_id = "heroine_a".into();
    let (nb_img, nb_col) = resolve_namebox_for_state(&rt, &state);
    assert_eq!(nb_img, "gui/say/namebox_a.png");
    assert_eq!(nb_col, palette::HEROINE_SPEAKER_TEXT);

    state.dialogue.speaker_id = "hero".into();
    let (nb_def, nb_def_col) = resolve_namebox_for_state(&rt, &state);
    assert_eq!(nb_def, "gui/say/namebox.png");
    assert_eq!(nb_def_col, palette::BRAND_PURPLE_SPEAKER);

    state.extended = Some(ExtendedUiState {
        active_namebox: Some("gui/say/namebox_override.png".into()),
        active_namebox_color: Some("#FF112233".into()),
        ..Default::default()
    });
    let (nb_ext, nb_ext_col) = resolve_namebox_for_state(&rt, &state);
    assert_eq!(nb_ext, "gui/say/namebox_override.png");
    assert_eq!(nb_ext_col, parse_hex_rgba("#FF112233", [0.0; 4]));

    // 6. 状态栏数字分段与分支按钮高度
    let runs = split_status_number_runs("剩余时间062 天 现有进度：000%");
    assert!(runs.iter().any(|(s, is_num)| s == "062" && *is_num));
    assert!(runs.iter().any(|(s, is_num)| s == "000%" && *is_num));
    assert_eq!(branch_button_asset_and_height(1), ("gui/say/branch_button1.png", 86.21));
    assert_eq!(branch_button_asset_and_height(2), ("gui/say/branch_button2.png", 156.74));
    assert_eq!(branch_button_asset_and_height(3), ("gui/say/branch_button3.png", 227.27));
}

#[test]
fn dialogue_3_line_scrolling_and_choice_keyboard_selection() {
    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt.dismiss_loading_for_test();

    let mut state = UiState::default();
    state.in_game = true;
    state.screen = ActiveScreen::Dialogue;
    state.dialogue.visible = true;
    state.dialogue.speaker = "Partner".into();
    state.dialogue.speaker_id = "heroine_a".into();
    state.dialogue.is_read = true;
    // 构造超过 3 行的长对白
    let long_text = "这是一段非常非常长的测试对白，用于验证在 1122px 宽、42px 字号、1.45 倍行高的三行裁剪视口下能够精确折行并触发自动滚动条。".repeat(3);
    state.dialogue.text = long_text.clone();
    state.dialogue.full_text = long_text;
    state.dialogue.typewriter_done = true;
    state.dialogue.skip_mode = true;
    state.extended = Some(ExtendedUiState {
        location_key: Some("plaza_night".into()),
        location_display_text: Some("中央广场・夜晚".into()),
        remaining_days: Some(62),
        progress_percent: Some(0),
        ..Default::default()
    });

    let out = rt.build_frame(&state, &PixelHostInput::default());
    assert!(out.stage_viewport_active);
    assert!(out.stage_viewport_rect.is_some());
    assert!(
        rt.dialogue.max_scroll > 10.0,
        "Expected >3 lines to produce max_scroll > 10, got {}",
        rt.dialogue.max_scroll
    );
    assert!(
        out.commands.iter().any(|c| matches!(c, UiDrawCommand::PushClip(_))),
        "Dialogue box should emit PushClip for avatar and 3-line body viewport"
    );

    // 测试分支选项键盘上下选择 + Enter 提交
    state.dialogue.skip_mode = false;
    state.choices = vec![
        ChoiceItem {
            index: 0,
            caption: "选项一".into(),
        },
        ChoiceItem {
            index: 1,
            caption: "选项二".into(),
        },
    ];
    let _ = rt.build_frame(&state, &PixelHostInput::default());
    rt.handle_key_down("ArrowDown", false, &state, false);
    rt.handle_key_down("ArrowDown", false, &state, false);
    rt.handle_key_down("Enter", false, &state, false);
    let out2 = rt.build_frame(&state, &PixelHostInput::default());
    assert!(out2.vm_commands.contains(&UiCommand::Choose(1)));
}

#[test]
fn pixel_vertical_text_font_fallbacks_and_palette_overrides() {
    let mut engine = TextEngine::new();
    engine.set_pixel_font_fallbacks(vec!["FallbackPixel".into(), "BackupSans".into()]);
    assert_eq!(engine.pixel_font_fallbacks(), &["FallbackPixel", "BackupSans"]);

    // 空资产目录下调用 register_project_fonts 不崩溃且返回 0
    let missing_fonts = vec![FontAssetConfig {
        path: "Assets/fonts/nonexistent_sample.ttf".into(),
        aliases: vec!["SampleFont".into()],
        fallback_for: vec!["PrimaryFont".into()],
    }];
    assert_eq!(engine.register_project_fonts(&[], None, &missing_fonts), 0);

    let (quads, metrics) = engine.layout_pixel_text(
        "测试第一行\n测试第二行",
        [0.0, 0.0, 600.0, 200.0],
        "SampleFont",
        32.0,
        400,
        1.45,
        0.0,
        "left",
        [1.0; 4],
        false,
        false,
        [1.0, 1.0],
        Some("zh-Hans-CN"),
    );
    assert!(!quads.is_empty());
    assert_eq!(metrics.line_count, 2);
    assert!((metrics.total_height - 32.0 * 1.45 * 2.0).abs() < 0.2);
    assert!(metrics.last_caret.is_some());

    // 竖排右→左：第 1 列（"甲乙"）应在最右，第 2 列（"丙丁"）在其左侧
    let (v_quads, bbox) = engine.layout_vertical_text(
        "甲乙\n丙丁",
        [0.0, 0.0, 400.0, 400.0],
        "SampleFont",
        40.0,
        400,
        8.0,
        4.0,
        true,
        "center",
        "center",
        [1.0; 4],
        [1.0, 1.0],
        Some("zh-Hans-CN"),
    );
    assert_eq!(v_quads.len(), 4);
    assert!((bbox[0] - (40.0 * 2.0 + 8.0)).abs() < 0.1);
    assert!((bbox[1] - (40.0 * 2.0 + 4.0)).abs() < 0.1);
    assert!(v_quads[0].rect[0] > v_quads[2].rect[0]);
    assert!(v_quads[0].rect[1] < v_quads[1].rect[1]);

    // Hex 颜色解析与 PixelThemePalette 覆写校验
    let c = parse_hex_rgba("#CC120040", [0.0; 4]);
    assert!((c[3] - 0xCC as f32 / 255.0).abs() < 0.01);
    assert!((c[0] - 0x12 as f32 / 255.0).abs() < 0.01);
    assert!((c[2] - 0x40 as f32 / 255.0).abs() < 0.01);

    let overrides = BTreeMap::from([
        ("backdrop".into(), "#FF102030".into()),
        ("menu_text".into(), "#FFAABBCC".into()),
    ]);
    let pal = PixelThemePalette::from_overrides(&overrides);
    assert_eq!(pal.backdrop, parse_hex_rgba("#FF102030", [0.0; 4]));
    assert_eq!(pal.menu_text, parse_hex_rgba("#FFAABBCC", [0.0; 4]));
    assert_eq!(pal.theme_pink, palette::THEME_PINK);
}

#[test]
fn visual_parity_p0_p1_p2_regressions() {
    use crate::pixel_ui::draw_helpers::{HitAction, TextShadowSpec, push_pixel_text_styled};
    use crate::pixel_ui::menu_space::format_pixel_save_date;
    use saki_renderer::TextureKey;
    use saki_vm::{HistoryEntry, SpecialPopupState};

    let cfg = sample_project_config();

    // 1. push_pixel_text_styled 柔光 blur 钳制
    {
        let mut engine = TextEngine::new();
        let mut cmds = Vec::new();
        let shadows = [TextShadowSpec::glow([0.6, 0.1, 0.8, 0.9], 18.0, 0.0)];
        push_pixel_text_styled(
            &mut cmds,
            &mut engine,
            "062",
            [0.0, 0.0, 200.0, 60.0],
            "PixelNum",
            41.5,
            400,
            1.0,
            0.0,
            "left",
            [1.0; 4],
            &shadows,
            true,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let mut glyph_count = 0usize;
        for cmd in &cmds {
            if let UiDrawCommand::GlyphRun { glyphs } = cmd {
                for g in glyphs {
                    glyph_count += 1;
                    assert!(
                        g.blur <= 1.16,
                        "单字形 UV 钳制 9-tap 柔光下 GlyphQuad.blur 必须 <= 1.15，实际: {}",
                        g.blur
                    );
                }
            }
        }
        assert!(glyph_count > 3);
    }

    // 2. 启动首帧激活 Startup 加载页且屏蔽主菜单按钮热区
    {
        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());
        let mut state = UiState::default();
        state.screen = ActiveScreen::MainMenu;
        let out = rt.build_frame(&state, &PixelHostInput::default());
        assert!(rt.loading.is_some());
        assert!(
            !rt.hit_regions
                .iter()
                .any(|r| matches!(r.action, HitAction::MainMenuStart)),
            "启动加载页激活期间不应注册主菜单按钮热区"
        );
        assert!(
            out.commands.iter().any(|c| matches!(
                c,
                UiDrawCommand::StyledQuad {
                    texture: Some(TextureKey::Asset(p)),
                    ..
                } if p.contains("gui/loading_background.png")
            )) && out.commands.iter().any(|c| matches!(
                c,
                UiDrawCommand::StyledQuad {
                    texture: Some(TextureKey::Asset(p)),
                    ..
                } if p.contains("gui/loading_bar/bar1_")
            )),
            "启动首帧必须绘制加载页底图与 54 节加载进度条"
        );
    }

    // 3. 独立顶栏、舞台底图/外框分离、挂锁状态、144 DPI 顶栏与全屏隐藏
    {
        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());
        rt.dismiss_loading_for_test();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        state.dialogue.text = "测试对白".into();
        state.dialogue.full_text = "测试对白".into();
        state.dialogue.typewriter_done = true;
        state.extended = Some(ExtendedUiState {
            location_key: Some("plaza_night".into()),
            location_display_text: Some("中央广场・夜晚".into()),
            ..Default::default()
        });

        let host_720p = PixelHostInput {
            is_fullscreen: false,
            pixel_scale: [1280.0 / 1920.0, 720.0 / 1080.0],
            ..Default::default()
        };
        let out = rt.build_frame(&state, &host_720p);
        assert!((out.top_bar_height_px - 30.0).abs() < 0.01);
        assert!(!out.top_bar_commands.is_empty());
        assert_eq!(
            out.stage_backdrop_asset.as_deref(),
            Some("Assets/gui/title_background.png")
        );
        assert!(out.stage_border.is_some());
        assert!(out.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/say/unlock.png")
        )));
        state.extended.as_mut().unwrap().playback_controls_locked = true;
        let out_locked = rt.build_frame(&state, &host_720p);
        assert!(out_locked.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/say/lock.png")
        )));

        let host_1080p_dpi144 = PixelHostInput {
            is_fullscreen: false,
            pixel_scale: [1.0, 1.0],
            window_scale_factor: 1.5,
            ..Default::default()
        };
        let out_dpi = rt.build_frame(&state, &host_1080p_dpi144);
        assert!((out_dpi.top_bar_height_px - 45.0).abs() < 0.01);
        assert!((out_dpi.top_bar_virtual_height - 45.0).abs() < 0.01);
        let top_drag = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "topbar_drag")
            .unwrap();
        assert!(top_drag.rect[1] < 0.0 && top_drag.rect[1] + top_drag.rect[3] < 0.0);
        assert!(!top_drag.contains([100.0, 10.0]));
        assert!(top_drag.contains([100.0, -20.0]));

        let host_fs = PixelHostInput {
            is_fullscreen: true,
            ..Default::default()
        };
        let out_fs = rt.build_frame(&state, &host_fs);
        assert_eq!(out_fs.top_bar_height_px, 0.0);
        assert!(out_fs.top_bar_commands.is_empty());
    }

    // 4. 倒计时弹窗加载期间冻结计时 + 消费 opening_echoes + 无场景时铺设 stage_backdrop
    {
        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.extended = Some(ExtendedUiState {
            popup: Some(SpecialPopupState::Countdown {
                days: 62,
                progress: 0,
                target_label: "status_popup_common_d62_p0_1".into(),
                label: "剩余62天".into(),
                is_opening: true,
                echo_count: 2,
                opening_echoes: vec![
                    OpeningEchoSpec {
                        days: 61,
                        dx: -0.25,
                        dy: -0.15,
                    },
                    OpeningEchoSpec {
                        days: 60,
                        dx: 0.25,
                        dy: 0.15,
                    },
                ],
                seq: 1,
            }),
            ..Default::default()
        });
        let _ = rt.build_frame(
            &state,
            &PixelHostInput {
                dt: 0.1,
                ..Default::default()
            },
        );
        assert_eq!(
            rt.overlays.countdown_opening_elapsed, 0.0,
            "加载页未结束前不得推进开场倒计时计时器"
        );
        rt.dismiss_loading_for_test();
        let out = rt.build_frame(
            &state,
            &PixelHostInput {
                dt: 0.1,
                ..Default::default()
            },
        );
        assert!(rt.overlays.countdown_opening_elapsed > 0.05);
        assert_eq!(
            out.stage_backdrop_asset.as_deref(),
            Some("Assets/gui/title_background.png")
        );
        assert!(out.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/title_background.png")
        )));
    }

    // 5. 菜单窗口默认尺寸、日期格式、局内双击推进、设置页精简项、About 无滚动条、画廊悬停与 LOG 滚动条防碰撞
    {
        let ms_def = crate::pixel_ui::MenuSpaceState::default();
        assert_eq!(ms_def.window_rect, [348.0, 81.0, 1224.0, 918.0]);

        assert_eq!(format_pixel_save_date("2026-04-06 13:22"), "2026/04/06");
        assert_eq!(format_pixel_save_date("2026/4/6"), "2026/04/06");
        let legacy = format_pixel_save_date("04-06 13:22");
        assert!(legacy.ends_with("/04/06") && legacy.len() == 10);

        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg);
        rt.dismiss_loading_for_test();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.dialogue.visible = true;
        let _ = rt.build_frame(&state, &PixelHostInput::default());
        rt.handle_double_click([960.0, 500.0], &state);
        let out = rt.build_frame(&state, &PixelHostInput::default());
        assert!(out.vm_commands.contains(&UiCommand::Advance));

        state.screen = ActiveScreen::Settings;
        let _ = rt.build_frame(&state, &PixelHostInput::default());
        assert!(!rt.hit_regions.iter().any(|r| {
            r.id.contains("window_resize_mode")
                || r.id.contains("auto_forward_time")
                || r.id.contains("master_volume")
        }));

        state.screen = crate::pixel_ui::MenuSpaceTab::About.to_screen();
        rt.menu_space.active_tab = Some(crate::pixel_ui::MenuSpaceTab::About);
        let out_about = rt.build_frame(&state, &PixelHostInput::default());
        assert!(!out_about.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/scroll_bar.png")
        )));

        // 画廊模式禁用 hover 与 save_hover.png；Load/Save 模式全 6 格（含空槽位）允许 hover 显示 save_hover.png
        state.screen = ActiveScreen::Gallery;
        rt.mouse_pos = [960.0, 420.0];
        let out_gal = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            !out_gal.commands.iter().any(|c| matches!(
                c,
                UiDrawCommand::StyledQuad {
                    texture: Some(TextureKey::Asset(p)),
                    ..
                } if p.contains("gui/save/save_hover.png")
            )),
            "画廊模式不得绘制 save_hover.png"
        );

        state.screen = ActiveScreen::Load;
        rt.mouse_pos = [960.0, 420.0];
        let out_load_empty = rt.build_frame(&state, &PixelHostInput::default());
        assert!(
            out_load_empty.commands.iter().any(|c| matches!(
                c,
                UiDrawCommand::StyledQuad {
                    texture: Some(TextureKey::Asset(p)),
                    ..
                } if p.contains("gui/save/save_hover.png")
            )),
            "Load 模式空槽位 hover 应绘制 save_hover.png"
        );

        state.screen = ActiveScreen::History;
        state.history = (0..30)
            .map(|i| HistoryEntry {
                index: i,
                speaker: "Hero".into(),
                text: format!("测试历史记录第 {i} 行内容"),
                time_label: String::new(),
                voice: None,
                can_jump: true,
            })
            .collect();
        let _ = rt.build_frame(&state, &PixelHostInput::default());
        let return_top = rt
            .hit_regions
            .iter()
            .find(|r| r.id == "menu_return_btn")
            .unwrap()
            .rect[1];
        let sb_bottom = rt
            .hit_regions
            .iter()
            .find_map(|r| match &r.action {
                HitAction::ScrollbarTrack { track_rect, .. } => {
                    Some(track_rect[1] + track_rect[3])
                }
                _ => None,
            })
            .expect("LOG 应注册滚动条轨道");
        assert!(
            sb_bottom + 12.0 < return_top,
            "LOG 滚动条底端 ({sb_bottom}) 必须位于返回按钮顶边 ({return_top}) 上方"
        );
    }
}

#[test]
fn slider_quantize_dedup_guards_and_independent_sfx() {
    use crate::pixel_ui::MenuSpaceTab;
    use crate::pixel_ui::draw_helpers::HitAction;
    use crate::pixel_ui::menu_space::quantize_slider_value;
    use saki_vm::ConfirmModal;

    // 1. 步进量化规则验证
    assert_eq!(quantize_slider_value("crt_level", 4.6, 10), 5.0);
    assert_eq!(quantize_slider_value("crt_animated_level", 9.7, 10), 10.0);
    assert!((quantize_slider_value("music_volume", 0.52, 20) - 0.50).abs() < 1e-5);
    assert!((quantize_slider_value("sound_volume", 0.53, 20) - 0.55).abs() < 1e-5);
    assert!((quantize_slider_value("dialog_opacity", 0.734, 100) - 0.73).abs() < 1e-5);
    assert_eq!(quantize_slider_value("text_cps", 52.0, 190), 50.0);
    assert_eq!(quantize_slider_value("text_cps", 53.0, 190), 55.0);

    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt.dismiss_loading_for_test();
    let mut state = UiState::default();
    state.in_game = true;
    state.screen = ActiveScreen::Settings;
    state.extended = Some(ExtendedUiState::default());

    let host = PixelHostInput::default();
    let _ = rt.build_frame(&state, &host);
    assert_eq!(rt.menu_space.active_tab, Some(MenuSpaceTab::Settings));

    // 找到 crt_level 滑块热区（若不在首屏则直接定位 text_cps 或 dialog_opacity 滑块）
    let slider_hit = rt
        .hit_regions
        .iter()
        .find(|r| matches!(&r.action, HitAction::SettingsSlider { key, .. } if key == "dialog_opacity"))
        .cloned()
        .expect("设置页首屏应注册 dialog_opacity 滑块热区");
    let track = match slider_hit.action {
        HitAction::SettingsSlider { track_rect, .. } => track_rect,
        _ => unreachable!(),
    };

    // 2. 按下后开始拖拽并记录 is_dragging_slider == true，同时独立更新 last_slider_sound_at
    rt.clock = 1.0;
    rt.last_hover_sound_at = 0.99; // 模拟刚播过 hover 音效
    rt.pending_vm_commands.clear();
    rt.pending_sounds.clear();
    let start_x = track[0] + track[2] * 0.50;
    let mid_y = track[1] + track[3] * 0.5;
    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    assert_eq!(rt.pending_vm_commands.len(), 1);
    assert_eq!(rt.pending_sounds, vec!["ui_adjust"]);
    assert!((rt.last_slider_sound_at - 1.0).abs() < 1e-5);
    assert!((rt.last_hover_sound_at - 0.99).abs() < 1e-5);

    // 3. 在同一量化步进内微小移动：既不重复推 VM 命令，也不播放音效
    rt.pending_vm_commands.clear();
    rt.pending_sounds.clear();
    rt.clock = 1.2;
    rt.handle_pointer_move([start_x + 0.1, mid_y], &state);
    assert!(rt.pending_vm_commands.is_empty());
    assert!(rt.pending_sounds.is_empty());

    // 4. 跨步进移动但未到 0.09s 节流窗：推命令但不播音效；到 0.09s 后播音效（且不受 hover 音效时间戳干扰）
    rt.clock = 1.05;
    rt.handle_pointer_move([track[0] + track[2] * 0.60, mid_y], &state);
    assert_eq!(rt.pending_vm_commands.len(), 1);
    assert!(rt.pending_sounds.is_empty());

    rt.pending_vm_commands.clear();
    rt.clock = 1.12;
    rt.last_hover_sound_at = 1.11;
    rt.handle_pointer_move([track[0] + track[2] * 0.70, mid_y], &state);
    assert_eq!(rt.pending_vm_commands.len(), 1);
    assert_eq!(rt.pending_sounds, vec!["ui_adjust"]);

    // 5. 强状态守卫：!mouse_down 立即终止拖拽
    rt.pending_vm_commands.clear();
    rt.mouse_down = false;
    rt.handle_pointer_move([track[0] + track[2] * 0.80, mid_y], &state);
    assert!(!rt.is_dragging_slider());
    assert!(rt.pending_vm_commands.is_empty());

    // 6. 强状态守卫：离开 Settings Tab / VM 确认弹窗时立即终止拖拽
    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    rt.menu_space.active_tab = Some(MenuSpaceTab::Load);
    rt.pending_vm_commands.clear();
    rt.handle_pointer_move([track[0] + track[2] * 0.85, mid_y], &state);
    assert!(!rt.is_dragging_slider());
    assert!(rt.pending_vm_commands.is_empty());

    rt.menu_space.active_tab = Some(MenuSpaceTab::Settings);
    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    state.confirm = Some(ConfirmModal {
        message: "测试弹窗".into(),
        confirm_action: "return_to_title".into(),
    });
    rt.pending_vm_commands.clear();
    rt.handle_pointer_move([track[0] + track[2] * 0.90, mid_y], &state);
    assert!(!rt.is_dragging_slider());
    assert!(rt.pending_vm_commands.is_empty());
    state.confirm = None;

    // 7. 非松手退出路径（Esc / 右键 / cancel_all_drags / handle_close_requested）均清空拖拽态
    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    rt.cancel_all_drags();
    assert!(!rt.is_dragging_slider());
    assert!(!rt.mouse_down);

    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    rt.handle_key_down("Escape", false, &state, false);
    assert!(!rt.is_dragging_slider());
    rt.glitch.active = false;
    rt.glitch.pending_action = None;

    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    rt.handle_pointer_down([start_x, mid_y], true, &state);
    assert!(!rt.is_dragging_slider());
    rt.glitch.active = false;
    rt.glitch.pending_action = None;

    rt.handle_pointer_down([start_x, mid_y], false, &state);
    assert!(rt.is_dragging_slider());
    rt.handle_close_requested(&state);
    assert!(!rt.is_dragging_slider());
    rt.overlays.confirm_dialog = None;

    // 8. 局内开设置页时双击不得被底层对话框滚动条误吞
    rt.dialogue.scrollbar_track_rect = [500.0, 500.0, 40.0, 120.0];
    rt.dialogue.max_scroll = 200.0;
    rt.dialogue.scroll_offset = 0.0;
    rt.menu_space.active_tab = Some(MenuSpaceTab::Settings);
    rt.handle_double_click([520.0, 550.0], &state);
    assert_eq!(rt.dialogue.scroll_offset, 0.0);
}

#[test]
fn topbar_double_click_maximizes_only_on_drag_area_and_icon_matches_state() {
    use crate::pixel_ui::draw_helpers::HitAction;
    use saki_renderer::TextureKey;

    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt.dismiss_loading_for_test();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;
    state.settings.fullscreen = false;

    // 1. 普通窗口态显示 fullscreen.png；最大化态显示 windows.png
    let host_win = PixelHostInput {
        is_fullscreen: false,
        is_maximized: false,
        ..Default::default()
    };
    let out_win = rt.build_frame(&state, &host_win);
    assert!(out_win.top_bar_commands.iter().any(|c| matches!(
        c,
        UiDrawCommand::StyledQuad {
            texture: Some(TextureKey::Asset(p)),
            ..
        } if p.contains("gui/windows/fullscreen.png")
    )));
    assert!(!out_win.top_bar_commands.iter().any(|c| matches!(
        c,
        UiDrawCommand::StyledQuad {
            texture: Some(TextureKey::Asset(p)),
            ..
        } if p.contains("gui/windows/windows.png")
    )));

    let host_max = PixelHostInput {
        is_fullscreen: false,
        is_maximized: true,
        ..Default::default()
    };
    let out_max = rt.build_frame(&state, &host_max);
    assert!(out_max.top_bar_commands.iter().any(|c| matches!(
        c,
        UiDrawCommand::StyledQuad {
            texture: Some(TextureKey::Asset(p)),
            ..
        } if p.contains("gui/windows/windows.png")
    )));

    // 2. 顶栏空白区域双击发射 ToggleMaximizeWindow（绝不发射 ToggleFullscreen）
    let _ = rt.build_frame(&state, &host_win);
    rt.pending_host_actions.clear();
    rt.handle_double_click([640.0, -16.0], &state);
    assert_eq!(
        rt.pending_host_actions,
        vec![PixelHostAction::ToggleMaximizeWindow]
    );

    // 3. 右上角三颗按钮与顶部缩放边缘双击均不得发射 ToggleMaximizeWindow 或 ToggleFullscreen
    for action in [
        HitAction::TopBarMinimize,
        HitAction::TopBarToggleFullscreen,
        HitAction::TopBarClose,
    ] {
        let r = rt
            .hit_regions
            .iter()
            .find(|h| h.action == action)
            .expect("顶栏控制按钮应已注册")
            .rect;
        rt.pending_host_actions.clear();
        rt.handle_double_click([r[0] + r[2] * 0.5, r[1] + r[3] * 0.5], &state);
        assert!(
            rt.pending_host_actions.is_empty(),
            "双击按钮 {:?} 不应发射顶栏最大化或全屏动作，实际: {:?}",
            action,
            rt.pending_host_actions
        );
    }

    let north_edge = rt
        .hit_regions
        .iter()
        .find(|h| h.id == "win_resize_n")
        .expect("应注册顶部缩放边缘")
        .rect;
    rt.pending_host_actions.clear();
    rt.handle_double_click(
        [north_edge[0] + 100.0, north_edge[1] + 1.0],
        &state,
    );
    assert!(
        rt.pending_host_actions.is_empty(),
        "双击顶部 8 向缩放边缘不应触发最大化"
    );

    // 4. 全屏态顶栏空白区双击不触发 ToggleMaximizeWindow
    state.settings.fullscreen = true;
    rt.pending_host_actions.clear();
    rt.handle_double_click([640.0, -16.0], &state);
    assert!(rt.pending_host_actions.is_empty());
}

#[test]
fn gaussian_energy_conserving_text_shadows_and_ui_parity() {
    use crate::pixel_ui::draw_helpers::{TextShadowSpec, palette, push_pixel_text_styled};
    use crate::pixel_ui::menu_space::{pagination_item_alphas, save_slot_date_style};
    use saki_renderer::PREBLURRED_GLYPH_BLUR;
    use saki_vm::{FullscreenTextState, HistoryEntry};

    // 1. 存档日期透明度与单层柔和黑影参数严格对齐
    let (a0, s0) = save_slot_date_style(0.0);
    assert!((a0 - 0.5).abs() < 1e-5);
    assert!((s0.color[3] - (0xAA as f32 / 255.0) * 0.5).abs() < 1e-5);
    assert_eq!(s0.blur, 4.0);
    assert_eq!(s0.spread, 0.0);
    assert_eq!(s0.offset, [0.0, 0.0]);

    let (a1, s1) = save_slot_date_style(1.0);
    assert!((a1 - 1.0).abs() < 1e-5);
    assert!((s1.color[3] - (0xAA as f32 / 255.0)).abs() < 1e-5);

    // 2. 分页条禁用/常态/选中透明度严格对齐原版（禁用 0.35/0.35，常态 0.50/1.0，选中 1.0/1.0）
    assert_eq!(pagination_item_alphas(false, 0.0), (0.35, 0.35));
    assert_eq!(pagination_item_alphas(false, 1.0), (0.35, 0.35));
    assert_eq!(pagination_item_alphas(true, 0.0), (0.50, 1.0));
    assert_eq!(pagination_item_alphas(true, 1.0), (1.0, 1.0));

    // 3. 2× Shadow(#9A16BB, blur=6.0) 对 32px 文本仅发射 2 条阴影 GlyphRun（每字形 1 个真高斯 Quad，而非 16 个假环）
    //    且实测真实高斯图集字形双层叠加中心有效覆盖度落在清晰可读区间（35%–75%）
    {
        let mut engine = TextEngine::new();
        let _ = engine.take_uploads();
        let mut cmds = Vec::new();
        let shadows = [
            TextShadowSpec::glow(palette::MENU_GLOW_DEFAULT, 6.0, 0.0),
            TextShadowSpec::glow(palette::MENU_GLOW_DEFAULT, 6.0, 0.0),
        ];
        push_pixel_text_styled(
            &mut cmds,
            &mut engine,
            "LOAD",
            [0.0, 0.0, 260.0, 60.0],
            "PixelUI",
            32.0,
            400,
            1.0,
            1.2,
            "left",
            palette::MENU_TEXT,
            &shadows,
            false,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let runs: Vec<&[saki_renderer::GlyphQuad]> = cmds
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
                _ => None,
            })
            .collect();
        // 2 条阴影 GlyphRun + 1 条锐利前景 GlyphRun = 3
        assert_eq!(runs.len(), 3, "2 层模糊阴影 + 1 层前景应恰好发射 3 条 GlyphRun");
        let fg_len = runs[2].len();
        assert_eq!(fg_len, 4, "LOAD 应包含 4 个前景字形");
        for shadow_idx in 0..2 {
            assert_eq!(
                runs[shadow_idx].len(),
                fg_len,
                "每条高斯模糊阴影每字形仅允许发 1 个 Quad（严禁 RING8 多圈拷贝）"
            );
            for (sg, fg) in runs[shadow_idx].iter().zip(runs[2].iter()) {
                assert_eq!(sg.blur, PREBLURRED_GLYPH_BLUR);
                assert_eq!(sg.color, palette::MENU_GLOW_DEFAULT);
                // 模糊字形包围盒必须比前景字形四边对称外扩
                assert!(sg.rect[2] > fg.rect[2] + 8.0);
                assert!(sg.rect[3] > fg.rect[3] + 8.0);
            }
        }
        assert!(runs[2].iter().all(|g| g.blur == 0.0));

        // 检视实际上传到字形图集的真二维高斯模糊字形：验证双层叠加峰值覆盖度落在 35%–75% 且边缘归零
        let uploads = engine.take_uploads();
        // 4 个唯一字符（L/O/A/D），每个字符 1 份模糊图 + 1 份前景图（2 条相同 blur 阴影共享同一缓存键！）
        assert_eq!(
            uploads.len(),
            8,
            "2 条相同 blur 阴影应 100% 命中同一字形缓存键，总上传数应为 4 模糊 + 4 锐利 = 8"
        );
        // 前 4 次上传是 4 个高斯模糊阴影字形（带有 1px 透明白保护边）
        for up in &uploads[..4] {
            let max_a = up.rgba.chunks_exact(4).map(|px| px[3]).max().unwrap_or(0) as f32 / 255.0;
            let two_layer_cov = 1.0 - (1.0 - max_a).powi(2);
            assert!(
                two_layer_cov >= 0.35 && two_layer_cov <= 0.78,
                "32px 字形双层 blur=6 真实高斯叠加峰值覆盖度应清晰可读（35%–78%），实际 {:.1}% (单层 {:.1}%)",
                two_layer_cov * 100.0,
                max_a * 100.0
            );
            // 验证 1px 保护边全透明，防止双线性采样串色
            for x in 0..up.w as usize {
                assert_eq!(up.rgba[x * 4 + 3], 0, "顶保护边必须全透明");
                assert_eq!(
                    up.rgba[((up.h as usize - 1) * up.w as usize + x) * 4 + 3],
                    0,
                    "底保护边必须全透明"
                );
            }
        }
    }

    // 4. 全色域（黑 / 深紫 / 蓝紫 / 亮白）完全统一透传颜色与真高斯掩码，零 luma 特判
    {
        let mut engine = TextEngine::new();
        let sample_colors = [
            ("black", [0.0, 0.0, 0.0, 1.0]),
            ("deep_purple", palette::MENU_GLOW_DEFAULT),
            ("blue_purple", palette::LOG_PROTAG_GLOW),
            ("bright_white", [0.996, 0.937, 0.996, 1.0]),
        ];
        let mut ref_uvs: Option<Vec<[f32; 4]>> = None;
        for (name, col) in sample_colors {
            let mut cmds = Vec::new();
            let sh = TextShadowSpec::glow(col, 6.0, 0.0);
            push_pixel_text_styled(
                &mut cmds,
                &mut engine,
                "LOAD",
                [0.0, 0.0, 260.0, 60.0],
                "PixelUI",
                40.0,
                400,
                1.0,
                1.2,
                "left",
                [1.0, 1.0, 1.0, 1.0],
                &[sh],
                false,
                true,
                [1.0, 1.0],
                Some("en-US"),
            );
            let shadow_run = match &cmds[0] {
                UiDrawCommand::GlyphRun { glyphs } => glyphs,
                other => panic!("{name} 首条指令应为阴影 GlyphRun，实际 {other:?}"),
            };
            assert_eq!(shadow_run.len(), 4);
            assert!(shadow_run.iter().all(|g| g.color == col && g.blur == PREBLURRED_GLYPH_BLUR));
            let uvs: Vec<[f32; 4]> = shadow_run.iter().map(|g| g.uv).collect();
            if let Some(ref expected) = ref_uvs {
                assert_eq!(&uvs, expected, "{name} 全色域应 100% 复用同一真高斯字形图集 UV");
            } else {
                ref_uvs = Some(uvs);
            }
        }
    }

    // 5. 存档日期常态黑影（24px w100 细体, blur=4.0, alpha=0.333）：1 条阴影 GlyphRun 且峰值黑度极柔和（8%–22%）
    {
        let mut engine = TextEngine::new();
        let _ = engine.take_uploads();
        let mut cmds = Vec::new();
        push_pixel_text_styled(
            &mut cmds,
            &mut engine,
            "2026/04/06",
            [0.0, 0.0, 300.0, 40.0],
            "Helvetica Neue, Segoe UI, PingFang SC, Microsoft YaHei, Arial, sans-serif",
            24.0,
            100,
            1.0,
            0.0,
            "left",
            [0.9, 0.82, 0.9, a0],
            &[s0],
            false,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let runs: Vec<&[saki_renderer::GlyphQuad]> = cmds
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(runs.len(), 2, "存档日期应为 1 条阴影 GlyphRun + 1 条前景 GlyphRun");
        assert_eq!(runs[0].len(), runs[1].len());
        assert!(runs[0].iter().all(|g| g.blur == PREBLURRED_GLYPH_BLUR));
        let uploads = engine.take_uploads();
        // 唯一字符 '2','0','6','/','4' 共 5 个：前 5 次上传是高斯模糊阴影，后 5 次是锐利前景
        assert_eq!(uploads.len(), 10, "2026/04/06 含 5 个唯一字符，应上传 5 模糊 + 5 锐利");
        let blur_uploads = &uploads[..5];
        let mut max_eff_blackness = 0.0f32;
        for up in blur_uploads {
            let mask_peak = up.rgba.chunks_exact(4).map(|px| px[3]).max().unwrap_or(0) as f32 / 255.0;
            let eff_blackness = s0.color[3] * mask_peak;
            max_eff_blackness = max_eff_blackness.max(eff_blackness);
            assert!(
                eff_blackness > 0.015 && eff_blackness <= 0.22,
                "存档日期常态黑影单字峰值黑度应柔和且无死黑描边，实际 {:.1}% (shadow_a={:.3}, mask_peak={:.3})",
                eff_blackness * 100.0,
                s0.color[3],
                mask_peak
            );
        }
        assert!(
            max_eff_blackness >= 0.03 && max_eff_blackness <= 0.22,
            "存档日期常态黑影整串峰值黑度应落在柔和区间（3%–22%，w100 细体约 4%–14%），实际 {:.1}%",
            max_eff_blackness * 100.0
        );
        // 悬停态 shadow_alpha 翻倍（0.667）：仍保持柔和透明黑影（6%–44%），彻底无死黑描边
        let hover_eff_blackness = max_eff_blackness * (s1.color[3] / s0.color[3]);
        assert!(
            hover_eff_blackness >= 0.06 && hover_eff_blackness <= 0.44,
            "存档日期悬停黑影峰值黑度应柔和，实际 {:.1}%",
            hover_eff_blackness * 100.0
        );
    }

    // 6. 硬描边（blur=0, spread>0）与锐利单偏移投影（blur=0, spread=0）保持原有清晰行为
    {
        let mut engine = TextEngine::new();
        let mut outline_cmds = Vec::new();
        push_pixel_text_styled(
            &mut outline_cmds,
            &mut engine,
            "A",
            [0.0, 0.0, 80.0, 40.0],
            "PixelUI",
            36.0,
            400,
            1.0,
            0.0,
            "left",
            [1.0; 4],
            &[TextShadowSpec::outline(palette::CHOICE_OUTLINE, 0.7)],
            false,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let outline_quads: Vec<_> = outline_cmds
            .iter()
            .flat_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => glyphs.as_slice(),
                _ => &[],
            })
            .collect();
        // 4 方向描边 + 1 前景 = 5
        assert_eq!(outline_quads.len(), 5);
        assert!(outline_quads.iter().all(|g| g.blur == 0.0));

        let mut drop_cmds = Vec::new();
        push_pixel_text_styled(
            &mut drop_cmds,
            &mut engine,
            "A",
            [0.0, 0.0, 80.0, 40.0],
            "PixelUI",
            12.0,
            700,
            1.0,
            0.0,
            "left",
            [1.0, 0.0, 1.0, 1.0],
            &[TextShadowSpec::drop([1.0, 1.0, 1.0, 0.8], [0.5, 0.5], 0.0)],
            false,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let drop_quads: Vec<_> = drop_cmds
            .iter()
            .flat_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => glyphs.as_slice(),
                _ => &[],
            })
            .collect();
        // 1 锐利偏移投影 + 1 前景 = 2
        assert_eq!(drop_quads.len(), 2);
        assert!(drop_quads.iter().all(|g| g.blur == 0.0));
        assert!((drop_quads[0].color[3] - 0.8).abs() < 1e-5);
    }

    // 7. LOG 正文无阴影且常态前景 alpha = 0.50
    {
        let cfg = sample_project_config();
        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg);
        rt.dismiss_loading_for_test();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::History;
        state.history = vec![
            HistoryEntry {
                index: 0,
                speaker: String::new(),
                text: "这是一条未选中的历史正文".into(),
                voice: None,
                can_jump: false,
                time_label: String::new(),
            },
            HistoryEntry {
                index: 1,
                speaker: String::new(),
                text: "这是一条默认选中的最新历史正文".into(),
                voice: None,
                can_jump: false,
                time_label: String::new(),
            },
        ];
        // 鼠标放在屏幕外避免悬停激活第 0 条
        rt.mouse_pos = [0.0, 0.0];
        let out = rt.build_frame(&state, &PixelHostInput::default());
        // 找到位于裁剪区内的两个正文 GlyphRun（最后两个 GlyphRun，标题在它们之前）
        let glyph_runs: Vec<&[saki_renderer::GlyphQuad]> = out
            .commands
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
                _ => None,
            })
            .collect();
        assert!(glyph_runs.len() >= 3, "LOG 页面应包含大标题与两条正文 GlyphRun");
        let body_run_inactive = glyph_runs[glyph_runs.len() - 2];
        let body_run_active = glyph_runs[glyph_runs.len() - 1];
        assert!(
            body_run_inactive.iter().all(|g| g.blur == 0.0),
            "LOG 未选中正文不得包含任何阴影字形"
        );
        assert!(
            body_run_active.iter().all(|g| g.blur == 0.0),
            "LOG 选中正文不得包含任何阴影字形"
        );
        assert!(
            (body_run_inactive[0].color[3] - 0.50).abs() < 1e-4,
            "LOG 未选中正文前景透明度应严格为 0.50，实际 {}",
            body_run_inactive[0].color[3]
        );
        assert!(
            (body_run_active[0].color[3] - 1.0).abs() < 1e-4,
            "LOG 选中正文前景透明度应为 1.0，实际 {}",
            body_run_active[0].color[3]
        );
    }

    // 8. fullscreen_text 非 plain 演出走真二维高斯阴影字形（1 Quad/字形，blur == PREBLURRED_GLYPH_BLUR）
    {
        let cfg = sample_project_config();
        let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg);
        rt.dismiss_loading_for_test();
        let mut state = UiState::default();
        state.in_game = true;
        state.screen = ActiveScreen::Dialogue;
        state.extended = Some(ExtendedUiState {
            fullscreen_text: Some(FullscreenTextState {
                text: "全屏演出测试".into(),
                plain: false,
                elapsed: 1.0,
                ..Default::default()
            }),
            ..Default::default()
        });
        let out = rt.build_frame(&state, &PixelHostInput::default());
        let mut shadow_quads = 0usize;
        let mut fg_quads = 0usize;
        for cmd in &out.commands {
            if let UiDrawCommand::GlyphRun { glyphs } = cmd {
                for g in glyphs {
                    assert!(
                        g.blur <= 0.01,
                        "fullscreen_text 阴影不得使用旧 9-tap 伪模糊，实际 blur={}",
                        g.blur
                    );
                    if g.blur == PREBLURRED_GLYPH_BLUR {
                        shadow_quads += 1;
                    } else if g.blur == 0.0 {
                        fg_quads += 1;
                    }
                }
            }
        }
        assert!(shadow_quads >= 6, "非 plain 全屏演出应发射真二维高斯阴影字形");
        assert_eq!(shadow_quads, 6, "全屏 6 字应恰好发射 6 个真高斯阴影 Quad");
        assert!(fg_quads >= 6);
    }

    // 8. 非 Retina 1× 小窗口（pixel_scale < 1.0）：layout 与 measure 保持一致且字号不被放大 1.5 倍
    {
        let mut eng = TextEngine::new();
        let (q_full, m_full) = eng.layout_pixel_text(
            "SAVE 2026",
            [0.0, 0.0, 400.0, 60.0],
            "PixelUI",
            32.0,
            400,
            1.0,
            0.0,
            "left",
            [1.0; 4],
            true,
            true,
            [1.0, 1.0],
            Some("en-US"),
        );
        let scale_720 = [1280.0 / 1920.0, 720.0 / 1080.0];
        let (q_720, m_720) = eng.layout_pixel_text(
            "SAVE 2026",
            [0.0, 0.0, 400.0, 60.0],
            "PixelUI",
            32.0,
            400,
            1.0,
            0.0,
            "left",
            [1.0; 4],
            true,
            true,
            scale_720,
            Some("en-US"),
        );
        let m_wrap_720 = eng.measure_pixel_text_wrapped(
            "SAVE 2026",
            400.0,
            "PixelUI",
            32.0,
            400,
            1.0,
            0.0,
            scale_720,
            Some("en-US"),
        );
        assert!(!q_full.is_empty() && !q_720.is_empty());
        assert!(
            (m_720.max_line_width - m_wrap_720.max_line_width).abs() < 1.0,
            "720p 下 layout 与 measure 宽度应一致: {} vs {}",
            m_720.max_line_width,
            m_wrap_720.max_line_width
        );
        assert!(
            (m_720.max_line_width - m_full.max_line_width).abs() < m_full.max_line_width * 0.15,
            "720p 下逻辑字宽不得被 1.0 下限错误放大 1.5x: 720p={} vs 1080p={}",
            m_720.max_line_width,
            m_full.max_line_width
        );
    }
}

#[test]
fn dynamic_logical_canvas_zero_stretch_across_aspect_ratios() {
    use crate::pixel_ui::draw_helpers::{cover_uv_centered, cover_uv_top_left};
    use crate::pixel_ui::stage_dialogue::compute_dialogue_grid_scale;
    use saki_renderer::TextureKey;

    let mut raw_cfg = (*sample_project_config()).clone();
    raw_cfg.pixel_ui.main_menu.first_frame_image =
        Some("Assets/gui/main_bg_first_frame.png".into());
    let cfg = Arc::new(raw_cfg);
    let mut rt = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), cfg.clone());

    // 1. 基准画布与 set_runtime_logical_size 过滤非法值校验
    assert_eq!(rt.base_logical_size(), (1920.0, 1080.0));
    assert_eq!(rt.logical_size(), (1920.0, 1080.0));
    rt.set_runtime_logical_size(0.0, 1080.0);
    rt.set_runtime_logical_size(f32::NAN, 1080.0);
    rt.set_runtime_logical_size(1920.0, -50.0);
    assert_eq!(rt.logical_size(), (1920.0, 1080.0));

    // 2. 1920×1080 下 DialogueLayout1080p::for_canvas 必须与 STANDARD 逐像素完全一致
    let std_from_canvas = DialogueLayout1080p::for_canvas(1920.0, 1080.0);
    assert_eq!(std_from_canvas, DialogueLayout1080p::STANDARD);

    // 3. 覆盖 5 种典型屏幕比例：16:9 / 16:10 / 5:4 / MacBook 刘海屏 / 21:9 超宽屏
    let cases: &[(&str, f32, f32, f32)] = &[
        ("16:9", 1920.0, 1080.0, 6.0),
        ("16:10", 1728.0, 1080.0, 5.4),
        ("5:4", 1350.0, 1080.0, 4.21875),
        ("macbook_notch", 1663.0, 1080.0, 1663.0 / 320.0),
        ("21:9", 2560.0, 1080.0, 6.0),
    ];

    let assert_rect_in_bounds = |name: &str, case: &str, r: [f32; 4], lw: f32, lh: f32| {
        assert!(
            r[2] > 0.0 && r[3] > 0.0,
            "{case}/{name}: 宽高必须为正: {r:?}"
        );
        assert!(
            r[0] >= -0.05 && r[1] >= -0.05 && r[0] + r[2] <= lw + 0.05 && r[1] + r[3] <= lh + 0.05,
            "{case}/{name}: 矩形越界 {r:?} (canvas={lw}x{lh})"
        );
    };

    for &(label, lw, lh, expect_grid_scale) in cases {
        rt.set_runtime_logical_size(lw, lh);
        assert_eq!(rt.logical_size(), (lw, lh));
        assert_eq!(rt.base_logical_size(), (1920.0, 1080.0));

        // 3.1 对话框动态网格缩放与全部 18+ 元素零拉伸、零越界校验
        let gs = compute_dialogue_grid_scale(lw, lh);
        assert!(
            (gs - expect_grid_scale).abs() < 1e-4,
            "{label}: grid_scale={gs} != {expect_grid_scale}"
        );
        let l = DialogueLayout1080p::for_canvas(lw, lh);
        let all_rects: &[(&str, [f32; 4], f32, f32)] = &[
            ("background", l.background, 195.0, 50.0),
            ("avatar", l.avatar, 47.0, 50.0),
            ("line", l.line, 300.0, 50.0),
            ("text_viewport_ordinary", l.text_viewport_ordinary, 187.0, 30.45),
            ("text_viewport_authored", l.text_viewport_authored, 187.0, 37.0),
            ("namebox", l.namebox, 47.0, 8.0),
            ("read_tag", l.read_tag, 16.0, 8.0),
            ("auto", l.auto, 13.0, 21.0),
            ("skip", l.skip, 13.0, 21.0),
            ("pause", l.pause, 27.0, 20.0),
            ("lock", l.lock, 13.0, 7.0),
            ("other", l.other, 13.0, 7.0),
            ("dontsee", l.dontsee, 9.0, 7.0),
            ("quicksave", l.quicksave, 11.0, 11.0),
            ("quickload", l.quickload, 11.0, 11.0),
            ("save", l.save, 12.0, 11.0),
            ("load", l.load, 12.0, 11.0),
            ("settings", l.settings, 12.0, 12.0),
            ("hidden_line", l.hidden_line, 287.0, 1.0),
            ("hidden_toggle", l.hidden_toggle, 9.0, 7.0),
        ];
        for &(elem, rect, gw, gh) in all_rects {
            assert_rect_in_bounds(elem, label, rect, lw, lh);
            let actual_aspect = rect[2] / rect[3];
            let design_aspect = gw / gh;
            assert!(
                (actual_aspect - design_aspect).abs() < 1e-3,
                "{label}/{elem}: 纵横比发生拉伸 actual={actual_aspect} vs design={design_aspect}"
            );
        }
        // 超宽屏对话框水平居中
        if lw > 1920.0 {
            let line_center = l.line[0] + l.line[2] * 0.5;
            assert!(
                (line_center - lw * 0.5).abs() < 0.05,
                "{label}: 对话框应水平居中 line_center={line_center}, lw/2={}",
                lw * 0.5
            );
        }

        // 3.2 25.5:9 画中画舞台框居中、合法边界与精确纵横比
        let (stage, _u_scale) = compute_stage_frame_rect(lw, lh, true);
        assert_rect_in_bounds("stage_frame", label, stage, lw, lh);
        let stage_aspect = stage[2] / stage[3];
        assert!(
            (stage_aspect - 25.5 / 9.0).abs() < 1e-3,
            "{label}: 舞台纵横比应为 25.5:9，实测={stage_aspect}"
        );
        let stage_cx = stage[0] + stage[2] * 0.5;
        assert!(
            (stage_cx - lw * 0.5).abs() < 0.1,
            "{label}: 舞台框应水平居中 cx={stage_cx} vs {}",
            lw * 0.5
        );

        // 3.3 Cover UV 零拉伸校验（居中加载背景 + 左上主菜单首帧垫图）
        let src_aspect = 16.0 / 9.0;
        let dst_aspect = lw / lh;
        let uv_c = cover_uv_centered(src_aspect, lw, lh);
        let uv_tl = cover_uv_top_left(src_aspect, lw, lh);
        for (tag, uv) in [("centered", uv_c), ("top_left", uv_tl)] {
            assert!(
                uv[0] >= -1e-5 && uv[1] >= -1e-5 && uv[2] <= 1.0 + 1e-5 && uv[3] <= 1.0 + 1e-5,
                "{label}/{tag}: UV 越界 {uv:?}"
            );
            let du = uv[2] - uv[0];
            let dv = uv[3] - uv[1];
            let sampled_aspect = (du / dv) * src_aspect;
            assert!(
                (sampled_aspect - dst_aspect).abs() < 1e-3,
                "{label}/{tag}: Cover UV 存在拉伸 sampled={sampled_aspect} vs dst={dst_aspect}"
            );
        }
        assert!((uv_c[0] + uv_c[2] - 1.0).abs() < 1e-5 && (uv_c[1] + uv_c[3] - 1.0).abs() < 1e-5);
        assert_eq!(uv_tl[0], 0.0);
        assert_eq!(uv_tl[1], 0.0);

        // 3.4 实际走一遍 build_frame：菜单窗口自动重算居中且在边界内，加载背景与首帧垫图均使用正确 Cover UV
        let mut state = UiState::default();
        state.screen = ActiveScreen::Settings;
        state.settings.menu_display_mode = "windowed".into();
        let host = PixelHostInput {
            dt: 1.0 / 60.0,
            ..Default::default()
        };
        rt.start_loading(LoadingKind::Startup);
        let out_load = rt.build_frame(&state, &host);
        assert_rect_in_bounds("menu_window", label, rt.menu_space.window_rect, lw, lh);
        let load_bg_uv = out_load.commands.iter().find_map(|c| match c {
            UiDrawCommand::StyledQuad {
                uv,
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.ends_with("loading_background.png") => Some(*uv),
            _ => None,
        });
        assert_eq!(
            load_bg_uv,
            Some(uv_c),
            "{label}: 加载页背景图应使用居中 BoxFit.cover UV"
        );

        // 主菜单双击跳过触发首帧垫图，校验 Alignment.topLeft Cover UV
        rt.dismiss_loading_for_test();
        state.screen = ActiveScreen::MainMenu;
        state.in_game = false;
        rt.main_menu.show_first_frame_fallback = true;
        let out_mm = rt.build_frame(&state, &host);
        let fb_uv = out_mm.commands.iter().find_map(|c| match c {
            UiDrawCommand::StyledQuad {
                uv,
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.ends_with("main_bg_first_frame.png") => Some(*uv),
            _ => None,
        });
        assert_eq!(
            fb_uv,
            Some(uv_tl),
            "{label}: 主菜单首帧垫图应使用 Alignment.topLeft BoxFit.cover UV"
        );
    }
}

#[test]
fn fps_overlay_uses_real_frame_interval_at_10fps_and_120fps() {
    let mut state = UiState::default();
    state.in_game = true;
    state.screen = ActiveScreen::Dialogue;
    state.extended = Some(ExtendedUiState {
        settings: saki_vm::ExtendedSettingsState {
            show_fps_overlay: true,
            ..Default::default()
        },
        ..Default::default()
    });

    // 1. 10 FPS（真实墙钟间隔 0.1s，即便 sim_dt 被钳制为 0.05s 也必须准确报 10.0 而非 20.0）
    let mut rt_10 = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt_10.dismiss_loading_for_test();
    let host_10 = PixelHostInput {
        dt: 0.05,
        frame_interval_secs: 0.1,
        fps: 20.0,
        ..Default::default()
    };
    for _ in 0..9 {
        let _ = rt_10.build_frame(&state, &host_10);
    }
    assert_eq!(rt_10.overlays.fps_display, None);
    // 插入一帧 > 2.0s 的休眠/后台异常间隔，必须被过滤而不拉歪均值
    let host_spike = PixelHostInput {
        dt: 0.15,
        frame_interval_secs: 3.5,
        fps: 10.0,
        ..Default::default()
    };
    let _ = rt_10.build_frame(&state, &host_spike);
    assert_eq!(rt_10.overlays.fps_display, None);
    // 第 10 帧有效采样使窗口总耗时达到 1.0s，准确刷新为 10.0 FPS
    let _ = rt_10.build_frame(&state, &host_10);
    let fps_10 = rt_10
        .overlays
        .fps_display
        .expect("10 FPS window should commit after ~1.0s");
    assert!(
        (fps_10 - 10.0).abs() < 0.05,
        "expected ~10.0 FPS, got {fps_10}"
    );
    assert!(rt_10.overlays.fps_samples.is_empty());

    // 2. 120 FPS（真实墙钟间隔 1/120s ≈ 0.008333s）：约 0.5s（60 帧）后准确刷新为 120.0 FPS
    let mut rt_120 =
        PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt_120.dismiss_loading_for_test();
    let host_120 = PixelHostInput {
        dt: 1.0 / 120.0,
        frame_interval_secs: 1.0 / 120.0,
        fps: 120.0,
        ..Default::default()
    };
    for _ in 0..60 {
        let _ = rt_120.build_frame(&state, &host_120);
    }
    let fps_120 = rt_120
        .overlays
        .fps_display
        .expect("120 FPS window should commit after ~0.5s");
    assert!(
        (fps_120 - 120.0).abs() < 0.2,
        "expected ~120.0 FPS, got {fps_120}"
    );

    // 3. 极低帧率（5 FPS, frame_interval_secs = 0.2s）：满足 samples >= 4 && sum >= 0.95 在 5 帧(~1s) 刷新为 5.0
    let mut rt_5 = PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt_5.dismiss_loading_for_test();
    let host_5 = PixelHostInput {
        dt: 0.15,
        frame_interval_secs: 0.2,
        ..Default::default()
    };
    for _ in 0..5 {
        let _ = rt_5.build_frame(&state, &host_5);
    }
    let fps_5 = rt_5
        .overlays
        .fps_display
        .expect("5 FPS window should commit after 5 frames (~1.0s)");
    assert!((fps_5 - 5.0).abs() < 0.05, "expected ~5.0 FPS, got {fps_5}");

    // 4. frame_interval_secs == 0.0 时兼容回退使用 host.dt
    let mut rt_fallback =
        PixelUiRuntime::new(Vec::new(), None, PathBuf::new(), sample_project_config());
    rt_fallback.dismiss_loading_for_test();
    let host_fb = PixelHostInput {
        dt: 1.0 / 60.0,
        frame_interval_secs: 0.0,
        ..Default::default()
    };
    for _ in 0..30 {
        let _ = rt_fallback.build_frame(&state, &host_fb);
    }
    let fps_fb = rt_fallback
        .overlays
        .fps_display
        .expect("fallback dt window should commit after ~0.5s");
    assert!(
        (fps_fb - 60.0).abs() < 0.1,
        "expected ~60.0 FPS fallback, got {fps_fb}"
    );
}
