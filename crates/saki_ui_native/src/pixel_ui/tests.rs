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

        state.screen = ActiveScreen::Gallery;
        rt.mouse_pos = [960.0, 420.0];
        let out_gal = rt.build_frame(&state, &PixelHostInput::default());
        assert!(out_gal.commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::StyledQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p.contains("gui/save/save_hover.png")
        )));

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
