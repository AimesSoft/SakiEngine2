use super::*;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use saki_assets::{LocalAssetStore, SakipakOptions, SakipakWriter};
use saki_renderer::{SakiRenderer, TextureKey, UiBlurStyle, UiDrawCommand};
use saki_ui_compiler::{
    BakedSkinSpec, CompiledNode, CompiledScreen, FontAsset, NodeBinding, NodeVisualStyle,
    UI_MANIFEST_COMPACT_FILE, UI_MANIFEST_LEGACY_JSON_FILE, UiManifest, encode_manifest_compact,
};
use saki_vm::{
    ActiveScreen, FlowchartNodeKind, FlowchartNodeView, GraphicsBackendChoice, UiCommand,
    UiSoundKind, UiState, parse_ui_action,
};

use crate::bindings::{
    build_list_items, eval_visibility, slider_model_to_command, toggle_model_to_command,
};
use crate::geom::{compute_contain_rect, lerp_color};
use crate::theme::{lerp_sks_dark_color, remap_sks_dark_color};
use crate::widgets::dropdown::dropdown_options_for_model;

#[test]
fn load_from_store_emits_asset_skin_keys_and_renders() {
    let base = std::env::temp_dir().join(format!(
        "saki_ui_store_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // 生成一张 4x4 纯色 PNG 皮肤
    let mut png_bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(4, 4, image::Rgba([60, 120, 220, 255]));
    img.write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();

    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "test_hash".into(),
        baked_with_chrome: true,
        fonts: vec![FontAsset {
            family: "FeiHuaSongTi-2".into(),
            path: "/nonexistent/dev/assets/web_overlay/fonts/FeiHuaSongTi-2.ttf".into(),
        }],
        screens: vec![CompiledScreen {
            id: "main_menu".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "btn_start".into(),
                tag: "button".into(),
                classes: vec![],
                rect: [100.0, 100.0, 220.0, 48.0],
                style: NodeVisualStyle::default(),
                static_text: Some("开始游戏".into()),
                image_src: None,
                baked_skin: Some(BakedSkinSpec {
                    normal_png: "skins/btn_start.png".into(),
                    hover_png: None,
                    active_png: None,
                    mask_png: None,
                    slice9: None,
                }),
                binding: NodeBinding {
                    action: Some("start_game".into()),
                    widget: Some("button".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        }],
    };

    let pak_path = base.join("game.sakipak");
    let mut writer = SakipakWriter::create(&pak_path, SakipakOptions::default()).unwrap();
    writer
        .add_bytes(
            "ui_baked/ui_manifest.json",
            &serde_json::to_vec_pretty(&manifest).unwrap(),
        )
        .unwrap();
    writer
        .add_bytes("ui_baked/skins/btn_start.png", &png_bytes)
        .unwrap();
    writer.finish().unwrap();

    let store = Arc::new(LocalAssetStore::new(&base));
    let mut ui = NativeUiRuntime::load_from_store(store.as_ref(), "ui_baked").unwrap();
    ui.attach_asset_store(store.clone());
    assert!(ui.is_store_backed());
    assert_eq!(
        ui.collect_all_ui_asset_paths(),
        vec!["ui_baked/skins/btn_start.png".to_string()]
    );

    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let state = UiState::default();
    let custom = CustomUiData::default();
    let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);

    let has_asset_skin = frame.draw_commands.iter().any(|cmd| {
        matches!(
            cmd,
            UiDrawCommand::Quad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p == "ui_baked/skins/btn_start.png"
        )
    });
    assert!(has_asset_skin, "应通过 TextureKey::Asset 发射烘焙皮肤");

    let rendered = renderer
        .render_offscreen_png(
            320,
            180,
            None,
            Some(store.as_ref()),
            &frame.draw_commands,
        )
        .unwrap();
    assert!(rendered.len() > 200);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn dropdown_interaction_and_ui_sound_dispatch() {
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "dropdown_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "settings".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![
                CompiledNode {
                    id: "btn_back".into(),
                    tag: "button".into(),
                    classes: vec!["pill-back-btn".into()],
                    rect: [40.0, 40.0, 120.0, 34.0],
                    style: NodeVisualStyle::default(),
                    static_text: Some("返回".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        action: Some("close_overlay".into()),
                        widget: Some("button".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
                CompiledNode {
                    id: "tab_audio".into(),
                    tag: "button".into(),
                    classes: vec!["settings-page-tab".into()],
                    rect: [40.0, 100.0, 120.0, 36.0],
                    style: NodeVisualStyle::default(),
                    static_text: Some("声音".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        action: Some("settings_tab:audio".into()),
                        widget: Some("button".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
                CompiledNode {
                    id: "vol_slider".into(),
                    tag: "div".into(),
                    classes: vec!["star-slider".into()],
                    rect: [40.0, 160.0, 240.0, 34.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("slider".into()),
                        model: Some("settings.master_volume".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
                CompiledNode {
                    id: "backend_dd".into(),
                    tag: "div".into(),
                    classes: vec!["settings-dropdown".into()],
                    rect: [400.0, 200.0, 188.0, 30.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("dropdown".into()),
                        model: Some("settings.graphics_backend".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
            ],
        }],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    state.settings.supported_backends = vec![
        GraphicsBackendChoice::Dx12,
        GraphicsBackendChoice::Vulkan,
        GraphicsBackendChoice::Opengl,
    ];
    state.settings.active_backend_name = "DirectX 12".into();
    state.settings.graphics_backend = GraphicsBackendChoice::Auto;
    let custom = CustomUiData::default();

    // 首帧建立命中表
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let mut cmds = Vec::new();

    // 1. 悬停并点击普通返回按钮 -> Hover + Cancel（CloseOverlay 映射为 Cancel 音效）
    ui.on_pointer_move(80.0, 56.0, &mut cmds);
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Hover]);
    assert!(ui.on_pointer_down(80.0, 56.0, &mut cmds));
    assert!(ui.on_pointer_up(80.0, 56.0, &state, &mut cmds));
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Cancel]);
    assert_eq!(cmds.pop(), Some(UiCommand::CloseOverlay));

    // 2. 点击设置页 Tab -> Switch
    assert!(ui.on_pointer_down(80.0, 118.0, &mut cmds));
    assert!(ui.on_pointer_up(80.0, 118.0, &state, &mut cmds));
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Switch]);
    assert_eq!(cmds.pop(), Some(UiCommand::SetSettingsTab("audio".into())));

    // 3. 按下滑块 -> Slider
    assert!(ui.on_pointer_down(140.0, 176.0, &mut cmds));
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Slider]);
    ui.on_pointer_up(140.0, 176.0, &state, &mut cmds);
    cmds.clear();

    // 4. 点击下拉菜单触发器展开，验证渲染后有 4 个选项 (Auto, DX12, Vulkan, OpenGL)
    assert!(ui.on_pointer_down(460.0, 215.0, &mut cmds));
    assert!(ui.on_pointer_up(460.0, 215.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Switch]);

    // 渲染展开帧（触发菜单与选项 HitTarget 注册）
    let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);

    // 5. 点击第一项（当前已选的 Auto）-> 收起但不派发重复重启命令
    // menu top = 200 + 30 + 4 = 234, pad = 5 -> opt 0 y=[239, 273]
    assert!(ui.on_pointer_down(460.0, 255.0, &mut cmds));
    assert!(ui.on_pointer_up(460.0, 255.0, &state, &mut cmds));
    assert!(!ui.has_open_dropdown());
    assert!(cmds.is_empty(), "重复点当前后端不应触发多余重启");
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Switch]);

    // 6. 再次展开并选择第 3 项 (Vulkan): opt 2 y=[239 + 68, 239 + 102] = [307, 341]
    assert!(ui.on_pointer_down(460.0, 215.0, &mut cmds));
    assert!(ui.on_pointer_up(460.0, 215.0, &state, &mut cmds));
    let _ = ui.take_ui_sounds();
    let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    assert!(ui.on_pointer_down(460.0, 322.0, &mut cmds));
    assert!(ui.on_pointer_up(460.0, 322.0, &state, &mut cmds));
    assert!(!ui.has_open_dropdown());
    assert_eq!(
        cmds.pop(),
        Some(UiCommand::RequestGraphicsBackend(GraphicsBackendChoice::Vulkan))
    );
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Switch]);

    // 7. 再次展开后点击外部空白区域 -> 收起且吞掉点击
    assert!(ui.on_pointer_down(460.0, 215.0, &mut cmds));
    assert!(ui.on_pointer_up(460.0, 215.0, &state, &mut cmds));
    let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    assert!(ui.on_pointer_down(80.0, 56.0, &mut cmds));
    assert!(!ui.has_open_dropdown());
    assert!(cmds.is_empty());

    // 8. 验证 compute_contain_rect 对 1920x1047 studio_logo 的 1:1 比例
    let r = compute_contain_rect(1920.0, 1047.0, 1280.0, 720.0);
    assert!((r[0] - 0.0).abs() < 0.01);
    assert!((r[1] - 11.0).abs() < 0.1);
    assert!((r[2] - 1280.0).abs() < 0.01);
    assert!((r[3] - 698.0).abs() < 0.1);
}

#[test]
fn rich_text_size_layout_and_nvlm_cinema_bars() {
    let mut engine = text::TextEngine::new();
    let plain_glyphs = engine.layout_text(
        "普通文字",
        [0.0, 0.0, 800.0, 120.0],
        [0.0; 4],
        "PingFang SC",
        24.0,
        400,
        34.0,
        0.0,
        "left",
        [1.0; 4],
        None,
        None,
        false,
        false,
        [1.0, 1.0],
    );
    let sized_glyphs = engine.layout_text(
        "普[size=1.8]大[/size]字",
        [0.0, 0.0, 800.0, 120.0],
        [0.0; 4],
        "PingFang SC",
        24.0,
        400,
        34.0,
        0.0,
        "left",
        [1.0; 4],
        None,
        None,
        false,
        false,
        [1.0, 1.0],
    );
    assert!(plain_glyphs.len() >= 4);
    assert!(sized_glyphs.len() >= 3);
    let max_plain_h = plain_glyphs
        .iter()
        .map(|g| g.rect[3])
        .fold(0.0f32, f32::max);
    let max_sized_h = sized_glyphs
        .iter()
        .map(|g| g.rect[3])
        .fold(0.0f32, f32::max);
    assert!(
        max_sized_h > max_plain_h * 1.4,
        "[size=1.8] 应光栅化出明显更大的字形: plain={max_plain_h}, sized={max_sized_h}"
    );

    assert_eq!(
        text::slice_rich_text_by_chars("普[size=1.8]大字[/size]尾", 2),
        "普[size=1.800]大[/size]"
    );

    // 验证 nvlm 影院黑边与底部字幕指令输出
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init renderer");
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "nvlm_test".into(),
        baked_with_chrome: false,
        fonts: Vec::new(),
        screens: vec![CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: Vec::new(),
        }],
    };
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut state = UiState::default();
    state.in_game = true;
    state.screen = saki_vm::ActiveScreen::Dialogue;
    state.dialogue.visible = true;
    state.dialogue.nvl_mode = Some("nvlm".into());
    state.dialogue.speaker = "有纪".into();
    state.dialogue.full_text = "天色暗下来了".into();
    state.dialogue.text = "天色暗下来了".into();
    state.dialogue.rich_text = "天色[size=1.5]暗[/size]下来了".into();
    state.dialogue.visible_chars = 6;
    let frame = ui.build_frame(0.016, (1280, 720), &state, &CustomUiData::default(), &mut renderer);
    let black_bars = frame
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::Quad { rect, .. } if (rect[2] - 1280.0).abs() < 1.0 && (rect[3] - 88.0).abs() < 1.0))
        .count();
    assert_eq!(black_bars, 2, "nvlm 应绘制上下两条 88px 影院黑边");
    assert!(
        frame.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "nvlm 应在底部黑边内渲染字幕字形"
    );
}

#[test]
fn canonical_font_alias_and_settings_dropdowns_for_language_and_wheel() {
    assert_eq!(canonical_font_alias("SourceHanSansCN"), "SourceHanSansCN-Bold");
    assert_eq!(canonical_font_alias("sourcehansanscn"), "SourceHanSansCN-Bold");
    assert_eq!(
        canonical_font_alias("SourceHanSansCN-Bold"),
        "SourceHanSansCN-Bold"
    );
    assert_eq!(
        canonical_font_alias("ChillJinshuSongPro_Soft"),
        "ChillJinshuSongPro_Soft"
    );
    assert_eq!(
        canonical_font_alias("chilljinshusongpro_soft"),
        "ChillJinshuSongPro_Soft"
    );

    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "sks_dd_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "settings".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![
                CompiledNode {
                    id: "lang_dd".into(),
                    tag: "div".into(),
                    classes: vec!["g-dropdown".into()],
                    rect: [120.0, 120.0, 200.0, 32.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("dropdown".into()),
                        model: Some("settings.script_language".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
                CompiledNode {
                    id: "wheel_dd".into(),
                    tag: "div".into(),
                    classes: vec!["g-dropdown".into()],
                    rect: [520.0, 120.0, 200.0, 32.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("dropdown".into()),
                        model: Some("settings.mouse_wheel_mode".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
            ],
        }],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    state.settings.script_language = "zhs".into();
    state.settings.mouse_wheel_mode = "history".into();
    let custom = CustomUiData::default();

    // 校验选项生成
    let (lang_label, lang_opts) = dropdown_options_for_model("settings.script_language", &state);
    assert_eq!(lang_label, "简体中文");
    assert_eq!(lang_opts.len(), 5);
    assert_eq!(
        lang_opts.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
        vec!["简体中文", "繁體中文", "English", "日本語", "한국어"]
    );
    assert!(lang_opts[0].selected);

    let (wheel_label, wheel_opts) =
        dropdown_options_for_model("settings.mouse_wheel_mode", &state);
    assert_eq!(wheel_label, "打开观看记录");
    assert_eq!(wheel_opts.len(), 2);
    assert_eq!(
        wheel_opts.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
        vec!["回退剧情", "打开观看记录"]
    );
    assert!(wheel_opts[1].selected);

    // 1. 展开语言下拉框并点选第 4 项（日本語 -> jp）
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let mut cmds = Vec::new();
    assert!(ui.on_pointer_down(200.0, 136.0, &mut cmds));
    assert!(ui.on_pointer_up(200.0, 136.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    // menu top = 120 + 32 + 4 = 156, pad = 5 -> opt 3 (jp) y = 161 + 3*34 + 17 = 280
    assert!(ui.on_pointer_down(200.0, 280.0, &mut cmds));
    assert!(ui.on_pointer_up(200.0, 280.0, &state, &mut cmds));
    assert!(!ui.has_open_dropdown());
    assert_eq!(cmds.pop(), Some(UiCommand::SetScriptLanguage("jp".into())));

    // 2. 展开滚轮模式下拉框并点选第 1 项（回退剧情 -> rollback）
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(ui.on_pointer_down(600.0, 136.0, &mut cmds));
    assert!(ui.on_pointer_up(600.0, 136.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    // opt 0 (rollback) y = 161 + 17 = 178
    assert!(ui.on_pointer_down(600.0, 178.0, &mut cmds));
    assert!(ui.on_pointer_up(600.0, 178.0, &state, &mut cmds));
    assert!(!ui.has_open_dropdown());
    assert_eq!(cmds.pop(), Some(UiCommand::SetMouseWheelMode("rollback".into())));
}

#[test]
fn theme_adaptive_widgets_border_bottom_dynamic_speaker_and_sks_slot_labels() {
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "adaptive_widgets_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "settings".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "header_row".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [40.0, 20.0, 600.0, 44.0],
                        style: NodeVisualStyle {
                            border_width: 0.0,
                            border_bottom_width: 1.5,
                            border_bottom_color: [0.541, 0.392, 0.325, 0.35],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![],
                    },
                    CompiledNode {
                        id: "opacity_slider".into(),
                        tag: "div".into(),
                        classes: vec!["g-slider".into()],
                        rect: [100.0, 100.0, 230.0, 44.0],
                        style: NodeVisualStyle {
                            border_radius: 0.0,
                            color: [0.541, 0.392, 0.325, 1.0],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("slider".into()),
                            model: Some("settings.dialog_opacity".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "punct_toggle".into(),
                        tag: "button".into(),
                        classes: vec!["g-switch".into()],
                        rect: [100.0, 180.0, 64.0, 26.0],
                        style: NodeVisualStyle {
                            border_radius: 0.0,
                            color: [0.541, 0.392, 0.325, 1.0],
                            border_color: [0.541, 0.392, 0.325, 0.5],
                            border_width: 1.33,
                            background: [0.97, 0.95, 0.93, 0.7],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("toggle".into()),
                            model: Some("settings.punctuation_pause".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "light_dd".into(),
                        tag: "button".into(),
                        classes: vec!["g-dropdown-trigger".into()],
                        rect: [400.0, 100.0, 160.0, 34.0],
                        style: NodeVisualStyle {
                            border_radius: 0.0,
                            background: [0.97, 0.95, 0.92, 1.0],
                            border_color: [0.541, 0.392, 0.325, 0.4],
                            border_width: 1.0,
                            color: [0.541, 0.392, 0.325, 1.0],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("dropdown".into()),
                            model: Some("settings.mouse_wheel_mode".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
            CompiledScreen {
                id: "dialogue".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "speaker_badge".into(),
                    tag: "span".into(),
                    classes: vec!["dlg-speaker".into()],
                    rect: [228.0, 520.0, 56.0, 32.0],
                    style: NodeVisualStyle {
                        background: [0.0, 0.0, 0.0, 1.0],
                        color: [1.0, 1.0, 1.0, 1.0],
                        font_size: 26.0,
                        padding: [1.0, 4.0, 1.0, 4.0],
                        ..Default::default()
                    },
                    static_text: Some("角色A".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        bind: Some("dialogue.speaker".into()),
                        ..Default::default()
                    },
                    children: vec![],
                }],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    let out = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);

    // 1. 底边框线绘制验证
    assert!(
        out.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, .. }
                if (rect[0] - 40.0).abs() < 0.5
                    && (rect[2] - 600.0).abs() < 0.5
                    && (rect[3] - 1.5).abs() < 0.2
        )),
        "border_bottom_width 应在底缘绘制对应高度细线"
    );

    // 2. settings.dialog_opacity 滑块交互映射 0.3..=1.0
    let mut cmds = Vec::new();
    // 滑块中点 x = 100 + 230/2 = 215 -> ratio = 0.5 -> 0.3 + 0.35 = 0.65
    assert!(ui.on_pointer_down(215.0, 122.0, &mut cmds));
    assert!(
        matches!(cmds.last(), Some(UiCommand::SetDialogOpacity(v)) if (*v - 0.65).abs() < 0.02),
        "滑块中点应映射到 dialog_opacity≈0.65，实际={:?}",
        cmds.last()
    );
    let _ = ui.on_pointer_up(215.0, 122.0, &state, &mut cmds);

    // 3. settings.punctuation_pause 方形开关交互
    cmds.clear();
    assert!(ui.on_pointer_down(132.0, 193.0, &mut cmds));
    assert!(ui.on_pointer_up(132.0, 193.0, &state, &mut cmds));
    assert_eq!(cmds.last(), Some(&UiCommand::SetPunctuationPause(false)));

    // 4. 亮主题下拉菜单展开使用浅色底而非深色档案底色
    cmds.clear();
    assert!(ui.on_pointer_down(480.0, 117.0, &mut cmds));
    assert!(ui.on_pointer_up(480.0, 117.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    let dd_out = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        dd_out.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { color, border_width, .. }
                if *border_width >= 0.9 && color[0] > 0.9 && color[1] > 0.9 && color[2] > 0.85
        )),
        "亮主题下拉面板应沿用节点浅米底色"
    );

    // 5. 说话人名牌动态宽度扩张（4 字人名撑开背景黑框 > 烘焙宽 56px）
    state.screen = ActiveScreen::Dialogue;
    state.dialogue.visible = true;
    state.dialogue.speaker = "测试角色".into();
    let dlg_out = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let badge_w = dlg_out
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, color, .. }
                if color[3] > 0.9 && color[0] < 0.05 && (rect[0] - 228.0).abs() < 0.5 =>
            {
                Some(rect[2])
            }
            _ => None,
        })
        .expect("应绘制黑色说话人名牌底框");
    assert!(
        badge_w > 90.0,
        "4 字说话人名牌宽度应动态扩张（原烘焙 56px），实际={badge_w}"
    );

    // 6. SKS 与 RPY 存档槽标签隔离验证
    let mut sks_state = UiState::default();
    sks_state.is_sks_project = true;
    sks_state.save_slots = (1..=16)
        .map(|i| saki_vm::SaveSlotInfo {
            slot_id: format!("1-{i}"),
            page: 1,
            index_in_page: i,
            exists: false,
            save_name: String::new(),
            excerpt: String::new(),
            timestamp: String::new(),
            thumbnail_path: None,
            thumbnail_png: None,
            is_legacy: false,
            is_locked: i == 1,
        })
        .collect();
    let sks_items = build_list_items("save_slots", &sks_state, &custom);
    assert_eq!(sks_items.len(), 16);
    assert_eq!(sks_items[0].fields.get("slot_label").map(String::as_str), Some("档位 01"));
    assert_eq!(sks_items[0].fields.get("is_locked").map(String::as_str), Some("true"));
    assert_eq!(sks_items[1].fields.get("is_locked").map(String::as_str), Some(""));
    assert_eq!(sks_items[15].fields.get("slot_label").map(String::as_str), Some("档位 16"));

    let mut rpy_state = UiState::default();
    rpy_state.is_sks_project = false;
    rpy_state.save_slots = (1..=6)
        .map(|i| saki_vm::SaveSlotInfo {
            slot_id: format!("1-{i}"),
            page: 1,
            index_in_page: i,
            exists: false,
            save_name: String::new(),
            excerpt: String::new(),
            timestamp: String::new(),
            thumbnail_path: None,
            thumbnail_png: None,
            is_legacy: false,
            is_locked: false,
        })
        .collect();
    let rpy_items = build_list_items("save_slots", &rpy_state, &custom);
    assert_eq!(rpy_items[0].fields.get("slot_label").map(String::as_str), Some("NO. 01"));
}

#[test]
fn wave2a_no_purple_glow_toggle_anim_dropdowns_tabs_tooltip_nvl_and_magnetic_wait() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    // 1. 全部 6 个设置项下拉框 + toggle/slider 命令绑定验证
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Settings;
    for (model, min_opts) in [
        ("settings.script_language", 5),
        ("settings.dialogue_font", 2),
        ("settings.menu_display_mode", 2),
        ("settings.aspect_ratio", 3),
        ("settings.mouse_wheel_mode", 2),
        ("settings.fast_forward_mode", 2),
    ] {
        let (label, opts) = dropdown_options_for_model(model, &state);
        assert!(!label.is_empty(), "{model} 当前标签不应为空");
        assert_eq!(opts.len(), min_opts, "{model} 选项数量不匹配");
        for o in &opts {
            assert!(
                parse_ui_action(&o.action).is_some(),
                "{model} 选项动作 {:?} 应可被 parse_ui_action 解析",
                o.action
            );
        }
    }
    assert_eq!(
        toggle_model_to_command("settings.speaker_animation", false),
        Some(UiCommand::SetSpeakerAnimation(false))
    );
    assert_eq!(
        toggle_model_to_command("settings.auto_hide_quick_menu", true),
        Some(UiCommand::SetAutoHideQuickMenu(true))
    );
    assert_eq!(
        toggle_model_to_command("settings.music_enabled", false),
        Some(UiCommand::SetMusicEnabled(false))
    );
    assert_eq!(
        toggle_model_to_command("settings.show_fps", true),
        Some(UiCommand::SetShowFps(true))
    );
    assert_eq!(
        toggle_model_to_command("settings.file_logging", true),
        Some(UiCommand::SetFileLogging(true))
    );
    assert_eq!(
        slider_model_to_command("settings.char_voice_hero", 0.7),
        Some(UiCommand::SetCharVoice {
            character: "hero".into(),
            value: 0.7
        })
    );
    assert_eq!(
        slider_model_to_command("settings.char_voice_alice", 0.5),
        Some(UiCommand::SetCharVoice {
            character: "alice".into(),
            value: 0.5
        })
    );
    assert_eq!(
        slider_model_to_command("settings.char_voice_bob", 0.3),
        Some(UiCommand::SetCharVoice {
            character: "bob".into(),
            value: 0.3
        })
    );

    // 2. 构建涵盖：无紫色光晕按钮、平滑开关、active_border_width Tab、独立子按钮卡片、兄弟 tooltip、顶对齐 typewriter
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "wave2a_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "settings".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "tab_sys".into(),
                        tag: "button".into(),
                        classes: vec!["st-tab".into()],
                        rect: [40.0, 20.0, 120.0, 36.0],
                        style: NodeVisualStyle {
                            color: [0.54, 0.39, 0.32, 1.0],
                            border_color: [0.54, 0.39, 0.32, 0.8],
                            border_width: 0.0,
                            active_border_width: Some(2.0),
                            ..Default::default()
                        },
                        static_text: Some("画面设置".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            action: Some("settings_tab:system".into()),
                            selected: Some("settings.tab == 'system'".into()),
                            widget: Some("button".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "sw_anim".into(),
                        tag: "button".into(),
                        classes: vec!["g-switch".into()],
                        rect: [40.0, 90.0, 64.0, 26.0],
                        style: NodeVisualStyle {
                            border_radius: 0.0,
                            color: [0.54, 0.39, 0.32, 1.0],
                            border_color: [0.54, 0.39, 0.32, 0.6],
                            border_width: 1.33,
                            background: [0.97, 0.95, 0.93, 0.8],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("toggle".into()),
                            model: Some("settings.speaker_animation".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "dd_font".into(),
                        tag: "button".into(),
                        classes: vec!["g-dropdown-trigger".into()],
                        rect: [200.0, 90.0, 180.0, 32.0],
                        style: NodeVisualStyle {
                            border_radius: 0.0,
                            background: [0.97, 0.95, 0.92, 1.0],
                            border_color: [0.54, 0.39, 0.32, 0.4],
                            border_width: 1.0,
                            color: [0.54, 0.39, 0.32, 1.0],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("dropdown".into()),
                            model: Some("settings.dialogue_font".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
            CompiledScreen {
                id: "dialogue".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "qm_item_0".into(),
                        tag: "div".into(),
                        classes: vec!["qm-item".into()],
                        rect: [10.0, 10.0, 34.0, 34.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![
                            CompiledNode {
                                id: "qm_btn_0".into(),
                                tag: "button".into(),
                                classes: vec!["qm-btn".into()],
                                rect: [10.0, 10.0, 34.0, 34.0],
                                style: NodeVisualStyle {
                                    color: [0.54, 0.39, 0.32, 1.0],
                                    ..Default::default()
                                },
                                static_text: Some("S".into()),
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding {
                                    action: Some("quick_save".into()),
                                    widget: Some("button".into()),
                                    ..Default::default()
                                },
                                children: vec![],
                            },
                            CompiledNode {
                                id: "qm_tip_0".into(),
                                tag: "div".into(),
                                classes: vec!["qm-tooltip".into()],
                                rect: [52.0, 12.0, 96.0, 30.0],
                                style: NodeVisualStyle {
                                    opacity: 0.0,
                                    background: [0.97, 0.95, 0.92, 0.95],
                                    border_color: [0.54, 0.39, 0.32, 0.4],
                                    border_width: 1.0,
                                    ..Default::default()
                                },
                                static_text: None,
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding::default(),
                                children: vec![CompiledNode {
                                    id: "qm_tip_txt".into(),
                                    tag: "span".into(),
                                    classes: vec!["qm-tooltip-text".into()],
                                    rect: [60.0, 16.0, 80.0, 22.0],
                                    style: NodeVisualStyle {
                                        color: [0.54, 0.39, 0.32, 1.0],
                                        font_size: 16.0,
                                        ..Default::default()
                                    },
                                    static_text: Some("快速存档".into()),
                                    image_src: None,
                                    baked_skin: None,
                                    binding: NodeBinding::default(),
                                    children: vec![],
                                }],
                            },
                        ],
                    },
                    CompiledNode {
                        id: "dlg_text".into(),
                        tag: "span".into(),
                        classes: vec!["dlg-text".into()],
                        rect: [240.0, 560.0, 800.0, 120.0],
                        style: NodeVisualStyle {
                            color: [0.2, 0.2, 0.2, 1.0],
                            font_size: 20.0,
                            line_height: 30.0,
                            v_center: false,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("dialogue.text".into()),
                            widget: Some("typewriter".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );

    // 2a. active_border_width 在选中 Tab 上生效（2.0px）
    let f0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f0.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, border_width, .. }
                if (rect[0] - 40.0).abs() < 0.5 && (*border_width - 2.0).abs() < 0.05
        )),
        "选中 Tab 应绘制 active_border_width = 2.0"
    );

    // 2b. 悬停在无 hover_text_glow 的按钮上不得注入紫色光晕 ([0.56, 0.48, 1.0])
    let mut cmds = Vec::new();
    ui.on_pointer_move(80.0, 36.0, &mut cmds);
    let f_hov = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    let has_purple_glyph = f_hov.draw_commands.iter().any(|c| match c {
        UiDrawCommand::GlyphRun { glyphs } => glyphs
            .iter()
            .any(|g| (g.color[0] - 0.56).abs() < 0.04 && (g.color[2] - 1.0).abs() < 0.04),
        _ => false,
    });
    assert!(!has_purple_glyph, "悬停无 hover_text_glow 按钮严禁注入紫色发光");

    // 2c. 开关平滑滑动动画：从 true 切 false 时在 140ms 处于中间位置而非瞬间跳变
    state.settings.speaker_animation = false;
    let f_mid = ui.build_frame(0.10, (1280, 720), &state, &custom, &mut renderer);
    let f_mid2 = ui.build_frame(0.06, (1280, 720), &state, &custom, &mut renderer);
    let knob_x_mid = f_mid2
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, border_width, .. }
                if (*border_width - 1.33).abs() < 0.05 && rect[2] < 24.0 =>
            {
                Some(rect[0])
            }
            _ => None,
        })
        .expect("应绘制开关内部滑块");
    let _ = f_mid;
    assert!(
        knob_x_mid > 43.0 && knob_x_mid < 80.0,
        "开关切换中段应位于中间位置而非瞬间跳到端点，实际 kx={knob_x_mid}"
    );

    // 2d. 下拉框展开后滚动自动收起
    assert!(ui.on_pointer_down(280.0, 106.0, &mut cmds));
    assert!(ui.on_pointer_up(280.0, 106.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    ui.on_scroll(-1.0);
    assert!(!ui.has_open_dropdown(), "滚动页面应立即收起下拉框");

    // 3. Dialogue 屏：兄弟 tooltip 悬停显示 + 对白顶对齐（非垂直居中压偏下）
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.full_text = "早上好呀！".into();
    state.dialogue.text = "早上好呀！".into();
    state.dialogue.visible_chars = 5;
    state.dialogue.typewriter_done = true;

    let f_dlg0 = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    let tip_bg_count_before = f_dlg0
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::Quad { rect, .. } if (rect[2] - 96.0).abs() < 1.0))
        .count();
    assert_eq!(tip_bg_count_before, 0, "未悬停按钮时 tooltip 不应显示");

    // 对白正文顶对齐验证：rect y=560 h=120，顶对齐时 glyph.y 应接近 560（远小于居中 605+）
    let dlg_glyph_min_y = f_dlg0
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs
                .iter()
                .filter(|g| g.rect[0] >= 230.0)
                .map(|g| g.rect[1])
                .reduce(f32::min),
            _ => None,
        })
        .reduce(f32::min)
        .expect("应渲染对白正文");
    assert!(
        dlg_glyph_min_y < 590.0,
        "对白正文应顶对齐于 rect.y=560，而非垂直居中压偏下，实际 min_y={dlg_glyph_min_y}"
    );

    // 悬停到 QuickMenu 按钮后 tooltip 应出现在延迟绘制队列顶部
    ui.on_pointer_move(25.0, 25.0, &mut cmds);
    let _ = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    let f_dlg_hov = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    let tip_bg_count_after = f_dlg_hov
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::Quad { rect, .. } if (rect[2] - 96.0).abs() < 1.0))
        .count();
    assert_eq!(tip_bg_count_after, 1, "悬停 qm-btn 后兄弟 qm-tooltip 应显示");

    // 4. `.sks` 累积式 NVLM 与 `builtin.magnetic_wait` 开场画布验证
    state.dialogue.nvl_mode = Some("nvlm".into());
    state.dialogue.nvl_entries = (0..6)
        .map(|i| NvlEntry {
            who: String::new(),
            speaker_id: String::new(),
            who_color: String::new(),
            text: format!("开场独白第 {} 句。", i + 1),
            rich_text: String::new(),
            visible_chars: 12,
            is_current: i == 5,
        })
        .collect();
    let _ = ui.build_frame(0.1, (1280, 720), &state, &custom, &mut renderer);
    let f_nvl = ui.build_frame(0.45, (1280, 720), &state, &custom, &mut renderer);
    let nvlm_bars = f_nvl
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::Quad { rect, color, .. } if (rect[2] - 1280.0).abs() < 1.0 && (rect[3] - 86.4).abs() < 0.5 && color[3] > 0.99))
        .count();
    assert_eq!(nvlm_bars, 2, ".sks nvlm 应绘制上下各 86.4px 纯黑电影黑边");

    state
        .custom
        .insert("magnetic_wait.line1".into(), "第一行等待文案，".into());
    state
        .custom
        .insert("magnetic_wait.line2".into(), "第二行等待文案。".into());
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.magnetic_wait".into(),
        elapsed: 3.5,
        duration: 9.6,
        progress: 3.5 / 9.6,
    });
    let f_mag = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_mag.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::Particles { instances } if !instances.is_empty())),
        "magnetic_wait 应调用 push_magnetic_wait_backdrop 绘制磁环与磁针粒子"
    );
    assert!(
        f_mag.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "magnetic_wait 应绘制调用参数提供的双行文案"
    );

    // 5. 16:10 (1440×900) 双轨 Contain + 全幅底板/电影黑边外扩至 full_rect=[0, -40, 1280, 800] 验证
    let f_mag_16_10 = ui.build_frame(0.016, (1440, 900), &state, &custom, &mut renderer);
    assert!(
        f_mag_16_10.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if rect[0].abs() < 0.5
                    && (rect[1] - (-40.0)).abs() < 0.5
                    && (rect[2] - 1280.0).abs() < 0.5
                    && (rect[3] - 800.0).abs() < 0.5
        )),
        "16:10 下 magnetic_wait 深炭底板应外扩至 full_rect [0, -40, 1280, 800]"
    );

    state.script_canvas = None;
    let f_nvl_16_10 = ui.build_frame(0.45, (1440, 900), &state, &custom, &mut renderer);
    assert!(
        f_nvl_16_10.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[1] - (-40.0)).abs() < 0.5
                    && (rect[3] - 800.0).abs() < 0.5
                    && (color[3] - 0.70).abs() < 0.02
        )),
        "16:10 下 nvlm 0.70 暗罩应外扩至 full_rect [0, -40, 1280, 800]"
    );
    let has_top_bar_16_10 = f_nvl_16_10.draw_commands.iter().any(|c| matches!(
        c,
        UiDrawCommand::Quad { rect, color, texture: None, .. }
            if (rect[1] - (-40.0)).abs() < 0.5
                && (rect[1] + rect[3] - 86.4).abs() < 0.5
                && color[3] > 0.99
    ));
    let has_bot_bar_16_10 = f_nvl_16_10.draw_commands.iter().any(|c| matches!(
        c,
        UiDrawCommand::Quad { rect, color, texture: None, .. }
            if (rect[1] - (720.0 - 86.4)).abs() < 0.5
                && (rect[1] + rect[3] - 760.0).abs() < 0.5
                && color[3] > 0.99
    ));
    assert!(
        has_top_bar_16_10 && has_bot_bar_16_10,
        "16:10 下 nvlm 电影黑边应从 full_rect 顶(-40)/底(760)无缝延展至 86.4 / 633.6 内缘"
    );
}

#[test]
fn wave_b1_fireflies_dark_theme_windowed_qm_speaker_tw_fps_cps_voice_gallery_flowchart() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    // 1. remap_sks_dark_color 色表精准映射
    let bg_dark = remap_sks_dark_color([0.953, 0.949, 0.945, 1.0], false);
    assert!((bg_dark[0] - 0.094).abs() < 0.01 && (bg_dark[2] - 0.106).abs() < 0.01);
    let surf_dark = remap_sks_dark_color([0.937, 0.914, 0.906, 1.0], false);
    assert!((surf_dark[0] - 0.125).abs() < 0.01 && (surf_dark[2] - 0.173).abs() < 0.01);
    let prim_dark = remap_sks_dark_color([0.541, 0.392, 0.325, 1.0], false);
    assert!((prim_dark[0] - 0.349).abs() < 0.01 && (prim_dark[2] - 0.518).abs() < 0.01);
    let txt_dark = remap_sks_dark_color([0.345, 0.282, 0.255, 1.0], true);
    assert!((txt_dark[0] - 0.890).abs() < 0.01 && (txt_dark[2] - 0.910).abs() < 0.01);

    // 2. 语速量程 10..=200（ratio >= 0.99 传 200）
    assert_eq!(slider_model_to_command("settings.text_cps", 0.0), Some(UiCommand::SetTextCps(10.0)));
    assert_eq!(slider_model_to_command("settings.text_cps", 0.5), Some(UiCommand::SetTextCps(105.0)));
    assert_eq!(slider_model_to_command("settings.text_cps", 0.99), Some(UiCommand::SetTextCps(200.0)));

    // 3. flowchart.chapter 下拉菜单选项
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.main_menu_theme_unlocked = true;
    state.main_menu_theme_light = false;
    let (fc_lbl, fc_opts) = dropdown_options_for_model("flowchart.chapter", &state);
    assert_eq!(fc_lbl, "第0章");
    assert_eq!(fc_opts.len(), 2);
    assert_eq!(fc_opts[0].action, "flowchart_chapter:prologue");
    assert_eq!(fc_opts[1].action, "flowchart_chapter:chapter1");

    // 4. 鉴赏列表数据源（stickers / backgrounds / char_poses / char_exprs）
    state.gallery.catalog.stickers.push(saki_vm::GalleryStickerEntry {
        id: "001".into(),
        title: "Bug".into(),
        path: "stickers/sticker_001.gif".into(),
    });
    state.gallery.catalog.backgrounds.push(saki_vm::GalleryBackgroundEntry {
        id: "bamboo".into(),
        title: "竹林".into(),
        path: "images/backgrounds/bamboo.webp".into(),
        variants: Vec::new(),
    });
    state.gallery.catalog.characters.push(saki_vm::GalleryCharacterEntry {
        id: "hero1".into(),
        title: "主角".into(),
        size: [1080, 1920],
        default_expression: "star".into(),
        outfits: vec![saki_vm::GalleryOutfit {
            id: "pose6".into(),
            title: "姿势 6".into(),
            path: "images/characters/story1/pose/hero1-pose6.webp".into(),
            lighting: Default::default(),
            overlay_path: Some("images/characters/story1/pose/hero1-hat.webp".into()),
            y_offset: 0.028,
        }],
        expressions: vec![saki_vm::GalleryNamedAsset {
            id: "star".into(),
            title: "星星眼".into(),
            path: "images/characters/story1/emoji/hero1-star.webp".into(),
        }],
        extras: vec![],
        details: vec![],
    });
    assert_eq!(build_list_items("custom.gallery_characters", &state, &custom).len(), 1);
    let gal_chars = build_list_items("gallery_characters", &state, &custom);
    assert_eq!(gal_chars.len(), 1);
    assert_eq!(gal_chars[0].id, "hero1");
    assert_eq!(gal_chars[0].fields.get("id").map(String::as_str), Some("hero1"));
    assert_eq!(gal_chars[0].fields.get("title").map(String::as_str), Some("主角"));
    assert!(gal_chars[0].selected);
    assert_eq!(build_list_items("custom.gallery_stickers", &state, &custom).len(), 1);
    assert_eq!(build_list_items("custom.gallery_backgrounds", &state, &custom).len(), 1);
    assert_eq!(build_list_items("custom.gallery_char_poses", &state, &custom).len(), 1);
    assert_eq!(build_list_items("custom.gallery_char_exprs", &state, &custom).len(), 1);

    // 5. 构建涵盖萤火虫、深色对白/不透明度/擦除/自动隐藏 QM、窗口模式设置/FPS/打字预览/角色试听的合成清单
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "wave_b1_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "mm_root".into(),
                    tag: "section".into(),
                    classes: vec![],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        particles: Some("fireflies".into()),
                        ..Default::default()
                    },
                    children: vec![],
                }],
            },
            CompiledScreen {
                id: "dialogue".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "qm".into(),
                        tag: "aside".into(),
                        classes: vec!["qm-bar".into()],
                        rect: [14.0, 14.0, 38.0, 420.0],
                        style: NodeVisualStyle {
                            background: [0.953, 0.949, 0.945, 0.9],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![],
                    },
                    CompiledNode {
                        id: "dlg_box".into(),
                        tag: "div".into(),
                        classes: vec!["dlg-box".into()],
                        rect: [96.0, 540.0, 1088.0, 168.0],
                        style: NodeVisualStyle {
                            background: [0.953, 0.949, 0.945, 0.9],
                            border_color: [0.541, 0.392, 0.325, 0.2],
                            border_width: 1.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![CompiledNode {
                            id: "dlg_back".into(),
                            tag: "div".into(),
                            classes: vec!["dlg-back-svg".into()],
                            rect: [97.0, 541.0, 1086.0, 166.0],
                            style: NodeVisualStyle::default(),
                            static_text: None,
                            image_src: None,
                            baked_skin: Some(BakedSkinSpec {
                                normal_png: "skins/back.png".into(),
                                hover_png: None,
                                active_png: None,
                                mask_png: None,
                                slice9: None,
                            }),
                            binding: NodeBinding::default(),
                            children: vec![],
                        }],
                    },
                    CompiledNode {
                        id: "spk".into(),
                        tag: "span".into(),
                        classes: vec!["dlg-speaker".into()],
                        rect: [228.0, 525.0, 80.0, 32.0],
                        style: NodeVisualStyle {
                            background: [0.0, 0.0, 0.0, 1.0],
                            color: [1.0, 1.0, 1.0, 1.0],
                            font_size: 24.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("dialogue.speaker".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
            CompiledScreen {
                id: "settings".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "bd".into(),
                    tag: "div".into(),
                    classes: vec!["ov-backdrop".into()],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        background: [0.290, 0.212, 0.176, 0.5],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![CompiledNode {
                        id: "panel".into(),
                        tag: "div".into(),
                        classes: vec!["ov-panel".into()],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle {
                            background: [0.953, 0.949, 0.945, 1.0],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![
                            CompiledNode {
                                id: "tw_txt".into(),
                                tag: "span".into(),
                                classes: vec!["st-tw-text".into()],
                                rect: [48.0, 560.0, 440.0, 14.5],
                                style: NodeVisualStyle {
                                    color: [0.345, 0.282, 0.255, 1.0],
                                    font_size: 16.0,
                                    ..Default::default()
                                },
                                static_text: None,
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding {
                                    bind: Some("custom.typewriter_preview".into()),
                                    ..Default::default()
                                },
                                children: vec![],
                            },
                            CompiledNode {
                                id: "voice_hero".into(),
                                tag: "div".into(),
                                classes: vec!["g-slider".into()],
                                rect: [700.0, 400.0, 400.0, 30.0],
                                style: NodeVisualStyle {
                                    border_radius: 0.0,
                                    color: [0.541, 0.392, 0.325, 1.0],
                                    ..Default::default()
                                },
                                static_text: None,
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding {
                                    widget: Some("slider".into()),
                                    model: Some("settings.char_voice_hero".into()),
                                    ..Default::default()
                                },
                                children: vec![],
                            },
                        ],
                    }],
                }],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );

    // 5a. 主菜单萤火虫同时输出 RadialGlow 外晕 + Particles 高亮点
    state.screen = ActiveScreen::MainMenu;
    let f_mm = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(f_mm.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::RadialGlow { .. })));
    assert!(f_mm.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::Particles { instances } if instances.len() == 8)));

    // 5b. 深色对白屏：dlg-box 50% 不透明度 + 深底 #181A1B + dlg-back-svg 冷蓝调 + 名牌反白 + 擦除 PushClip + QM 自动隐藏左移
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.speaker = "主角".into();
    state.settings.dialog_opacity = 0.50;
    state.settings.speaker_animation = true;
    state.settings.auto_hide_quick_menu = true;

    let mut cmds = Vec::new();
    ui.on_pointer_move(640.0, 360.0, &mut cmds);
    // 第 1 帧刚变更说话人（speaker_wipe_t 刚开始），推进 0.05s 处于擦除中段
    let f_dlg1 = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    let f_dlg2 = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    let _ = f_dlg1;
    assert!(
        f_dlg2.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[2] - 1088.0).abs() < 1.0
                    && (color[0] - 0.094).abs() < 0.02
                    && (color[3] - 0.50).abs() < 0.03
        )),
        "深色模式下 dlg-box 应映射为 #181A1B 且实时响应 50% 不透明度"
    );
    assert!(
        f_dlg2.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { color, texture: Some(_), .. }
                if (color[0] - 1.0).abs() < 0.02
                    && (color[1] - 1.0).abs() < 0.02
                    && (color[2] - 1.0).abs() < 0.02
                    && (color[3] - 0.25).abs() < 0.02
        )),
        "深色模式下 dlg-back-svg 应保留烘焙冷紫罗兰原色 [1.0, 1.0, 1.0, ...] 且仅乘 0.5 * dialog_opacity"
    );
    assert!(
        f_dlg2.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[0] - 228.0).abs() < 1.0 && color[0] > 0.95 && color[1] > 0.95 && color[2] > 0.95
        )),
        "深色模式下说话人名牌底色应反转为纯白 #FFFFFF"
    );
    assert!(
        f_dlg2.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::PushClip(r) if (r[0] - 228.0).abs() < 1.0 && r[2] < 80.0
        )),
        "speaker_animation 擦除中段应对 dlg-speaker 施加水平 PushClip"
    );
    // 鼠标离开左缘超过 0.7s 后 .qm-bar 应向左收缩 -64px
    let f_qm_hide = ui.build_frame(0.80, (1280, 720), &state, &custom, &mut renderer);
    let f_qm_hide2 = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
    let _ = f_qm_hide;
    assert!(
        f_qm_hide2.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[2] - 38.0).abs() < 1.0 && rect[0] < -20.0
        )),
        "auto_hide_quick_menu 离开超过 0.5s 后 qm-bar 应向左滑出收缩"
    );

    // 5c. 窗口模式设置页 (1088×576 居中) + FPS 徽章 + TypewriterPreview 实时输出 + 角色语音松手试听
    state.screen = ActiveScreen::Settings;
    state.settings.menu_display_mode = "windowed".into();
    state.settings.show_fps = true;
    state.settings.text_cps = 40.0;
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let f_set = ui.build_frame(0.25, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_set.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[0] - 96.0).abs() < 1.0
                    && (rect[1] - 72.0).abs() < 1.0
                    && (rect[2] - 1088.0).abs() < 1.0
                    && (rect[3] - 576.0).abs() < 1.0
        )),
        "windowed 模式应将 ov-panel 居中缩放为精确 1088×576 ([96, 72, 1088, 576])"
    );
    assert!(
        f_set.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[0] - 1184.0).abs() < 1.0 && (rect[2] - 84.0).abs() < 1.0
        )),
        "show_fps 开启时应在右上角绘制 FPS 徽章"
    );
    assert!(
        !ui.current_tw_preview_text(&state).is_empty(),
        "TypewriterPreview 推进后应输出实时打字切片"
    );
    // 角色语音滑块缩放后位于 x = 96 + 700*0.85 = 691, w = 400*0.85 = 340, y = 72 + 400*0.80 = 392, h = 24
    cmds.clear();
    assert!(ui.on_pointer_down(820.0, 404.0, &mut cmds));
    assert!(ui.on_pointer_up(820.0, 404.0, &state, &mut cmds));
    assert!(
        cmds.contains(&UiCommand::PreviewCharVoice("hero".into())),
        "角色语音滑块松手后应触发 PreviewCharVoice(\"hero\")，实际={cmds:?}"
    );
}

#[test]
fn gal_pills_wrap_vertical_flow_dy_scrollbar_and_track_selection() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init renderer");

    let pill_style = NodeVisualStyle {
        background: [0.937, 0.914, 0.906, 0.45],
        active_background: Some([0.541, 0.392, 0.325, 0.82]),
        border_color: [0.541, 0.392, 0.325, 0.25],
        active_border_color: Some([0.541, 0.392, 0.325, 1.0]),
        border_width: 1.0,
        border_radius: 4.0,
        color: [0.345, 0.282, 0.255, 1.0],
        active_color: Some([1.0, 1.0, 1.0, 1.0]),
        font_size: 12.0,
        line_height: 14.4,
        text_align: "center".into(),
        padding: [7.0, 12.0, 7.0, 12.0],
        v_center: true,
        ..Default::default()
    };
    let make_pill_tpl = |id: &str, action: &str| CompiledNode {
        id: id.into(),
        tag: "button".into(),
        classes: vec!["gal-pill".into()],
        rect: [945.0, 192.0, 58.0, 30.4],
        style: pill_style.clone(),
        static_text: Some("姿势 1".into()),
        image_src: None,
        baked_skin: None,
        binding: NodeBinding {
            bind: Some("item.label".into()),
            selected: Some("item.selected".into()),
            action: Some(action.into()),
            widget: Some("button".into()),
            ..Default::default()
        },
        children: vec![],
    };

    // 1. 验证 .gal-pills 在 302px 宽下 8 个短胶囊排为 2 行 (<75px)，且 "含泪微笑 1" > 80px
    let mut expr_tpl = make_pill_tpl("expr_tpl", "custom:gal_expr:{{item.id}}");
    expr_tpl.rect = [945.0, 317.0, 58.0, 30.4];

    let gallery_nodes = vec![
        CompiledNode {
            id: "char_controls".into(),
            tag: "div".into(),
            classes: vec!["gal-glass".into(), "gal-char-controls".into()],
            rect: [928.0, 139.0, 330.0, 320.0],
            style: NodeVisualStyle {
                overflow_scroll: true,
                border_color: [0.541, 0.392, 0.325, 0.22],
                border_width: 1.0,
                padding: [16.0, 12.0, 16.0, 16.0],
                ..Default::default()
            },
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding {
                widget: Some("scroll".into()),
                ..Default::default()
            },
            children: vec![
                CompiledNode {
                    id: "head_pose".into(),
                    tag: "div".into(),
                    classes: vec!["gal-ctrl-head".into()],
                    rect: [944.0, 155.0, 302.0, 26.0],
                    style: NodeVisualStyle::default(),
                    static_text: Some("姿势".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                },
                CompiledNode {
                    id: "pills_pose".into(),
                    tag: "div".into(),
                    classes: vec!["gal-pills".into()],
                    rect: [944.0, 191.0, 302.0, 68.8],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        for_source: Some("custom.gallery_char_poses".into()),
                        widget: Some("grid".into()),
                        ..Default::default()
                    },
                    children: vec![make_pill_tpl("pose_tpl", "custom:gal_pose:{{item.id}}")],
                },
                CompiledNode {
                    id: "head_expr".into(),
                    tag: "div".into(),
                    classes: vec!["gal-ctrl-head".into(), "gal-ctrl-head-expr".into()],
                    rect: [944.0, 279.8, 302.0, 26.0],
                    style: NodeVisualStyle {
                        color: [0.541, 0.392, 0.325, 1.0],
                        ..Default::default()
                    },
                    static_text: Some("表情差分".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                },
                CompiledNode {
                    id: "pills_expr".into(),
                    tag: "div".into(),
                    classes: vec!["gal-pills".into()],
                    rect: [944.0, 315.8, 302.0, 68.8],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        for_source: Some("custom.gallery_char_exprs".into()),
                        widget: Some("grid".into()),
                        ..Default::default()
                    },
                    children: vec![expr_tpl],
                },
            ],
        },
        CompiledNode {
            id: "track_list".into(),
            tag: "div".into(),
            classes: vec!["gal-track-list".into()],
            rect: [371.0, 140.0, 886.0, 300.0],
            style: NodeVisualStyle {
                overflow_scroll: true,
                ..Default::default()
            },
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding {
                for_source: Some("gallery_tracks".into()),
                widget: Some("scroll".into()),
                ..Default::default()
            },
            children: vec![CompiledNode {
                id: "track_row".into(),
                tag: "button".into(),
                classes: vec!["gal-track-row".into()],
                rect: [371.0, 140.0, 886.0, 52.0],
                style: NodeVisualStyle {
                    background: [0.0, 0.0, 0.0, 0.0],
                    active_background: Some([0.541, 0.392, 0.325, 0.1]),
                    ..Default::default()
                },
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    action: Some("gallery:music_track:{{item.index}}".into()),
                    widget: Some("button".into()),
                    ..Default::default()
                },
                children: vec![
                    CompiledNode {
                        id: "track_num".into(),
                        tag: "span".into(),
                        classes: vec!["gal-track-num".into()],
                        rect: [387.0, 158.0, 34.0, 16.0],
                        style: NodeVisualStyle {
                            color: [0.549, 0.482, 0.451, 1.0],
                            ..Default::default()
                        },
                        static_text: Some("01".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("item.number".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "track_play".into(),
                        tag: "span".into(),
                        classes: vec!["gal-track-play".into()],
                        rect: [421.0, 149.0, 34.0, 34.0],
                        style: NodeVisualStyle {
                            background: [0.937, 0.914, 0.906, 0.5],
                            border_radius: 17.0,
                            color: [0.549, 0.482, 0.451, 1.0],
                            ..Default::default()
                        },
                        static_text: Some("▶".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![],
                    },
                    CompiledNode {
                        id: "track_title".into(),
                        tag: "span".into(),
                        classes: vec!["gal-track-title".into()],
                        rect: [468.0, 150.0, 400.0, 18.0],
                        style: NodeVisualStyle {
                            color: [0.345, 0.282, 0.255, 1.0],
                            ..Default::default()
                        },
                        static_text: Some("清晨".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("item.title".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            }],
        },
    ];

    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "pills_wrap_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "gallery".into(),
            source_file: "screens.saki.html".into(),
            nodes: gallery_nodes,
        }],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.main_menu_theme_light = true;
    state.screen = ActiveScreen::Gallery;
    state.gallery.catalog.music = vec![
        saki_vm::GalleryMusicEntry {
            id: "asa".into(),
            title: "清晨".into(),
            path: "bgm/asa.ogg".into(),
            collection: "".into(),
            duration: 120.0,
            cover: "".into(),
            mixes: vec![],
        },
        saki_vm::GalleryMusicEntry {
            id: "dream".into(),
            title: "梦".into(),
            path: "bgm/dream.ogg".into(),
            collection: "".into(),
            duration: 140.0,
            cover: "".into(),
            mixes: vec![],
        },
    ];
    state.gallery.music_track = Some(1);

    let make_item = |id: &str, label: &str, selected: bool| {
        let mut fields = BTreeMap::new();
        fields.insert("id".into(), id.into());
        fields.insert("label".into(), label.into());
        CustomListItem {
            id: id.into(),
            fields,
            selected,
            accent_color: None,
        }
    };

    // Case A: 8 个短姿势胶囊 + 包含 "含泪微笑 1" 的表情列表
    let mut custom = CustomUiData::default();
    custom.lists.insert(
        "gallery_char_poses".into(),
        (1..=8)
            .map(|i| make_item(&format!("pose{i}"), &format!("姿势 {i}"), i == 1))
            .collect(),
    );
    custom.lists.insert(
        "gallery_char_exprs".into(),
        vec![
            make_item("smile", "微笑", true),
            make_item("smilenaka1", "含泪微笑 1", false),
        ],
    );

    let f_case_a = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let pose_hits: Vec<&HitTarget> = ui
        .hit_targets
        .iter()
        .filter(|h| h.action.as_deref().is_some_and(|a| a.starts_with("custom:gal_pose:")))
        .collect();
    assert_eq!(pose_hits.len(), 8);
    let mut pose_rows: Vec<f32> = pose_hits.iter().map(|h| h.rect[1]).collect();
    pose_rows.sort_by(|a, b| a.total_cmp(b));
    pose_rows.dedup_by(|a, b| (*a - *b).abs() < 0.5);
    assert_eq!(pose_rows.len(), 2, "8 个短姿势胶囊在 302px 宽下应排为 2 行");
    let poses_total_h = pose_rows[1] + pose_hits[0].rect[3] - pose_rows[0];
    assert!(
        poses_total_h < 75.0,
        "8 个短姿势胶囊 2 行总高应 < 75px，实际={poses_total_h}"
    );
    for h in &pose_hits {
        assert!(
            h.rect[0] >= 944.0 && h.rect[0] + h.rect[2] <= 944.0 + 302.0 + 0.5,
            "姿势胶囊不应溢出 302px 容器: {:?}",
            h.rect
        );
    }

    let tear_smile_hit = ui
        .hit_targets
        .iter()
        .find(|h| h.action.as_deref() == Some("custom:gal_expr:smilenaka1"))
        .expect("含泪微笑 1 命中区");
    assert!(
        tear_smile_hit.rect[2] > 80.0 && tear_smile_hit.rect[2] <= 302.0,
        "含泪微笑 1 胶囊应获得 >80px 且不超过容器宽的自适应宽度，实际={}",
        tear_smile_hit.rect[2]
    );
    // Case A 中第 1 个列表刚好 68.8px == 烘焙高度，表情标题保持在 279.8 与第 1 列表零重叠
    assert!(
        tear_smile_hit.rect[1] >= 315.8 - 0.5,
        "第二列表 y 不应上移叠压第一列表: {}",
        tear_smile_hit.rect[1]
    );
    let _ = f_case_a;

    // Case B: 首列表超长换行（16 个姿势 = 4 行，flow_dy > 0）+ 第二列表 42 个表情
    custom.lists.insert(
        "gallery_char_poses".into(),
        (1..=16)
            .map(|i| make_item(&format!("pose{i}"), &format!("姿势 {i}"), i == 1))
            .collect(),
    );
    custom.lists.insert(
        "gallery_char_exprs".into(),
        (1..=42)
            .map(|i| make_item(&format!("expr{i}"), &format!("表情 {i}"), i == 1))
            .collect(),
    );
    let f_case_b = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let pose_hits_b: Vec<&HitTarget> = ui
        .hit_targets
        .iter()
        .filter(|h| h.action.as_deref().is_some_and(|a| a.starts_with("custom:gal_pose:")))
        .collect();
    let poses_bottom_b = pose_hits_b
        .iter()
        .map(|h| h.rect[1] + h.rect[3])
        .fold(0.0f32, f32::max);
    let first_expr_b = ui
        .hit_targets
        .iter()
        .find(|h| h.action.as_deref() == Some("custom:gal_expr:expr1"))
        .expect("第二列表首胶囊");
    // 16 个姿势 4 行 = 30.4 * 4 + 8 * 3 = 145.6px -> delta = 145.6 - 68.8 = +76.8px
    // head_expr 原 y=279.8 (+26高=305.8)，second pills 原 y=315.8 -> 下移后 >= 315.8 + 76.0
    assert!(
        first_expr_b.rect[1] > poses_bottom_b + 30.0,
        "首列表超长换行后第二列表应被 flow_dy 精确下移且与首列表底部(含标题)零重叠: poses_bottom={poses_bottom_b}, second_y={}",
        first_expr_b.rect[1]
    );

    // 验证滚动范围包含 flow_dy 且普通滚动容器绘制 4px 圆角滚动条滑块
    let char_scroll = ui
        .scroll_regions
        .iter()
        .find(|(uid, _, _)| uid.ends_with("/char_controls"))
        .expect("char_controls 滚动区");
    assert!(
        char_scroll.2 > 300.0,
        "42 个表情展开后 char_controls max_scroll 应计入 flow_dy 并覆盖底部，实际={}",
        char_scroll.2
    );
    assert!(
        f_case_b.draw_commands.iter().any(|cmd| matches!(
            cmd,
            UiDrawCommand::Quad { rect, radius, color, texture: None, .. }
                if (rect[2] - 3.0).abs() < 0.5 && *radius <= 0.1 && rect[0] > 1240.0 && color[3] > 0.3
        )),
        "直角风格滚动容器 max_scroll > 1.0 时应在右缘绘制 3px 纯直角滚动条滑块"
    );

    // 3. 验证 eval_visibility("item.selected" / "!item.selected")、gallery_tracks is_playing 与行选中继承视觉
    let sel_item = make_item("t1", "曲目", true);
    let unsel_item = make_item("t2", "曲目2", false);
    assert!(eval_visibility("item.selected", &state, Some(&sel_item)));
    assert!(!eval_visibility("item.selected", &state, Some(&unsel_item)));
    assert!(!eval_visibility("!item.selected", &state, Some(&sel_item)));
    assert!(eval_visibility("!item.selected", &state, Some(&unsel_item)));

    let track_items = build_list_items("gallery_tracks", &state, &custom);
    assert_eq!(track_items.len(), 2);
    assert_eq!(
        track_items[0].fields.get("is_playing").map(String::as_str),
        Some("")
    );
    assert_eq!(
        track_items[1].fields.get("is_playing").map(String::as_str),
        Some("true")
    );

    // 选中第 2 行曲目时，.gal-track-play 圆背景应跟随选中态切换为 SKS 主色 [0.541, 0.392, 0.325, 1.0]，
    // 且 .gal-track-num / .gal-track-title 的字形颜色切换为主色
    let play_circles_primary = f_case_b
        .draw_commands
        .iter()
        .filter(|cmd| matches!(
            cmd,
            UiDrawCommand::Quad { rect, color, radius, texture: None, .. }
                if (rect[2] - 34.0).abs() < 0.5
                    && (rect[3] - 34.0).abs() < 0.5
                    && (*radius - 17.0).abs() < 0.5
                    && (color[0] - 0.541).abs() < 0.02
                    && (color[1] - 0.392).abs() < 0.02
        ))
        .count();
    assert_eq!(
        play_circles_primary, 1,
        "仅当前播放行的 .gal-track-play 应继承选中态主色圆底"
    );
    let has_selected_track_title_glyphs = f_case_b.draw_commands.iter().any(|cmd| {
        if let UiDrawCommand::GlyphRun { glyphs } = cmd {
            glyphs.iter().any(|g| {
                (g.color[0] - 0.541).abs() < 0.02
                    && (g.color[1] - 0.392).abs() < 0.02
                    && g.rect[1] > 190.0
            })
        } else {
            false
        }
    });
    assert!(
        has_selected_track_title_glyphs,
        "当前播放行的 .gal-track-num / .gal-track-title 应继承选中态主色"
    );
}

#[test]
fn sks_parity_p0_p1_overlay_backdrop_magnetic_tw_cursor_gallery_dropdown() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init renderer");

    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "sks_parity_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "mm_copy".into(),
                    tag: "span".into(),
                    classes: vec!["mm-copyright".into(), "mm-copyright-light".into()],
                    rect: [760.0, 668.0, 500.0, 32.0],
                    style: NodeVisualStyle {
                        color: [1.0, 1.0, 1.0, 1.0],
                        font_size: 24.0,
                        line_height: 28.8,
                        text_align: "right".into(),
                        ..Default::default()
                    },
                    static_text: Some("Ⓒ Copyright 2023-2026 Aimes Soft".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        bind: Some("custom.main_menu_copyright".into()),
                        ..Default::default()
                    },
                    children: vec![],
                }],
            },
            CompiledScreen {
                id: "settings".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "ov_bd".into(),
                        tag: "div".into(),
                        classes: vec!["ov-backdrop".into()],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![CompiledNode {
                            id: "ov_p".into(),
                            tag: "div".into(),
                            classes: vec!["ov-panel".into()],
                            rect: [0.0, 0.0, 1280.0, 720.0],
                            style: NodeVisualStyle {
                                background: [0.953, 0.949, 0.945, 1.0],
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding::default(),
                            children: vec![
                                CompiledNode {
                                    id: "tw_box".into(),
                                    tag: "span".into(),
                                    classes: vec!["st-tw-text".into()],
                                    rect: [160.0, 320.0, 380.0, 44.0],
                                    style: NodeVisualStyle {
                                        color: [0.345, 0.282, 0.255, 1.0],
                                        font_size: 12.0,
                                        line_height: 17.4,
                                        ..Default::default()
                                    },
                                    static_text: None,
                                    image_src: None,
                                    baked_skin: None,
                                    binding: NodeBinding {
                                        bind: Some("custom.typewriter_preview".into()),
                                        ..Default::default()
                                    },
                                    children: vec![],
                                },
                                CompiledNode {
                                    id: "dd_menu_disp".into(),
                                    tag: "button".into(),
                                    classes: vec!["g-dropdown-trigger".into()],
                                    rect: [720.0, 220.0, 133.33, 32.0],
                                    style: NodeVisualStyle {
                                        background: [0.953, 0.949, 0.945, 1.0],
                                        border_color: [0.541, 0.392, 0.325, 0.35],
                                        border_width: 1.0,
                                        color: [0.541, 0.392, 0.325, 1.0],
                                        font_size: 12.0,
                                        ..Default::default()
                                    },
                                    static_text: None,
                                    image_src: None,
                                    baked_skin: None,
                                    binding: NodeBinding {
                                        widget: Some("dropdown".into()),
                                        model: Some("settings.menu_display_mode".into()),
                                        ..Default::default()
                                    },
                                    children: vec![],
                                },
                            ],
                        }],
                    },
                ],
            },
            CompiledScreen {
                id: "gallery".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "tab_chars".into(),
                        tag: "button".into(),
                        classes: vec!["gal-tab".into()],
                        rect: [40.0, 80.0, 110.0, 40.0],
                        style: NodeVisualStyle {
                            border_width: 0.0,
                            border_bottom_width: 2.0,
                            border_bottom_color: [0.0; 4],
                            active_background: Some([0.541, 0.392, 0.325, 0.16]),
                            active_border_color: Some([0.541, 0.392, 0.325, 1.0]),
                            active_border_width: Some(2.0),
                            color: [0.345, 0.282, 0.255, 1.0],
                            active_color: Some([0.541, 0.392, 0.325, 1.0]),
                            font_size: 13.0,
                            ..Default::default()
                        },
                        static_text: Some("角色立绘".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            action: Some("gallery:tab:chars".into()),
                            selected: Some("gallery.tab == 'chars'".into()),
                            widget: Some("button".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "pill_pose1".into(),
                        tag: "button".into(),
                        classes: vec!["gal-pill".into()],
                        rect: [940.0, 190.0, 72.0, 30.0],
                        style: NodeVisualStyle {
                            background: [0.937, 0.914, 0.906, 0.45],
                            hover_background: Some([0.541, 0.392, 0.325, 0.14]),
                            active_background: Some([0.541, 0.392, 0.325, 0.82]),
                            color: [0.345, 0.282, 0.255, 1.0],
                            active_color: Some([1.0, 1.0, 1.0, 1.0]),
                            font_size: 12.0,
                            ..Default::default()
                        },
                        static_text: Some("姿势 1".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            action: Some("custom:gal_pose:pose1".into()),
                            selected: Some("gallery.tab == 'chars'".into()),
                            widget: Some("button".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
            CompiledScreen {
                id: "dialogue".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "dlg_t".into(),
                    tag: "span".into(),
                    classes: vec!["dlg-text".into()],
                    rect: [240.0, 560.0, 800.0, 120.0],
                    style: NodeVisualStyle {
                        color: [0.345, 0.282, 0.255, 1.0],
                        font_size: 20.0,
                        line_height: 32.0,
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        bind: Some("dialogue.text".into()),
                        ..Default::default()
                    },
                    children: vec![],
                }],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.main_menu_theme_light = true;
    state.screen = ActiveScreen::Settings;
    state.settings.menu_display_mode = "windowed".into();
    state.settings.text_cps = 20.0;
    let custom = CustomUiData::default();
    state.custom.insert(
        "main_menu_copyright".into(),
        "Ⓒ Copyright 950-2050 Aimes Soft".into(),
    );

    // 1. 窗口化覆盖层下持续渲染底层主菜单并输出 MaskedBackdrop，同时打字中动态绘制实时预览光标
    let f_set = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_set.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::MaskedBackdrop { .. })),
        "windowed 设置页应对 .ov-backdrop 发出 MaskedBackdrop"
    );
    assert!(
        f_set.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::GlyphRun { .. })),
        "windowed 设置页下方应持续绘制底层主菜单版权与文字"
    );
    assert!(
        f_set.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[2] - 1.5).abs() < 0.05 && rect[0] > 160.0 && rect[0] < 320.0
        )),
        "实时预览打字中应在末字符紧右侧绘出动态竖线光标"
    );

    // 2. SKS 下拉菜单宽度严格等于触发按钮 width (133.33)
    let mut cmds = Vec::new();
    // windowed ov-panel 居中 0.85 缩放：left=96 + 720*0.85=708, top=72 + 220*0.85=259
    assert!(ui.on_pointer_down(750.0, 272.0, &mut cmds));
    assert!(ui.on_pointer_up(750.0, 272.0, &state, &mut cmds));
    assert!(ui.has_open_dropdown());
    let f_dd = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_dd.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[2] - 133.33 * 0.85).abs() < 1.5 && rect[3] < 80.0
        )),
        "SKS 下拉菜单宽度应严格等于触发按钮宽度而不被强行撑宽到 196px"
    );

    // 3. 鉴赏：选中 .gal-tab 绘出 2px 底边框，选中 .gal-pill 悬停不被洗白
    state.screen = ActiveScreen::Gallery;
    state.gallery.tab = "chars".into();
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    ui.on_pointer_move(960.0, 200.0, &mut cmds);
    let f_gal = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_gal.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[0] - 40.0).abs() < 0.5 && (rect[2] - 110.0).abs() < 0.5 && (rect[3] - 2.0).abs() < 0.2
        )),
        "选中 .gal-tab 应绘出 2px 底部强调下划线"
    );
    assert!(
        f_gal.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[0] - 940.0).abs() < 0.5 && (color[3] - 0.82).abs() < 0.05
        )),
        "已选中 .gal-pill 悬停时应保持 active_background(alpha=0.82) 不被 hover_background 洗白"
    );

    // 4. 开场 builtin.magnetic_wait 时序验证（p=0.38 显现第 1 行、p=0.55 双行皆现）
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state
        .custom
        .insert("magnetic_wait.line1".into(), "第一行等待文案，".into());
    state
        .custom
        .insert("magnetic_wait.line2".into(), "第二行等待文案。".into());
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.magnetic_wait".into(),
        progress: 0.38,
        elapsed: 3.8,
        duration: 10.0,
    });
    let f_mag1 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let glyph_runs_38 = f_mag1
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();
    assert!(
        glyph_runs_38 >= 1,
        "magnetic_wait 在 p=0.38 时应显现第 1 行文案"
    );
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.magnetic_wait".into(),
        progress: 0.55,
        elapsed: 5.5,
        duration: 10.0,
    });
    let f_mag2 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let glyph_runs_55 = f_mag2
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();
    assert!(
        glyph_runs_55 > glyph_runs_38,
        "magnetic_wait 在 p=0.55 时应双行文案皆现"
    );

    // 5. 列表字段验证：history 正序 +「」引号 + time_label、gallery_cgs 动画/差分、gallery_films ID·时长
    state.history.push(saki_vm::HistoryEntry {
        index: 0,
        speaker: "主角".into(),
        text: "早安".into(),
        voice: None,
        can_jump: true,
        time_label: "2 分钟前".into(),
    });
    state.history.push(saki_vm::HistoryEntry {
        index: 1,
        speaker: String::new(),
        text: "旁白".into(),
        voice: None,
        can_jump: true,
        time_label: "刚刚".into(),
    });
    state.gallery.catalog.cgs.push(saki_vm::GalleryCgEntry {
        id: "cg1".into(),
        title: "CG".into(),
        base: "cg/base.webp".into(),
        thumbnail: "cg/base.webp".into(),
        variants: vec![
            saki_vm::GalleryCgVariant { id: "a".into(), path: None },
            saki_vm::GalleryCgVariant { id: "b".into(), path: None },
        ],
        ..Default::default()
    });
    state.gallery.catalog.cgs.push(saki_vm::GalleryCgEntry {
        id: "cg_anim".into(),
        title: "动态CG".into(),
        base: "cg/anim.webp".into(),
        thumbnail: "cg/anim.webp".into(),
        is_animated: true,
        ..Default::default()
    });
    state.gallery.catalog.films.push(saki_vm::GalleryFilmEntry {
        id: "op".into(),
        title: "OP".into(),
        collection: "opening".into(),
        path: "video/op.mp4".into(),
        thumbnail: String::new(),
        duration: 87.0,
    });
    let hist_items = build_list_items("history", &state, &custom);
    assert_eq!(hist_items.len(), 2);
    assert_eq!(
        hist_items[0].fields.get("time_label").map(String::as_str),
        Some("2 分钟前")
    );
    assert_eq!(
        hist_items[0].fields.get("text").map(String::as_str),
        Some("「早安」")
    );
    assert_eq!(
        hist_items[1].fields.get("text").map(String::as_str),
        Some("旁白")
    );
    let cg_items = build_list_items("gallery_cgs", &state, &custom);
    assert_eq!(
        cg_items[0].fields.get("meta").map(String::as_str),
        Some("2 个差分")
    );
    assert_eq!(
        cg_items[1].fields.get("meta").map(String::as_str),
        Some("动画")
    );
    let film_items = build_list_items("gallery_films", &state, &custom);
    assert_eq!(
        film_items[0].fields.get("duration").map(String::as_str),
        Some("OP · 1:27")
    );

    // 6. 带前导图标下拉框保留右侧箭头与展开翻转 + 历史页首帧自动滚到底部
    let f2_manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "f2_extra".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "settings".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "dd_aspect".into(),
                    tag: "button".into(),
                    classes: vec!["g-dropdown-trigger".into()],
                    rect: [100.0, 100.0, 140.0, 32.0],
                    style: NodeVisualStyle {
                        background: [0.953, 0.949, 0.945, 1.0],
                        border_color: [0.541, 0.392, 0.325, 0.35],
                        border_width: 1.0,
                        color: [0.541, 0.392, 0.325, 1.0],
                        font_size: 12.0,
                        v_center: true,
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("dropdown".into()),
                        model: Some("settings.aspect_ratio".into()),
                        ..Default::default()
                    },
                    children: vec![
                        CompiledNode {
                            id: "lead_ic".into(),
                            tag: "svg".into(),
                            classes: vec!["g-dd-lead-icon".into()],
                            rect: [109.0, 109.0, 14.0, 14.0],
                            style: NodeVisualStyle {
                                color: [0.541, 0.392, 0.325, 1.0],
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: Some(BakedSkinSpec {
                                normal_png: "skins/lead.png".into(),
                                hover_png: None,
                                active_png: None,
                                mask_png: None,
                                slice9: None,
                            }),
                            binding: NodeBinding::default(),
                            children: vec![],
                        },
                        CompiledNode {
                            id: "arrow_ic".into(),
                            tag: "svg".into(),
                            classes: vec!["g-dropdown-arrow".into()],
                            rect: [218.0, 109.0, 13.33, 13.33],
                            style: NodeVisualStyle {
                                color: [0.541, 0.392, 0.325, 1.0],
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: Some(BakedSkinSpec {
                                normal_png: "skins/arrow.png".into(),
                                hover_png: None,
                                active_png: None,
                                mask_png: None,
                                slice9: None,
                            }),
                            binding: NodeBinding::default(),
                            children: vec![],
                        },
                    ],
                }],
            },
            CompiledScreen {
                id: "history".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "rev_list".into(),
                    tag: "div".into(),
                    classes: vec!["rev-list".into()],
                    rect: [0.0, 65.0, 1280.0, 180.0],
                    style: NodeVisualStyle {
                        overflow_scroll: true,
                        padding: [10.67, 21.33, 10.67, 21.33],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        widget: Some("scroll".into()),
                        for_source: Some("history".into()),
                        ..Default::default()
                    },
                    children: vec![CompiledNode {
                        id: "rev_entry".into(),
                        tag: "article".into(),
                        classes: vec!["rev-entry".into()],
                        rect: [21.33, 75.67, 1237.34, 70.66],
                        style: NodeVisualStyle {
                            border_bottom_width: 1.0,
                            border_bottom_color: [0.541, 0.392, 0.325, 0.1],
                            padding: [8.0, 13.33, 8.0, 13.33],
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![CompiledNode {
                            id: "rev_txt".into(),
                            tag: "p".into(),
                            classes: vec!["rev-text".into()],
                            rect: [34.65, 113.33, 1210.68, 24.0],
                            style: NodeVisualStyle {
                                font_size: 15.0,
                                line_height: 24.0,
                                v_center: true,
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding {
                                bind: Some("item.text".into()),
                                ..Default::default()
                            },
                            children: vec![],
                        }],
                    }],
                }],
            },
        ],
    };
    let mut f2_ui = NativeUiRuntime::from_parts(
        f2_manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    state.screen = ActiveScreen::Settings;
    state.main_menu_theme_light = false;
    let f_dd_closed = f2_ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_dd_closed.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, uv, texture: Some(TextureKey::FilePath(p)), .. }
                if p.ends_with("skins/arrow.png")
                    && (rect[0] - 218.0).abs() < 0.5
                    && (uv[1] - 0.0).abs() < 0.01
        )),
        "深色模式下带前导图标的下拉框也应绘制右侧 .g-dropdown-arrow 箭头"
    );
    assert!(f2_ui.on_pointer_down(150.0, 116.0, &mut cmds));
    assert!(f2_ui.on_pointer_up(150.0, 116.0, &state, &mut cmds));
    let f_dd_open = f2_ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_dd_open.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { uv, texture: Some(TextureKey::FilePath(p)), .. }
                if p.ends_with("skins/arrow.png") && (uv[1] - 1.0).abs() < 0.01 && (uv[3] - 0.0).abs() < 0.01
        )),
        "下拉框展开时 .g-dropdown-arrow 应通过 UV 纵向翻转为朝上 ^"
    );

    for idx in 2..8 {
        state.history.push(saki_vm::HistoryEntry {
            index: idx,
            speaker: "林澄".into(),
            text: format!("第 {idx} 句对话"),
            voice: None,
            can_jump: true,
            time_label: "刚刚".into(),
        });
    }
    state.screen = ActiveScreen::History;
    let _ = f2_ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let hist_scroll = f2_ui
        .scroll_offsets
        .get("history/rev_list")
        .copied()
        .unwrap_or(0.0);
    assert!(
        hist_scroll > 100.0,
        "进入 history 屏幕首帧应自动滚动到底部 max_scroll，实际 scroll={hist_scroll}"
    );
}

#[test]
fn p2_warmup_pruning_tab_scoping_opaque_overlay_skip_and_path_cache() {
    let base = std::env::temp_dir().join(format!(
        "saki_ui_p2_opt_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    let baked_dir = base.join("ui_baked");
    let skins_dir = baked_dir.join("skins");
    let bg_dir = base.join("assets/images/backgrounds");
    fs::create_dir_all(&skins_dir).unwrap();
    fs::create_dir_all(&bg_dir).unwrap();
    fs::write(bg_dir.join("stone-asa.webp"), b"placeholder_tpl").unwrap();
    fs::write(bg_dir.join("kichi.webp"), b"placeholder_dead").unwrap();
    fs::write(bg_dir.join("sky.webp"), b"placeholder_hidden_tab").unwrap();
    fs::write(skins_dir.join("ov_back.png"), b"skin").unwrap();
    fs::write(skins_dir.join("tab_stickers.png"), b"skin").unwrap();
    fs::write(skins_dir.join("tab_cgs.png"), b"skin").unwrap();

    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "p2_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "main_menu".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "mm_plate".into(),
                    tag: "div".into(),
                    classes: vec!["mm-plate".into()],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        background: [0.12, 0.24, 0.36, 1.0],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                }],
            },
            CompiledScreen {
                id: "save_load".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "sl_panel".into(),
                    tag: "div".into(),
                    classes: vec!["ov-panel".into()],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        background: [0.953, 0.949, 0.945, 1.0],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: Some(BakedSkinSpec {
                        normal_png: "skins/ov_back.png".into(),
                        hover_png: None,
                        active_png: None,
                        mask_png: None,
                        slice9: None,
                    }),
                    binding: NodeBinding::default(),
                    children: vec![CompiledNode {
                        id: "sl_grid".into(),
                        tag: "div".into(),
                        classes: vec!["sl-grid".into()],
                        rect: [40.0, 80.0, 1200.0, 560.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("grid".into()),
                            for_source: Some("save_slots".into()),
                            ..Default::default()
                        },
                        children: vec![
                            CompiledNode {
                                id: "slot_tpl".into(),
                                tag: "div".into(),
                                classes: vec!["sl-card".into()],
                                rect: [40.0, 80.0, 280.0, 120.0],
                                style: NodeVisualStyle::default(),
                                static_text: None,
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding::default(),
                                children: vec![CompiledNode {
                                    id: "slot_img_tpl".into(),
                                    tag: "img".into(),
                                    classes: vec![],
                                    rect: [48.0, 90.0, 100.0, 60.0],
                                    style: NodeVisualStyle::default(),
                                    static_text: None,
                                    image_src: Some("/assets/images/backgrounds/stone-asa.webp".into()),
                                    baked_skin: None,
                                    binding: NodeBinding {
                                        bind: Some("item.thumb".into()),
                                        visible: Some("item.has_thumb".into()),
                                        ..Default::default()
                                    },
                                    children: vec![],
                                }],
                            },
                            CompiledNode {
                                id: "slot_dead_2".into(),
                                tag: "div".into(),
                                classes: vec!["sl-card".into()],
                                rect: [340.0, 80.0, 280.0, 120.0],
                                style: NodeVisualStyle::default(),
                                static_text: None,
                                image_src: Some("/assets/images/backgrounds/kichi.webp".into()),
                                baked_skin: None,
                                binding: NodeBinding::default(),
                                children: vec![],
                            },
                        ],
                    }],
                }],
            },
            CompiledScreen {
                id: "gallery".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![
                    CompiledNode {
                        id: "pane_stickers".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: None,
                        baked_skin: Some(BakedSkinSpec {
                            normal_png: "skins/tab_stickers.png".into(),
                            hover_png: None,
                            active_png: None,
                            mask_png: None,
                            slice9: None,
                        }),
                        binding: NodeBinding {
                            visible: Some("gallery.tab == 'stickers'".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "pane_cgs".into(),
                        tag: "div".into(),
                        classes: vec![],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle::default(),
                        static_text: None,
                        image_src: Some("/assets/images/backgrounds/sky.webp".into()),
                        baked_skin: Some(BakedSkinSpec {
                            normal_png: "skins/tab_cgs.png".into(),
                            hover_png: None,
                            active_png: None,
                            mask_png: None,
                            slice9: None,
                        }),
                        binding: NodeBinding {
                            visible: Some("gallery.tab == 'cgs'".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            },
            CompiledScreen {
                id: "flowchart".into(),
                source_file: "screens.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "fc_panel".into(),
                    tag: "div".into(),
                    classes: vec!["ov-panel".into()],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        background: [0.953, 0.949, 0.945, 1.0],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                }],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        baked_dir.clone(),
        vec![base.clone()],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.main_menu_theme_light = true;
    let custom = CustomUiData::default();

    // 1. canonical_screen_id("save" | "load") -> "save_load", 且剪枝 data-saki-for 死节点与 item.thumb 占位图
    let save_paths = ui.collect_ui_texture_paths_filtered(Some("save"), Some(&state));
    assert_eq!(save_paths.len(), 1);
    assert!(save_paths[0].ends_with("skins/ov_back.png"));
    assert!(!save_paths.iter().any(|p| p.contains("stone-asa") || p.contains("kichi")));

    // 2. gallery 页签严格按当前 tab 过滤，不预热隐藏 tab 资产
    state.gallery.tab = "stickers".into();
    let gal_sticker_paths = ui.collect_ui_texture_paths_filtered(Some("gallery"), Some(&state));
    assert_eq!(gal_sticker_paths.len(), 1);
    assert!(gal_sticker_paths[0].ends_with("skins/tab_stickers.png"));
    assert!(!gal_sticker_paths.iter().any(|p| p.contains("tab_cgs") || p.contains("sky.webp")));

    // 3. warm_screen_textures 使用复合 key，切换 gallery.tab 时可增量预热新 tab
    ui.warm_screen_textures("gallery", Some(&state), &mut renderer);
    assert!(ui.warmed_texture_screens.contains("gallery:stickers"));
    assert!(!ui.warmed_texture_screens.contains("gallery:cgs"));
    state.gallery.tab = "cgs".into();
    ui.warm_screen_textures("gallery", Some(&state), &mut renderer);
    assert!(ui.warmed_texture_screens.contains("gallery:cgs"));

    // 4. resolve_image_key_cached 命中缓存（删除磁盘原文件后仍命中缓存；热重载清空后重新探测）
    let k1 = ui.resolve_image_key_cached("/assets/images/backgrounds/stone-asa.webp");
    assert!(matches!(k1, Some(TextureKey::FilePath(ref p)) if p.ends_with("stone-asa.webp")));
    assert!(ui.image_path_cache.contains_key("/assets/images/backgrounds/stone-asa.webp"));
    fs::remove_file(bg_dir.join("stone-asa.webp")).unwrap();
    let k2 = ui.resolve_image_key_cached("/assets/images/backgrounds/stone-asa.webp");
    assert_eq!(k1, k2);

    // 5. 全屏不透明 .ov-panel 在 screen_elapsed >= 0.35 后跳过底屏重绘；flowchart 保留底屏
    state.screen = ActiveScreen::Load;
    let f_load_enter = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    let has_mm_plate = |cmds: &[UiDrawCommand]| {
        cmds.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { color, texture: None, .. }
                    if (color[0] - 0.12).abs() < 0.01 && (color[1] - 0.24).abs() < 0.01
            )
        })
    };
    assert!(has_mm_plate(&f_load_enter.draw_commands), "进场阶段应保留底屏");
    let _ = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
    let f_load_settled = ui.build_frame(0.20, (1280, 720), &state, &custom, &mut renderer);
    assert!(!has_mm_plate(&f_load_settled.draw_commands), "全屏不透明 ov-panel 稳定后应跳过底屏重绘");

    state.screen = ActiveScreen::Flowchart;
    let _ = ui.build_frame(0.40, (1280, 720), &state, &custom, &mut renderer);
    let f_fc = ui.build_frame(0.40, (1280, 720), &state, &custom, &mut renderer);
    assert!(has_mm_plate(&f_fc.draw_commands), "flowchart 应稳妥保留底屏");

    let _ = fs::remove_dir_all(&base);
}

fn tex_matches_suffix(tex: &Option<TextureKey>, suffix: &str) -> bool {
    match tex {
        Some(TextureKey::FilePath(p)) | Some(TextureKey::Asset(p)) => {
            p.replace('\\', "/").ends_with(suffix)
        }
        _ => false,
    }
}

fn test_sks_project_root() -> Option<PathBuf> {
    let raw = std::env::var("SAKI_TEST_SKS_PROJECT").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let root = PathBuf::from(trimmed);
    root.join("ui_baked").is_dir().then_some(root)
}

fn try_load_sks_main_menu_runtime() -> Option<NativeUiRuntime> {
    let root = test_sks_project_root()?;
    let baked_dir = root.join("ui_baked");
    NativeUiRuntime::load(baked_dir, vec![root]).ok()
}

#[test]
fn main_menu_fireflies_render_above_background() {
    if test_sks_project_root().is_none() {
        return;
    }
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    for (is_light, bg_suffix) in [(true, "gui/main.png"), (false, "gui/main_yoru.png")] {
        let Some(mut ui) = try_load_sks_main_menu_runtime() else {
            return;
        };
        let mut state = UiState::default();
        state.is_sks_project = true;
        state.screen = ActiveScreen::MainMenu;
        state.main_menu_theme_light = is_light;
        state.main_menu_theme_unlocked = true;

        let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
        let bg_idx = frame
            .draw_commands
            .iter()
            .rposition(|c| match c {
                UiDrawCommand::Quad { texture, .. } => tex_matches_suffix(texture, bg_suffix),
                _ => false,
            })
            .expect("main_menu 应绘制背景图 Quad");

        let glow_indices: Vec<usize> = frame
            .draw_commands
            .iter()
            .enumerate()
            .filter_map(|(i, c)| matches!(c, UiDrawCommand::RadialGlow { .. }).then_some(i))
            .collect();
        assert_eq!(glow_indices.len(), 8, "应绘制 8 条萤火虫 RadialGlow");
        assert!(
            glow_indices.iter().all(|&i| i > bg_idx),
            "所有萤火虫 RadialGlow 下标 {glow_indices:?} 必须大于背景图下标 {bg_idx}"
        );

        let particle_cmds: Vec<(usize, usize)> = frame
            .draw_commands
            .iter()
            .enumerate()
            .filter_map(|(i, c)| match c {
                UiDrawCommand::Particles { instances } => Some((i, instances.len())),
                _ => None,
            })
            .collect();
        assert_eq!(particle_cmds.len(), 1, "应存在 1 条 Particles 指令");
        assert_eq!(particle_cmds[0].1, 8, "Particles 指令应含 8 个萤火虫实例");
        assert!(
            particle_cmds[0].0 > bg_idx,
            "Particles 指令下标 {} 必须大于背景图下标 {bg_idx}",
            particle_cmds[0].0
        );
    }
}

#[test]
fn main_menu_theme_transition_crossfades_bg_and_rotates_icon() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::MainMenu;
    state.main_menu_theme_light = true;
    state.main_menu_theme_unlocked = true;

    // 首帧稳定浅色：只有 main.png，无 main_yoru.png，零 RotatedQuad
    let f0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(f0.draw_commands.iter().any(|c| match c {
        UiDrawCommand::Quad { texture, color, .. } => {
            tex_matches_suffix(texture, "gui/main.png") && (color[3] - 1.0).abs() < 0.01
        }
        _ => false,
    }));
    assert!(!f0.draw_commands.iter().any(|c| match c {
        UiDrawCommand::Quad { texture, .. } => tex_matches_suffix(texture, "gui/main_yoru.png"),
        _ => false,
    }));
    assert!(
        !f0.draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::RotatedQuad { .. }))
    );

    // 切换到深色主题，分 4 帧推进总计 0.20s
    state.main_menu_theme_light = false;
    let mut f_mid = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..3 {
        f_mid = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }

    let light_bg = f_mid.draw_commands.iter().enumerate().find_map(|(i, c)| match c {
        UiDrawCommand::Quad { texture, color, .. }
            if tex_matches_suffix(texture, "gui/main.png") =>
        {
            Some((i, color[3]))
        }
        _ => None,
    });
    let dark_bg = f_mid.draw_commands.iter().enumerate().find_map(|(i, c)| match c {
        UiDrawCommand::Quad { texture, color, .. }
            if tex_matches_suffix(texture, "gui/main_yoru.png") =>
        {
            Some((i, color[3]))
        }
        _ => None,
    });
    let (light_idx, light_a) = light_bg.expect("过渡期应保留浅色底图防黑闪");
    let (dark_idx, dark_a) = dark_bg.expect("过渡期应叠绘深色顶图交叉淡入");
    assert!(
        (light_a - 1.0).abs() < 0.01,
        "浅色底图 alpha 应保持 ≈ 1.0，实际={light_a}"
    );
    assert!(
        dark_a > 0.1 && dark_a < 0.9,
        "深色背景 alpha 应在 (0.1, 0.9) 之间，实际={dark_a}"
    );
    assert!(dark_idx > light_idx, "深色背景应绘制在浅色背景之上");

    let first_glow_idx = f_mid
        .draw_commands
        .iter()
        .position(|c| matches!(c, UiDrawCommand::RadialGlow { .. }))
        .expect("过渡期应持续绘制萤火虫 RadialGlow");
    assert!(
        light_idx < first_glow_idx && dark_idx < first_glow_idx,
        "双背景图下标 ({light_idx}, {dark_idx}) 均应小于萤火虫下标 {first_glow_idx}"
    );

    let rotated_cnt = f_mid
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::RotatedQuad { rotation_rad, .. } if rotation_rad.abs() > 0.01))
        .count();
    assert!(
        rotated_cnt >= 2,
        "过渡期应至少有 2 条旋转角度非零的 RotatedQuad，实际={rotated_cnt}"
    );

    // 再推进 5 帧（总计 0.45s），动画完成
    let mut f_end = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..4 {
        f_end = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    assert!(
        !f_end.draw_commands.iter().any(|c| match c {
            UiDrawCommand::Quad { texture, .. } => tex_matches_suffix(texture, "gui/main.png"),
            _ => false,
        }),
        "过渡完成后不应再绘制 main.png"
    );
    let end_dark_a = f_end
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { texture, color, .. }
                if tex_matches_suffix(texture, "gui/main_yoru.png") =>
            {
                Some(color[3])
            }
            _ => None,
        })
        .expect("过渡完成后应绘制 main_yoru.png");
    assert!(
        (end_dark_a - 1.0).abs() < 0.01,
        "过渡完成后 main_yoru.png alpha 应 ≈ 1.0，实际={end_dark_a}"
    );
    assert!(
        !f_end
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::RotatedQuad { .. })),
        "过渡完成后不应再发射 RotatedQuad"
    );
}

#[test]
fn sks_dark_color_lerps_smoothly() {
    let bg_light = [0.953, 0.949, 0.945, 1.0];
    let bg_dark = remap_sks_dark_color(bg_light, false);
    assert_eq!(lerp_sks_dark_color(bg_light, false, 0.0), bg_light);
    assert_eq!(lerp_sks_dark_color(bg_light, false, 1.0), bg_dark);
    let bg_mid = lerp_sks_dark_color(bg_light, false, 0.5);
    for ch in 0..4 {
        let expected = (bg_light[ch] + bg_dark[ch]) * 0.5;
        assert!(
            (bg_mid[ch] - expected).abs() < 1e-5,
            "bg mid[{ch}]={} != {expected}",
            bg_mid[ch]
        );
    }

    let txt_light = [0.541, 0.392, 0.325, 0.9];
    let txt_dark = remap_sks_dark_color(txt_light, true);
    assert_eq!(lerp_sks_dark_color(txt_light, true, 0.0), txt_light);
    assert_eq!(lerp_sks_dark_color(txt_light, true, 1.0), txt_dark);
    let txt_mid = lerp_sks_dark_color(txt_light, true, 0.5);
    for ch in 0..4 {
        let expected = (txt_light[ch] + txt_dark[ch]) * 0.5;
        assert!(
            (txt_mid[ch] - expected).abs() < 1e-5,
            "txt mid[{ch}]={} != {expected}",
            txt_mid[ch]
        );
    }
}

#[test]
fn dark_main_menu_shadows_emit_single_pass_without_aliasing_hacks() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::MainMenu;
    state.main_menu_theme_light = false;
    state.main_menu_theme_unlocked = true;
    state.has_continue_save = true;
    state.settings.script_language = "zhs".into();

    // 先进入主菜单再推进 0.5s 让 .mm-menu-wrap (fade-in 340ms) 完全显现
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let frame = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);

    let count_tex = |suffix: &str| -> usize {
        frame
            .draw_commands
            .iter()
            .filter(|cmd| match cmd {
                UiDrawCommand::Quad { texture, .. }
                | UiDrawCommand::RotatedQuad { texture, .. } => {
                    tex_matches_suffix(texture, suffix)
                }
                UiDrawCommand::StateBlend { tex_a, tex_b, .. } => {
                    let ok_a = match tex_a {
                        TextureKey::FilePath(p) | TextureKey::Asset(p) => {
                            p.replace('\\', "/").ends_with(suffix)
                        }
                        _ => false,
                    };
                    let ok_b = match tex_b {
                        TextureKey::FilePath(p) | TextureKey::Asset(p) => {
                            p.replace('\\', "/").ends_with(suffix)
                        }
                        _ => false,
                    };
                    ok_a || ok_b
                }
                _ => false,
            })
            .count()
    };

    // 1. 无 .mm-title-light 8 次硬偏移重绘；.mm-title-dark 跳过冗余烘焙皮肤，直接单次渲染原图 title_chs.png
    for light_title in [
        "skins/main_menu_n_6_normal.png",
        "skins/main_menu_n_9_normal.png",
        "skins/main_menu_n_12_normal.png",
        "skins/main_menu_n_15_normal.png",
    ] {
        assert_eq!(
            count_tex(light_title),
            0,
            "纯深色主菜单不应再叠绘亮色标题皮肤 {light_title}"
        );
    }
    assert_eq!(
        count_tex("skins/main_menu_n_7_normal.png"),
        0,
        "深色主菜单标题 .mm-title-dark 不应依赖冗余烘焙皮肤"
    );
    assert_eq!(
        count_tex("gui/title_chs.png"),
        1,
        "深色主菜单标题 .mm-title-dark 应直接单次渲染原图 gui/title_chs.png"
    );

    // 2. 夜间阴影皮肤各自严格单次绘制（无 ±1.5px 5 遍叠绘）
    for dark_shadow in [
        "skins/main_menu_n_41_normal.png",
        "skins/main_menu_n_46_normal.png",
        "skins/main_menu_n_90_normal.png",
        "skins/main_menu_n_98_normal.png",
        "skins/main_menu_n_111_normal.png",
    ] {
        let cnt = count_tex(dark_shadow);
        assert!(
            cnt == 1,
            "夜间阴影皮肤 {dark_shadow} 应恰好单次绘制，实际={cnt}"
        );
    }

    // 3. .mm-btn-dark / .mm-copyright-dark 等文本不注入强制字形发光（无 blur > 0.0）
    let blurred_glyphs = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs),
            _ => None,
        })
        .flatten()
        .filter(|g| g.blur > 0.0)
        .count();
    assert_eq!(
        blurred_glyphs, 0,
        "深色主菜单静止态不应出现强制 text_glow 模糊字形，实际={blurred_glyphs}"
    );

    // 4. 切换回浅色主菜单后，带 filter: invert(1) 的 .mm-title-light 仍保留烘焙皮肤单次渲染
    state.main_menu_theme_light = true;
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let light_frame = ui.build_frame(1.0, (1280, 720), &state, &custom, &mut renderer);
    let count_light_tex = |suffix: &str| -> usize {
        light_frame
            .draw_commands
            .iter()
            .filter(|cmd| match cmd {
                UiDrawCommand::Quad { texture, .. }
                | UiDrawCommand::RotatedQuad { texture, .. } => {
                    tex_matches_suffix(texture, suffix)
                }
                UiDrawCommand::StateBlend { tex_a, tex_b, .. } => {
                    let ok_a = match tex_a {
                        TextureKey::FilePath(p) | TextureKey::Asset(p) => {
                            p.replace('\\', "/").ends_with(suffix)
                        }
                        _ => false,
                    };
                    let ok_b = match tex_b {
                        TextureKey::FilePath(p) | TextureKey::Asset(p) => {
                            p.replace('\\', "/").ends_with(suffix)
                        }
                        _ => false,
                    };
                    ok_a || ok_b
                }
                _ => false,
            })
            .count()
    };
    assert_eq!(
        count_light_tex("skins/main_menu_n_6_normal.png"),
        1,
        "浅色主菜单标题 .mm-title-light (filter: invert(1)) 应保留烘焙皮肤单次渲染"
    );
    assert_eq!(
        count_light_tex("gui/title_chs.png"),
        0,
        "纯浅色主菜单不应再叠绘深色标题原图 gui/title_chs.png"
    );
}

#[test]
fn flowchart_canvas_renders_dynamic_nodes_edges_and_pan_zoom() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };

    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Flowchart;
    state.flowchart = saki_vm::FlowchartState {
        chapter: "chapter1".into(),
        reset_counter: 1,
        unlocked_nodes: vec!["ch1_root".into(), "ch1_branch".into(), "ch1_opt".into()],
        chapters: vec![
            saki_vm::FlowchartChapterOption {
                id: "prologue".into(),
                label: "第0章".into(),
                ..Default::default()
            },
            saki_vm::FlowchartChapterOption {
                id: "chapter1".into(),
                label: "第一章".into(),
                ..Default::default()
            },
            saki_vm::FlowchartChapterOption {
                id: "chapter2".into(),
                label: "第二章".into(),
                ..Default::default()
            },
        ],
        current_node_id: Some("ch1_branch".into()),
        nodes: vec![
            FlowchartNodeView {
                id: "ch1_root".into(),
                kind: FlowchartNodeKind::Chapter,
                display_name: "第一章开端".into(),
                type_label: "章节起点".into(),
                chapter_id: "chapter1".into(),
                target_label: "ch1_start".into(),
                x: 0.0,
                y: 0.0,
                w: 240.0,
                h: 72.0,
                unlocked: true,
                is_current: false,
                clickable: true,
                ..Default::default()
            },
            FlowchartNodeView {
                id: "ch1_branch".into(),
                kind: FlowchartNodeKind::Branch,
                display_name: "天台分歧".into(),
                type_label: "剧情分支".into(),
                chapter_id: "chapter1".into(),
                target_label: "ch1_roof".into(),
                x: 340.0,
                y: 0.0,
                w: 240.0,
                h: 72.0,
                unlocked: true,
                is_current: true,
                clickable: true,
                ..Default::default()
            },
            FlowchartNodeView {
                id: "ch1_opt".into(),
                kind: FlowchartNodeKind::Option,
                display_name: "去天文台".into(),
                type_label: "选项".into(),
                chapter_id: "chapter1".into(),
                target_label: "ch1_obs".into(),
                x: 680.0,
                y: -60.0,
                w: 180.0,
                h: 44.0,
                unlocked: true,
                is_current: false,
                clickable: false,
                ..Default::default()
            },
            FlowchartNodeView {
                id: "ch1_end".into(),
                kind: FlowchartNodeKind::Ending,
                display_name: "未解锁结局".into(),
                type_label: "结局".into(),
                chapter_id: "chapter1".into(),
                target_label: "ch1_end".into(),
                x: 680.0,
                y: 70.0,
                w: 220.0,
                h: 72.0,
                unlocked: false,
                is_current: false,
                clickable: false,
                ..Default::default()
            },
        ],
        edges: vec![
            saki_vm::FlowchartEdgeView {
                from_id: "ch1_root".into(),
                to_id: "ch1_branch".into(),
            },
            saki_vm::FlowchartEdgeView {
                from_id: "ch1_branch".into(),
                to_id: "ch1_opt".into(),
            },
            saki_vm::FlowchartEdgeView {
                from_id: "ch1_branch".into(),
                to_id: "ch1_end".into(),
            },
        ],
        ..Default::default()
    };

    // 验证动态章节下拉列表反映 state.flowchart.chapters
    let (ch_lbl, ch_opts) = dropdown_options_for_model("flowchart.chapter", &state);
    assert_eq!(ch_lbl, "第一章");
    assert_eq!(ch_opts.len(), 3);
    assert_eq!(ch_opts[2].label, "第二章");
    assert_eq!(ch_opts[2].action, "flowchart_chapter:chapter2");
    assert!(ch_opts[1].selected);

    // 首帧进入 Flowchart 后推进 screen_elapsed 超过 panel-enter (300ms)，检查 PushClip / PopClip / 连线与 HitTarget
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let f0 = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f0.draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::PushClip(_)))
    );
    assert!(
        f0.draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::PopClip))
    );
    let edge_segs = f0
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::RotatedQuad { .. }))
        .count();
    assert!(
        edge_segs >= 18 * 3,
        "3 条贝塞尔连线应产出至少 54 段 RotatedQuad，实际={edge_segs}"
    );

    let find_node_rect = |runtime: &NativeUiRuntime, action: &str| -> [f32; 4] {
        runtime
            .hit_targets
            .iter()
            .find(|h| h.action.as_deref() == Some(action))
            .expect("应注册可点击流程图节点 HitTarget")
            .rect
    };
    let init_rect = find_node_rect(&ui, "flowchart_jump:ch1_root");
    assert!(init_rect[2] > 200.0 && init_rect[3] > 50.0);

    // 验证平移（注意 pan_flowchart 传入屏幕像素 dx, dy）
    ui.pan_flowchart(120.0, -40.0);
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let panned_rect = find_node_rect(&ui, "flowchart_jump:ch1_root");
    assert!(
        (panned_rect[0] - (init_rect[0] + 120.0)).abs() < 0.05,
        "水平平移偏差: {} vs {}",
        panned_rect[0],
        init_rect[0] + 120.0
    );
    assert!(
        (panned_rect[1] - (init_rect[1] - 40.0)).abs() < 0.05,
        "垂直平移偏差: {} vs {}",
        panned_rect[1],
        init_rect[1] - 40.0
    );

    // 验证以节点中心为锚点缩放：尺寸按 1.5x 变化且中心点纹丝不动
    let anchor = [
        panned_rect[0] + panned_rect[2] * 0.5,
        panned_rect[1] + panned_rect[3] * 0.5,
    ];
    ui.zoom_flowchart(0.5, anchor);
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let zoomed_rect = find_node_rect(&ui, "flowchart_jump:ch1_root");
    let zoomed_cx = zoomed_rect[0] + zoomed_rect[2] * 0.5;
    let zoomed_cy = zoomed_rect[1] + zoomed_rect[3] * 0.5;
    assert!(
        (zoomed_cx - anchor[0]).abs() < 0.1 && (zoomed_cy - anchor[1]).abs() < 0.1,
        "锚点缩放后节点中心应保持不变: ({zoomed_cx}, {zoomed_cy}) vs {:?}",
        anchor
    );
    assert!(
        (zoomed_rect[2] - panned_rect[2] * 1.5).abs() < 0.2,
        "缩放后节点宽度应放大 1.5 倍: {} vs {}",
        zoomed_rect[2],
        panned_rect[2] * 1.5
    );

    // 验证复位视图
    ui.reset_flowchart_view();
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let reset_rect = find_node_rect(&ui, "flowchart_jump:ch1_root");
    assert!(
        (reset_rect[0] - init_rect[0]).abs() < 0.05
            && (reset_rect[1] - init_rect[1]).abs() < 0.05
            && (reset_rect[2] - init_rect[2]).abs() < 0.05,
        "reset_flowchart_view 后应精准回到初始居中矩形: {:?} vs {:?}",
        reset_rect,
        init_rect
    );
}

#[test]
fn dark_mode_preserves_white_text_and_lifts_low_alpha_descriptions() {
    let srgb_to_linear = |c: f32| -> f32 {
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let rel_luminance = |rgb: [f32; 3]| -> f32 {
        0.2126 * srgb_to_linear(rgb[0])
            + 0.7152 * srgb_to_linear(rgb[1])
            + 0.0722 * srgb_to_linear(rgb[2])
    };
    let wcag_contrast = |a: [f32; 3], b: [f32; 3]| -> f32 {
        let la = rel_luminance(a);
        let lb = rel_luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    };

    // 1. 纯白与半透明白文字在深色重映射下保持纯白 RGB 不变
    for alpha in [1.0f32, 0.67] {
        let out = remap_sks_dark_color([1.0, 1.0, 1.0, alpha], true);
        assert!(
            (out[0] - 1.0).abs() < 1e-5
                && (out[1] - 1.0).abs() < 1e-5
                && (out[2] - 1.0).abs() < 1e-5
                && (out[3] - alpha).abs() < 1e-5,
            "#FFFFFF (a={alpha}) 应保持纯白 RGB 与原 alpha 不变，实际={out:?}"
        );
    }

    // 2. #EFE9E7 (a=1.0) 依然精确映射至 #20292C
    let surf_light = [0.937, 0.914, 0.906, 1.0];
    let surf_dark = remap_sks_dark_color(surf_light, false);
    assert!(
        (surf_dark[0] - 0.125).abs() < 1e-3
            && (surf_dark[1] - 0.161).abs() < 1e-3
            && (surf_dark[2] - 0.173).abs() < 1e-3
            && (surf_dark[3] - 1.0).abs() < 1e-5,
        "#EFE9E7 应映射至 #20292C，实际={surf_dark:?}"
    );

    // 3. #8A6453 (a=0.60) 描述文本提亮并在 [0.110, 0.133, 0.141] 背景上满足 WCAG >= 4.5
    let desc_dark = remap_sks_dark_color([0.541, 0.392, 0.325, 0.60], true);
    let bg = [0.110f32, 0.133, 0.141];
    let a = desc_dark[3].clamp(0.0, 1.0);
    let composited = [
        desc_dark[0] * a + bg[0] * (1.0 - a),
        desc_dark[1] * a + bg[1] * (1.0 - a),
        desc_dark[2] * a + bg[2] * (1.0 - a),
    ];
    let ratio = wcag_contrast(composited, bg);
    assert!(
        ratio >= 4.5,
        "低 Alpha 主色描述文本在深色底上的 WCAG 对比度应 >= 4.5，实际={ratio:.2} (desc_dark={desc_dark:?})"
    );
}

#[test]
fn gallery_variant_switch_emits_composite_blend_crossfade() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };

    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Gallery;
    state.main_menu_theme_light = false;
    state.main_menu_theme_unlocked = true;
    state.gallery.unlocked = true;
    state.gallery.tab = "characters".into();
    state.gallery.catalog.characters.push(saki_vm::GalleryCharacterEntry {
        id: "hero1".into(),
        title: "主角".into(),
        size: [1080, 1920],
        default_expression: "expr_a".into(),
        outfits: vec![saki_vm::GalleryOutfit {
            id: "pose6".into(),
            title: "姿势 6".into(),
            path: "skins/gallery_n_31_normal.png".into(),
            lighting: Default::default(),
            overlay_path: None,
            y_offset: 0.028,
        }],
        expressions: vec![
            saki_vm::GalleryNamedAsset {
                id: "expr_a".into(),
                title: "表情 A".into(),
                path: "skins/main_menu_n_6_normal.png".into(),
            },
            saki_vm::GalleryNamedAsset {
                id: "expr_b".into(),
                title: "表情 B".into(),
                path: "skins/main_menu_n_15_normal.png".into(),
            },
        ],
        extras: vec![],
        details: vec![],
    });
    state.gallery.catalog.cgs.push(saki_vm::GalleryCgEntry {
        id: "cg_01".into(),
        title: "CG 01".into(),
        base: "skins/main_menu_n_9_normal.png".into(),
        thumbnail: "skins/main_menu_n_9_normal.png".into(),
        variants: vec![
            saki_vm::GalleryCgVariant {
                id: "v0".into(),
                path: Some("skins/main_menu_n_9_normal.png".into()),
            },
            saki_vm::GalleryCgVariant {
                id: "v1".into(),
                path: Some("skins/main_menu_n_12_normal.png".into()),
            },
        ],
        ..Default::default()
    });
    state.gallery.catalog.backgrounds.push(saki_vm::GalleryBackgroundEntry {
        id: "bg_01".into(),
        title: "背景 01".into(),
        path: "skins/main_menu_n_22_normal.png".into(),
        variants: vec![
            saki_vm::GalleryBackgroundVariant {
                id: "day".into(),
                title: "白昼".into(),
                time: "day".into(),
                path: "skins/main_menu_n_22_normal.png".into(),
            },
            saki_vm::GalleryBackgroundVariant {
                id: "night".into(),
                title: "夜晚".into(),
                time: "night".into(),
                path: "skins/main_menu_n_27_normal.png".into(),
            },
        ],
    });

    let assert_steady = |cmds: &[UiDrawCommand], label: &str| {
        let blends: Vec<_> = cmds
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::CompositeBlend {
                    from_layers,
                    to_layers,
                    blend_t,
                    ..
                } => Some((from_layers, to_layers, *blend_t)),
                _ => None,
            })
            .collect();
        assert!(!blends.is_empty(), "{label}: 应发出 CompositeBlend");
        for (from, to, t) in blends {
            assert!(!to.is_empty(), "{label}: to_layers 不应为空");
            assert!(
                from.is_empty() || (t - 1.0).abs() < 1e-4,
                "{label}: 稳态下不应含跨阶段残影 (from_len={}, blend_t={t})",
                from.len()
            );
        }
    };

    let assert_mid_crossfade = |cmds: &[UiDrawCommand], label: &str| {
        let found = cmds.iter().any(|c| match c {
            UiDrawCommand::CompositeBlend {
                from_layers,
                to_layers,
                blend_t,
                ..
            } => {
                !from_layers.is_empty()
                    && from_layers != to_layers
                    && *blend_t > 0.05
                    && *blend_t < 0.95
            }
            _ => false,
        });
        assert!(
            found,
            "{label}: 过渡中应包含 from_layers 非空、from != to 且 0.05 < blend_t < 0.95 的 CompositeBlend"
        );
    };

    // 1. 立绘舞台切差分（先推进超过 panel-enter 入场淡入，0.30s ease_in_out_cubic）
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let f_char_0 = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_char_0.draw_commands, "立绘首帧");
    state.gallery.char_expression = 1;
    let f_char_mid = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    assert_mid_crossfade(&f_char_mid.draw_commands, "立绘切差分 0.15s");
    let f_char_end = ui.build_frame(0.25, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_char_end.draw_commands, "立绘切差分结束");

    // 2. CG 大图切差分（0.30s ease_in_out_cubic）
    state.gallery.tab = "cgs".into();
    state.gallery.viewer_kind = Some("cg".into());
    state.gallery.viewer_index = 0;
    state.gallery.viewer_variant = 0;
    let f_cg_0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_cg_0.draw_commands, "CG 首帧");
    state.gallery.viewer_variant = 1;
    let f_cg_mid = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    assert_mid_crossfade(&f_cg_mid.draw_commands, "CG 切差分 0.15s");
    let f_cg_end = ui.build_frame(0.25, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_cg_end.draw_commands, "CG 切差分结束");

    // 3. 背景大图切差分（关闭 CG 后打开背景，0.18s 线性）
    state.gallery.viewer_kind = None;
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    state.gallery.tab = "backgrounds".into();
    state.gallery.viewer_kind = Some("background".into());
    state.gallery.viewer_index = 0;
    state.gallery.viewer_variant = 0;
    let f_bg_0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_bg_0.draw_commands, "背景首帧");
    state.gallery.viewer_variant = 1;
    let f_bg_mid = ui.build_frame(0.09, (1280, 720), &state, &custom, &mut renderer);
    assert_mid_crossfade(&f_bg_mid.draw_commands, "背景切差分 0.09s");
    let f_bg_end = ui.build_frame(0.15, (1280, 720), &state, &custom, &mut renderer);
    assert_steady(&f_bg_end.draw_commands, "背景切差分结束");
}

#[test]
fn sks_character_stage_scenes_blur_fullscreen_and_no_clickthrough() {
    let Some(project) = test_sks_project_root() else {
        return;
    };
    if !project.join("GameScript").is_dir() {
        return;
    }
    let save_dir = std::env::temp_dir().join(format!(
        "saki_ui_sks_stage_scenes_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&save_dir);
    let mut vm = saki_vm::GameVm::load_project(
        project,
        Box::new(saki_assets::LocalSaveStorage::new(save_dir.clone()).unwrap()),
    )
    .expect("load real SKS project");
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    vm.dispatch(UiCommand::OpenScreen(ActiveScreen::Gallery), None);
    vm.dispatch(UiCommand::GallerySetTab("characters".into()), None);

    // 1. 校验 custom.gallery_scenes 返回 20 项（1 项 "无背景" + 19 组真实场景），默认仅 "无背景" selected == true
    let scene_items = build_list_items("custom.gallery_scenes", &vm.ui, &custom);
    assert_eq!(scene_items.len(), 20, "应包含 1 项无背景 + 19 组真实场景");
    assert_eq!(scene_items[0].id, "none");
    assert_eq!(
        scene_items[0].fields.get("label").map(String::as_str),
        Some("无背景")
    );
    assert!(scene_items[0].selected, "默认应选中 无背景");
    assert!(
        scene_items[1..].iter().all(|it| !it.selected),
        "默认其余 19 项场景不应被选中"
    );

    // 2. 切至 characters 页签并推进过入场动画：未选场景时 gallery.scene_blur 未出现，且「场景背景」上方与右侧滚动高度不留空洞
    let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let f_no_scene = ui.build_frame(0.8, (1280, 720), &vm.ui, &custom, &mut renderer);
    assert!(
        !ui.hit_targets
            .iter()
            .any(|h| h.model.as_deref() == Some("gallery.scene_blur")),
        "未选场景时 gallery.scene_blur 滑块不应出现在 hit_targets"
    );
    assert!(
        !ui.hit_targets
            .iter()
            .any(|h| h.action.as_deref() == Some("gallery:toggle_scene_blur")),
        "未选场景时模糊开关不应出现在 hit_targets"
    );
    assert!(
        !f_no_scene.draw_commands.iter().any(|cmd| matches!(
            cmd,
            UiDrawCommand::BlurredTexture { rect, .. } if rect[0] >= 200.0 && rect[0] < 920.0
        )),
        "未选场景时舞台不应发出 BlurredTexture"
    );
    let (_, _, max_scroll_no_scene) = ui
        .scroll_regions
        .iter()
        .find(|(uid, _, _)| uid.contains("n_72"))
        .expect("gal-char-controls 滚动区域")
        .clone();
    // 验证滚动到最底部时最后一个场景胶囊刚好落在控制区底缘内，无 193px 隐藏块空洞
    let ctrl_uid = ui
        .scroll_regions
        .iter()
        .find(|(uid, _, _)| uid.contains("n_72"))
        .map(|(uid, _, _)| uid.clone())
        .unwrap();
    ui.scroll_offsets.insert(ctrl_uid.clone(), max_scroll_no_scene);
    let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let expr_bottom = ui
        .hit_targets
        .iter()
        .filter(|h| h.action.as_deref().is_some_and(|a| a.starts_with("custom:gal_expr:")))
        .map(|h| h.rect[1] + h.rect[3])
        .fold(0.0f32, f32::max);
    let first_scene_top = ui
        .hit_targets
        .iter()
        .find(|h| h.action.as_deref() == Some("custom:gal_scene:none"))
        .expect("custom:gal_scene:none 胶囊")
        .rect[1];
    let scene_gap = first_scene_top - expr_bottom;
    assert!(
        scene_gap >= 40.0 && scene_gap <= 68.0,
        "「场景背景」标题与表情列表之间间距应正常紧凑无空洞 (gap={scene_gap})"
    );
    let last_scene_bottom = ui
        .hit_targets
        .iter()
        .filter(|h| h.action.as_deref().is_some_and(|a| a.starts_with("custom:gal_scene:")))
        .map(|h| h.rect[1] + h.rect[3])
        .fold(0.0f32, f32::max);
    assert!(
        (last_scene_bottom - (664.0 - 20.0)).abs() <= 2.5,
        "无场景时折叠隐藏区块后 max_scroll 应紧贴场景胶囊底部 (last_scene_bottom={last_scene_bottom})"
    );

    // 额外验证单张场景（无时段差分 gallery.has_scene_variants == false）时，模糊控件向上折叠无 86px 空洞
    vm.dispatch(parse_ui_action("custom:gal_scene:sun").unwrap(), None);
    ui.scroll_offsets.insert(ctrl_uid.clone(), 0.0);
    let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let (_, _, max_scroll_sun) = ui
        .scroll_regions
        .iter()
        .find(|(uid, _, _)| uid == &ctrl_uid)
        .unwrap()
        .clone();
    ui.scroll_offsets.insert(ctrl_uid.clone(), max_scroll_sun);
    let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let sun_scenes_bottom = ui
        .hit_targets
        .iter()
        .filter(|h| h.action.as_deref().is_some_and(|a| a.starts_with("custom:gal_scene:")))
        .map(|h| h.rect[1] + h.rect[3])
        .fold(0.0f32, f32::max);
    let sun_blur_mode_y = ui
        .hit_targets
        .iter()
        .find(|h| h.action.as_deref() == Some("gallery:blur_style:gaussian"))
        .expect("单张场景下模糊风格按钮应可见")
        .rect[1];
    let sun_blur_slider_y = ui
        .hit_targets
        .iter()
        .find(|h| h.model.as_deref() == Some("gallery.scene_blur"))
        .expect("单张场景下模糊滑块应可见")
        .rect[1];
    // n_122 内含 20px margin-top + 31.4px head + 10px gap = ~61.4px（到模糊风格按钮）；
    // 再加 30.4px gal-blur-modes + 10px gap = ~101.8px（到模糊滑块）；未折叠则会多出 86.4px (~148px / ~188px)
    let sun_gap_to_modes = sun_blur_mode_y - sun_scenes_bottom;
    assert!(
        sun_gap_to_modes < 80.0,
        "单张场景隐藏「时段差分」后模糊风格行应上移折叠无 86px 空洞 (gap={sun_gap_to_modes})"
    );
    let sun_gap_to_slider = sun_blur_slider_y - sun_scenes_bottom;
    assert!(
        sun_gap_to_slider < 120.0,
        "单张场景隐藏「时段差分」后模糊滑块应上移折叠无 86px 空洞 (gap={sun_gap_to_slider})"
    );

    // 3. 选中多差分场景 home（4 差分）并开启模糊 char_scene_blur = 45.0
    vm.dispatch(parse_ui_action("custom:gal_scene:home").unwrap(), None);
    vm.dispatch(UiCommand::GallerySetSceneBlur(45.0), None);
    let variant_items = build_list_items("custom.gallery_scene_variants", &vm.ui, &custom);
    assert_eq!(variant_items.len(), 4, "home 场景应输出 4 个时段差分");

    ui.scroll_offsets.insert(ctrl_uid.clone(), 0.0);
    let _ = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let (_, _, max_scroll_home) = ui
        .scroll_regions
        .iter()
        .find(|(uid, _, _)| uid == &ctrl_uid)
        .unwrap()
        .clone();
    ui.scroll_offsets.insert(ctrl_uid.clone(), max_scroll_home);
    let f_home_blur = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);

    let slider_hit = ui
        .hit_targets
        .iter()
        .find(|h| h.model.as_deref() == Some("gallery.scene_blur"))
        .expect("滚动到底部后 gallery.scene_blur 滑块应可命中")
        .clone();
    let slider_cx = slider_hit.rect[0] + slider_hit.rect[2] * 0.5;
    let slider_cy = slider_hit.rect[1] + slider_hit.rect[3] * 0.5;
    assert_eq!(
        ui.hit_test(slider_cx, slider_cy).and_then(|h| h.model.as_deref()),
        Some("gallery.scene_blur"),
        "hit_test 滑块中心应精确命中 gallery.scene_blur"
    );
    let mut drag_cmds = Vec::new();
    assert!(ui.on_pointer_down(slider_cx, slider_cy, &mut drag_cmds));
    assert_eq!(
        ui.dragging_slider.as_ref().map(|(_, m, r, _)| (m.as_str(), *r)),
        Some(("gallery.scene_blur", slider_hit.rect)),
        "dragging_slider 的 rect 应与滚动+流式下移后的 HitTarget 100% 对齐"
    );
    ui.on_pointer_move(slider_hit.rect[0] + slider_hit.rect[2] * 0.75, slider_cy, &mut drag_cmds);
    assert!(
        drag_cmds.iter().any(|c| matches!(c, UiCommand::GallerySetSceneBlur(_))),
        "拖动模糊滑块应发出 GallerySetSceneBlur 指令"
    );
    ui.on_pointer_up(slider_cx, slider_cy, &vm.ui, &mut drag_cmds);

    assert!(
        f_home_blur.draw_commands.iter().any(|cmd| matches!(
            cmd,
            UiDrawCommand::BlurredTexture { rect, blur_uv, style, .. }
                if rect[0] >= 200.0
                    && rect[0] < 920.0
                    && *blur_uv > 0.01
                    && *style == UiBlurStyle::Gaussian
        )),
        "开启模糊后舞台区域应发出 UiDrawCommand::BlurredTexture (Gaussian)"
    );
    for style_act in ["gallery:blur_style:gaussian", "gallery:blur_style:frosted"] {
        let hit = ui
            .hit_targets
            .iter()
            .find(|h| h.action.as_deref() == Some(style_act))
            .unwrap_or_else(|| panic!("右侧栏应包含 {style_act} 命中区域"));
        assert!(
            hit.rect[2] > 0.0 && hit.rect[3] > 0.0,
            "{style_act} 命中区域尺寸应有效: {:?}",
            hit.rect
        );
        let cx = hit.rect[0] + hit.rect[2] * 0.5;
        let cy = hit.rect[1] + hit.rect[3] * 0.5;
        assert_eq!(
            ui.hit_test(cx, cy).and_then(|h| h.action.as_deref()),
            Some(style_act),
            "右侧栏按钮 {style_act} 中心应可命中"
        );
    }

    let stage_char_rect = |cmds: &[UiDrawCommand]| -> [f32; 4] {
        cmds.iter()
            .rev()
            .find_map(|cmd| match cmd {
                UiDrawCommand::CompositeBlend { rect, .. }
                    if rect[0] > 200.0 && rect[2] < 900.0 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("舞台立绘 CompositeBlend")
    };
    let char_rect_base = stage_char_rect(&f_home_blur.draw_commands);
    vm.ui.gallery.char_zoom = 1.4;
    vm.ui.gallery.char_pan = [32.0, -18.0];
    let f_home_zoomed = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    let char_rect_zoomed = stage_char_rect(&f_home_zoomed.draw_commands);
    assert!(
        char_rect_zoomed[2] > char_rect_base[2] * 1.25
            && (char_rect_zoomed[0] - char_rect_base[0]).abs() > 1.0
            && (char_rect_zoomed[1] - char_rect_base[1]).abs() > 1.0,
        "立绘绘制矩形应受 char_zoom/char_pan 影响: base={char_rect_base:?}, zoomed={char_rect_zoomed:?}"
    );

    vm.ui.gallery.char_scene_blur_style = "frosted".into();
    let f_home_frosted = ui.build_frame(0.016, (1280, 720), &vm.ui, &custom, &mut renderer);
    assert!(
        f_home_frosted.draw_commands.iter().any(|cmd| matches!(
            cmd,
            UiDrawCommand::BlurredTexture { rect, blur_uv, style, .. }
                if rect[0] >= 200.0
                    && rect[0] < 920.0
                    && *blur_uv > 0.01
                    && *style == UiBlurStyle::FrostedGlass
        )),
        "切换为 frosted 后舞台区域应发出 UiDrawCommand::BlurredTexture (FrostedGlass)"
    );

    // 4. 打开全屏立绘 viewer_kind = Some("portrait")，验证零穿透与工具条可命中
    vm.dispatch(parse_ui_action("gallery:portrait_fullscreen").unwrap(), None);
    assert_eq!(vm.ui.gallery.viewer_kind.as_deref(), Some("portrait"));
    let f_fullscreen = ui.build_frame(0.5, (1280, 720), &vm.ui, &custom, &mut renderer);
    assert!(
        f_fullscreen.draw_commands.iter().any(|cmd| matches!(
            cmd,
            UiDrawCommand::BlurredTexture { rect, blur_uv, style, .. }
                if rect[2] > 900.0 && *blur_uv > 0.01 && *style == UiBlurStyle::FrostedGlass
        )),
        "全屏查看器下应维持 FrostedGlass 模糊风格"
    );

    assert!(
        !ui.hit_targets.iter().any(|h| {
            h.action.as_deref().is_some_and(|a| {
                a.starts_with("custom:gal_char:")
                    || a.starts_with("custom:gal_pose:")
                    || a.starts_with("custom:gal_expr:")
                    || a.starts_with("custom:gal_scene:")
                    || a.starts_with("gallery:tab:")
            })
        }),
        "全屏查看器打开时底层角色/姿势/表情/场景/页签 HitTarget 应全部清除，避免点击穿透"
    );
    assert!(
        !ui.scroll_regions.iter().any(|(uid, _, _)| uid.contains("n_72")),
        "全屏查看器打开时底层滚动区应清除"
    );
    for required_act in [
        "gallery:close_viewer",
        "gallery:reset_camera",
        "gallery:zoom:0.2",
        "gallery:toggle_scene_blur",
        "gallery:toggle_blur_style",
    ] {
        let btn = ui
            .hit_targets
            .iter()
            .find(|h| h.action.as_deref() == Some(required_act))
            .unwrap_or_else(|| panic!("全屏查看器工具条应包含 {required_act}"));
        assert!(
            btn.rect[2] > 0.0 && btn.rect[3] > 0.0,
            "全屏查看器按钮 {required_act} 尺寸应有效: {:?}",
            btn.rect
        );
        let bx = btn.rect[0] + btn.rect[2] * 0.5;
        let by = btn.rect[1] + btn.rect[3] * 0.5;
        assert_eq!(
            ui.hit_test(bx, by).and_then(|h| h.action.as_deref()),
            Some(required_act),
            "全屏查看器按钮 {required_act} 中心应可命中"
        );
    }
    assert!(
        ui.is_pointer_in_gallery_stage(640.0, 360.0),
        "全屏查看器下舞台中心 (640, 360) 应处于 gallery_stage_rect 内"
    );

    let _ = fs::remove_dir_all(&save_dir);
}

#[test]
fn sks_dialogue_and_nvl_next_arrow_uses_material_icons_and_clockwork_anim() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    // 用例 1：NVLM 旁白 (use_default_arrow == true)
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.typewriter_done = true;
    state.dialogue.use_default_arrow = true;
    state.dialogue.nvl_mode = Some("nvlm".into());
    state.dialogue.nvl_entries = vec![NvlEntry {
        who: String::new(),
        speaker_id: String::new(),
        who_color: String::new(),
        text: "开场独白第一句。".into(),
        rich_text: String::new(),
        visible_chars: 8,
        is_current: true,
    }];

    let f_nvl_1 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let nvl_glyph_runs = f_nvl_1
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();
    assert_eq!(
        nvl_glyph_runs, 1,
        "NVLM 只有 1 条正文时只应有 1 条 GlyphRun，绝不能再发出硬编码 \">\" 的 GlyphRun"
    );
    let nvl_arrow_rect_1 = f_nvl_1
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad {
                rect,
                color,
                texture,
                ..
            } if tex_matches_suffix(texture, "skins/dialogue_n_127_normal.png")
                && color[0] > 0.5 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("NVLM 旁白应发出带 dialogue_n_127_normal.png 纹理的 Quad");

    let f_nvl_2 = ui.build_frame(0.60, (1280, 720), &state, &custom, &mut renderer);
    let nvl_arrow_rect_2 = f_nvl_2
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad {
                rect,
                color,
                texture,
                ..
            } if tex_matches_suffix(texture, "skins/dialogue_n_127_normal.png")
                && color[0] > 0.5 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("步进时间后 NVLM 旁白仍应发出 dialogue_n_127_normal.png Quad");
    assert!(
        (nvl_arrow_rect_2[0] - nvl_arrow_rect_1[0]).abs() > 1.0,
        "默认续行箭头应沿 X 轴水平往复呼吸: r1={nvl_arrow_rect_1:?}, r2={nvl_arrow_rect_2:?}"
    );
    assert!(
        (nvl_arrow_rect_2[1] - nvl_arrow_rect_1[1]).abs() < 1e-4,
        "默认续行箭头 Y 坐标应保持不变: r1={nvl_arrow_rect_1:?}, r2={nvl_arrow_rect_2:?}"
    );

    // 用例 2：ADV 旁白 (use_default_arrow == true)
    state.dialogue.nvl_mode = None;
    state.dialogue.nvl_entries.clear();
    state.dialogue.speaker.clear();
    state.dialogue.speaker_id.clear();
    state.dialogue.full_text = "早上好呀！".into();
    state.dialogue.text = "早上好呀！".into();
    state.dialogue.visible_chars = 5;
    state.dialogue.typewriter_done = false;
    let f_adv_typing = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let adv_runs_typing = f_adv_typing
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();

    state.dialogue.typewriter_done = true;
    let f_adv_done = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let adv_runs_done = f_adv_done
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();
    assert_eq!(
        adv_runs_done, adv_runs_typing,
        "ADV 打字完成后不应额外发射硬编码 \">\" GlyphRun"
    );
    assert!(
        f_adv_done.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { texture, .. }
                if tex_matches_suffix(texture, "skins/dialogue_n_127_normal.png")
        )),
        "ADV 旁白打字完成后应发出带 dialogue_n_127_normal.png 纹理的 Quad"
    );

    // 用例 3：角色说话 (use_default_arrow == false) — 发条式 90° 旋转 + 弹性缩放
    let Some(mut ui_alt) = try_load_sks_main_menu_runtime() else {
        return;
    };
    state.dialogue.use_default_arrow = false;
    state.dialogue.speaker = "主角".into();
    state.dialogue.speaker_id = "hero".into();

    // clock = 0.08s -> step_p = 0.1333 < 0.4（处于旋转+放大窗口期）
    let f_x1 = ui_alt.build_frame(0.08, (1280, 720), &state, &custom, &mut renderer);
    let x1_rect = f_x1
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::RotatedQuad {
                rect,
                rotation_rad,
                texture,
                ..
            } if tex_matches_suffix(texture, "skins/dialogue_n_125_normal.png")
                && rotation_rad.abs() > 0.01 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("角色说话在旋转窗口期应发出带 dialogue_n_125_normal.png 且角度非零的 RotatedQuad");

    // clock = 0.17s -> t ≈ 0.708（处于弹性收缩 0.85x 阶段，与 clock=0.08s 明显不同）
    let f_x2 = ui_alt.build_frame(0.09, (1280, 720), &state, &custom, &mut renderer);
    let x2_rect = f_x2
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::RotatedQuad {
                rect,
                rotation_rad,
                texture,
                ..
            } if tex_matches_suffix(texture, "skins/dialogue_n_125_normal.png")
                && rotation_rad.abs() > 0.01 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("角色说话在缩放阶段应继续发出 dialogue_n_125_normal.png RotatedQuad");
    assert!(
        (x2_rect[2] - x1_rect[2]).abs() > 1.0,
        "角色续行图标在缩放阶段 rect[2] 应随时间变化: r1={x1_rect:?}, r2={x2_rect:?}"
    );
}

#[test]
fn sks_nvl_hides_overlay_and_text_when_dialogue_not_visible() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let Some(mut ui) = try_load_sks_main_menu_runtime() else {
        return;
    };
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.typewriter_done = true;
    state.dialogue.nvl_mode = Some("nvlm".into());
    state.dialogue.nvl_entries = vec![NvlEntry {
        who: String::new(),
        speaker_id: String::new(),
        who_color: String::new(),
        text: "转场前的独白文本。".into(),
        rich_text: String::new(),
        visible_chars: 9,
        is_current: true,
    }];

    // 正常显示时应绘制 NVLM 全幅暗色遮罩、上下电影黑边与正文文本
    let _ = ui.build_frame(0.1, (1280, 720), &state, &custom, &mut renderer);
    let f_visible = ui.build_frame(0.45, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_visible.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[2] - 1280.0).abs() < 1.0
                    && (rect[3] - 720.0).abs() < 1.0
                    && color[3] > 0.5
        )),
        "visible=true 时应绘制 NVLM 全幅暗色遮罩"
    );
    assert_eq!(
        f_visible
            .draw_commands
            .iter()
            .filter(|c| matches!(
                c,
                UiDrawCommand::Quad { rect, color, texture: None, .. }
                    if (rect[2] - 1280.0).abs() < 1.0
                        && (rect[3] - 86.4).abs() < 0.5
                        && color[3] > 0.99
            ))
            .count(),
        2,
        "visible=true 时应绘制上下两条 86.4px 电影黑边"
    );
    assert!(
        f_visible
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "visible=true 时应绘制 NVLM 文本"
    );

    // 切景转场期间 dialogue.visible = false，即使 nvl_mode / nvl_entries 仍保留也不得绘制黑底与文本
    state.dialogue.visible = false;
    let f_hidden_transition = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        !f_hidden_transition.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[2] - 1280.0).abs() < 1.0
                    && (rect[3] - 720.0).abs() < 1.0
                    && color[3] > 0.5
        )),
        "visible=false 转场期间不应绘制 NVL 全幅黑底遮罩"
    );
    assert_eq!(
        f_hidden_transition
            .draw_commands
            .iter()
            .filter(|c| matches!(
                c,
                UiDrawCommand::Quad { rect, color, texture: None, .. }
                    if (rect[2] - 1280.0).abs() < 1.0
                        && (rect[3] - 86.4).abs() < 0.5
                        && color[3] > 0.99
            ))
            .count(),
        0,
        "visible=false 转场期间不应绘制 NVLM 上下电影黑边"
    );
    assert!(
        !f_hidden_transition
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "visible=false 转场期间不应绘制 NVL 文本"
    );
}

#[test]
fn lerp_color_from_transparent_keeps_target_rgb() {
    let mid = lerp_color([0.0; 4], [0.89, 0.94, 0.95, 1.0], 0.5);
    assert!((mid[0] - 0.89).abs() < 1e-5);
    assert!((mid[1] - 0.94).abs() < 1e-5);
    assert!((mid[2] - 0.95).abs() < 1e-5);
    assert!((mid[3] - 0.5).abs() < 1e-5);

    let fade_out = lerp_color([0.89, 0.94, 0.95, 0.8], [0.0; 4], 0.5);
    assert!((fade_out[0] - 0.89).abs() < 1e-5);
    assert!((fade_out[1] - 0.94).abs() < 1e-5);
    assert!((fade_out[2] - 0.95).abs() < 1e-5);
    assert!((fade_out[3] - 0.4).abs() < 1e-5);
}

#[test]
fn load_and_hot_reload_compact_sakiui_manifest() {
    let base = std::env::temp_dir().join(format!(
        "saki_ui_compact_hot_reload_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let make_manifest = |tag_hash: &str| UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: tag_hash.into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "main_menu".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "n0".into(),
                tag: "div".into(),
                classes: vec![],
                rect: [0.0, 0.0, 1280.0, 720.0],
                static_text: Some(tag_hash.into()),
                image_src: None,
                style: NodeVisualStyle::default(),
                binding: NodeBinding::default(),
                baked_skin: None,
                children: vec![],
            }],
        }],
    };

    // 1. 仅有旧版 ui_manifest.json 时向下兼容加载
    let legacy_manifest = make_manifest("LegacyJsonTitle");
    let legacy_path = base.join(UI_MANIFEST_LEGACY_JSON_FILE);
    fs::write(&legacy_path, serde_json::to_string(&legacy_manifest).unwrap()).unwrap();

    let mut ui = NativeUiRuntime::load(base.clone(), vec![]).unwrap();
    assert_eq!(ui.manifest.source_hash, "LegacyJsonTitle");

    // 2. 写入紧凑 ui_manifest.sakiui：check_hot_reload 应立即检测路径切换并热重载为紧凑版
    let compact_manifest_v1 = make_manifest("CompactIrV1");
    let compact_path = base.join(UI_MANIFEST_COMPACT_FILE);
    fs::write(
        &compact_path,
        encode_manifest_compact(&compact_manifest_v1).unwrap(),
    )
    .unwrap();

    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    assert!(
        ui.check_hot_reload(&mut renderer),
        "从 ui_manifest.json 切换到 ui_manifest.sakiui 应触发热重载"
    );
    assert_eq!(ui.manifest.source_hash, "CompactIrV1");
    assert!(
        !ui.check_hot_reload(&mut renderer),
        "未再变更时不应重复触发热重载"
    );

    // 3. 重新从目录 load 时优先读取 ui_manifest.sakiui 而非旧版 ui_manifest.json
    let reloaded = NativeUiRuntime::load(base.clone(), vec![]).unwrap();
    assert_eq!(reloaded.manifest.source_hash, "CompactIrV1");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn load_from_store_reads_compact_sakiui_and_falls_back_to_json() {
    let base = std::env::temp_dir().join(format!(
        "saki_ui_store_compact_fallback_test_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let make_manifest = |tag_hash: &str| UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: tag_hash.into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "main_menu".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![],
        }],
    };

    // 场景 A：仅包含旧版 ui_manifest.json 时应正常回退读取
    let json_only_dir = base.join("json_only");
    fs::create_dir_all(json_only_dir.join("ui_baked")).unwrap();
    fs::write(
        json_only_dir
            .join("ui_baked")
            .join(UI_MANIFEST_LEGACY_JSON_FILE),
        serde_json::to_string(&make_manifest("StoreJsonFallback")).unwrap(),
    )
    .unwrap();
    let json_store = LocalAssetStore::new(&json_only_dir);
    let ui_json = NativeUiRuntime::load_from_store(&json_store, "ui_baked").unwrap();
    assert!(ui_json.is_store_backed());
    assert_eq!(ui_json.manifest.source_hash, "StoreJsonFallback");

    // 场景 B：同时存在 ui_manifest.sakiui 与 ui_manifest.json 时应优先读取紧凑 IR
    let both_dir = base.join("both");
    fs::create_dir_all(both_dir.join("ui_baked")).unwrap();
    fs::write(
        both_dir
            .join("ui_baked")
            .join(UI_MANIFEST_LEGACY_JSON_FILE),
        serde_json::to_string(&make_manifest("StoreOldJson")).unwrap(),
    )
    .unwrap();
    fs::write(
        both_dir.join("ui_baked").join(UI_MANIFEST_COMPACT_FILE),
        encode_manifest_compact(&make_manifest("StoreCompactSakiui")).unwrap(),
    )
    .unwrap();
    let both_store = LocalAssetStore::new(&both_dir);
    let ui_compact = NativeUiRuntime::load_from_store(&both_store, "ui_baked").unwrap();
    assert!(ui_compact.is_store_backed());
    assert_eq!(ui_compact.manifest.source_hash, "StoreCompactSakiui");

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn native_ui_cancel_drag_and_slider_threshold_dedup() {
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "slider_cancel_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "settings".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "vol_slider".into(),
                tag: "div".into(),
                classes: vec!["star-slider".into()],
                rect: [100.0, 100.0, 230.0, 34.0],
                style: NodeVisualStyle::default(),
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    widget: Some("slider".into()),
                    model: Some("settings.master_volume".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        }],
    };
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    let custom = CustomUiData::default();
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);

    let mut cmds = Vec::new();
    // 1. 按下滑块推 1 次命令
    assert!(ui.on_pointer_down(215.0, 117.0, &mut cmds));
    assert_eq!(cmds.len(), 1);
    assert!(ui.dragging_slider.is_some());

    // 2. 小于 1e-3 的微移不推重复命令（200px 有效轨宽下 0.05px -> 0.00025 < 1e-3）
    cmds.clear();
    ui.on_pointer_move(215.05, 117.0, &mut cmds);
    assert!(cmds.is_empty(), "小于 1e-3 阈值的微移不应推重复滑块命令");

    // 3. 超过 1e-3 阈值才推命令
    ui.on_pointer_move(235.0, 117.0, &mut cmds);
    assert_eq!(cmds.len(), 1);

    // 4. cancel_drag 清空拖拽、按压与 mouse_down，后续移动不再推命令
    cmds.clear();
    ui.cancel_drag();
    assert!(ui.dragging_slider.is_none());
    assert!(!ui.mouse_down);
    assert!(ui.pressed_uid.is_none());
    ui.on_pointer_move(260.0, 117.0, &mut cmds);
    assert!(cmds.is_empty());
}

#[test]
fn builtin_clock_shift_renders_all_phases_without_nan_and_supports_offscreen_png() {
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "clock_shift_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![],
    };
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();

    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = false;
    state
        .custom
        .insert("canvas.builtin.clock_shift.from".into(), "23:59:58".into());
    state
        .custom
        .insert("canvas.builtin.clock_shift.pre".into(), "23:59:59".into());
    state
        .custom
        .insert("canvas.builtin.clock_shift.to".into(), "00:00:00".into());

    let custom = CustomUiData::default();
    let duration = 3.8f32;
    let dump_png = std::env::var_os("SAKI_DUMP_CLOCK_SHIFT_PNG").is_some();

    let assert_all_finite = |cmds: &[UiDrawCommand], phase: f32| {
        for cmd in cmds {
            match cmd {
                UiDrawCommand::Quad {
                    rect,
                    uv,
                    color,
                    border_color,
                    border_width,
                    radius,
                    ..
                } => {
                    assert!(
                        rect.iter()
                            .chain(uv.iter())
                            .chain(color.iter())
                            .chain(border_color.iter())
                            .all(|v| v.is_finite())
                            && border_width.is_finite()
                            && radius.is_finite(),
                        "p={phase} Quad 包含非有限浮点数"
                    );
                }
                UiDrawCommand::RadialGlow { rect, color, power } => {
                    assert!(
                        rect.iter().chain(color.iter()).all(|v| v.is_finite())
                            && power.is_finite(),
                        "p={phase} RadialGlow 包含非有限浮点数"
                    );
                }
                UiDrawCommand::VerticalGradient {
                    rect,
                    top_color,
                    bottom_color,
                } => {
                    assert!(
                        rect.iter()
                            .chain(top_color.iter())
                            .chain(bottom_color.iter())
                            .all(|v| v.is_finite()),
                        "p={phase} VerticalGradient 包含非有限浮点数"
                    );
                }
                UiDrawCommand::Vignette { rect, color } => {
                    assert!(
                        rect.iter().chain(color.iter()).all(|v| v.is_finite()),
                        "p={phase} Vignette 包含非有限浮点数"
                    );
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    for g in glyphs {
                        assert!(
                            g.rect.iter().chain(g.color.iter()).all(|v| v.is_finite()),
                            "p={phase} GlyphQuad 包含非有限浮点数"
                        );
                    }
                }
                _ => {}
            }
        }
    };

    for &p in &[0.12f32, 0.30, 0.45, 0.54, 0.57, 0.76, 0.95] {
        state.script_canvas = Some(saki_vm::ScriptCanvasView {
            id: "builtin.clock_shift".into(),
            elapsed: p * duration,
            duration,
            progress: p,
        });
        assert!(
            screens::script_canvas::is_exclusive_script_canvas(&state),
            "builtin.clock_shift 必须被判定为独占全屏画布"
        );

        let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
        assert_all_finite(&frame.draw_commands, p);

        let quad_count = frame
            .draw_commands
            .iter()
            .filter(|c| matches!(c, UiDrawCommand::Quad { .. }))
            .count();
        let glyph_run_count = frame
            .draw_commands
            .iter()
            .filter(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty()))
            .count();
        assert!(
            quad_count >= 1,
            "p={p} 应至少包含全屏底板 Quad，实际={quad_count}"
        );
        assert!(
            glyph_run_count >= 8,
            "p={p} 应渲染全部 8 个时钟槽位字形，实际={glyph_run_count}"
        );

        // 核验正常阶段 (0.12 / 0.76) 为纯黑底板、零点反相阶段 (0.54) 切为高对比亮白底板 + 漆黑前景字
        if (p - 0.12).abs() < 1e-4 || (p - 0.76).abs() < 1e-4 {
            let has_dark_bg = frame.draw_commands.iter().any(|c| {
                matches!(
                    c,
                    UiDrawCommand::Quad { color, texture: None, .. }
                        if color[0] < 0.08 && color[1] < 0.08 && color[2] < 0.08 && color[3] > 0.95
                )
            });
            assert!(has_dark_bg, "p={p} 应为极简纯黑背景");
        }
        if (p - 0.54).abs() < 1e-4 {
            let has_inverted_white_bg = frame.draw_commands.iter().any(|c| {
                matches!(
                    c,
                    UiDrawCommand::Quad { color, texture: None, .. }
                        if color[0] > 0.90 && color[1] > 0.90 && color[2] > 0.90 && color[3] > 0.95
                )
            });
            let has_dark_glyphs = frame.draw_commands.iter().any(|c| {
                matches!(
                    c,
                    UiDrawCommand::GlyphRun { glyphs }
                        if glyphs.iter().any(|g| g.color[0] < 0.10 && g.color[1] < 0.10 && g.color[2] < 0.10)
                )
            });
            assert!(has_inverted_white_bg, "p=0.54 零点反相帧应为高对比亮白背景");
            assert!(has_dark_glyphs, "p=0.54 零点反相帧数字应翻转为深黑色");
        }

        // 走一遍真实 wgpu 离屏渲染管线验证零报错
        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &frame.draw_commands)
            .expect("wgpu 离屏渲染 builtin.clock_shift 应成功");
        assert!(png.len() > 2048, "p={p} 离屏渲染 PNG 体积异常偏小: {}", png.len());
        if dump_png {
            let label = (p * 100.0).round() as u32;
            let _ = std::fs::write(format!("/tmp/clock_shift_preview_p{label:02}.png"), &png);
        }
    }

    // 16:10 (1440x900) 视口下背景底板应铺满 full_rect [0, -40, 1280, 800] 无黑边
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.clock_shift".into(),
        elapsed: 0.45 * duration,
        duration,
        progress: 0.45,
    });
    let frame_16_10 = ui.build_frame(0.016, (1440, 900), &state, &custom, &mut renderer);
    assert!(
        frame_16_10.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if rect[0].abs() < 0.5
                    && (rect[1] - (-40.0)).abs() < 0.5
                    && (rect[2] - 1280.0).abs() < 0.5
                    && (rect[3] - 800.0).abs() < 0.5
        )),
        "16:10 视口下 clock_shift 背景底板应铺满 full_rect [0, -40, 1280, 800]"
    );
}

#[test]
fn declarative_dialogue_panel_bound_to_not_hidden_still_hides_when_dialogue_not_visible() {
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "dialogue_visible_guard_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "scr".into(),
                tag: "section".into(),
                classes: vec!["screen-dialogue".into()],
                rect: [0.0, 0.0, 1280.0, 720.0],
                style: NodeVisualStyle {
                    background: [0.0, 0.0, 0.0, 0.0],
                    opacity: 1.0,
                    ..Default::default()
                },
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding::default(),
                children: vec![
                    CompiledNode {
                        id: "dlg_hit".into(),
                        tag: "div".into(),
                        classes: vec!["dlg-hit".into()],
                        rect: [0.0, 0.0, 1280.0, 720.0],
                        style: NodeVisualStyle {
                            background: [0.0, 0.0, 0.0, 0.0],
                            opacity: 1.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            action: Some("advance".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "qm_bar".into(),
                        tag: "aside".into(),
                        classes: vec!["qm-bar".into()],
                        rect: [16.0, 16.0, 44.0, 120.0],
                        style: NodeVisualStyle {
                            background: [0.2, 0.3, 0.4, 0.9],
                            opacity: 1.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding::default(),
                        children: vec![],
                    },
                    CompiledNode {
                        id: "dlg_wrap".into(),
                        tag: "div".into(),
                        classes: vec!["dlg-wrap".into()],
                        rect: [60.0, 480.0, 1160.0, 210.0],
                        style: NodeVisualStyle {
                            background: [0.05, 0.06, 0.10, 0.88],
                            opacity: 1.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            visible: Some("!dialogue.hidden".into()),
                            ..Default::default()
                        },
                        children: vec![
                            CompiledNode {
                                id: "dlg_speaker".into(),
                                tag: "span".into(),
                                classes: vec!["dlg-speaker".into()],
                                rect: [80.0, 486.0, 160.0, 32.0],
                                style: NodeVisualStyle {
                                    color: [1.0, 1.0, 1.0, 1.0],
                                    font_size: 22.0,
                                    opacity: 1.0,
                                    ..Default::default()
                                },
                                static_text: Some("旁白".into()),
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding {
                                    bind: Some("dialogue.speaker".into()),
                                    ..Default::default()
                                },
                                children: vec![],
                            },
                            CompiledNode {
                                id: "dlg_text".into(),
                                tag: "p".into(),
                                classes: vec!["dlg-text".into()],
                                rect: [88.0, 526.0, 1100.0, 120.0],
                                style: NodeVisualStyle {
                                    color: [1.0, 1.0, 1.0, 1.0],
                                    font_size: 24.0,
                                    opacity: 1.0,
                                    ..Default::default()
                                },
                                static_text: Some("占位文本".into()),
                                image_src: None,
                                baked_skin: None,
                                binding: NodeBinding {
                                    bind: Some("dialogue.text".into()),
                                    widget: Some("typewriter".into()),
                                    ..Default::default()
                                },
                                children: vec![],
                            },
                        ],
                    },
                ],
            }],
        }],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();

    // 1. 转场/停顿期：dialogue.visible = false，但 dialogue.hidden = false 且残留上一句台词
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = false;
    state.dialogue.hidden = false;
    state.dialogue.speaker = "系统".into();
    state.dialogue.text = "powerd: 进入低功耗休眠待机 (S3)......".into();
    state.dialogue.full_text = state.dialogue.text.clone();
    state.dialogue.rich_text = "[size=1.2]powerd: 进入低功耗休眠待机 (S3)......[/size]".into();
    state.dialogue.visible_chars = 30;

    let f_hidden = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        !f_hidden.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, .. } if (rect[0] - 60.0).abs() < 0.5 && (rect[2] - 1160.0).abs() < 0.5
        )),
        "dialogue.visible=false 时，仅绑定 !dialogue.hidden 的对话框面板不应绘制底框"
    );
    assert!(
        !f_hidden
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "dialogue.visible=false 时不得绘制上一句残留台词或说话人字形"
    );
    assert!(
        f_hidden.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, .. } if (rect[0] - 16.0).abs() < 0.5 && (rect[2] - 44.0).abs() < 0.5
        )),
        "非对白内容的同级快捷栏应继续正常绘制"
    );

    // 2. 新台词进入：dialogue.visible = true -> 对话框与新台词正常绘制
    state.dialogue.visible = true;
    state.dialogue.speaker.clear();
    state.dialogue.text = "夜晚的风直往身上灌，冷的不行。".into();
    state.dialogue.full_text = state.dialogue.text.clone();
    state.dialogue.rich_text = state.dialogue.text.clone();
    state.dialogue.visible_chars = state.dialogue.text.chars().count();

    let f_visible = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        f_visible.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::Quad { rect, .. } if (rect[0] - 60.0).abs() < 0.5 && (rect[2] - 1160.0).abs() < 0.5
        )),
        "dialogue.visible=true 时对话框底框应正常绘制"
    );
    assert!(
        f_visible
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty())),
        "dialogue.visible=true 时新台词应正常绘制"
    );
}

#[test]
fn typewriter_layout_text_time_driven_fade_sharpens_during_punctuation_pause() {
    let mut engine = TextEngine::new();
    let text = "你好，";
    // 模拟“你”(t=0.02)、“好”(t=0.04)、“，”(t=0.06) 逐字露出，随后 vis_count 冻结进入 160ms 标点停顿
    let reveal_times = [0.02f32, 0.04, 0.06];

    // 1. 标点刚出现瞬间 (clock = 0.06)：末字 '，' 处于淡入起点（半透明 + 模糊）
    let glyphs_t0 = engine.layout_text(
        text,
        [0.0, 0.0, 400.0, 80.0],
        [0.0; 4],
        "PingFang SC",
        28.0,
        400,
        36.0,
        0.0,
        "left",
        [1.0, 1.0, 1.0, 1.0],
        None,
        Some(crate::text::TypewriterFadeState {
            reveal_times: &reveal_times,
            clock: 0.06,
            prefix_chars: 0,
        }),
        false,
        false,
        [1.0, 1.0],
    );
    // 最后一个前景字形对应刚露出的 '，'（前面可能带有 char-bloom 辉光层，取最末 fg quad）
    let punct_t0 = glyphs_t0.last().expect("should rasterize punctuation glyph");
    assert!(
        punct_t0.color[3] < 0.30 && punct_t0.blur > 2.0,
        "刚露出的标点应从柔和淡入模糊态起步，实际 alpha={}, blur={}",
        punct_t0.color[3],
        punct_t0.blur
    );

    // 2. vis_count 保持完全冻结，仅时钟推进 0.10s (clock = 0.16，仍在 160ms 停顿期内)：
    //    标点必须已顺滑完成锐化（alpha == 1.0, blur == 0.0），绝不卡死在半透明糊字态！
    let glyphs_t1 = engine.layout_text(
        text,
        [0.0, 0.0, 400.0, 80.0],
        [0.0; 4],
        "PingFang SC",
        28.0,
        400,
        36.0,
        0.0,
        "left",
        [1.0, 1.0, 1.0, 1.0],
        None,
        Some(crate::text::TypewriterFadeState {
            reveal_times: &reveal_times,
            clock: 0.16,
            prefix_chars: 0,
        }),
        false,
        false,
        [1.0, 1.0],
    );
    assert!(
        !glyphs_t1.is_empty(),
        "停顿期间应继续完整输出全部清晰字形"
    );
    for (idx, q) in glyphs_t1.iter().enumerate() {
        assert!(
            (q.color[3] - 1.0).abs() < 1e-4 && q.blur.abs() < 1e-4,
            "停顿期内经过 0.10s 后第 {idx} 个字形必须 100% 清晰无模糊，实际 alpha={}, blur={}",
            q.color[3],
            q.blur
        );
    }

    // 3. 验证 prefix_chars（如 NVL "林寒: " 或影院字幕 "林寒："）：前缀字符始终 100% 清晰，不参与淡入
    let prefixed = "林寒：好";
    let body_reveal = [1.00f32]; // 仅正文第 0 字 '好' 在 t=1.00 刚露出
    let glyphs_pref = engine.layout_text(
        prefixed,
        [0.0, 0.0, 400.0, 80.0],
        [0.0; 4],
        "PingFang SC",
        28.0,
        400,
        36.0,
        0.0,
        "left",
        [1.0, 1.0, 1.0, 1.0],
        None,
        Some(crate::text::TypewriterFadeState {
            reveal_times: &body_reveal,
            clock: 1.00,
            prefix_chars: 3, // "林寒："
        }),
        false,
        false,
        [1.0, 1.0],
    );
    // 前景字形中跳过可能插入的 bloom（蓝白辉光 color[0] < 0.9）
    let fg_pref: Vec<_> = glyphs_pref
        .iter()
        .filter(|q| q.color[0] > 0.95)
        .collect();
    assert_eq!(fg_pref.len(), 4, "应输出 4 个前景字形");
    for i in 0..3 {
        assert!(
            (fg_pref[i].color[3] - 1.0).abs() < 1e-4 && fg_pref[i].blur.abs() < 1e-4,
            "前缀字符 {i} 不得被淡入模糊"
        );
    }
    assert!(
        fg_pref[3].color[3] < 0.30 && fg_pref[3].blur > 2.0,
        "正文首字 '好' 应正常执行时间驱动淡入"
    );
}

#[test]
fn typewriter_fade_tracker_keeps_tail_fade_and_snaps_on_instant_skip() {
    let mut tracker = crate::types::TypewriterFadeTracker::default();
    let line = "测试一下。";

    // 正常逐字推进直到最后一字触发 typewriter_done = true
    tracker.sync(line, 1, 1, false, false, true, 1.00, 0.016);
    tracker.sync(line, 1, 2, false, false, true, 1.02, 0.020);
    tracker.sync(line, 1, 3, false, false, true, 1.04, 0.020);
    tracker.sync(line, 1, 4, false, false, true, 1.06, 0.020);
    tracker.sync(line, 1, 5, true, false, true, 1.08, 0.020);

    // 正常打完最后一字进入 typewriter_done == true 时，尾字不应被硬切掉
    assert!(
        tracker.has_active_fade(1.08),
        "正常逐字打完最后一字时必须保留尾动画过渡"
    );
    assert!(
        tracker.fade_state(1.12, 0).is_some(),
        "40ms 时尾字仍处于平滑淡入中"
    );
    assert!(
        !tracker.has_active_fade(1.18),
        "经过 100ms (> 95ms) 后所有字符淡入完成"
    );

    // 中途暴增全显（模拟点击跳过剩余字）：立即全部清晰，不闪糊
    let long_line = "这是一段很长的对白文本用来测试中途瞬间全显不会闪糊。";
    tracker.sync(long_line, 1, 2, false, false, true, 2.00, 0.016);
    assert!(tracker.has_active_fade(2.00));
    tracker.sync(
        long_line,
        1,
        long_line.chars().count(),
        true,
        false,
        true,
        2.016,
        0.016,
    );
    assert!(
        !tracker.has_active_fade(2.016),
        "中途瞬间全显必须直接置为已完成态，绝不闪糊"
    );

    // skip_mode 开启时绝不淡入模糊
    tracker.sync("快进台词", 1, 2, false, true, true, 3.00, 0.016);
    assert!(!tracker.has_active_fade(3.00));
}

#[test]
fn typewriter_preview_combined_punctuation_and_no_end_of_sentence_pause() {
    let mut ui = NativeUiRuntime::empty(vec![]);
    let mut state = UiState::default();
    state.settings.script_language = "zhs".into();
    state.settings.text_cps = 50.0; // 0.02s / char
    state.settings.punctuation_pause = true;
    state.settings.typewriter_blur = true;

    // 默认首句："平凡的天才展现自己的才能，真正的天才让人忘记才能。"
    // 共 25 字，第 13 字是 '，'，第 25 字是句尾 '。'
    ui.clock = 0.0;
    for _ in 0..13 {
        ui.clock += 0.02;
        ui.tick_typewriter_preview(0.02, &state);
    }
    assert_eq!(ui.tw_preview_chars, 13);
    assert!(
        ui.current_tw_preview_text(&state).ends_with('，'),
        "应在显示完'，'后触发停顿，当前文本：{}",
        ui.current_tw_preview_text(&state)
    );
    assert!(
        ui.tw_preview_pause_timer > 0.08 && ui.tw_preview_pause_timer <= 0.16,
        "逗号应触发轻停顿，实际 {}",
        ui.tw_preview_pause_timer
    );

    // 停顿期内推进 0.10s：预览字符数冻结在 13，但淡入追踪器已顺滑完成锐化
    for _ in 0..5 {
        ui.clock += 0.02;
        ui.tick_typewriter_preview(0.02, &state);
    }
    assert_eq!(ui.tw_preview_chars, 13);
    assert!(
        !ui.tw_preview_fade.has_active_fade(ui.clock),
        "标点停顿期间经过 0.10s 后预览标点必须已完成锐化"
    );

    // 继续推进至完整句尾 '。'（共 25 字）：到达句尾不得触发额外停顿计时器
    for _ in 0..40 {
        ui.clock += 0.02;
        ui.tick_typewriter_preview(0.02, &state);
        if ui.tw_preview_chars >= 25 {
            break;
        }
    }
    assert_eq!(ui.tw_preview_chars, 25);
    assert!(
        ui.tw_preview_pause_timer.abs() < 1e-6,
        "句尾标点绝不应触发额外标点停顿，实际 tw_preview_pause_timer={}",
        ui.tw_preview_pause_timer
    );
}

#[test]
fn builtin_linux_boot_renders_all_phases_offscreen_without_error() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("headless wgpu renderer");
    let mut ui = NativeUiRuntime::empty(Vec::new());
    let custom = CustomUiData::default();

    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state
        .custom
        .insert("canvas.builtin.linux_boot.header".into(), "#[panic_handler] boot_test // initramfs".into());
    state
        .custom
        .insert("canvas.builtin.linux_boot.footer".into(), "Err(nvme0) => fallback(nvme1)".into());
    state
        .custom
        .insert("canvas.builtin.linux_boot.line1".into(), "[    0.418205] nvme0: controller is down".into());
    state
        .custom
        .insert("canvas.builtin.linux_boot.line2".into(), "[    1.920441] EXT4-fs error: mount failed".into());
    state
        .custom
        .insert("canvas.builtin.linux_boot.line3".into(), "[    5.402718] powerd: entering S3 standby".into());

    let duration = 6.8f32;
    for &p in &[0.08f32, 0.18, 0.35, 0.65, 0.94] {
        state.script_canvas = Some(saki_vm::ScriptCanvasView {
            id: "builtin.linux_boot".into(),
            elapsed: p * duration,
            duration,
            progress: p,
        });
        assert!(
            screens::script_canvas::is_exclusive_script_canvas(&state),
            "builtin.linux_boot 必须被判定为独占全屏画布"
        );
        let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
        assert!(
            frame.draw_commands.iter().any(|c| matches!(c, UiDrawCommand::Quad { .. })),
            "p={p} linux_boot 应至少输出背景与图形 Quad"
        );
        if p >= 0.30 && p < 0.96 {
            let glyph_runs = frame
                .draw_commands
                .iter()
                .filter(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty()))
                .count();
            assert!(
                glyph_runs >= 3,
                "p={p} linux_boot 终端阶段应输出顶栏/日志/底栏字形，实际={glyph_runs}"
            );
        }
        if (p - 0.18).abs() < 1e-4 {
            let has_white_flash = frame.draw_commands.iter().any(|c| {
                matches!(
                    c,
                    UiDrawCommand::Quad { color, texture: None, .. }
                        if color[0] > 0.95 && color[1] > 0.95 && color[2] > 0.95 && color[3] > 0.7
                )
            });
            assert!(has_white_flash, "p=0.18 撞击阶段应包含纯白冲击闪光");
        }
        let png = renderer
            .render_offscreen_png(1280, 720, None, None, &frame.draw_commands)
            .expect("wgpu 离屏渲染 builtin.linux_boot 应成功");
        assert!(png.len() > 1024, "p={p} linux_boot 离屏 PNG 过小: {}", png.len());
    }
}

#[test]
fn slider_matrix_hover_invert_magnetic_bar_dissolve_veil_and_matrix_wipe_work() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("headless wgpu renderer");
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "native_ui_enhancements_test".into(),
        baked_with_chrome: false,
        fonts: vec![],
        screens: vec![
            CompiledScreen {
                id: "dialogue".into(),
                source_file: "dialogue.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "dlg_root".into(),
                    tag: "section".into(),
                    classes: vec![],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        opacity: 1.0,
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![
                        CompiledNode {
                            id: "veil".into(),
                            tag: "div".into(),
                            classes: vec!["dlg-dissolve-veil".into()],
                            rect: [0.0, 472.0, 1280.0, 248.0],
                            style: NodeVisualStyle {
                                opacity: 1.0,
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding::default(),
                            children: vec![],
                        },
                        CompiledNode {
                            id: "qbar".into(),
                            tag: "div".into(),
                            classes: vec!["magnetic-bar".into()],
                            rect: [120.0, 670.0, 320.0, 30.0],
                            style: NodeVisualStyle {
                                opacity: 1.0,
                                ..Default::default()
                            },
                            static_text: None,
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding::default(),
                            children: vec![
                                CompiledNode {
                                    id: "btn_auto".into(),
                                    tag: "button".into(),
                                    classes: vec!["hover-invert-sweep".into()],
                                    rect: [120.0, 670.0, 80.0, 24.0],
                                    style: NodeVisualStyle {
                                        color: [1.0, 1.0, 1.0, 0.85],
                                        font_size: 13.0,
                                        opacity: 1.0,
                                        ..Default::default()
                                    },
                                    static_text: Some("自动".into()),
                                    image_src: None,
                                    baked_skin: None,
                                    binding: NodeBinding {
                                        action: Some("toggle_auto".into()),
                                        widget: Some("button".into()),
                                        ..Default::default()
                                    },
                                    children: vec![],
                                },
                                CompiledNode {
                                    id: "btn_confirm".into(),
                                    tag: "button".into(),
                                    classes: vec![],
                                    rect: [210.0, 670.0, 80.0, 24.0],
                                    style: NodeVisualStyle {
                                        color: [1.0, 1.0, 1.0, 0.85],
                                        font_size: 13.0,
                                        opacity: 1.0,
                                        ..Default::default()
                                    },
                                    static_text: Some("确认".into()),
                                    image_src: None,
                                    baked_skin: None,
                                    binding: NodeBinding {
                                        action: Some("confirm_accept".into()),
                                        widget: Some("button".into()),
                                        ..Default::default()
                                    },
                                    children: vec![],
                                },
                            ],
                        },
                    ],
                }],
            },
            CompiledScreen {
                id: "settings".into(),
                source_file: "settings.saki.html".into(),
                nodes: vec![CompiledNode {
                    id: "set_root".into(),
                    tag: "section".into(),
                    classes: vec![],
                    rect: [0.0, 0.0, 1280.0, 720.0],
                    style: NodeVisualStyle {
                        opacity: 1.0,
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![CompiledNode {
                        id: "vol_matrix".into(),
                        tag: "div".into(),
                        classes: vec!["slider-matrix".into()],
                        rect: [200.0, 200.0, 354.0, 30.0],
                        style: NodeVisualStyle {
                            opacity: 1.0,
                            ..Default::default()
                        },
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            widget: Some("slider".into()),
                            model: Some("settings.master_volume".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    }],
                }],
            },
        ],
    };

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        std::path::PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        std::collections::HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.ui_transition = Some("matrix_wipe".into());

    // 首帧建立命中区并验证 V2-C 溶解遮罩输出 MaskedBackdrop + VerticalGradient + 微粒
    let f0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let feathered_backdrops: Vec<f32> = f0
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::MaskedBackdrop { feather_top, .. } => Some(*feather_top),
            _ => None,
        })
        .collect();
    let grad_cnt = f0
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::VerticalGradient { .. }))
        .count();
    assert_eq!(
        feathered_backdrops.len(),
        1,
        "dlg-dissolve-veil 应输出单通道顶部羽化 MaskedBackdrop（消除硬切边并省去冗余 blur pass），实际={feathered_backdrops:?}"
    );
    assert!(
        feathered_backdrops[0] >= 0.50,
        "dlg-dissolve-veil 的 MaskedBackdrop 顶部羽化比例应 >= 0.50，实际={}",
        feathered_backdrops[0]
    );
    assert!(grad_cnt >= 5, "dlg-dissolve-veil 应输出多段纯黑 VerticalGradient，实际={grad_cnt}");

    // 悬停到 .hover-invert-sweep 按钮，推进 hover_t > 0.5，验证纯白反相横扫 PushClip + 3×3 微方点 + 磁吸标尺
    let mut cmds = Vec::new();
    ui.on_pointer_move(160.0, 682.0, &mut cmds);
    let mut f_hov = ui.build_frame(0.08, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..4 {
        f_hov = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    let has_sweep_clip = f_hov
        .draw_commands
        .iter()
        .any(|c| matches!(c, UiDrawCommand::PushClip(r) if (r[0] - 120.0).abs() < 1.0 && (r[1] - 670.0).abs() < 1.0));
    let has_corner_dot = f_hov.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - 117.0).abs() < 0.5 && (rect[1] - 667.0).abs() < 0.5
                    && (rect[2] - 3.0).abs() < 0.5 && color[0] > 0.95 && color[3] > 0.2
        )
    });
    let has_magnetic_rail = f_hov.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - 120.0).abs() < 2.0 && (rect[2] - 80.0).abs() < 2.0
                    && (rect[3] - 2.0).abs() < 0.2 && color[0] > 0.95 && color[3] > 0.5
        )
    });
    assert!(has_sweep_clip, "hover-invert-sweep 悬停时应发射 PushClip 反相横扫");
    assert!(has_corner_dot, "hover-invert-sweep 在 hover_t > 0.35 时应绘左上 3×3 微方点");
    assert!(has_magnetic_rail, "magnetic-bar 应在底沿绘制 2px 纯白磁吸滑动标尺");

    // 点击 confirm_accept 按钮 -> 触发 UiSoundKind::Confirm
    let _ = ui.take_ui_sounds();
    ui.on_pointer_move(250.0, 682.0, &mut cmds);
    let _ = ui.take_ui_sounds();
    assert!(ui.on_pointer_down(250.0, 682.0, &mut cmds));
    assert!(ui.on_pointer_up(250.0, 682.0, &state, &mut cmds));
    assert_eq!(ui.take_ui_sounds(), vec![UiSoundKind::Confirm]);

    // 切屏到 Settings：验证 20×12 方块矩阵波浪全局转场 + .slider-matrix 20 格滑块
    state.screen = ActiveScreen::Settings;
    state.settings.master_volume = 0.5;
    let f_set = ui.build_frame(0.08, (1280, 720), &state, &custom, &mut renderer);
    let matrix_slider_cells = f_set
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, border_width, .. }
                    if rect[1] >= 195.0 && rect[1] <= 230.0 && rect[0] >= 198.0 && rect[0] <= 560.0
                        && (*border_width - 1.0).abs() < 0.1
            )
        })
        .count();
    assert_eq!(
        matrix_slider_cells, 20,
        "slider-matrix 应精确绘制 20 枚硬切方格，实际={matrix_slider_cells}"
    );
    let wipe_tiles = f_set
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, border_width, texture: None, .. }
                    if *border_width == 0.0 && rect[2] >= 20.0 && rect[2] <= 70.0 && rect[3] >= 15.0 && rect[3] <= 66.0
            )
        })
        .count();
    assert!(
        wipe_tiles >= 20,
        "ui_transition=matrix_wipe 切屏时应渲染 20×12 方块矩阵波浪擦除，实际方格数={wipe_tiles}"
    );

    // 验证 slider-matrix 满幅点击定位（左端 0.0、右端 1.0）
    cmds.clear();
    assert!(ui.on_pointer_down(200.0, 215.0, &mut cmds));
    assert_eq!(
        cmds.pop(),
        Some(UiCommand::SetVolume {
            channel: "master".into(),
            value: 0.0,
        })
    );
    ui.on_pointer_move(554.0, 215.0, &mut cmds);
    assert_eq!(
        cmds.pop(),
        Some(UiCommand::SetVolume {
            channel: "master".into(),
            value: 1.0,
        })
    );
    ui.on_pointer_up(554.0, 215.0, &state, &mut cmds);
}

fn make_node(id: &str, rect: [f32; 4]) -> CompiledNode {
    CompiledNode {
        id: id.into(),
        tag: "div".into(),
        classes: Vec::new(),
        rect,
        style: NodeVisualStyle {
            opacity: 1.0,
            ..Default::default()
        },
        static_text: None,
        image_src: None,
        baked_skin: None,
        binding: NodeBinding::default(),
        children: Vec::new(),
    }
}

fn make_manifest(screens: Vec<CompiledScreen>) -> UiManifest {
    UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "engine_fixes_test".into(),
        baked_with_chrome: false,
        fonts: Vec::new(),
        screens,
    }
}

#[test]
fn inline_block_cursor_and_no_default_next_arrow_render_cleanly() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let make_dialogue_text = |id: &str, classes: &[&str]| {
        let mut n = make_node(id, [120.0, 560.0, 960.0, 110.0]);
        n.classes = classes.iter().map(|s| s.to_string()).collect();
        n.binding.bind = Some("dialogue.text".into());
        n.style.font_size = 22.0;
        n.style.line_height = 34.0;
        n.style.color = [1.0, 1.0, 1.0, 1.0];
        n
    };

    let manifest_block = make_manifest(vec![CompiledScreen {
        id: "dialogue".into(),
        source_file: "dialogue.saki.html".into(),
        nodes: vec![make_dialogue_text("dlg_text", &["inline-block-cursor"])],
    }]);
    let mut ui_block = NativeUiRuntime::from_parts(
        manifest_block,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );

    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.typewriter_done = true;
    state.dialogue.text = "测试纯矢量行尾闪烁方块光标。".into();

    let f1 = ui_block.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let block_quads: Vec<([f32; 4], [f32; 4])> = f1
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::Quad {
                rect,
                color,
                texture: None,
                border_width,
                ..
            } if *border_width == 0.0
                && rect[0] >= 120.0
                && rect[1] >= 560.0
                && (rect[2] - 6.0).abs() < 0.5
                && (rect[3] - 6.0).abs() < 0.5 =>
            {
                Some((*rect, *color))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        block_quads.len(),
        1,
        ".inline-block-cursor 在打字完成时应绘制 1 枚 6×6px 纯白正方光标，实际={block_quads:?}"
    );
    assert!(
        block_quads[0].1[0] > 0.95 && block_quads[0].1[1] > 0.95 && block_quads[0].1[2] > 0.95,
        "行尾方块光标应为纯白，实际={:?}",
        block_quads[0].1
    );
    assert!(
        ui_block.has_active_animations(&state),
        "显示呼吸方块光标时 has_active_animations 应保持 true 以便持续重绘"
    );
    // 确认未绘制默认暖棕橙色箭头字形
    let has_orange_glyph = f1.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::GlyphRun { glyphs }
                if glyphs.iter().any(|g| g.color[0] > 0.45 && g.color[0] < 0.65 && g.color[2] < 0.40)
        )
    });
    assert!(!has_orange_glyph, ".inline-block-cursor 不应绘制旧版橙褐色默认箭头");

    // 推进半周期（1.1s），确认 2.2s 呼吸闪烁透明度明显变化（0.26..0.94）
    let f2 = ui_block.build_frame(1.10, (1280, 720), &state, &custom, &mut renderer);
    let a2 = f2
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad {
                rect,
                color,
                texture: None,
                border_width,
                ..
            } if *border_width == 0.0
                && (rect[2] - 6.0).abs() < 0.5
                && (rect[3] - 6.0).abs() < 0.5 =>
            {
                Some(color[3])
            }
            _ => None,
        })
        .expect("半周期后仍应存在方块光标");
    assert!(
        (block_quads[0].1[3] - a2).abs() > 0.4,
        "方块光标应在 1.0s 周期内平滑明暗呼吸闪烁：a1={}, a2={}",
        block_quads[0].1[3],
        a2
    );

    // .no-default-next-arrow：既不绘橙色箭头也不绘方块光标
    let manifest_none = make_manifest(vec![CompiledScreen {
        id: "dialogue".into(),
        source_file: "dialogue.saki.html".into(),
        nodes: vec![make_dialogue_text("dlg_text", &["no-default-next-arrow"])],
    }]);
    let mut ui_none = NativeUiRuntime::from_parts(
        manifest_none,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let fn_out = ui_none.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let has_any_cursor_quad = fn_out.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad {
                rect,
                texture: None,
                border_width,
                ..
            } if *border_width == 0.0
                && rect[2] >= 5.0
                && rect[2] <= 12.0
                && rect[3] >= 10.0
                && rect[3] <= 22.0
        )
    });
    assert!(!has_any_cursor_quad, ".no-default-next-arrow 不应绘制方块光标");
    let has_orange_none = fn_out.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::GlyphRun { glyphs }
                if glyphs.iter().any(|g| g.color[0] > 0.45 && g.color[0] < 0.65 && g.color[2] < 0.40)
        )
    });
    assert!(!has_orange_none, ".no-default-next-arrow 不应绘制默认橙褐色箭头");
}

#[test]
fn clock_shift_phase3_white_inversion_xor_slabs_cover_full_impact_window() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");
    let manifest = make_manifest(vec![CompiledScreen {
        id: "dialogue".into(),
        source_file: "dialogue.saki.html".into(),
        nodes: Vec::new(),
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.custom.insert("clock_header".into(), "demo // clock_shift".into());

    // Phase 3 Beat 1 反相冲击段（[0.520, 0.558)）输出全屏 #f5f5f5 反相底板 + 纯黑 500 字重数字 + 6 枚纯黑切块（PushClip 内干净 #f5f5f5 反相重绘）
    for &p in &[0.525f32, 0.540, 0.555] {
        state.script_canvas = Some(saki_vm::ScriptCanvasView {
            id: "builtin.clock_shift".into(),
            elapsed: p * 3.8,
            duration: 3.8,
            progress: p,
        });
        let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
        let has_full_white_bg = frame.draw_commands.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, color, texture: None, .. }
                    if rect[2] >= 1279.0 && rect[3] >= 719.0
                        && (color[0] - 245.0 / 255.0).abs() < 0.01
                        && (color[1] - 245.0 / 255.0).abs() < 0.01
                        && (color[2] - 245.0 / 255.0).abs() < 0.01
                        && color[3] > 0.99
            )
        });
        assert!(has_full_white_bg, "p={p} 应渲染全屏 #f5f5f5 反相底板");

        let push_clip_cnt = frame
            .draw_commands
            .iter()
            .filter(|c| matches!(c, UiDrawCommand::PushClip(_)))
            .count();
        assert!(
            push_clip_cnt >= 6,
            "p={p} 应至少包含 6 枚反相切块 PushClip，实际={push_clip_cnt}"
        );

        let has_black_glyph = frame.draw_commands.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::GlyphRun { glyphs }
                    if glyphs.iter().any(|g| g.color[0] < 0.02 && g.color[1] < 0.02 && g.color[2] < 0.02)
            )
        });
        let has_white_xor_glyph = frame.draw_commands.iter().any(|c| {
            matches!(
                c,
                UiDrawCommand::GlyphRun { glyphs }
                    if glyphs.iter().any(|g| g.color[0] > 0.94 && g.color[1] > 0.94 && g.color[2] > 0.94)
            )
        });
        assert!(has_black_glyph, "p={p} 应包含纯黑主字形");
        assert!(has_white_xor_glyph, "p={p} 切块内部应包含 #f5f5f5 反相字形");
    }

    // Phase 3 Beat 2（[0.592, 0.618)）输出 #e8e8e8 银白短拍底板且右上毫秒徽章非反相（无纯黑徽章块）
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.clock_shift".into(),
        elapsed: 0.602 * 3.8,
        duration: 3.8,
        progress: 0.602,
    });
    let f_b2 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let has_silver_bg = f_b2.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if rect[2] >= 1279.0 && rect[3] >= 719.0
                    && (color[0] - 232.0 / 255.0).abs() < 0.01
                    && (color[1] - 232.0 / 255.0).abs() < 0.01
                    && (color[2] - 232.0 / 255.0).abs() < 0.01
        )
    });
    assert!(has_silver_bg, "p=0.602 Beat 2 应渲染 #e8e8e8 银白底板");
    let has_inverted_badge = f_b2.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[0] - (1224.0 - 128.0)).abs() < 2.0
                    && (rect[1] - 31.0).abs() < 2.0
                    && (rect[2] - 128.0).abs() < 2.0
                    && color[0] < 0.05
        )
    });
    assert!(
        !has_inverted_badge,
        "Beat 2 应将 badgeInvert 置为 false（右上毫秒不反相实黑块）"
    );
}

#[test]
fn slider_matrix_lights_min_one_block_for_small_positive_ratio() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut auto_slider = make_node("auto_slider", [200.0, 200.0, 360.0, 26.0]);
    auto_slider.classes = vec!["slider-matrix".into()];
    auto_slider.binding.widget = Some("slider".into());
    auto_slider.binding.model = Some("settings.auto_forward_time".into());

    let mut vol_slider = make_node("vol_slider", [200.0, 260.0, 360.0, 26.0]);
    vol_slider.classes = vec!["slider-matrix".into()];
    vol_slider.binding.widget = Some("slider".into());
    vol_slider.binding.model = Some("settings.master_volume".into());

    let manifest = make_manifest(vec![CompiledScreen {
        id: "settings".into(),
        source_file: "settings.saki.html".into(),
        nodes: vec![auto_slider, vol_slider],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    state.settings.auto_forward_time = 1.5; // ratio = 0.5 / 29.0 ≈ 0.01724 > 0.001
    state.settings.master_volume = 0.0; // ratio = 0.0

    let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let auto_lit = frame
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, color, border_width, .. }
                    if (*border_width - 1.0).abs() < 0.1
                        && rect[1] >= 190.0 && rect[1] <= 230.0
                        && color[0] > 0.95 && color[1] > 0.95 && color[2] > 0.95
            )
        })
        .count();
    let vol_lit = frame
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, color, border_width, .. }
                    if (*border_width - 1.0).abs() < 0.1
                        && rect[1] >= 250.0 && rect[1] <= 290.0
                        && color[0] > 0.95 && color[1] > 0.95 && color[2] > 0.95
            )
        })
        .count();
    assert_eq!(auto_lit, 1, "auto_forward_time=1.5s 应至少点亮 1 格矩阵方块，实际={auto_lit}");
    assert_eq!(vol_lit, 0, "master_volume=0.0 时应点亮 0 格，实际={vol_lit}");
}

#[test]
fn horizontal_flow_collapses_hidden_sibling_without_affecting_overlapping_badges() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let make_btn = |id: &str, x: f32, vis: Option<&str>, action: &str| {
        let mut n = make_node(id, [x, 120.0, 80.0, 36.0]);
        n.tag = "button".into();
        n.binding.visible = vis.map(str::to_string);
        n.binding.action = Some(action.into());
        n.style.background = [0.2, 0.2, 0.2, 1.0];
        n
    };
    let mut row = make_node("backend_row", [100.0, 120.0, 440.0, 36.0]);
    row.children = vec![
        make_btn("b_auto", 100.0, None, "set_backend:auto"),
        make_btn(
            "b_cond",
            188.0,
            Some("settings.fullscreen"),
            "set_backend:metal",
        ),
        make_btn("b_vulkan", 276.0, None, "set_backend:vulkan"),
        make_btn("b_dx12", 364.0, None, "set_backend:dx12"),
    ];

    // 同位叠放互斥徽章（相同 X/Y，隐藏首项时绝不可水平位移第二项）
    let mut badge_a = make_node("badge_a", [100.0, 220.0, 60.0, 24.0]);
    badge_a.binding.visible = Some("settings.fullscreen".into());
    badge_a.binding.action = Some("toggle_fullscreen".into());
    badge_a.style.background = [0.4, 0.4, 0.4, 1.0];
    let mut badge_b = make_node("badge_b", [100.0, 220.0, 60.0, 24.0]);
    badge_b.binding.action = Some("toggle_mute".into());
    badge_b.style.background = [0.6, 0.6, 0.6, 1.0];
    let mut stacked = make_node("stacked_badges", [100.0, 220.0, 60.0, 24.0]);
    stacked.children = vec![badge_a, badge_b];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "settings".into(),
        source_file: "settings.saki.html".into(),
        nodes: vec![row, stacked],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    state.settings.fullscreen = false;

    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let find_x = |act: &str| {
        ui.hit_targets
            .iter()
            .find(|h| h.action.as_deref() == Some(act))
            .map(|h| h.rect[0])
    };
    assert_eq!(find_x("set_backend:metal"), None, "隐藏条件按钮不应有命中区");
    assert!(
        (find_x("set_backend:auto").unwrap() - 100.0).abs() < 0.5,
        "Auto 按钮应留在 x=100"
    );
    assert!(
        (find_x("set_backend:vulkan").unwrap() - 188.0).abs() < 0.5,
        "Vulkan 按钮应向左折叠步距 88px 补位到 x=188，实际={:?}",
        find_x("set_backend:vulkan")
    );
    assert!(
        (find_x("set_backend:dx12").unwrap() - 276.0).abs() < 0.5,
        "DX12 按钮应向左折叠补位到 x=276，实际={:?}",
        find_x("set_backend:dx12")
    );
    assert!(
        (find_x("toggle_mute").unwrap() - 100.0).abs() < 0.5,
        "同位叠放互斥徽章不应被错误水平折叠，实际={:?}",
        find_x("toggle_mute")
    );
}

#[test]
fn flowchart_locked_node_renders_achromatic_dashed_unclickable_placeholder() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut canvas_node = make_node("fc_canvas", [54.0, 148.0, 1172.0, 474.0]);
    canvas_node.classes = vec!["fc-canvas".into(), "fc-mono".into()];
    canvas_node.binding.part = Some("flowchart-canvas".into());
    let manifest = make_manifest(vec![CompiledScreen {
        id: "flowchart".into(),
        source_file: "test.saki.html".into(),
        nodes: vec![canvas_node],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Flowchart;
    state.flowchart = saki_vm::FlowchartState {
        chapter: "prologue".into(),
        reset_counter: 1,
        unlocked_nodes: vec!["n_open".into()],
        chapters: vec![saki_vm::FlowchartChapterOption {
            id: "prologue".into(),
            label: "第0章".into(),
            ..Default::default()
        }],
        current_node_id: Some("n_open".into()),
        nodes: vec![
            FlowchartNodeView {
                id: "n_open".into(),
                kind: FlowchartNodeKind::Chapter,
                display_name: "00.00 开场".into(),
                type_label: "章节".into(),
                chapter_id: "prologue".into(),
                target_label: "prologue".into(),
                x: 0.0,
                y: 0.0,
                w: 280.0,
                h: 76.0,
                unlocked: true,
                is_current: true,
                clickable: true,
                ..Default::default()
            },
            FlowchartNodeView {
                id: "n_locked".into(),
                kind: FlowchartNodeKind::Branch,
                display_name: saki_vm::LOCKED_FLOWCHART_PLACEHOLDER.into(),
                type_label: String::new(),
                chapter_id: "prologue".into(),
                target_label: String::new(),
                x: 340.0,
                y: 0.0,
                w: 280.0,
                h: 76.0,
                unlocked: false,
                is_current: false,
                // 故意设置 true 验证渲染层双保险仍禁止注册命中区
                clickable: true,
                ..Default::default()
            },
        ],
        edges: vec![saki_vm::FlowchartEdgeView {
            from_id: "n_open".into(),
            to_id: "n_locked".into(),
        }],
        ..Default::default()
    };

    let frame = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);

    // 1. 仅已解锁节点注册 HitTarget，未解锁节点严格不可点击
    assert!(ui
        .hit_targets
        .iter()
        .any(|h| h.action.as_deref() == Some("flowchart_jump:n_open")));
    assert!(ui
        .hit_targets
        .iter()
        .all(|h| h.action.as_deref() != Some("flowchart_jump:n_locked")));

    // 2. 所有绘制指令在 fc-mono 模式下均保持严格无彩黑白灰 (R == G == B)
    for cmd in &frame.draw_commands {
        match cmd {
            UiDrawCommand::Quad {
                color,
                border_color,
                radius,
                ..
            } => {
                assert!(
                    (color[0] - color[1]).abs() < 1e-4 && (color[1] - color[2]).abs() < 1e-4,
                    "fc-mono Quad 填充不应含彩色: {color:?}"
                );
                assert!(
                    (border_color[0] - border_color[1]).abs() < 1e-4
                        && (border_color[1] - border_color[2]).abs() < 1e-4,
                    "fc-mono Quad 边框不应含彩色: {border_color:?}"
                );
                assert_eq!(*radius, 0.0, "fc-mono 卡片应保持 0px 直角");
            }
            UiDrawCommand::RotatedQuad { color, .. } => {
                assert!(
                    (color[0] - color[1]).abs() < 1e-4 && (color[1] - color[2]).abs() < 1e-4,
                    "fc-mono 连线/虚线框不应含彩色: {color:?}"
                );
            }
            _ => {}
        }
    }
}

#[test]
fn grid_overflow_hidden_emits_clip_and_save_slot_labels_follow_per_page_count() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    // 1. 验证 6 格/页时第 1 页槽位标签为 01..=06，第 2 页为 07..=12
    let make_slots = |page: usize, count: usize| -> Vec<saki_vm::SaveSlotInfo> {
        (1..=count)
            .map(|idx| saki_vm::SaveSlotInfo {
                slot_id: format!("{page}-{idx}"),
                page,
                index_in_page: idx,
                exists: false,
                save_name: String::new(),
                excerpt: String::new(),
                timestamp: String::new(),
                thumbnail_path: None,
                thumbnail_png: None,
                is_legacy: false,
                is_locked: false,
            })
            .collect()
    };

    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.is_sks_project = true;
    state.screen = ActiveScreen::Save;
    state.save_page = 1;
    state.save_slots = make_slots(1, 6);
    let p1_labels: Vec<String> = crate::bindings::build_list_items("save_slots", &state, &custom)
        .into_iter()
        .map(|it| it.fields.get("slot_label").cloned().unwrap_or_default())
        .collect();
    assert_eq!(
        p1_labels,
        vec!["档位 01", "档位 02", "档位 03", "档位 04", "档位 05", "档位 06"]
    );

    state.save_page = 2;
    state.save_slots = make_slots(2, 6);
    let p2_labels: Vec<String> = crate::bindings::build_list_items("save_slots", &state, &custom)
        .into_iter()
        .map(|it| it.fields.get("slot_label").cloned().unwrap_or_default())
        .collect();
    assert_eq!(
        p2_labels,
        vec!["档位 07", "档位 08", "档位 09", "档位 10", "档位 11", "档位 12"]
    );

    // 2. 验证带 overflow_hidden 的 grid 容器对超界子项施加成对 PushClip/PopClip 且限制命中区裁切
    let mut card_tpl = make_node("save_card", [54.0, 152.0, 382.0, 220.0]);
    card_tpl.binding.action = Some("click_save_slot:{{item.slot_id}}".into());
    card_tpl.binding.widget = Some("button".into());
    card_tpl.style.background = [0.1, 0.1, 0.1, 0.9];

    let mut grid = make_node("save_grid", [54.0, 152.0, 1172.0, 472.0]);
    grid.binding.for_source = Some("save_slots".into());
    grid.binding.widget = Some("grid".into());
    grid.style.overflow_hidden = true;
    grid.children = vec![card_tpl];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "save_load".into(),
        source_file: "test.saki.html".into(),
        nodes: vec![grid],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    // 故意放入 12 个槽位（4 行），高度 472px 仅容 2 行（y=152..624）
    state.save_page = 1;
    state.save_slots = make_slots(1, 12);
    let frame = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);

    let push_clips: Vec<[f32; 4]> = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::PushClip(r) => Some(*r),
            _ => None,
        })
        .collect();
    let pop_clip_cnt = frame
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PopClip))
        .count();
    assert_eq!(push_clips.len(), pop_clip_cnt, "PushClip 与 PopClip 必须成对平衡");
    assert!(
        push_clips.iter().any(|r| {
            (r[0] - 54.0).abs() < 0.5
                && (r[1] - 152.0).abs() < 0.5
                && (r[2] - 1172.0).abs() < 0.5
                && (r[3] - 472.0).abs() < 0.5
        }),
        "overflow_hidden 网格必须发射与容器边界一致的 PushClip，实际={push_clips:?}"
    );
    // 第 4 行（1-10..1-12，y=848 > 624）应完全被剔除，所有已注册 HitTarget 都应携带容器 clip
    assert!(
        ui.hit_targets
            .iter()
            .all(|h| h.action.as_deref() != Some("click_save_slot:1-10")),
        "完全在裁切区外的网格子项不应注册命中区"
    );
    assert!(
        ui.hit_targets.iter().all(|h| h.clip == Some([54.0, 152.0, 1172.0, 472.0])),
        "网格子项命中区应绑定容器 clip"
    );
}

#[test]
fn wave1b1_fast_hover_exit_tiers_magnetic_bar_single_pass_and_auto_hide_fade() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut btn_sweep = make_node("btn_sweep", [120.0, 660.0, 80.0, 28.0]);
    btn_sweep.classes = vec!["hover-invert-sweep".into()];
    btn_sweep.binding.action = Some("open_history".into());
    btn_sweep.static_text = Some("回顾".into());

    let mut btn_menu = make_node("btn_menu", [220.0, 660.0, 100.0, 28.0]);
    btn_menu.classes = vec!["hover-invert-sweep-menu".into()];
    btn_menu.binding.action = Some("open_settings".into());
    btn_menu.static_text = Some("设置".into());

    let mut btn_bright = make_node("btn_bright", [340.0, 660.0, 90.0, 28.0]);
    btn_bright.classes = vec!["hover-brighten".into()];
    btn_bright.binding.action = Some("open_save".into());
    btn_bright.static_text = Some("微亮".into());

    let mut btn_fast = make_node("btn_fast", [450.0, 660.0, 90.0, 28.0]);
    btn_fast.classes = vec!["hover-invert-fast".into()];
    btn_fast.binding.action = Some("close_overlay".into());
    btn_fast.static_text = Some("返回".into());

    let mut btn_cta = make_node("btn_cta", [560.0, 660.0, 110.0, 32.0]);
    btn_cta.classes = vec!["hover-confirm-cta".into()];
    btn_cta.binding.action = Some("confirm_accept".into());
    btn_cta.static_text = Some("确定".into());

    let mut bar = make_node("quick_bar", [110.0, 654.0, 600.0, 42.0]);
    bar.classes = vec!["magnetic-bar".into(), "auto-hide-fade".into()];
    bar.children = vec![btn_sweep, btn_menu, btn_bright, btn_fast, btn_cta];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "dialogue".into(),
        source_file: "dialogue.saki.html".into(),
        nodes: vec![bar],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;

    // 1. 悬停 btn_sweep 直到完全进入，然后移走鼠标 120ms 内必须 100% 干净退场（零 750ms 拖尾）
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let mut cmds = Vec::new();
    ui.on_pointer_move(150.0, 674.0, &mut cmds);
    for _ in 0..10 {
        let _ = ui.build_frame(0.02, (1280, 720), &state, &custom, &mut renderer);
    }
    let sweep_uid = "dialogue/quick_bar/btn_sweep";
    assert!(
        ui.hover_linear_t(sweep_uid) >= 0.99,
        "入场后 hover_linear_t 应达 1.0"
    );

    // 验证 .magnetic-bar 仅绘制 1 条 2px 磁吸白条（彻底消除双重执行 Bug）
    let f_bar = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let rail_bars = f_bar
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, color, border_width, .. }
                    if *border_width == 0.0
                        && (rect[3] - 2.0).abs() < 0.1
                        && (rect[2] - 80.0).abs() < 2.0
                        && color[0] > 0.95 && color[3] > 0.5
            )
        })
        .count();
    assert_eq!(rail_bars, 1, ".magnetic-bar 只能绘制一遍 2px 纯白滑轨，实际={rail_bars}");

    // 鼠标移出，推进 120ms（6 × 20ms）必须完全归零，且不再发射扫白 PushClip
    ui.on_pointer_move(10.0, 10.0, &mut cmds);
    let mut f_exit = ui.build_frame(0.02, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..5 {
        f_exit = ui.build_frame(0.02, (1280, 720), &state, &custom, &mut renderer);
    }
    assert!(
        ui.hover_linear_t(sweep_uid) <= 0.001,
        "移走鼠标 120ms 后悬停必须 100% 干净退场，实际={}",
        ui.hover_linear_t(sweep_uid)
    );
    let has_residual_sweep = f_exit
        .draw_commands
        .iter()
        .any(|c| matches!(c, UiDrawCommand::PushClip(r) if (r[0] - 120.0).abs() < 1.0));
    assert!(!has_residual_sweep, "退场 120ms 后不应残留任何白色扫白裁剪");

    // 2. .hover-invert-sweep-menu：仅内部右上 4×4 黑点，绝不画外部 3×3 白点
    ui.on_pointer_move(260.0, 674.0, &mut cmds);
    let mut f_menu = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..4 {
        f_menu = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    let has_inner_black_dot = f_menu.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - (220.0 + 100.0 - 8.0)).abs() < 0.5
                    && (rect[1] - (660.0 + 4.0)).abs() < 0.5
                    && (rect[2] - 4.0).abs() < 0.2
                    && color[0] < 0.05 && color[3] > 0.5
        )
    });
    let has_outer_white_dot = f_menu.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, .. }
                if (rect[0] - 217.0).abs() < 0.5 && (rect[1] - 657.0).abs() < 0.5
        )
    });
    assert!(has_inner_black_dot, ".hover-invert-sweep-menu 应绘内部右上 4×4 黑点");
    assert!(!has_outer_white_dot, ".hover-invert-sweep-menu 绝不应绘外部左上 3×3 白点");

    // 3. .hover-brighten：仅微亮，绝不绘纯白底填充
    ui.on_pointer_move(380.0, 674.0, &mut cmds);
    let mut f_br = ui.build_frame(0.06, (1280, 720), &state, &custom, &mut renderer);
    for _ in 0..3 {
        f_br = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    let has_white_fill_on_brighten = f_br.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - 340.0).abs() < 1.0 && (rect[2] - 90.0).abs() < 1.0
                    && color[0] > 0.9 && color[1] > 0.9 && color[2] > 0.9 && color[3] > 0.5
        )
    });
    assert!(!has_white_fill_on_brighten, ".hover-brighten 绝不能使用不透明白底填充");

    // 4. .auto-hide-fade：开启 auto_hide_quick_menu 且鼠标在热区外时平滑淡至 0.34，且不左移 -64px
    state.settings.auto_hide_quick_menu = true;
    ui.on_pointer_move(20.0, 20.0, &mut cmds);
    for _ in 0..25 {
        let _ = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    let fade_a = ui
        .auto_hide_fade_alpha
        .get("dialogue/quick_bar")
        .copied()
        .unwrap_or(1.0);
    assert!(
        (fade_a - 0.34).abs() < 0.02,
        ".auto-hide-fade 非悬停时应淡至 0.34，实际={fade_a}"
    );
    // 开启 auto_mode 后恢复 1.0
    state.dialogue.auto_mode = true;
    for _ in 0..25 {
        let _ = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    }
    let fade_a_on = ui
        .auto_hide_fade_alpha
        .get("dialogue/quick_bar")
        .copied()
        .unwrap_or(0.0);
    assert!(
        (fade_a_on - 1.0).abs() < 0.02,
        ".auto-hide-fade 在 auto_mode 开启时应恢复 1.0，实际={fade_a_on}"
    );
}

#[test]
fn wave1b1_tab_glider_slider_bounce_audio_meter_toast_and_keycap_echo() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    // Settings 屏：包含 .tab-glider-rail + .tab-glider-macro + .slider-matrix + audio_meter + aspect_wireframe + keycap-test + preview
    let mut tab1 = make_node("tab_display", [54.0, 20.0, 140.0, 68.0]);
    tab1.binding.selected = Some("settings.tab == 'display'".into());
    tab1.binding.action = Some("settings_tab:display".into());
    tab1.static_text = Some("01 显示".into());

    let mut tab2 = make_node("tab_audio", [210.0, 20.0, 160.0, 68.0]);
    tab2.binding.selected = Some("settings.tab == 'audio'".into());
    tab2.binding.action = Some("settings_tab:audio".into());
    tab2.static_text = Some("03 音频".into());

    let mut macro_lbl = make_node("tab_macro", [74.0, 111.0, 220.0, 20.0]);
    macro_lbl.classes = vec!["tab-glider-macro".into()];
    macro_lbl.static_text = Some("#[cfg(tab)]".into());

    let mut header = make_node("s1_header", [54.0, 0.0, 1172.0, 138.0]);
    header.classes = vec!["tab-glider-rail".into()];
    header.children = vec![tab1, tab2, macro_lbl];

    let mut slider = make_node("vol_slider", [100.0, 200.0, 354.0, 30.0]);
    slider.classes = vec!["slider-matrix".into()];
    slider.binding.widget = Some("slider".into());
    slider.binding.model = Some("settings.master_volume".into());

    let mut meter = make_node("bus_meter", [700.0, 200.0, 260.0, 112.0]);
    meter.binding.widget = Some("audio_meter".into());

    let mut mute_num = make_node("mute_num", [500.0, 200.0, 90.0, 44.0]);
    mute_num.classes = vec!["audio-mute-strike".into()];
    mute_num.static_text = Some("80".into());

    let mut aspect_box = make_node("aspect_box", [700.0, 340.0, 84.0, 54.0]);
    aspect_box.binding.widget = Some("aspect_wireframe".into());

    let mut kc_card = make_node("kc_space", [100.0, 340.0, 140.0, 110.0]);
    kc_card.classes = vec!["keycap-test".into()];
    kc_card.binding.action = Some("keycap_test:Space:推进对话".into());
    kc_card.static_text = Some("SPACE".into());

    let mut kc_echo = make_node("kc_echo", [100.0, 470.0, 320.0, 24.0]);
    kc_echo.binding.bind = Some("controls_key_echo".into());

    let mut tw_prev = make_node("tw_prev", [100.0, 510.0, 520.0, 64.0]);
    tw_prev.classes = vec!["block-cursor".into(), "live-veil-preview".into()];
    tw_prev.binding.bind = Some("custom.typewriter_preview".into());

    let mut root = make_node("root", [0.0, 0.0, 1280.0, 720.0]);
    root.children = vec![header, slider, meter, mute_num, aspect_box, kc_card, kc_echo, tw_prev];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "settings".into(),
        source_file: "settings.saki.html".into(),
        nodes: vec![root],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;
    state.settings.settings_tab = "display".into();
    state.settings.master_volume = 0.5;
    state.settings.music_volume = 0.8;
    state.settings.sound_volume = 0.6;
    state.settings.voice_volume = 0.9;
    state.settings.dialog_opacity = 0.5;
    state.preview_samples = vec!["自定义预览首句。".into(), "自定义预览次句。".into()];

    // 首帧初始化
    let f0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    // 验证 audio_meter 4×11 = 44 格水平细条
    let meter_bars = f0
        .draw_commands
        .iter()
        .filter(|c| {
            matches!(
                c,
                UiDrawCommand::Quad { rect, border_width, .. }
                    if *border_width == 0.0 && rect[0] >= 700.0 && rect[0] <= 960.0
                        && rect[1] >= 200.0 && rect[1] <= 312.0 && (rect[3] - 5.0).abs() < 0.1
            )
        })
        .count();
    assert_eq!(meter_bars, 44, "audio_meter 应精确绘制 4×11 = 44 格电平条，实际={meter_bars}");
    assert!(ui.audio_meter_active, "非静音且音量>0时 audio_meter 应激活保活");

    // 1. 切换 Tab：验证 .tab-glider-rail 310ms 滑动 + 4 微几何 + 440ms 切线脉冲 + 离场缓存
    state.settings.settings_tab = "audio".into();
    let f_tab = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    assert!(ui.leaving_tab_cmds.is_some(), "切 Tab 应触发 180ms 离场退出动画");
    assert!(ui.has_active_animations(&state), "Tab 滑块滑动中必须保持活跃重绘");
    let has_notch = f_tab.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[2] - 14.0).abs() < 0.2 && (rect[3] - 2.0).abs() < 0.2 && color[0] < 0.05
        )
    });
    let has_outer_9x9 = f_tab.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[2] - 9.0).abs() < 0.2 && (rect[3] - 9.0).abs() < 0.2 && color[0] > 0.95
        )
    });
    assert!(has_notch, ".tab-glider-rail 白块左沿应含 14×2 切线黑缺口");
    assert!(has_outer_9x9, ".tab-glider-rail 白块右上应含 9×9 外延白点");

    // 2. .slider-matrix 220ms 弹跳：改变音量触发前沿格向上弹出（高度 > 28px，底边锁定）
    state.settings.master_volume = 0.75; // 10 -> 15 格
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let f_bounce = ui.build_frame(0.07, (1280, 720), &state, &custom, &mut renderer);
    let max_cell_h = f_bounce
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::Quad { rect, border_width, .. }
                if (*border_width - 1.0).abs() < 0.1
                    && rect[0] >= 98.0 && rect[0] <= 460.0
                    && (rect[2] - 12.0).abs() < 0.5 =>
            {
                Some(rect[3])
            }
            _ => None,
        })
        .fold(0.0f32, f32::max);
    assert!(
        max_cell_h >= 30.0,
        ".slider-matrix 变更后活跃格应弹跳超常规高度（>=30px），实际 max_h={max_cell_h}"
    );

    // 3. 静音冻结 + 2px 纯白删除线
    state.settings.all_muted = true;
    let f_mute = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(!ui.audio_meter_active, "静音时 audio_meter 应冻结律动");
    let has_strike = f_mute.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, .. }
                if rect[0] >= 498.0 && rect[0] <= 590.0
                    && (rect[3] - 2.0).abs() < 0.1
                    && color[0] > 0.95 && color[3] > 0.7
        )
    });
    assert!(has_strike, ".audio-mute-strike 在静音时应绘制 2px 纯白删除线");

    // 4. 操作页真实按键测试回显（Space 命中，Escape 不拦截）
    state.settings.settings_tab = "controls".into();
    assert!(!ui.on_key_press("Escape", &state), "Escape 不应被操作页键帽测试拦截");
    assert!(ui.on_key_press("Space", &state), "Space 应触发键帽测试回显");
    assert!(
        ui.controls_key_echo.starts_with("KEY_EVENT :: SPACE ->"),
        "controls_key_echo 应更新为 KEY_EVENT 格式，实际={}",
        ui.controls_key_echo
    );

    // 5. Toast 独立 toast_elapsed 进出场（绝不误用已累计的 screen_elapsed）
    for _ in 0..20 {
        let _ = ui.build_frame(0.2, (1280, 720), &state, &custom, &mut renderer);
    }
    assert!(ui.screen_elapsed > 3.0);
    state.toast = Some(saki_vm::ToastNotice {
        message: "测试独立计时提示".into(),
        remaining_secs: 2.0,
    });
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        ui.toast_elapsed < 0.05,
        "新 Toast 弹出时 toast_elapsed 必须从 0 重新计时，实际={}",
        ui.toast_elapsed
    );
    state.toast = None;
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert!(ui.leaving_toast.is_some(), "Toast 消失后应进入 160ms 离场动画");
    assert!(ui.has_active_animations(&state), "leaving_toast 进行中必须保持活跃重绘");
}

#[test]
fn flowchart_cards_row_and_grid_render_thumbnails_and_dispatch_select_even_on_locked() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    // 准备真实临时背景缩略图（验证 stem / 跨扩展名与 Assets/images/backgrounds 解析绝不黑框）
    let tmp_root = std::env::temp_dir().join(format!(
        "saki_fc_cards_test_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let bg_dir = tmp_root.join("Assets/images/backgrounds");
    std::fs::create_dir_all(&bg_dir).expect("mkdir bg_dir");
    let png_path = bg_dir.join("bg_sample_night.png");
    let img = image::RgbaImage::from_pixel(32, 18, image::Rgba([48, 92, 140, 255]));
    img.save(&png_path).expect("save sample png");

    let fc_node = CompiledNode {
        id: "fc_cards".into(),
        tag: "div".into(),
        classes: vec![],
        rect: [54.0, 146.0, 1172.0, 400.0],
        style: NodeVisualStyle::default(),
        static_text: None,
        image_src: None,
        baked_skin: None,
        binding: NodeBinding {
            widget: Some("flowchart_cards".into()),
            ..Default::default()
        },
        children: vec![],
    };
    let manifest = make_manifest(vec![CompiledScreen {
        id: "flowchart".into(),
        source_file: "flowchart.saki.html".into(),
        nodes: vec![fc_node],
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        tmp_root.clone(),
        vec![tmp_root.clone()],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Flowchart;
    state.flowchart.active_layout = "cards_row".into();
    state.flowchart.nodes = vec![
        FlowchartNodeView {
            id: "p1".into(),
            kind: FlowchartNodeKind::Chapter,
            display_name: "故障自检".into(),
            type_label: "PROLOGUE".into(),
            chapter_id: "prologue".into(),
            target_label: "prologue".into(),
            unlocked: true,
            is_current: false,
            clickable: true,
            code: "00-1".into(),
            kicker: "PROLOGUE :: 01".into(),
            node_tag: "NODE_00_1".into(),
            preview_kind: Some("terminal".into()),
            preview_lines: vec![
                "[ 0.418 ] nvme0: offline".into(),
                "fallback :: /dev/nvme1n1".into(),
                "STATE :: S3_STANDBY _".into(),
            ],
            ..Default::default()
        },
        FlowchartNodeView {
            id: "p2".into(),
            kind: FlowchartNodeKind::Chapter,
            display_name: "两片夜空".into(),
            type_label: "PROLOGUE".into(),
            chapter_id: "prologue".into(),
            target_label: "scene_02".into(),
            unlocked: true,
            is_current: true,
            is_selected: true,
            clickable: true,
            code: "00-2".into(),
            kicker: "PROLOGUE :: 02".into(),
            node_tag: "NODE_00_2".into(),
            preview_kind: Some("image".into()),
            // 故意传无后缀/异后缀名，验证跨扩展名解析到真实 png 文件
            preview_image: Some("images/backgrounds/bg_sample_night.jpg".into()),
            ..Default::default()
        },
        FlowchartNodeView {
            id: "p3".into(),
            kind: FlowchartNodeKind::Chapter,
            display_name: "零点".into(),
            type_label: "PROLOGUE".into(),
            chapter_id: "prologue".into(),
            target_label: "scene_03".into(),
            unlocked: true,
            is_current: false,
            clickable: true,
            code: "00-3".into(),
            kicker: "PROLOGUE :: 03".into(),
            node_tag: "NODE_00_3".into(),
            preview_kind: Some("badge".into()),
            preview_badge: Some("00:00:00".into()),
            ..Default::default()
        },
    ];

    let f_row = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert_eq!(ui.hit_targets.len(), 3, "cards_row 3 张卡应注册 3 个 HitTarget");
    assert!(
        ui.flowchart_cards_breathing_active && ui.has_active_animations(&state),
        "含 CURRENT 卡时必须保持呼吸动画保活"
    );
    let has_resolved_thumb = f_row.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { texture: Some(TextureKey::FilePath(p)), .. }
                if p.ends_with("bg_sample_night.png")
        )
    });
    assert!(
        has_resolved_thumb,
        "preview_image 应解析为真实磁盘缩略图纹理（跨扩展名命中 bg_sample_night.png）"
    );
    let has_selected_7x7_dot = f_row.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { rect, color, texture: None, .. }
                if (rect[2] - 7.0).abs() < 0.2 && (rect[3] - 7.0).abs() < 0.2
                    && color[0] > 0.95 && color[3] > 0.95
        )
    });
    assert!(has_selected_7x7_dot, "选中卡与轴线端应绘制 7×7px 纯白方点");

    // 切换到 cards_grid（2×3 含 4 张未解锁加密卡），验证锁定卡仍注册 HitTarget 并点击发射 FlowchartSelectNode
    state.flowchart.active_layout = "cards_grid".into();
    state.flowchart.nodes = (1..=6)
        .map(|i| FlowchartNodeView {
            id: format!("c{i}"),
            kind: FlowchartNodeKind::Chapter,
            display_name: format!("第{i}章"),
            chapter_id: "part1".into(),
            target_label: format!("ch_{i}"),
            unlocked: i <= 2,
            is_current: i == 2,
            is_selected: i == 2,
            clickable: i <= 2,
            code: format!("{i:02}"),
            kicker: format!("CHAPTER {i:02}"),
            node_tag: format!("NODE_{i:02}"),
            preview_kind: if i <= 2 { Some("image".into()) } else { None },
            preview_image: if i <= 2 {
                Some("bg_sample_night".into())
            } else {
                None
            },
            ..Default::default()
        })
        .collect();
    let f_grid = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert_eq!(
        ui.hit_targets.len(),
        6,
        "cards_grid 全部 6 张卡（含未解锁卡）都必须注册 HitTarget"
    );
    let has_grid_thumb = f_grid.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::Quad { texture: Some(TextureKey::FilePath(p)), .. }
                if p.ends_with("bg_sample_night.png")
        )
    });
    assert!(has_grid_thumb, "cards_grid 裸 stem preview_image 应正确解析到缩略图");

    // 点击第 4 张未解锁卡（c4），验证发射 UiCommand::FlowchartSelectNode("c4")
    let c4_rect = ui
        .hit_targets
        .iter()
        .find(|t| t.node_uid == "fc_card/c4")
        .expect("应存在未解锁卡 c4 的 HitTarget")
        .rect;
    let cx = c4_rect[0] + c4_rect[2] * 0.5;
    let cy = c4_rect[1] + c4_rect[3] * 0.5;
    let mut out_cmds = Vec::new();
    assert!(ui.on_pointer_down(cx, cy, &mut out_cmds));
    assert!(ui.on_pointer_up(cx, cy, &state, &mut out_cmds));
    assert!(
        out_cmds.contains(&UiCommand::FlowchartSelectNode("c4".into())),
        "点击未解锁卡应发射 FlowchartSelectNode(\"c4\") 以便 VM 弹 Toast，实际={out_cmds:?}"
    );

    // 验证悬停已解锁卡（c1）触发 hover_anim 并纳入 has_active_animations
    let c1_rect = ui
        .hit_targets
        .iter()
        .find(|t| t.node_uid == "fc_card/c1")
        .expect("应存在已解锁卡 c1 的 HitTarget")
        .rect;
    ui.on_pointer_move(c1_rect[0] + 20.0, c1_rect[1] + 20.0, &mut out_cmds);
    let _ = ui.build_frame(0.04, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        ui.hover_linear_t("fc_card/c1") > 0.05,
        "悬停已解锁卡片应推进 hover_anim 动画"
    );

    let _ = std::fs::remove_dir_all(&tmp_root);
}

#[test]
fn builtin_linux_boot_supports_three_part_header_footer_right_and_9x16_cursor() {
    let (a, m, c) = screens::script_canvas::split_linux_header_segments(
        "#[panic_handler] use demo::boot; // initramfs",
    );
    assert_eq!(a, "#[panic_handler]");
    assert_eq!(m, "use demo::boot;");
    assert_eq!(c, "// initramfs");

    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");
    let manifest = make_manifest(vec![CompiledScreen {
        id: "dialogue".into(),
        source_file: "dialogue.saki.html".into(),
        nodes: Vec::new(),
    }]);
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        Vec::new(),
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.custom.insert(
        "canvas.builtin.linux_boot.header".into(),
        "#[panic_handler] use demo::boot; // initramfs".into(),
    );
    state.custom.insert(
        "canvas.builtin.linux_boot.footer".into(),
        "Err(nvme0) => fallback(nvme1)".into(),
    );
    state.custom.insert(
        "canvas.builtin.linux_boot.footer_right".into(),
        "STATE :: S3_STANDBY".into(),
    );
    state.script_canvas = Some(saki_vm::ScriptCanvasView {
        id: "builtin.linux_boot".into(),
        elapsed: 3.4,
        duration: 6.8,
        progress: 0.50,
    });

    let frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);

    // 验证 9×16 光标（而非旧 8×18）
    let has_9x16_cursor = frame.draw_commands.iter().any(|cmd| {
        matches!(
            cmd,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[2] - 9.0).abs() < 0.1 && (rect[3] - 16.0).abs() < 0.1
        )
    });
    assert!(has_9x16_cursor, "linux_boot 光标尺寸应校准为 9×16px");

    // 传入 footer_right 时不应绘制冲突的 160×2px 右侧进度条
    let has_progress_bar = frame.draw_commands.iter().any(|cmd| {
        matches!(
            cmd,
            UiDrawCommand::Quad { rect, texture: None, .. }
                if (rect[2] - 160.0).abs() < 0.5 && (rect[3] - 2.0).abs() < 0.1 && rect[1] > 640.0
        )
    });
    assert!(
        !has_progress_bar,
        "传入 footer_right 时不应绘制冲突的右侧进度微条"
    );

    // 顶栏三段着色（0.62 / 0.88 / 0.40）应产出三个不同透明度的 GlyphRun
    let top_alphas: Vec<f32> = frame
        .draw_commands
        .iter()
        .filter_map(|cmd| match cmd {
            UiDrawCommand::GlyphRun { glyphs }
                if glyphs.first().is_some_and(|g| g.rect[1] < 90.0 && g.rect[0] < 800.0) =>
            {
                Some(glyphs[0].color[3])
            }
            _ => None,
        })
        .collect();
    assert!(
        top_alphas.iter().any(|a| (*a - 0.62).abs() < 0.04)
            && top_alphas.iter().any(|a| (*a - 0.88).abs() < 0.04)
            && top_alphas.iter().any(|a| (*a - 0.40).abs() < 0.04),
        "linux_boot 顶栏三段应按 0.62 / 0.88 / 0.40 分层着色，实际 alphas={top_alphas:?}"
    );
}

#[test]
fn history_filter_clamp_scroll_from_50_to_1_renders_visible_item_and_jump_button() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut list_style = NodeVisualStyle::default();
    list_style.overflow_scroll = true;
    let mut text_style = NodeVisualStyle::default();
    text_style.font_size = 15.0;
    text_style.line_height = 24.0;
    text_style.color = [1.0, 1.0, 1.0, 1.0];
    let mut btn_style = NodeVisualStyle::default();
    btn_style.font_size = 12.0;
    btn_style.line_height = 20.0;
    btn_style.color = [1.0, 1.0, 1.0, 1.0];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "history".into(),
        source_file: "screens.saki.html".into(),
        nodes: vec![CompiledNode {
            id: "hist_list".into(),
            tag: "div".into(),
            classes: vec!["hist-list".into()],
            rect: [80.0, 140.0, 960.0, 440.0],
            style: list_style,
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding {
                for_source: Some("history".into()),
                widget: Some("scroll".into()),
                ..Default::default()
            },
            children: vec![CompiledNode {
                id: "hist_row".into(),
                tag: "div".into(),
                classes: vec!["hist-row-fx".into()],
                rect: [80.0, 140.0, 960.0, 64.0],
                style: NodeVisualStyle::default(),
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding::default(),
                children: vec![
                    CompiledNode {
                        id: "hist_text".into(),
                        tag: "p".into(),
                        classes: vec!["hist-text".into()],
                        rect: [100.0, 152.0, 720.0, 32.0],
                        style: text_style,
                        static_text: None,
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("item.text".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                    CompiledNode {
                        id: "hist_jump".into(),
                        tag: "button".into(),
                        classes: vec!["hist-jump-btn".into()],
                        rect: [860.0, 154.0, 96.0, 30.0],
                        style: btn_style,
                        static_text: Some("跳转".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            action: Some("history_jump:{{item.index}}".into()),
                            widget: Some("button".into()),
                            ..Default::default()
                        },
                        children: vec![],
                    },
                ],
            }],
        }],
    }]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::History;
    state.history_filter = "all".into();

    // 50 条记录：49 条旁白 + 1 条带说话人的对白
    for i in 0..50usize {
        state.history.push(saki_vm::HistoryEntry {
            index: i,
            speaker: if i == 25 { "角色甲".into() } else { String::new() },
            text: format!("第 {i:02} 条回顾测试文本内容"),
            voice: None,
            can_jump: true,
            time_label: "00:00".into(),
        });
    }

    // 首帧进入回顾页应自动滚至底部且 scroll_y > 1000.0
    let _ = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let scroll_all = ui
        .scroll_offsets
        .get("history/hist_list")
        .copied()
        .unwrap_or(0.0);
    assert!(
        scroll_all > 1000.0,
        "50 条回顾滚动到底部时 scroll_y 应大于 1000.0，实际={scroll_all}"
    );

    // 切到 02 仅看对白（仅剩 1 条）并渲染：必须先夹紧 scroll_y == 0.0 且该条文本与跳转按钮都在视口内真实绘制
    state.history_filter = "dialogue".into();
    let frame_dlg = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let scroll_dlg = ui
        .scroll_offsets
        .get("history/hist_list")
        .copied()
        .unwrap_or(-1.0);
    assert!(
        scroll_dlg.abs() < 0.01,
        "切至仅剩 1 条的对白筛选后 scroll_y 必须立即夹紧为 0.0，实际={scroll_dlg}"
    );

    let has_visible_glyph = frame_dlg.draw_commands.iter().any(|cmd| {
        matches!(
            cmd,
            UiDrawCommand::GlyphRun { glyphs }
                if glyphs.iter().any(|g| g.rect[1] >= 140.0 && g.rect[1] <= 580.0)
        )
    });
    assert!(
        has_visible_glyph,
        "切至仅看对白（1 条）后，该条对白文本应在视口 [140, 580] 内真实绘制"
    );

    let jump_hit = ui
        .hit_targets
        .iter()
        .find(|h| h.action.as_deref() == Some("history_jump:25"));
    let jump_hit = jump_hit.expect("唯一对白条的跳转按钮 history_jump:25 应被绘制并注册命中区");
    assert!(
        jump_hit.rect[1] >= 140.0 && jump_hit.rect[1] + jump_hit.rect[3] <= 580.0,
        "跳转按钮应落在视口 [140, 580] 内，实际 rect={:?}",
        jump_hit.rect
    );
}

#[test]
fn aspect_wireframe_renders_centered_ratio_label_and_confirm_detail_zero_height_fallback() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut detail_style = NodeVisualStyle::default();
    detail_style.font_size = 13.0;
    detail_style.line_height = 21.0;
    detail_style.color = [0.65, 0.65, 0.65, 1.0];

    let manifest = make_manifest(vec![
        CompiledScreen {
            id: "settings".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "wire_box".into(),
                tag: "div".into(),
                classes: vec!["s1-aspect-wire-box".into()],
                rect: [400.0, 220.0, 84.0, 54.0],
                style: NodeVisualStyle::default(),
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    widget: Some("aspect_wireframe".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        },
        CompiledScreen {
            id: "confirm".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "modal_detail".into(),
                tag: "p".into(),
                classes: vec!["modal-detail".into()],
                rect: [420.0, 340.0, 420.0, 0.0],
                style: detail_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("confirm.detail".into()),
                    visible: Some("confirm.has_detail".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        },
    ]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Settings;

    for ratio in ["16:9", "16:10", "5:4"] {
        state.settings.aspect_ratio = ratio.into();
        let frame = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
        let glyphs: Vec<_> = frame
            .draw_commands
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(
            !glyphs.is_empty(),
            "aspect_wireframe 在 {ratio} 下应在内线框中央绘制比例字样"
        );
        let min_x = glyphs.iter().map(|g| g.rect[0]).fold(f32::INFINITY, f32::min);
        let max_x = glyphs
            .iter()
            .map(|g| g.rect[0] + g.rect[2])
            .fold(f32::NEG_INFINITY, f32::max);
        let min_y = glyphs.iter().map(|g| g.rect[1]).fold(f32::INFINITY, f32::min);
        let max_y = glyphs
            .iter()
            .map(|g| g.rect[1] + g.rect[3])
            .fold(f32::NEG_INFINITY, f32::max);
        let cx = (min_x + max_x) * 0.5;
        let cy = (min_y + max_y) * 0.5;
        assert!(
            (cx - 442.0).abs() <= 4.0 && (cy - 247.0).abs() <= 4.0,
            "aspect_wireframe({ratio}) 居中文字中心 ({cx:.1}, {cy:.1}) 应对齐框中心 (442, 247)"
        );
    }

    // 验证 confirm.detail 即使烘焙 rect[3]==0 也能兜底绘出副说明字形
    state.confirm = Some(saki_vm::ConfirmModal {
        title: "退出程序".into(),
        message: "确定要退出游戏吗？".into(),
        detail: "未保存的当前进度将会丢失。".into(),
        confirm_action: "quit_game_now".into(),
    });
    let frame_confirm = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let has_detail_glyph = frame_confirm.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::GlyphRun { glyphs }
                if glyphs.iter().any(|g| g.rect[0] >= 420.0 && g.rect[1] >= 340.0 && g.rect[1] <= 380.0)
        )
    });
    assert!(
        has_detail_glyph,
        "confirm.detail 即使烘焙 rect[3]==0 也应正常绘出副说明字形"
    );
}

#[test]
fn hide_restore_dialogue_ui_200ms_ease_in_out_immediate_interaction_nvl_fade_and_zoom_badge() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let custom = CustomUiData::default();
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "hide_restore_200ms_test".into(),
        baked_with_chrome: true,
        fonts: vec![],
        screens: vec![CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![
                CompiledNode {
                    id: "dlg_box".into(),
                    tag: "div".into(),
                    classes: vec!["dialogue-panel".into()],
                    rect: [100.0, 520.0, 1080.0, 160.0],
                    style: NodeVisualStyle {
                        background: [0.10, 0.12, 0.18, 1.0],
                        ..Default::default()
                    },
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                },
                CompiledNode {
                    id: "qm_save".into(),
                    tag: "button".into(),
                    classes: vec![],
                    rect: [1040.0, 640.0, 80.0, 32.0],
                    style: NodeVisualStyle {
                        background: [0.2, 0.3, 0.4, 1.0],
                        ..Default::default()
                    },
                    static_text: Some("存档".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        action: Some("open:save".into()),
                        widget: Some("button".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
            ],
        }],
    };
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );

    let mut state = UiState::default();
    state.in_game = true;
    state.is_sks_project = true;
    state.screen = ActiveScreen::Dialogue;
    state.dialogue.visible = true;
    state.dialogue.hidden = false;
    state.dialogue.nvl_mode = Some("nvl".into());
    state.dialogue.nvl_entries = vec![saki_vm::NvlEntry {
        who: "旁白".into(),
        speaker_id: String::new(),
        who_color: "#ffffff".into(),
        text: "测试 NVL 淡隐淡显".into(),
        rich_text: "测试 NVL 淡隐淡显".into(),
        visible_chars: 11,
        is_current: true,
    }];

    // 初始显示帧：dialogue_hide_t == 0.0，按钮可交互
    let f0 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    assert_eq!(ui.dialogue_hide_t, 0.0);
    assert!(!f0.draw_commands.is_empty());
    let mut cmds = Vec::new();
    assert!(ui.on_pointer_down(1080.0, 656.0, &mut cmds));
    assert!(ui.on_pointer_up(1080.0, 656.0, &state, &mut cmds));
    assert_eq!(cmds.pop(), Some(UiCommand::OpenScreen(ActiveScreen::Save)));

    // 1. 切换隐藏 UI：首帧（dt=0.02s）立即不再拦截鼠标（interactive == false）
    state.dialogue.hidden = true;
    let f_hide_1 = ui.build_frame(0.02, (1280, 720), &state, &custom, &mut renderer);
    assert!((ui.dialogue_hide_t - 0.10).abs() < 1e-4);
    assert!(
        !ui.on_pointer_down(1080.0, 656.0, &mut cmds),
        "隐藏 UI 后应立即停止拦截鼠标，方便直接缩放/拖拽舞台"
    );
    // 隐藏过渡中途 NVL 与对话框均平滑淡出（仍有绘制且遮罩 alpha < 0.70）
    let mid_nvl_quad = f_hide_1.draw_commands.iter().find_map(|c| match c {
        UiDrawCommand::Quad { rect, color, .. }
            if (rect[2] - 1280.0).abs() < 1.0 && (rect[3] - 720.0).abs() < 1.0 =>
        {
            Some(color[3])
        }
        _ => None,
    });
    assert!(
        mid_nvl_quad.is_some_and(|a| a > 0.05 && a < 0.70),
        "隐藏途中 NVL 遮罩应按 dialogue_alpha 平滑淡隐，实际={mid_nvl_quad:?}"
    );

    // 推进至 100ms（进度 0.5）：ease_in_out_cubic(0.5) == 0.5 -> dialogue_alpha == 0.5
    let f_hide_100 = ui.build_frame(0.08, (1280, 720), &state, &custom, &mut renderer);
    assert!((ui.dialogue_hide_t - 0.50).abs() < 1e-4);
    let dlg_alpha_100 = f_hide_100.draw_commands.iter().find_map(|c| match c {
        UiDrawCommand::Quad { rect, color, .. }
            if (rect[0] - 100.0).abs() < 1.0 && (rect[2] - 1080.0).abs() < 1.0 =>
        {
            Some(color[3])
        }
        _ => None,
    });
    assert!(
        dlg_alpha_100.is_some_and(|a: f32| (a - 0.5).abs() < 0.02),
        "100ms 应精确过半约 50% 不透明，实际={dlg_alpha_100:?}"
    );

    // 推进至 200ms：dialogue_hide_t 严格到达 1.0（无指数拖尾），对话框与 NVL 均跳过绘制
    let f_hide_200 = ui.build_frame(0.10, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        (ui.dialogue_hide_t - 1.0).abs() < 1e-6,
        "200ms 必须精确到达 1.0，实际 {}",
        ui.dialogue_hide_t
    );
    assert!(
        f_hide_200.draw_commands.is_empty(),
        "200ms 完全隐藏后对话框与 NVL 叠层应全部跳过绘制，实际仍有 {} 条命令",
        f_hide_200.draw_commands.len()
    );

    // 2. 隐藏态显示左上角倍率角标（纯视觉不注册热区）
    state.dialogue.scene_zoom_indicator_visible = true;
    state.dialogue.scene_zoom_indicator_value = 2.25;
    let f_badge = ui.build_frame(0.16, (1280, 720), &state, &custom, &mut renderer);
    assert!((ui.zoom_indicator_t - 1.0).abs() < 1e-5);
    let has_badge_quad = f_badge.draw_commands.iter().any(|c| {
        matches!(c, UiDrawCommand::Quad { rect, .. } if rect[0] >= 60.0 && rect[0] <= 80.0 && rect[1] >= 14.0 && rect[1] <= 26.0)
    });
    let has_badge_text = f_badge
        .draw_commands
        .iter()
        .any(|c| matches!(c, UiDrawCommand::GlyphRun { glyphs } if !glyphs.is_empty()));
    assert!(has_badge_quad && has_badge_text, "左上角应绘制倍率角标胶囊与文字");
    assert!(
        !ui.on_pointer_down(95.0, 32.0, &mut cmds),
        "倍率角标必须为 IgnorePointer，不得拦截点击"
    );

    // 3. 恢复 UI：恢复首帧（dt=0.05s）哪怕仍在淡入途中（alpha ≈ 0.0625 < 0.5）也立即 interactive == true，200ms 严格回到 0.0
    state.dialogue.hidden = false;
    state.dialogue.scene_zoom_indicator_visible = false;
    let _f_show_50 = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    assert!((ui.dialogue_hide_t - 0.75).abs() < 1e-4);
    let dy_50 = crate::anim::ease_in_out_cubic(0.75) * 24.0;
    cmds.clear();
    assert!(
        ui.on_pointer_down(1080.0, 656.0 + dy_50, &mut cmds),
        "恢复 UI 首帧应立刻可交互（IgnorePointer 仅取决于 state.dialogue.hidden）"
    );
    assert!(ui.on_pointer_up(1080.0, 656.0 + dy_50, &state, &mut cmds));
    assert_eq!(cmds.pop(), Some(UiCommand::OpenScreen(ActiveScreen::Save)));

    // 累计 200ms：严格归零，完全不透明且无拖尾
    let _f_show_150 = ui.build_frame(0.10, (1280, 720), &state, &custom, &mut renderer);
    let f_show_200 = ui.build_frame(0.05, (1280, 720), &state, &custom, &mut renderer);
    assert!(
        ui.dialogue_hide_t.abs() < 1e-6,
        "恢复 200ms 后 dialogue_hide_t 必须严格到达 0.0，实际 {}",
        ui.dialogue_hide_t
    );
    let full_alpha = f_show_200.draw_commands.iter().find_map(|c| match c {
        UiDrawCommand::Quad { rect, color, .. }
            if (rect[0] - 100.0).abs() < 1.0 && (rect[2] - 1080.0).abs() < 1.0 =>
        {
            Some(color[3])
        }
        _ => None,
    });
    assert!(
        full_alpha.is_some_and(|a: f32| (a - 1.0).abs() < 1e-4),
        "恢复 200ms 后对话框应严格到达 100% 不透明，实际={full_alpha:?}"
    );
}

#[test]
fn modal_title_block_dynamic_expand_corner_cut_and_ultra_long_hard_ceiling() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    // 模拟真实烘焙阶段：按 4 字占位符 "确认操作" 与 "::" 前缀（font_weight=700, letter_spacing=1.5）测出静态框宽
    let mut probe_text = TextEngine::new();
    let font_family = "PingFang SC";
    let font_size = 15.0f32;
    let font_weight = 700u16;
    let letter_spacing = 1.5f32;
    let prefix_w = probe_text
        .measure_styled_text_width(
            "::",
            font_family,
            font_size,
            font_weight,
            letter_spacing,
            [1.0, 1.0],
            crate::text::TextRenderOptions::plain(),
        )
        .ceil();
    let title4_w = probe_text
        .measure_styled_text_width(
            "确认操作",
            font_family,
            font_size,
            font_weight,
            letter_spacing,
            [1.0, 1.0],
            crate::text::TextRenderOptions::plain(),
        )
        .ceil();
    let pad_l = 10.0f32;
    let pad_r = 12.0f32;
    let inner_gap = 6.0f32;
    let badge_x = 360.0f32;
    let badge_y = 224.0f32;
    let badge_h = 28.0f32;
    let baked_badge_w = pad_l + prefix_w + inner_gap + title4_w + pad_r;
    let cut_size = 4.0f32;
    let fn_sig_x = 760.0f32;

    let mut header_style = NodeVisualStyle::default();
    header_style.width_fixed = true;

    let mut badge_style = NodeVisualStyle::default();
    badge_style.background = [1.0, 1.0, 1.0, 1.0];
    badge_style.padding = [4.0, pad_r, 4.0, pad_l];
    badge_style.width_auto = true;

    let mut text_style = NodeVisualStyle::default();
    text_style.color = [0.0, 0.0, 0.0, 1.0];
    text_style.font_family = font_family.into();
    text_style.font_size = font_size;
    text_style.font_weight = font_weight;
    text_style.letter_spacing = letter_spacing;
    text_style.no_wrap = true;
    text_style.v_center = true;
    text_style.width_auto = true;

    let mut cut_style = NodeVisualStyle::default();
    cut_style.background = [0.0, 0.0, 0.0, 1.0];
    cut_style.out_of_flow = true;
    cut_style.right_anchored = true;

    let mut fn_sig_style = NodeVisualStyle::default();
    fn_sig_style.color = [0.7, 0.7, 0.7, 1.0];
    fn_sig_style.font_family = font_family.into();
    fn_sig_style.font_size = 13.0;
    fn_sig_style.no_wrap = true;
    fn_sig_style.v_center = true;
    fn_sig_style.right_anchored = true;

    let manifest = make_manifest(vec![CompiledScreen {
        id: "confirm".into(),
        source_file: "screens.saki.html".into(),
        nodes: vec![CompiledNode {
            id: "modal_header".into(),
            tag: "div".into(),
            classes: vec!["modal-header".into()],
            rect: [360.0, 220.0, 560.0, 36.0],
            style: header_style,
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding::default(),
            children: vec![
                CompiledNode {
                    id: "modal_title_block".into(),
                    tag: "div".into(),
                    classes: vec!["modal-title-block".into()],
                    rect: [badge_x, badge_y, baked_badge_w, badge_h],
                    style: badge_style,
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![
                        CompiledNode {
                            id: "title_prefix".into(),
                            tag: "span".into(),
                            classes: vec![],
                            rect: [badge_x + pad_l, badge_y + 4.0, prefix_w, 20.0],
                            style: text_style.clone(),
                            static_text: Some("::".into()),
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding::default(),
                            children: vec![],
                        },
                        CompiledNode {
                            id: "title_val".into(),
                            tag: "span".into(),
                            classes: vec![],
                            rect: [
                                badge_x + pad_l + prefix_w + inner_gap,
                                badge_y + 4.0,
                                title4_w,
                                20.0,
                            ],
                            style: text_style.clone(),
                            static_text: Some("确认操作".into()),
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding {
                                bind: Some("confirm.title".into()),
                                ..Default::default()
                            },
                            children: vec![],
                        },
                        CompiledNode {
                            id: "modal_title_cut".into(),
                            tag: "div".into(),
                            classes: vec!["modal-title-cut".into()],
                            rect: [badge_x + baked_badge_w - cut_size, badge_y, cut_size, cut_size],
                            style: cut_style,
                            static_text: None,
                            image_src: None,
                            baked_skin: None,
                            binding: NodeBinding::default(),
                            children: vec![],
                        },
                    ],
                },
                CompiledNode {
                    id: "modal_fn_sig".into(),
                    tag: "span".into(),
                    classes: vec!["modal-fn-sig".into()],
                    rect: [fn_sig_x, badge_y + 4.0, 160.0, 20.0],
                    style: fn_sig_style,
                    static_text: Some("fn confirm() -> bool".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                },
            ],
        }],
    }]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;

    let find_white_badge = |cmds: &[UiDrawCommand]| -> [f32; 4] {
        cmds.iter()
            .find_map(|c| match c {
                UiDrawCommand::Quad { rect, color, .. }
                    if (rect[0] - badge_x).abs() < 1.0
                        && (rect[1] - badge_y).abs() < 1.0
                        && (rect[3] - badge_h).abs() < 1.0
                        && color[0] > 0.95
                        && color[1] > 0.95
                        && color[2] > 0.95 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("white modal-title-block quad must exist")
    };
    let find_corner_cut = |cmds: &[UiDrawCommand]| -> [f32; 4] {
        cmds.iter()
            .find_map(|c| match c {
                UiDrawCommand::Quad { rect, color, .. }
                    if (rect[1] - badge_y).abs() < 0.5
                        && (rect[2] - cut_size).abs() < 0.5
                        && (rect[3] - cut_size).abs() < 0.5
                        && color[0] < 0.05
                        && color[3] > 0.9 =>
                {
                    Some(*rect)
                }
                _ => None,
            })
            .expect("4x4 modal-title-cut corner dot must exist")
    };
    let max_title_glyph_right = |cmds: &[UiDrawCommand]| -> f32 {
        cmds.iter()
            .filter_map(|c| match c {
                UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
                _ => None,
            })
            .flatten()
            // 仅统计黑色标题标牌内字形（排除右侧灰色 fn confirm() -> bool）
            .filter(|g| g.color[0] < 0.1 && g.rect[0] < fn_sig_x)
            .map(|g| g.rect[0] + g.rect[2])
            .fold(0.0f32, f32::max)
    };

    // 1. 4 字原占位长度：白底盒保持原烘焙宽，角标贴紧右缘
    state.confirm = Some(saki_vm::ConfirmModal {
        title: "确认操作".into(),
        message: "确认继续？".into(),
        detail: String::new(),
        confirm_action: "ok".into(),
    });
    let f4 = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
    let badge4 = find_white_badge(&f4.draw_commands);
    let cut4 = find_corner_cut(&f4.draw_commands);
    assert!(
        (badge4[2] - baked_badge_w).abs() <= 4.0,
        "4 字原长不应异常撑宽: baked={baked_badge_w:.1}, actual={:.1}",
        badge4[2]
    );
    assert!(
        ((cut4[0] + cut4[2]) - (badge4[0] + badge4[2])).abs() <= 0.5,
        "4 字时角标应紧贴白底盒右缘"
    );

    // 2. 核心复现场景：动态绑定 6 字 "切换渲染后端"
    state.confirm.as_mut().unwrap().title = "切换渲染后端".into();
    let f6 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let badge6 = find_white_badge(&f6.draw_commands);
    let cut6 = find_corner_cut(&f6.draw_commands);
    let glyph6_max_x = max_title_glyph_right(&f6.draw_commands);
    assert!(
        badge6[2] > baked_badge_w + 20.0,
        "6 字标题必须触发白底标牌正向撑宽: baked={baked_badge_w:.1}, actual={:.1}",
        badge6[2]
    );
    assert!(
        glyph6_max_x <= badge6[0] + badge6[2] - 4.0,
        "「端」字等全部字形必须严密包在白底盒内: glyph_max_x={glyph6_max_x:.1}, badge_right={:.1}",
        badge6[0] + badge6[2]
    );
    assert!(
        ((cut6[0] + cut6[2]) - (badge6[0] + badge6[2])).abs() <= 0.5,
        "右上 4×4 角标必须同步右移贴紧撑宽后的白底盒右缘: cut_right={:.1}, badge_right={:.1}",
        cut6[0] + cut6[2],
        badge6[0] + badge6[2]
    );
    assert!(
        badge6[0] + badge6[2] <= fn_sig_x - 12.0 + 0.5,
        "撑宽后的白底盒绝不能撞上右侧 fn confirm() -> bool: badge_right={:.1}, fn_sig_x={fn_sig_x:.1}",
        badge6[0] + badge6[2]
    );

    // 3. 超长 24 字硬上限场景：撞停靠墙前留白 >= 12px，缩字至 >= 0.78× + 省略号截断 + 成对 PushClip/PopClip，零越界
    state.confirm.as_mut().unwrap().title =
        "切换渲染后端并且立即重新初始化全部图形渲染管线配置".into();
    let f24 = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let badge24 = find_white_badge(&f24.draw_commands);
    let cut24 = find_corner_cut(&f24.draw_commands);
    let badge24_right = badge24[0] + badge24[2];
    assert!(
        fn_sig_x - badge24_right >= 11.5,
        "超长标题白底盒必须停在右侧兄弟安全墙前（留白 >= 12px）: badge_right={badge24_right:.1}, fn_sig_x={fn_sig_x:.1}"
    );
    assert!(
        ((cut24[0] + cut24[2]) - badge24_right).abs() <= 0.5,
        "夹紧后右上角标仍应严格贴紧白底盒右缘: cut_right={:.1}, badge_right={badge24_right:.1}",
        cut24[0] + cut24[2]
    );
    let push_clips: Vec<[f32; 4]> = f24
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::PushClip(r) => Some(*r),
            _ => None,
        })
        .collect();
    let pop_cnt = f24
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PopClip))
        .count();
    assert_eq!(push_clips.len(), pop_cnt, "PushClip / PopClip 必须严格成对平衡");
    assert!(
        push_clips
            .iter()
            .any(|r| r[0] >= badge_x && (r[0] + r[2]) <= badge24_right + 0.5),
        "超长标题触发第二层防溢出时必须在白底盒内发射 PushClip，实际={push_clips:?}"
    );
    let glyph24_max_x = max_title_glyph_right(&f24.draw_commands);
    assert!(
        glyph24_max_x <= badge24_right - pad_r + 2.0,
        "经 0.78× 缩字与省略号截断后，所有字形右缘不得越出白底盒内容区: glyph_max_x={glyph24_max_x:.1}, limit={:.1}",
        badge24_right - pad_r
    );
}

#[test]
fn width_fixed_button_ellipsis_card_and_fixed_height_multiline_overflow_guards() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut fixed_btn_style = NodeVisualStyle::default();
    fixed_btn_style.background = [0.2, 0.2, 0.25, 1.0];
    fixed_btn_style.color = [1.0, 1.0, 1.0, 1.0];
    fixed_btn_style.font_family = "PingFang SC".into();
    fixed_btn_style.font_size = 16.0;
    fixed_btn_style.no_wrap = true;
    fixed_btn_style.v_center = true;
    fixed_btn_style.width_fixed = true;
    fixed_btn_style.padding = [0.0, 10.0, 0.0, 10.0];

    let mut ellipsis_style = fixed_btn_style.clone();
    ellipsis_style.text_ellipsis = true;
    ellipsis_style.padding = [0.0, 6.0, 0.0, 6.0];

    let mut fixed_para_style = NodeVisualStyle::default();
    fixed_para_style.color = [0.9, 0.9, 0.9, 1.0];
    fixed_para_style.font_family = "PingFang SC".into();
    fixed_para_style.font_size = 15.0;
    fixed_para_style.line_height = 20.0;
    fixed_para_style.width_fixed = true;
    fixed_para_style.height_fixed = true;

    let mut natural_para_style = fixed_para_style.clone();
    natural_para_style.height_fixed = false;

    let manifest = make_manifest(vec![CompiledScreen {
        id: "main_menu".into(),
        source_file: "screens.saki.html".into(),
        nodes: vec![
            CompiledNode {
                id: "fixed_btn".into(),
                tag: "button".into(),
                classes: vec!["hover-invert-sweep".into()],
                rect: [100.0, 100.0, 120.0, 36.0],
                style: fixed_btn_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("custom.btn_label".into()),
                    action: Some("start_game".into()),
                    widget: Some("button".into()),
                    ..Default::default()
                },
                children: vec![],
            },
            CompiledNode {
                id: "card_title_ellipsis".into(),
                tag: "div".into(),
                classes: vec![],
                rect: [100.0, 160.0, 110.0, 28.0],
                style: ellipsis_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("custom.card_title".into()),
                    ..Default::default()
                },
                children: vec![],
            },
            CompiledNode {
                id: "fixed_height_para".into(),
                tag: "p".into(),
                classes: vec![],
                rect: [100.0, 220.0, 180.0, 40.0],
                style: fixed_para_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("custom.long_para".into()),
                    ..Default::default()
                },
                children: vec![],
            },
            CompiledNode {
                id: "natural_para".into(),
                tag: "p".into(),
                classes: vec![],
                rect: [400.0, 220.0, 180.0, 40.0],
                style: natural_para_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("custom.long_para".into()),
                    ..Default::default()
                },
                children: vec![],
            },
        ],
    }]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;
    state.custom.insert(
        "btn_label".into(),
        "这是一个非常非常长的定宽按钮文案测试".into(),
    );
    state.custom.insert(
        "card_title".into(),
        "第一章超长存档卡片标题溢出截断测试".into(),
    );
    state.custom.insert(
        "long_para".into(),
        "这是一段故意写得很长的多行说明文字用于验证定高文本槽会在两行处截断并裁剪而自然段落不会被误裁。".into(),
    );

    let frame = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);

    // 1. 定宽按钮宽度严格保持 120px，不得撑破卡片布局
    let btn_quad = frame
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, .. }
                if (rect[0] - 100.0).abs() < 0.5 && (rect[1] - 100.0).abs() < 0.5 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("fixed button quad must exist");
    assert!(
        (btn_quad[2] - 120.0).abs() < 0.5,
        "width_fixed 按钮不得扩张宽度，实际={:.1}",
        btn_quad[2]
    );

    // 2. PushClip / PopClip 严格成对，且覆盖定宽按钮、ellipsis 卡片标题、定高多行段落，绝不误裁自然折行段落 (x=400)
    let push_clips: Vec<[f32; 4]> = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::PushClip(r) => Some(*r),
            _ => None,
        })
        .collect();
    let pop_cnt = frame
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PopClip))
        .count();
    assert_eq!(push_clips.len(), pop_cnt, "PushClip/PopClip 必须成对平衡");
    assert!(
        push_clips
            .iter()
            .any(|r| (r[1] - 100.0).abs() < 1.0 && r[0] >= 100.0 && r[0] + r[2] <= 220.5),
        "定宽按钮超宽文案必须包裹 PushClip，实际={push_clips:?}"
    );
    assert!(
        push_clips
            .iter()
            .any(|r| (r[1] - 160.0).abs() < 1.0 && r[0] >= 100.0 && r[0] + r[2] <= 210.5),
        "text_ellipsis 卡片标题必须包裹 PushClip，实际={push_clips:?}"
    );
    assert!(
        push_clips
            .iter()
            .any(|r| (r[0] - 100.0).abs() < 1.0 && (r[1] - 220.0).abs() < 1.0),
        "height_fixed 多行文本超限时必须截断并包裹 PushClip，实际={push_clips:?}"
    );
    assert!(
        !push_clips.iter().any(|r| (r[0] - 400.0).abs() < 1.0),
        "未设 height_fixed 与 overflow_hidden 的自然折行段落不得被误裁剪，实际={push_clips:?}"
    );

    // 3. 验证定高多行段落末行字形底部不超过容器底部，而自然折行段落正常向下展开超过 2 行
    let fixed_para_max_y = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
            _ => None,
        })
        .flatten()
        .filter(|g| g.rect[0] >= 95.0 && g.rect[0] < 320.0 && g.rect[1] >= 215.0)
        .map(|g| g.rect[1] + g.rect[3])
        .fold(0.0f32, f32::max);
    let natural_para_max_y = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
            _ => None,
        })
        .flatten()
        .filter(|g| g.rect[0] >= 395.0 && g.rect[1] >= 215.0)
        .map(|g| g.rect[1] + g.rect[3])
        .fold(0.0f32, f32::max);
    assert!(
        fixed_para_max_y <= 264.0,
        "height_fixed 2 行段落字形应控制在 2 行内: max_y={fixed_para_max_y:.1}"
    );
    assert!(
        natural_para_max_y > fixed_para_max_y + 15.0,
        "自然折行段落应完整展开多行不被截断: natural_max_y={natural_para_max_y:.1} vs fixed_max_y={fixed_para_max_y:.1}"
    );

    // 4. 悬停定宽按钮触发 hover-invert-sweep 时，反色层 PushClip 仍保持在按钮安全框内且 Push/Pop 平衡
    let mut cmds = Vec::new();
    ui.on_pointer_move(140.0, 118.0, &mut cmds);
    let f_hover = ui.build_frame(0.10, (1280, 720), &state, &custom, &mut renderer);
    let h_push = f_hover
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PushClip(_)))
        .count();
    let h_pop = f_hover
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PopClip))
        .count();
    assert_eq!(h_push, h_pop, "悬停反色层与防溢出裁剪叠加时 PushClip/PopClip 必须平衡");
}

#[test]
fn normal_container_overflow_hidden_clips_children_and_exempts_full_canvas() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut screen_style = NodeVisualStyle::default();
    screen_style.overflow_hidden = true;

    let mut box_style = NodeVisualStyle::default();
    box_style.overflow_hidden = true;
    box_style.background = [0.1, 0.1, 0.12, 1.0];

    let mut btn_style = NodeVisualStyle::default();
    btn_style.background = [0.4, 0.5, 0.9, 1.0];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "main_menu".into(),
        source_file: "screens.saki.html".into(),
        nodes: vec![CompiledNode {
            id: "full_screen_root".into(),
            tag: "section".into(),
            classes: vec!["saki-screen".into()],
            rect: [0.0, 0.0, 1280.0, 720.0],
            style: screen_style,
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding::default(),
            children: vec![CompiledNode {
                id: "clip_box".into(),
                tag: "div".into(),
                classes: vec![],
                rect: [100.0, 120.0, 200.0, 80.0],
                style: box_style,
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding::default(),
                children: vec![CompiledNode {
                    id: "overflow_btn".into(),
                    tag: "button".into(),
                    classes: vec![],
                    rect: [260.0, 140.0, 120.0, 32.0],
                    style: btn_style,
                    static_text: Some("OK".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        action: Some("start_game".into()),
                        widget: Some("button".into()),
                        ..Default::default()
                    },
                    children: vec![],
                }],
            }],
        }],
    }]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;

    let frame = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
    let push_clips: Vec<[f32; 4]> = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::PushClip(r) => Some(*r),
            _ => None,
        })
        .collect();
    let pop_cnt = frame
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::PopClip))
        .count();
    assert_eq!(push_clips.len(), pop_cnt, "PushClip / PopClip 必须成对平衡");
    assert!(
        push_clips
            .iter()
            .any(|r| (r[0] - 100.0).abs() < 0.5 && (r[1] - 120.0).abs() < 0.5 && (r[2] - 200.0).abs() < 0.5 && (r[3] - 80.0).abs() < 0.5),
        "普通 overflow_hidden 容器必须发射与容器边界一致的 PushClip，实际={push_clips:?}"
    );
    assert!(
        !push_clips
            .iter()
            .any(|r| (r[2] - 1280.0).abs() < 2.0 && (r[3] - 720.0).abs() < 2.0),
        "全屏 1280×720 底板容器不得触发 overflow_hidden 裁剪（保护 16:10 满铺底板），实际={push_clips:?}"
    );

    // 命中区同样受 overflow_hidden 裁剪：容器内部可点，容器外溢出部分不可点
    let mut cmds = Vec::new();
    assert!(
        ui.on_pointer_down(280.0, 156.0, &mut cmds),
        "容器边界内的按钮区域应可点击"
    );
    assert!(
        !ui.on_pointer_down(340.0, 156.0, &mut cmds),
        "超出 overflow_hidden 容器右缘的按钮部分不得响应点击"
    );
}

#[test]
fn styled_text_measure_ellipsize_and_tight_horizontal_flow_siblings_push_right() {
    // 1. 验证 measure_styled_text_width 真实计入 letter_spacing 且 ellipsize_styled_text_to_width 严格 <= max_w
    let mut te = TextEngine::new();
    let opts = crate::text::TextRenderOptions::plain();
    let w_ls0 = te.measure_styled_text_width("切换渲染后端", "PingFang SC", 16.0, 700, 0.0, [1.0, 1.0], opts);
    let w_ls3 = te.measure_styled_text_width("切换渲染后端", "PingFang SC", 16.0, 700, 3.0, [1.0, 1.0], opts);
    assert!(
        w_ls3 > w_ls0 + 10.0,
        "高字距测宽应显著大于 0 字距: w_ls0={w_ls0:.1}, w_ls3={w_ls3:.1}"
    );
    let max_w = 72.0f32;
    let clipped = crate::geom::ellipsize_styled_text_to_width(
        &mut te,
        "切换渲染后端并且重启图形管线",
        "PingFang SC",
        16.0,
        700,
        2.0,
        max_w,
        [1.0, 1.0],
    );
    assert!(clipped.ends_with('…'), "截断结果应以省略号结尾: {clipped}");
    let clipped_w = te.measure_styled_text_width(&clipped, "PingFang SC", 16.0, 700, 2.0, [1.0, 1.0], opts);
    assert!(
        clipped_w <= max_w + 0.05,
        "ellipsize_styled_text_to_width 必须严格保证宽度 <= max_w: clipped_w={clipped_w:.2}, max_w={max_w:.2}"
    );

    // 2. 验证同排紧密流式兄弟（如标签组）在左侧标签动态撑宽时向右顺推，且不越出父容器右缘
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    let mut row_style = NodeVisualStyle::default();
    row_style.width_fixed = true;

    let mut tag_style = NodeVisualStyle::default();
    tag_style.background = [0.2, 0.6, 0.9, 1.0];
    tag_style.color = [1.0, 1.0, 1.0, 1.0];
    tag_style.font_family = "PingFang SC".into();
    tag_style.font_size = 14.0;
    tag_style.no_wrap = true;
    tag_style.v_center = true;
    tag_style.padding = [2.0, 8.0, 2.0, 8.0];
    tag_style.width_auto = true;

    let mut tag2_style = tag_style.clone();
    tag2_style.background = [0.9, 0.4, 0.2, 1.0];

    let manifest = make_manifest(vec![CompiledScreen {
        id: "main_menu".into(),
        source_file: "screens.saki.html".into(),
        nodes: vec![CompiledNode {
            id: "spec_tags_row".into(),
            tag: "div".into(),
            classes: vec!["s1-spec-tags".into()],
            rect: [100.0, 300.0, 400.0, 32.0],
            style: row_style,
            static_text: None,
            image_src: None,
            baked_skin: None,
            binding: NodeBinding::default(),
            children: vec![
                CompiledNode {
                    id: "tag_1".into(),
                    tag: "span".into(),
                    classes: vec![],
                    rect: [100.0, 304.0, 52.0, 24.0],
                    style: tag_style,
                    static_text: Some("短标".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        bind: Some("custom.tag1".into()),
                        ..Default::default()
                    },
                    children: vec![],
                },
                CompiledNode {
                    id: "tag_2".into(),
                    tag: "span".into(),
                    classes: vec![],
                    rect: [160.0, 304.0, 64.0, 24.0],
                    style: tag2_style,
                    static_text: Some("右侧标签".into()),
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding::default(),
                    children: vec![],
                },
            ],
        }],
    }]);

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::MainMenu;
    state.custom.insert("tag1".into(), "动态撑宽长标签测试".into());

    let frame = ui.build_frame(0.30, (1280, 720), &state, &custom, &mut renderer);
    let tag1_quad = frame
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[1] - 304.0).abs() < 0.5 && color[2] > 0.8 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("tag1 quad");
    let tag2_quad = frame
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[1] - 304.0).abs() < 0.5 && color[0] > 0.8 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("tag2 quad");
    assert!(
        tag1_quad[2] > 100.0,
        "tag1 应按动态长文案正向撑宽: width={:.1}",
        tag1_quad[2]
    );
    let expected_shift = tag1_quad[2] - 52.0;
    assert!(
        (tag2_quad[0] - (160.0 + expected_shift)).abs() <= 1.0,
        "同排紧密兄弟 tag2 应顺滑向右推移 delta={expected_shift:.1}: tag2_x={:.1}",
        tag2_quad[0]
    );
    assert!(
        tag2_quad[0] + tag2_quad[2] <= 500.5,
        "推移后的 tag2 不得越出父容器右缘 500px: right={:.1}",
        tag2_quad[0] + tag2_quad[2]
    );
}

#[test]
fn ui_loader_and_pixel_ui_resolve_assets_case_and_web_overlay_consistently() {
    use saki_assets::{AssetError, AssetStore, ProjectConfig};

    struct SimpleMemStore(HashMap<String, Vec<u8>>);
    impl AssetStore for SimpleMemStore {
        fn exists(&self, path: &str) -> bool {
            self.0.contains_key(path)
        }
        fn read_bytes(&self, path: &str) -> saki_assets::Result<Vec<u8>> {
            self.0
                .get(path)
                .cloned()
                .ok_or_else(|| AssetError::NotFound(path.to_string()))
        }
        fn list_files(&self) -> Vec<String> {
            self.0.keys().cloned().collect()
        }
    }

    let mut png_bytes = Vec::new();
    let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([60, 140, 240, 255]));
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();

    // 1. Store 模式下 NativeUiRuntime::load_from_store 识别 Assets/web_overlay/、assets/web_overlay/ 与 thumb:// 逻辑资产
    let manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "test".into(),
        baked_with_chrome: false,
        fonts: Vec::new(),
        screens: Vec::new(),
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let mut store_map = HashMap::new();
    store_map.insert("ui_baked/ui_manifest.json".to_string(), manifest_bytes);
    store_map.insert("Assets/web_overlay/images/star.png".to_string(), png_bytes.clone());
    store_map.insert("assets/web_overlay/gui/btn.png".to_string(), png_bytes.clone());
    store_map.insert("Assets/cg/thumb_probe.png".to_string(), png_bytes.clone());
    let store: Arc<dyn AssetStore> = Arc::new(SimpleMemStore(store_map));

    let mut rt = NativeUiRuntime::load_from_store(store.as_ref(), "ui_baked").unwrap();
    rt.attach_asset_store(Arc::clone(&store));

    assert_eq!(
        rt.find_optional_asset("images/star.png"),
        Some(TextureKey::asset("Assets/web_overlay/images/star.png"))
    );
    assert_eq!(
        rt.resolve_image_key("gui/btn.png"),
        Some(TextureKey::asset("assets/web_overlay/gui/btn.png"))
    );
    let thumb_key = rt
        .resolve_image_key("thumb://cg/thumb_probe.png")
        .expect("thumb:// 逻辑资产应成功解析");
    assert_eq!(
        thumb_key,
        saki_renderer::asset_thumbnail_key("Assets/cg/thumb_probe.png", 128)
    );
    let mut renderer = SakiRenderer::new(
        saki_vm::GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init renderer");
    rt.ensure_resolved_texture(&thumb_key, &mut renderer);
    assert!(
        renderer.has_texture(&thumb_key),
        "ensure_resolved_texture 应能同步预加载逻辑资产缩略图"
    );

    // 2. 磁盘模式下 NativeUiRuntime::load 识别 Assets/fonts/ 与 Assets/web_overlay/
    let dir = std::env::temp_dir().join("saki_ui_native_loader_assets_consistency_test");
    let _ = fs::remove_dir_all(&dir);
    let baked = dir.join("ui_baked");
    fs::create_dir_all(&baked).unwrap();
    fs::create_dir_all(dir.join("Assets/web_overlay/images")).unwrap();
    fs::create_dir_all(dir.join("Assets/fonts")).unwrap();
    fs::write(
        baked.join("ui_manifest.json"),
        serde_json::to_vec(&UiManifest {
            version: 1,
            canvas: [1280, 720],
            source_hash: "disk".into(),
            baked_with_chrome: false,
            fonts: vec![saki_ui_compiler::FontAsset {
                family: "DiskTestFont".into(),
                path: "custom_disk.ttf".into(),
            }],
            screens: Vec::new(),
        })
        .unwrap(),
    )
    .unwrap();
    let web_overlay_img = dir.join("Assets/web_overlay/images/range_star_thumb.png");
    fs::write(&web_overlay_img, &png_bytes).unwrap();
    let disk_font = dir.join("Assets/fonts/custom_disk.ttf");
    fs::write(&disk_font, b"dummy").unwrap();

    let disk_rt = NativeUiRuntime::load(baked.clone(), vec![dir.clone()]).unwrap();
    assert_eq!(
        disk_rt.find_optional_asset("images/range_star_thumb.png"),
        Some(TextureKey::FilePath(
            web_overlay_img.to_string_lossy().into_owned()
        ))
    );
    assert!(
        disk_rt.text.has_registered_font_alias("DiskTestFont"),
        "磁盘模式应从 Assets/fonts/ 解析并登记字体"
    );

    // 3. PixelUiRuntime::resolve_tex 覆盖 assets/web_overlay/ 并规范化 TextureKey::Asset
    let mut pixel_rt = crate::pixel_ui::PixelUiRuntime::new(
        Vec::new(),
        Some(Arc::clone(&store)),
        dir.clone(),
        Arc::new(ProjectConfig::default()),
    );
    assert_eq!(
        pixel_rt.resolve_tex("./gui\\btn.png"),
        TextureKey::asset("assets/web_overlay/gui/btn.png")
    );
    assert_eq!(
        pixel_rt.resolve_tex("./gui\\missing_icon.png"),
        TextureKey::asset("Assets/gui/missing_icon.png")
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn legacy_speaker_badge_in_tight_wrapper_expands_without_ellipsis() {
    // 回归测试：旧版 v1 清单（无 width_auto / width_fixed / out_of_flow 标记，属于 LegacyUnknown）中，
    // 外层 `.dlg-speaker-wrap` 与内层 `.dlg-speaker` 均按 2 字占位文本烘焙成 60.6px 窄盒。
    // 当角色名变为 3 字及以上（如 "陈雏莺"）时，名牌及包裹盒必须正常扩张，不得被父盒 avail_h_bounds
    // 反向夹死在 60.6px 而截断成 "陈…"；同时新清单显式 width_fixed 名牌仍须遵守固定宽度。
    let mut speaker_style = NodeVisualStyle::default();
    speaker_style.background = [0.0, 0.0, 0.0, 1.0];
    speaker_style.color = [1.0, 1.0, 1.0, 1.0];
    speaker_style.font_size = 23.0;
    speaker_style.letter_spacing = 0.3;
    speaker_style.padding = [2.0, 7.0, 2.0, 7.0];
    speaker_style.no_wrap = true;

    let legacy_manifest = UiManifest {
        version: 1,
        canvas: [1280, 720],
        source_hash: "legacy_speaker_test".into(),
        baked_with_chrome: true,
        fonts: Vec::new(),
        screens: vec![CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "dlg_root".into(),
                tag: "div".into(),
                classes: vec!["dlg-screen".into()],
                rect: [0.0, 0.0, 1280.0, 720.0],
                style: NodeVisualStyle::default(),
                static_text: None,
                image_src: None,
                baked_skin: None,
                binding: NodeBinding::default(),
                children: vec![CompiledNode {
                    id: "speaker_wrap".into(),
                    tag: "div".into(),
                    classes: vec!["dlg-speaker-wrap".into()],
                    rect: [228.27, 526.69, 60.6, 29.3],
                    style: NodeVisualStyle::default(),
                    static_text: None,
                    image_src: None,
                    baked_skin: None,
                    binding: NodeBinding {
                        visible: Some("dialogue.has_speaker".into()),
                        ..Default::default()
                    },
                    children: vec![CompiledNode {
                        id: "speaker_badge".into(),
                        tag: "span".into(),
                        classes: vec!["dlg-speaker".into()],
                        rect: [228.27, 526.69, 60.6, 29.3],
                        style: speaker_style.clone(),
                        static_text: Some("夏悠".into()),
                        image_src: None,
                        baked_skin: None,
                        binding: NodeBinding {
                            bind: Some("dialogue.speaker".into()),
                            ..Default::default()
                        },
                        children: Vec::new(),
                    }],
                }],
            }],
        }],
    };

    let mut ui = NativeUiRuntime::from_parts(
        legacy_manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.dialogue.visible = true;
    state.dialogue.speaker = "陈雏莺".into();
    state.dialogue.speaker_id = "ccy".into();
    state.dialogue.text = "嘿嘿...三秒之后见咯...".into();
    state.settings.speaker_animation = false;

    let mut renderer = SakiRenderer::new(
        saki_vm::GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init renderer");
    let frame = ui.build_frame(0.5, (1280, 720), &state, &custom, &mut renderer);

    let badge_quad = frame
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - 228.27).abs() < 1.0
                    && (rect[1] - 526.69).abs() < 1.0
                    && color[3] > 0.9 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("legacy speaker badge quad must be rendered");
    assert!(
        badge_quad[2] > 76.0,
        "旧清单 3 字说话人名牌必须从 60.6px 正常扩张以容纳全名，实际宽={:.1}",
        badge_quad[2]
    );

    let badge_glyphs: Vec<_> = frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.as_slice()),
            _ => None,
        })
        .flatten()
        .filter(|g| g.rect[1] >= 520.0 && g.rect[1] <= 565.0)
        .collect();
    assert_eq!(
        badge_glyphs.len(),
        3,
        "「陈雏莺」3 个字形必须全部完整渲染，不得被截断成「陈…」，实际字形数={}",
        badge_glyphs.len()
    );
    let max_glyph_right = badge_glyphs
        .iter()
        .map(|g| g.rect[0] + g.rect[2])
        .fold(0.0f32, f32::max);
    assert!(
        max_glyph_right <= badge_quad[0] + badge_quad[2],
        "全部名牌字形必须完整落在扩张后的黑底名牌内: max_glyph_right={max_glyph_right:.1}, badge_right={:.1}",
        badge_quad[0] + badge_quad[2]
    );
    let has_overflow_clip = frame.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::PushClip(r) if (r[1] - 526.69).abs() < 2.0
        )
    });
    assert!(
        !has_overflow_clip,
        "正常扩张后的旧清单名牌不得触发防溢出缩字/省略号裁剪"
    );

    // 显式 width_fixed=true 的定宽名牌仍须遵守固定宽度，不被动态扩宽破坏
    let mut fixed_style = speaker_style;
    fixed_style.width_fixed = true;
    let fixed_manifest = UiManifest {
        version: saki_ui_compiler::UI_MANIFEST_CURRENT_VERSION,
        canvas: [1280, 720],
        source_hash: "fixed_speaker_test".into(),
        baked_with_chrome: true,
        fonts: Vec::new(),
        screens: vec![CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "speaker_fixed".into(),
                tag: "span".into(),
                classes: vec!["dlg-speaker".into()],
                rect: [228.27, 526.69, 60.6, 29.3],
                style: fixed_style,
                static_text: Some("夏悠".into()),
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("dialogue.speaker".into()),
                    ..Default::default()
                },
                children: Vec::new(),
            }],
        }],
    };
    let mut fixed_ui = NativeUiRuntime::from_parts(
        fixed_manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let fixed_frame = fixed_ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let fixed_quad = fixed_frame
        .draw_commands
        .iter()
        .find_map(|c| match c {
            UiDrawCommand::Quad { rect, color, .. }
                if (rect[0] - 228.27).abs() < 1.0
                    && (rect[1] - 526.69).abs() < 1.0
                    && color[3] > 0.9 =>
            {
                Some(*rect)
            }
            _ => None,
        })
        .expect("fixed speaker badge quad must be rendered");
    assert!(
        (fixed_quad[2] - 60.6).abs() < 0.5,
        "显式 width_fixed 名牌不得扩张宽度，实际宽={:.1}",
        fixed_quad[2]
    );
}

#[test]
fn ending_credits_cuts_mode_renders_inverted_title_and_flicker_blur_sequence() {
    let manifest = UiManifest {
        version: saki_ui_compiler::UI_MANIFEST_CURRENT_VERSION,
        canvas: [1280, 720],
        source_hash: "ending_credits_cuts_test".into(),
        baked_with_chrome: true,
        fonts: Vec::new(),
        screens: Vec::new(),
    };
    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .unwrap();
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = false;
    state.settings.script_language = "zhs".into();
    state.custom.insert(
        "canvas.builtin.ending_credits.style".into(),
        "cuts".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.title_image".into(),
        "gui/title_chs.png".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.title_invert".into(),
        "true".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.cgs".into(),
        "cg1|cg2|cg3".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.cut1".into(),
        "role@186,232,0.34::美术|name@560,404,0.28::测试人员".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.cut2".into(),
        "head@120,120,0.40::配音|role@120,220,0.30::夏悠|name@224,204,0.32::软糖".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.cut3".into(),
        "blank".into(),
    );
    let custom = CustomUiData::default();

    let run_at = |ui: &mut NativeUiRuntime,
                  state: &mut UiState,
                  renderer: &mut SakiRenderer,
                  p: f32| {
        state.script_canvas = Some(saki_vm::ScriptCanvasView {
            id: "builtin.ending_credits".into(),
            elapsed: p * 94.0,
            duration: 94.0,
            progress: p,
        });
        ui.build_frame(0.016, (1280, 720), state, &custom, renderer)
    };

    // 1. Phase 1 稳态：发射精确反色 FilteredQuad (contrast == -1.0) + 真实标题图，无多余文字
    let f_title = run_at(&mut ui, &mut state, &mut renderer, 0.08);
    let has_inv_title = f_title.draw_commands.iter().any(|c| {
        matches!(
            c,
            UiDrawCommand::FilteredQuad {
                contrast,
                texture: Some(TextureKey::Asset(p)),
                color,
                ..
            } if (*contrast + 1.0).abs() < 1e-3 && p == "gui/title_chs.png" && color[3] > 0.8
        )
    });
    assert!(has_inv_title, "Phase 1 必须通过 FilteredQuad 反色绘制标题图");
    let title_glyphs = f_title
        .draw_commands
        .iter()
        .filter(|c| matches!(c, UiDrawCommand::GlyphRun { .. }))
        .count();
    assert_eq!(title_glyphs, 0, "有标题图时 Phase 1 不得绘制多余装饰文字");

    // 2. Cut 1 入场中段（step = 0.825 / 3 = 0.275，local_t = 0.14 => p = 0.135 + 0.275 * 0.14）
    let p_enter = 0.135 + 0.275 * 0.14;
    let f_enter = run_at(&mut ui, &mut state, &mut renderer, p_enter);
    assert!(
        f_enter
            .draw_commands
            .iter()
            .any(|c| matches!(c, UiDrawCommand::Vignette { .. })),
        "Phase 2 必须绘制 M3 径向暗角 Vignette"
    );
    let enter_blurred = f_enter.draw_commands.iter().any(|c| {
        if let UiDrawCommand::GlyphRun { glyphs } = c {
            glyphs.iter().any(|g| g.blur > 0.2)
        } else {
            false
        }
    });
    assert!(enter_blurred, "Cut 1 入场中段应出现原生高斯模糊聚焦字形");

    // 3. Cut 1 稳态（local_t = 0.50）：全部字符清晰无模糊
    let p_hold = 0.135 + 0.275 * 0.50;
    let f_hold = run_at(&mut ui, &mut state, &mut renderer, p_hold);
    let hold_glyph_cnt: usize = f_hold
        .draw_commands
        .iter()
        .map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs.len(),
            _ => 0,
        })
        .sum();
    let hold_blurred = f_hold.draw_commands.iter().any(|c| {
        if let UiDrawCommand::GlyphRun { glyphs } = c {
            glyphs.iter().any(|g| g.blur > 0.05)
        } else {
            false
        }
    });
    assert!(hold_glyph_cnt >= 6, "Cut 1 稳态应完整点亮全部字符");
    assert!(!hold_blurred, "Cut 1 稳态字符应完全聚焦清晰（blur=0）");

    // 4. Cut 1 离场末段（local_t = 0.97）：全部字符已熄灭清零
    let p_out = 0.135 + 0.275 * 0.97;
    let f_out = run_at(&mut ui, &mut state, &mut renderer, p_out);
    let out_glyph_cnt: usize = f_out
        .draw_commands
        .iter()
        .map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(out_glyph_cnt, 0, "Cut 1 离场末段全部字符应已熄灭");

    // 5. Cut 3 (blank)：纯净留白，零文字
    let p_blank = 0.135 + 0.275 * 2.5;
    let f_blank = run_at(&mut ui, &mut state, &mut renderer, p_blank);
    let blank_glyph_cnt: usize = f_blank
        .draw_commands
        .iter()
        .map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(blank_glyph_cnt, 0, "blank 留白幕不得输出任何文字");

    // 6. 切换英文 (en)：验证 title_image.en + 长英文串 cut1.en 的稳态完整聚焦与离场彻底熄灭
    state.settings.script_language = "en".into();
    state.custom.insert(
        "canvas.builtin.ending_credits.title_image.en".into(),
        "gui/title_en.png".into(),
    );
    state.custom.insert(
        "canvas.builtin.ending_credits.cut1.en".into(),
        "role@740,158,0.06::Script / Program / Direction|name@740,212,0.22::irigaS".into(),
    );
    let f_en_title = run_at(&mut ui, &mut state, &mut renderer, 0.08);
    assert!(
        f_en_title.draw_commands.iter().any(|c| matches!(
            c,
            UiDrawCommand::FilteredQuad {
                texture: Some(TextureKey::Asset(p)),
                ..
            } if p == "gui/title_en.png"
        )),
        "英文环境下 Phase 1 应切换至 title_image.en"
    );
    let f_en_hold = run_at(&mut ui, &mut state, &mut renderer, p_hold);
    let en_hold_glyphs: usize = f_en_hold
        .draw_commands
        .iter()
        .map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs.len(),
            _ => 0,
        })
        .sum();
    let en_hold_blurred = f_en_hold.draw_commands.iter().any(|c| {
        if let UiDrawCommand::GlyphRun { glyphs } = c {
            glyphs.iter().any(|g| g.blur > 0.05)
        } else {
            false
        }
    });
    assert!(
        en_hold_glyphs >= 28,
        "英文长串 Cut 1 稳态应完整点亮全部非空字符，实得 {en_hold_glyphs}"
    );
    assert!(!en_hold_blurred, "英文长串 Cut 1 稳态字符应已完全聚焦清晰");
    let p_en_out = 0.135 + 0.275 * 0.99;
    let f_en_out = run_at(&mut ui, &mut state, &mut renderer, p_en_out);
    let en_out_glyphs: usize = f_en_out
        .draw_commands
        .iter()
        .map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => glyphs.len(),
            _ => 0,
        })
        .sum();
    assert_eq!(en_out_glyphs, 0, "英文长串 Cut 1 离场末段应已彻底熄灭");
}

#[test]
fn long_dialogue_wraps_into_multiple_lines_without_shrinking_even_on_legacy_v2_manifest() {
    let mut renderer = SakiRenderer::new(
        GraphicsBackendChoice::Auto,
        wgpu::TextureFormat::Rgba8Unorm,
    )
    .expect("init wgpu renderer");

    // 复现历史 v2 烘焙清单：.dlg-text 占位仅 1 行（rect.h == line_height == 38），
    // 被旧烘焙器误标 v_center = true，且 height_fixed = false、width_fixed = true、no_wrap = false。
    let mut dlg_style = NodeVisualStyle::default();
    dlg_style.color = [0.95, 0.95, 0.95, 1.0];
    dlg_style.font_family = "PingFang SC".into();
    dlg_style.font_size = 22.0;
    dlg_style.line_height = 38.0;
    dlg_style.letter_spacing = 0.6;
    dlg_style.v_center = true;
    dlg_style.width_fixed = true;
    dlg_style.height_fixed = false;
    dlg_style.no_wrap = false;

    let mut msg_style = NodeVisualStyle::default();
    msg_style.color = [1.0, 1.0, 1.0, 1.0];
    msg_style.font_family = "PingFang SC".into();
    msg_style.font_size = 16.0;
    msg_style.line_height = 26.0;
    msg_style.v_center = true;
    msg_style.width_fixed = true;
    msg_style.height_fixed = false;
    msg_style.no_wrap = false;

    let mut manifest = make_manifest(vec![
        CompiledScreen {
            id: "dialogue".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "dlg_text".into(),
                tag: "span".into(),
                classes: vec!["dlg-text".into(), "inline-block-cursor".into()],
                rect: [156.0, 546.0, 796.0, 38.0],
                style: dlg_style,
                static_text: Some("晚风冰凉地打在身上......".into()),
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("dialogue.text".into()),
                    widget: Some("typewriter".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        },
        CompiledScreen {
            id: "confirm".into(),
            source_file: "screens.saki.html".into(),
            nodes: vec![CompiledNode {
                id: "modal_msg".into(),
                tag: "p".into(),
                classes: vec!["modal-message".into()],
                rect: [420.0, 300.0, 320.0, 26.0],
                style: msg_style,
                static_text: Some("确定要执行此操作吗？".into()),
                image_src: None,
                baked_skin: None,
                binding: NodeBinding {
                    bind: Some("confirm.message".into()),
                    ..Default::default()
                },
                children: vec![],
            }],
        },
    ]);
    // 明确模拟旧版 v2 + Chrome 烘焙清单
    manifest.version = 2;
    manifest.baked_with_chrome = true;

    let mut ui = NativeUiRuntime::from_parts(
        manifest,
        PathBuf::new(),
        vec![],
        TextEngine::new(),
        None,
        HashSet::new(),
        None,
    );
    let custom = CustomUiData::default();

    // 1. 先测短对话（1 行）的典型字形高度作基准
    let mut state = UiState::default();
    state.screen = ActiveScreen::Dialogue;
    state.in_game = true;
    state.dialogue.visible = true;
    state.dialogue.typewriter_done = true;
    state.dialogue.text = "晚风冰凉地打在身上。".into();
    state.dialogue.visible_chars = state.dialogue.text.chars().count();
    let short_frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let short_glyphs: Vec<&saki_renderer::GlyphQuad> = short_frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.iter()),
            _ => None,
        })
        .flatten()
        .collect();
    let short_max_h = short_glyphs
        .iter()
        .map(|g| g.rect[3])
        .fold(0.0f32, f32::max);
    assert!(short_max_h > 10.0, "基准短对话应产出可见字形");

    // 2. 长对话（远超 796px 宽度，约 75 个汉字，应当自然折成 3 行，且字号不变小、无单行裁剪）
    state.dialogue.text = "如果世界本身是一段被引入的模块，那么站在深夜的月亮底下、听着远处街道风声与旧电脑硬盘嗡鸣声的我们，究竟是谁写下的初始值，又会在什么时候被系统重新加载呢？".into();
    state.dialogue.visible_chars = state.dialogue.text.chars().count();
    let long_frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let has_clip = long_frame
        .draw_commands
        .iter()
        .any(|c| matches!(c, UiDrawCommand::PushClip(_)));
    assert!(!has_clip, "自然折行的长对话不得触发单行溢出 PushClip 裁剪");

    let long_glyphs: Vec<&saki_renderer::GlyphQuad> = long_frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.iter()),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(
        long_glyphs.len() >= 60,
        "长对话不应被省略号截断，实得字形数={}",
        long_glyphs.len()
    );
    let min_y = long_glyphs
        .iter()
        .map(|g| g.rect[1])
        .fold(f32::INFINITY, f32::min);
    let max_y = long_glyphs
        .iter()
        .map(|g| g.rect[1])
        .fold(f32::NEG_INFINITY, f32::max);
    let max_x = long_glyphs
        .iter()
        .map(|g| g.rect[0] + g.rect[2])
        .fold(f32::NEG_INFINITY, f32::max);
    let long_max_h = long_glyphs
        .iter()
        .map(|g| g.rect[3])
        .fold(0.0f32, f32::max);

    assert!(
        max_y - min_y >= 55.0,
        "长对话应自动折成至少 3 行（行高 38px），实际 Y 跨度={:.1} (min_y={min_y:.1}, max_y={max_y:.1})",
        max_y - min_y
    );
    assert!(
        min_y >= 542.0,
        "长对话顶行不得因 v_center 上飘出对话框顶部，实际 min_y={min_y:.1}"
    );
    assert!(
        max_x <= 156.0 + 796.0 + 4.0,
        "长对话折行后右缘不得超出文本框宽度，实际 max_x={max_x:.1}"
    );
    assert!(
        (long_max_h - short_max_h).abs() <= 1.5,
        "长对话不得缩小字号：short_max_h={short_max_h:.1}, long_max_h={long_max_h:.1}"
    );

    // 3. 验证历史 v2 清单里未定高、定宽、可换行的普通动态段落（如 confirm.message）同样自动折行不缩字
    state.dialogue.visible = false;
    state.confirm = Some(saki_vm::ConfirmModal {
        title: "确认".into(),
        message: "确定要覆盖当前存档槽位吗？该操作将永久替换此槽位中原本保存的章节进度与截图记录。".into(),
        detail: String::new(),
        confirm_action: "confirm_ok".into(),
    });
    let confirm_frame = ui.build_frame(0.016, (1280, 720), &state, &custom, &mut renderer);
    let msg_glyphs: Vec<&saki_renderer::GlyphQuad> = confirm_frame
        .draw_commands
        .iter()
        .filter_map(|c| match c {
            UiDrawCommand::GlyphRun { glyphs } => Some(glyphs.iter()),
            _ => None,
        })
        .flatten()
        .collect();
    let msg_min_y = msg_glyphs
        .iter()
        .map(|g| g.rect[1])
        .fold(f32::INFINITY, f32::min);
    let msg_max_y = msg_glyphs
        .iter()
        .map(|g| g.rect[1])
        .fold(f32::NEG_INFINITY, f32::max);
    assert!(
        msg_max_y - msg_min_y >= 20.0,
        "confirm.message 超宽时应自动折成多行，实际 Y 跨度={:.1}",
        msg_max_y - msg_min_y
    );
}
