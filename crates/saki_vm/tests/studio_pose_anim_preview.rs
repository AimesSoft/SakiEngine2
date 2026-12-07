use std::sync::Arc;

use saki_assets::{AssetStore, MemoryAssetStore, MemorySaveStorage, SaveStorage};
use saki_audio::AudioEngine;
use saki_script::ast::{SksAnimKeyframe, SksAnimationDecl, SksPoseDecl};
use saki_vm::{GameVm, PoseCatalogInfo, StageCharacterMetrics, UiCommand};

#[test]
fn studio_pose_catalog_preview_animation_draft_and_stage_metrics() {
    let mut store = MemoryAssetStore::new();
    let mut png_bytes = Vec::new();
    {
        let img = image::RgbaImage::new(400, 800);
        let mut cursor = std::io::Cursor::new(&mut png_bytes);
        img.write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode test png");
    }
    store
        .insert_bytes("Assets/images/characters/hero-pose1.png", png_bytes)
        .unwrap();
    store
        .insert_bytes(
            "GameScript/configs/characters.sks",
            b"hero : \"Hero\" : hero at default_pose\n".to_vec(),
        )
        .unwrap();
    store
        .insert_bytes(
            "GameScript/configs/poses.sks",
            concat!(
                "pose10: scale=1.25 xcenter=0.3 ycenter=0.7 anchor=bottomCenter\n",
                "pose2: scale=1.6 xcenter=0.5 ycenter=0.8 anchor=center\n",
                "default_pose: scale=0 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n",
            )
            .as_bytes()
            .to_vec(),
        )
        .unwrap();
    store
        .insert_bytes(
            "GameScript/labels/start.sks",
            b"label start\n\"Ready\"\n".to_vec(),
        )
        .unwrap();

    let assets: Arc<dyn AssetStore> = Arc::new(store);
    let saves: Box<dyn SaveStorage> = Box::new(MemorySaveStorage::default());
    let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new_software(48_000))
        .expect("init vm");
    vm.dispatch(UiCommand::StartGame, None);

    // 1. list_catalog_poses: 自然排序与摘要文案
    let poses: Vec<PoseCatalogInfo> = vm.list_catalog_poses();
    let ids: Vec<&str> = poses.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec!["default_pose", "pose2", "pose10"]);
    assert_eq!(poses[0].summary, "自适应 · (0.50, 1.00) · bottomCenter");
    assert_eq!(poses[1].summary, "1.6x · (0.50, 0.80) · center");
    assert_eq!(poses[2].summary, "1.25x · (0.30, 0.70) · bottomCenter");

    // 2. 空舞台触发 dev_preview_pose：自动临时上场，退出预览时移除
    assert!(vm.dev_preview_pose(None, "nonexistent", false).is_err());
    let (spawned_tag, spawned_new) = vm
        .dev_preview_pose(None, "pose2", false)
        .expect("preview pose2");
    assert_eq!(spawned_tag, "hero");
    assert!(spawned_new);
    let metrics_auto_spawn: StageCharacterMetrics = vm
        .dev_get_character_stage_metrics(Some("hero"), None)
        .expect("metrics after spawn");
    assert_eq!(metrics_auto_spawn.tag, "hero");
    assert_eq!(metrics_auto_spawn.canvas_size, [1280.0, 720.0]);
    assert!((metrics_auto_spawn.current_scale - 1.6).abs() < 1e-4);
    vm.dev_restore_pose_preview(&spawned_tag, spawned_new);
    assert!(
        vm.dev_get_character_stage_metrics(Some("hero"), None).is_none(),
        "临时上场立绘在 remove_spawned=true 后应被移除"
    );

    // 3. 已在场角色：平滑预览（0.25s PoseTween + tick_scene_animations_only）与无损还原
    vm.dev_set_character("hero", &[], Some("default_pose"), Some("none"));
    let orig_base = vm
        .scene
        .layers
        .get("master")
        .and_then(|v| v.iter().find(|o| o.tag == "hero"))
        .and_then(|o| o.base_transform.clone())
        .expect("hero base_transform");

    let zoom_pose = SksPoseDecl {
        id: "draft_zoom".into(),
        scale: 1.5,
        xcenter: 0.5,
        ycenter: 0.8,
        anchor: "center".into(),
    };
    let (tag, spawned) = vm
        .dev_preview_pose_decl(Some("hero"), &zoom_pose, true)
        .expect("smooth pose preview");
    assert_eq!(tag, "hero");
    assert!(!spawned);
    assert!(
        vm.scene.has_active_atl(),
        "smooth=true 挂上 pose_tween 后 has_active_atl 应为 true"
    );
    // 推进 0.10s：仍在平滑过渡中
    assert!(vm.tick_scene_animations_only(0.10));
    // 再推进 0.10s（累计 0.20s < 0.25s）：仍在平滑过渡中
    assert!(vm.tick_scene_animations_only(0.10));
    // 再推进 0.10s（累计 0.30s >= 0.25s）：过渡完成并精确落位
    assert!(!vm.tick_scene_animations_only(0.10));

    // 校验与 saki_renderer 一致的几何包围盒（源图 400x800，画布 1280x720，scale=1.5，center @ (0.5, 0.8)）
    // draw_h = 720 * 1.5 = 1080, draw_w = 400 * (1080 / 800) = 540
    // anchor_pos = [640, 576], draw_rect = [370, 36, 540, 1080]
    let m = vm
        .dev_get_character_stage_metrics(Some("hero"), None)
        .expect("metrics after zoom_pose");
    assert!((m.anchor_pos[0] - 640.0).abs() < 1e-3);
    assert!((m.anchor_pos[1] - 576.0).abs() < 1e-3);
    assert!((m.anchor_frac[0] - 0.5).abs() < 1e-4);
    assert!((m.anchor_frac[1] - 0.5).abs() < 1e-4);
    assert!((m.draw_rect[0] - 370.0).abs() < 1e-3);
    assert!((m.draw_rect[1] - 36.0).abs() < 1e-3);
    assert!((m.draw_rect[2] - 540.0).abs() < 1e-3);
    assert!((m.draw_rect[3] - 1080.0).abs() < 1e-3);
    assert!((m.current_scale - 1.5).abs() < 1e-4);
    // base_transform 未被预览覆盖（仍是 default_pose: 0.5, 1.0, scale=0 -> base_scale=1.0）
    assert!((m.base_xcenter - 0.5).abs() < 1e-4);
    assert!((m.base_ycenter - 1.0).abs() < 1e-4);
    assert!((m.base_scale - 1.0).abs() < 1e-4);

    // 4. 动画草稿静态定格帧与动态预览（带 base_pose_override）
    let draft_anim = SksAnimationDecl {
        name: "draft_bounce".into(),
        profile: "saki".into(),
        preset_properties: vec![("xcenter".into(), -0.10), ("alpha".into(), -0.50)],
        keyframes: vec![
            SksAnimKeyframe {
                kind: "ease".into(),
                duration: 0.20,
                properties: vec![("ycenter".into(), -0.10), ("scale".into(), 0.25)],
            },
            SksAnimKeyframe {
                kind: "hold".into(),
                duration: 0.10,
                properties: vec![],
            },
            SksAnimKeyframe {
                kind: "linear".into(),
                duration: 0.20,
                properties: vec![("xcenter".into(), 0.0), ("alpha".into(), 0.0)],
            },
        ],
    };

    // 初始态（frame_index = None）
    vm.dev_preview_animation_frame_decl(Some("hero"), &draft_anim, None, Some(&zoom_pose))
        .expect("preview preset frame");
    let obj_preset = vm
        .scene
        .layers
        .get("master")
        .unwrap()
        .iter()
        .find(|o| o.tag == "hero")
        .unwrap();
    assert!((obj_preset.transform.xpos.as_f32_raw() - 0.40).abs() < 1e-4);
    assert!((obj_preset.transform.ypos.as_f32_raw() - 0.80).abs() < 1e-4);
    assert!((obj_preset.transform.alpha - 0.50).abs() < 1e-4);

    // 第 0 帧结束：保留 preset 的 xcenter=-0.10、alpha=0.50，同时应用 ycenter=-0.10 与 scale=+0.25
    vm.dev_preview_animation_frame_decl(Some("hero"), &draft_anim, Some(0), Some(&zoom_pose))
        .expect("preview frame 0");
    let m_f0 = vm
        .dev_get_character_stage_metrics(Some("hero"), Some(&zoom_pose))
        .expect("metrics frame 0");
    assert!((m_f0.anchor_pos[0] - 1280.0 * 0.40).abs() < 1e-2);
    assert!((m_f0.anchor_pos[1] - 720.0 * 0.70).abs() < 1e-2);
    assert!((m_f0.current_scale - 1.75).abs() < 1e-4);
    assert!((m_f0.base_xcenter - 0.5).abs() < 1e-4);
    assert!((m_f0.base_ycenter - 0.8).abs() < 1e-4);
    assert!((m_f0.base_scale - 1.5).abs() < 1e-4);

    // 第 1 帧（hold）：状态不变
    vm.dev_preview_animation_frame_decl(Some("hero"), &draft_anim, Some(1), Some(&zoom_pose))
        .expect("preview frame 1");
    let m_f1 = vm
        .dev_get_character_stage_metrics(Some("hero"), Some(&zoom_pose))
        .expect("metrics frame 1");
    assert_eq!(m_f1, m_f0);

    // 第 2 帧结束：xcenter 回到 0.50，alpha 回到 1.0，ycenter/scale 维持第 0 帧值
    vm.dev_preview_animation_frame_decl(Some("hero"), &draft_anim, Some(2), Some(&zoom_pose))
        .expect("preview frame 2");
    let obj_f2 = vm
        .scene
        .layers
        .get("master")
        .unwrap()
        .iter()
        .find(|o| o.tag == "hero")
        .unwrap();
    assert!((obj_f2.transform.xpos.as_f32_raw() - 0.50).abs() < 1e-4);
    assert!((obj_f2.transform.ypos.as_f32_raw() - 0.70).abs() < 1e-4);
    assert!((obj_f2.transform.alpha - 1.0).abs() < 1e-4);
    assert_eq!(
        obj_f2.base_transform.as_ref(),
        Some(&orig_base),
        "预览草稿帧不得覆盖原 base_transform"
    );

    // 实时播放未保存草稿动画
    let (anim_tag, anim_spawned) = vm
        .dev_preview_animation_decl(Some("hero"), &draft_anim, Some(1), Some(&zoom_pose))
        .expect("play draft anim");
    assert_eq!(anim_tag, "hero");
    assert!(!anim_spawned);
    assert!(vm.scene.has_active_atl());
    for _ in 0..8 {
        vm.tick_scene_animations_only(0.10);
    }
    assert!(!vm.scene.has_active_atl());

    // 5. dev_restore_pose_preview 无损恢复到原 default_pose（scale=0 自适应：draw_w=360, draw_h=720）
    vm.dev_restore_pose_preview("hero", false);
    let m_restored = vm
        .dev_get_character_stage_metrics(Some("hero"), None)
        .expect("metrics after restore");
    assert!((m_restored.anchor_pos[0] - 640.0).abs() < 1e-3);
    assert!((m_restored.anchor_pos[1] - 720.0).abs() < 1e-3);
    assert!((m_restored.anchor_frac[0] - 0.5).abs() < 1e-4);
    assert!((m_restored.anchor_frac[1] - 1.0).abs() < 1e-4);
    assert!((m_restored.draw_rect[0] - 460.0).abs() < 1e-3);
    assert!((m_restored.draw_rect[1] - 0.0).abs() < 1e-3);
    assert!((m_restored.draw_rect[2] - 360.0).abs() < 1e-3);
    assert!((m_restored.draw_rect[3] - 720.0).abs() < 1e-3);
    assert!((m_restored.current_scale - 1.0).abs() < 1e-4);
}

#[test]
fn stage_metrics_falls_back_to_512x1024_when_image_bytes_unreadable() {
    let mut store = MemoryAssetStore::new();
    // 放入非图片占位字节，验证无法解析宽高时回退到 512x1024 且不崩溃
    store
        .insert_bytes("Assets/images/characters/ghost-pose1.png", b"not-a-png".to_vec())
        .unwrap();
    store
        .insert_bytes(
            "GameScript/configs/characters.sks",
            b"ghost : \"Ghost\" : ghost at pose\n".to_vec(),
        )
        .unwrap();
    store
        .insert_bytes(
            "GameScript/configs/poses.sks",
            b"pose: scale=1.0 xcenter=0.5 ycenter=1.0 anchor=bottomCenter\n".to_vec(),
        )
        .unwrap();
    store
        .insert_bytes(
            "GameScript/labels/start.sks",
            b"label start\n\"Ready\"\n".to_vec(),
        )
        .unwrap();

    let assets: Arc<dyn AssetStore> = Arc::new(store);
    let saves: Box<dyn SaveStorage> = Box::new(MemorySaveStorage::default());
    let mut vm = GameVm::load_from_store(assets, saves, AudioEngine::new_software(48_000))
        .expect("init vm");
    vm.dispatch(UiCommand::StartGame, None);

    let (tag, spawned) = vm
        .dev_preview_pose(Some("ghost"), "pose", false)
        .expect("preview ghost pose");
    assert_eq!(tag, "ghost");
    assert!(spawned);

    // 512x1024 在 1280x720 上 scale=1.0 => draw_h = 720, draw_w = 512 * (720/1024) = 360
    let m = vm
        .dev_get_character_stage_metrics(Some("ghost"), None)
        .expect("fallback metrics");
    assert!((m.draw_rect[2] - 360.0).abs() < 1e-3);
    assert!((m.draw_rect[3] - 720.0).abs() < 1e-3);
    assert!((m.anchor_pos[0] - 640.0).abs() < 1e-3);
    assert!((m.anchor_pos[1] - 720.0).abs() < 1e-3);
}
