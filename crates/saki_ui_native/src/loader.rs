use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::SystemTime;

use anyhow::Result;
use saki_assets::AssetStore;
use saki_renderer::{SakiRenderer, TextureKey};
#[cfg(not(target_arch = "wasm32"))]
use saki_ui_compiler::{find_manifest_path_in_dir, load_manifest_from_dir};
use saki_ui_compiler::{
    CompiledNode, UI_MANIFEST_COMPACT_FILE, UI_MANIFEST_LEGACY_JSON_FILE, UiManifest,
    decode_manifest_bytes,
};
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::bindings::{canonical_screen_id, eval_visibility, is_item_vis_expr, screen_tab_cache_key};
use crate::text::TextEngine;
use crate::types::{
    DialogueVisualMode, GalleryLayerTransition, THEME_ICON_SECS, THEME_TRANSITION_SECS,
};

const FONT_SUB_PREFIXES: &[&str] = &["fonts", "web_overlay/fonts"];

const FALLBACK_UI_FONTS: &[(&str, &str)] = &[
    ("FeiHuaSongTi-2.ttf", "FeiHua Song Ti"),
    ("happy-times-at-the-ikob-2.otf", "Happy Times at the IKOB"),
    ("SourceHanSansCN-Bold.ttf", "SourceHanSansCN-Bold"),
    ("ChillJinshuSongPro_Soft.otf", "ChillJinshuSongPro_Soft"),
];

impl NativeUiRuntime {
    /// 创建一个空清单的占位原生 UI 运行时（供纯自绘定制模块在无 `ui_baked/` 时的优雅回退使用）。
    pub fn empty(asset_roots: Vec<PathBuf>) -> Self {
        Self::from_parts(
            UiManifest {
                version: 1,
                canvas: [1280, 720],
                source_hash: String::new(),
                baked_with_chrome: false,
                fonts: Vec::new(),
                screens: Vec::new(),
            },
            PathBuf::new(),
            asset_roots,
            TextEngine::new(),
            None,
            HashSet::new(),
            #[cfg(not(target_arch = "wasm32"))]
            None,
        )
    }

    pub fn load(baked_dir: PathBuf, asset_roots: Vec<PathBuf>) -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        let (manifest, manifest_path) = load_manifest_from_dir(&baked_dir)?;
        #[cfg(target_arch = "wasm32")]
        let (manifest, manifest_path) = {
            let compact = baked_dir.join(UI_MANIFEST_COMPACT_FILE);
            let path = if compact.is_file() {
                compact
            } else {
                baked_dir.join(UI_MANIFEST_LEGACY_JSON_FILE)
            };
            let bytes = fs::read(&path)?;
            (decode_manifest_bytes(&bytes)?, path)
        };
        #[cfg(not(target_arch = "wasm32"))]
        let mtime = fs::metadata(&manifest_path).and_then(|m| m.modified()).ok();

        let mut text = TextEngine::new();
        let mut registered_font_paths: HashSet<PathBuf> = HashSet::new();
        let mut register_unique = |alias: &str, p: &PathBuf| {
            let canon = p.canonicalize().unwrap_or_else(|_| p.clone());
            if registered_font_paths.insert(canon) {
                // 使用按需懒加载登记字体路径：启动期 0 次 mmap / 0 次 OpenType 表解析，
                // 仅在排版实际命中该字体族时零拷贝物化。
                text.register_lazy_font_file(alias, p.clone());
            }
        };
        for f in &manifest.fonts {
            let low = f.family.to_ascii_lowercase();
            if low.contains("sourcehansanslite") {
                continue;
            }
            let alias = canonical_font_alias(&f.family);
            let p = PathBuf::from(&f.path);
            if p.is_file() {
                register_unique(alias, &p);
            } else if let Some(found) = resolve_disk_font_path(&f.path, &asset_roots) {
                register_unique(alias, &found);
            }
        }
        for (font_file, alias) in FALLBACK_UI_FONTS {
            for cand in saki_assets::expand_asset_path_candidates(font_file, FONT_SUB_PREFIXES) {
                for root in &asset_roots {
                    let fp = root.join(&cand);
                    if fp.is_file() {
                        register_unique(alias, &fp);
                    }
                }
            }
        }

        #[cfg(target_arch = "wasm32")]
        let _ = manifest_path;
        #[allow(unused_mut)]
        let mut rt = Self::from_parts(
            manifest,
            baked_dir,
            asset_roots,
            text,
            None,
            HashSet::new(),
            #[cfg(not(target_arch = "wasm32"))]
            mtime,
        );
        #[cfg(not(target_arch = "wasm32"))]
        {
            rt.manifest_file_path = Some(manifest_path);
        }
        Ok(rt)
    }

    /// 纯数据化 UI 加载入口：完全通过 `AssetStore`（支持 `.sakipak` 封包或散文件）读取 `ui_manifest.json`、
    /// 2x 烘焙皮肤 PNG（发射 `TextureKey::Asset(...)`）并以内存字节注册字体。
    pub fn load_from_store(store: &dyn AssetStore, ui_prefix: &str) -> Result<Self> {
        let prefix = normalize_ui_prefix(ui_prefix);
        let compact_rel = join_ui_rel(&prefix, UI_MANIFEST_COMPACT_FILE);
        let bytes = match store.read_bytes(&compact_rel) {
            Ok(b) => b,
            Err(_) => {
                let legacy_rel = join_ui_rel(&prefix, UI_MANIFEST_LEGACY_JSON_FILE);
                store.read_bytes(&legacy_rel)?
            }
        };
        let manifest: UiManifest = decode_manifest_bytes(&bytes)?;
        let known_store_files: HashSet<String> = store.list_files().into_iter().collect();

        let mut text = TextEngine::new();
        let mut registered_keys: HashSet<String> = HashSet::new();
        let mut register_store_font = |alias: &str, logical_path: &str| {
            if registered_keys.contains(logical_path) {
                return;
            }
            if let Ok(bytes) = store.read_bytes(logical_path) {
                if text.register_font_bytes(alias, bytes) {
                    registered_keys.insert(logical_path.to_string());
                }
            }
        };

        for f in &manifest.fonts {
            let low = f.family.to_ascii_lowercase();
            if low.contains("sourcehansanslite") {
                continue;
            }
            let alias = canonical_font_alias(&f.family);
            if let Some(logical) =
                resolve_store_font_path(&f.path, &prefix, &known_store_files, store)
            {
                register_store_font(alias, &logical);
            }
        }
        for (font_file, alias) in FALLBACK_UI_FONTS {
            for cand in saki_assets::expand_asset_path_candidates(font_file, FONT_SUB_PREFIXES) {
                if known_store_files.contains(&cand) || store.exists(&cand) {
                    register_store_font(alias, &cand);
                    break;
                }
            }
        }

        Ok(Self::from_parts(
            manifest,
            PathBuf::new(),
            Vec::new(),
            text,
            Some(prefix),
            known_store_files,
            #[cfg(not(target_arch = "wasm32"))]
            None,
        ))
    }

    /// 绑定共享 `AssetStore` 句柄，启用 `AssetStore` 模式下后台多线程纹理预解码与首帧尺寸查询。
    pub fn attach_asset_store(&mut self, store: Arc<dyn AssetStore>) {
        self.asset_store = Some(store);
        self.image_path_cache.clear();
    }

    pub fn is_store_backed(&self) -> bool {
        self.ui_store_prefix.is_some()
    }

    pub(crate) fn from_parts(
        manifest: UiManifest,
        baked_dir: PathBuf,
        asset_roots: Vec<PathBuf>,
        text: TextEngine,
        ui_store_prefix: Option<String>,
        known_store_files: HashSet<String>,
        #[cfg(not(target_arch = "wasm32"))] manifest_mtime: Option<SystemTime>,
    ) -> Self {
        let (dlg_arrow_default_key, dlg_arrow_alt_key) =
            Self::extract_dialogue_arrow_keys(&manifest, ui_store_prefix.as_deref(), &baked_dir);
        Self {
            manifest: Arc::new(manifest),
            baked_dir,
            asset_roots,
            text,
            ui_store_prefix,
            known_store_files,
            asset_store: None,
            image_path_cache: HashMap::new(),
            #[cfg(not(target_arch = "wasm32"))]
            manifest_file_path: None,
            #[cfg(not(target_arch = "wasm32"))]
            manifest_mtime,
            mouse_pos: [640.0, 360.0],
            hover_light_pos: [640.0, 360.0],
            hover_light_alpha: 0.0,
            mouse_down: false,
            hovered_uid: None,
            pressed_uid: None,
            dragging_slider: None,
            last_slider_ratio: -1.0,
            last_slider_cmd_ratio: -1.0,
            open_dropdown: None,
            pending_sounds: Vec::new(),
            last_hover_sound_clock: None,
            last_slider_sound_clock: None,
            was_splash_blocking: false,
            focused_input_model: None,
            ime_preedit: String::new(),
            scroll_offsets: HashMap::new(),
            hover_blend: HashMap::new(),
            hover_anim: HashMap::new(),
            press_anim: HashMap::new(),
            click_flashes: Vec::new(),
            toggle_anim: HashMap::new(),
            deferred_tooltips: Vec::new(),
            hit_targets: Vec::new(),
            scroll_regions: Vec::new(),
            particles: None,
            particles_emitted_this_frame: false,
            gallery_viewer_rendered_this_frame: false,
            last_frame_dt: 0.016,
            last_screen: String::new(),
            screen_elapsed: 0.0,
            history_pending_scroll_bottom: false,
            last_history_filter: String::new(),
            leaving_screen: None,
            curtain_timer: None,
            matrix_wipe_timer: None,
            magnetic_bar_rails: HashMap::new(),
            tab_gliders: HashMap::new(),
            last_screen_glider_x: HashMap::new(),
            last_tab_cache_key: String::new(),
            prev_tab_cmds: Vec::new(),
            leaving_tab_cmds: None,
            matrix_slider_ripples: HashMap::new(),
            auto_hide_fade_alpha: HashMap::new(),
            last_settings_tab: String::new(),
            last_help_tab: String::new(),
            last_gallery_tab: String::new(),
            tab_elapsed: 0.0,
            dialogue_hide_t: 0.0,
            zoom_indicator_t: 0.0,
            zoom_indicator_last_value: 1.0,
            last_dialogue_mode: DialogueVisualMode::Hidden,
            dialogue_mode_elapsed: 0.0,
            nvl_cached_entries: Vec::new(),
            nvl_cached_expected_lines: Vec::new(),
            leaving_nvl: None,
            adv_delay_after_nvl: 0.0,
            last_dialogue_shake_nonce: 0,
            dialogue_shake_elapsed: 10.0,
            last_nvl_float_seed: 0,
            nvl_float_elapsed: 10.0,
            gallery_stage_rect: None,
            frame_seq: 0,
            gal_char_trans: GalleryLayerTransition::default(),
            gal_stage_bg_trans: GalleryLayerTransition::default(),
            gal_viewer_trans: GalleryLayerTransition::default(),
            gal_music_cover_trans: GalleryLayerTransition::default(),
            flowchart_canvas_rect: None,
            flowchart_pan: [0.0, 0.0],
            flowchart_zoom: 1.25,
            flowchart_view_initialized: false,
            flowchart_last_reset_counter: 0,
            flowchart_last_chapter: String::new(),
            was_choices_visible: false,
            choice_elapsed: 0.0,
            leaving_choice: None,
            was_confirm_visible: false,
            confirm_elapsed: 0.0,
            leaving_confirm: None,
            toast_elapsed: 0.0,
            last_toast_text: None,
            leaving_toast: None,
            qm_hide_timer: 0.0,
            qm_slide_t: 0.0,
            last_speaker_text: String::new(),
            speaker_wipe_t: 1.0,
            tw_preview_quote_idx: 0,
            tw_preview_chars: 0,
            tw_preview_char_accum: 0.0,
            tw_preview_pause_timer: 0.0,
            tw_preview_hold_timer: 0.0,
            tw_preview_last_cps: -1.0,
            tw_preview_last_lang: String::new(),
            tw_preview_last_punct_pause: true,
            tw_preview_last_auto_time: -1.0,
            tw_preview_last_replay_seq: 0,
            tw_preview_active: false,
            dialogue_tw_fade: crate::types::TypewriterFadeTracker::default(),
            tw_preview_fade: crate::types::TypewriterFadeTracker::default(),
            audio_meter_active: false,
            flowchart_cards_breathing_active: false,
            aspect_wireframe_cur: [76.0, 43.0],
            aspect_wireframe_start: [76.0, 43.0],
            aspect_wireframe_target: [76.0, 43.0],
            aspect_wireframe_elapsed: 0.26,
            aspect_wireframe_init: false,
            aspect_wireframe_last_seq: 0,
            controls_key_echo: "READY :: AWAITING_INPUT".to_string(),
            keycap_flash: HashMap::new(),
            keycap_targets: HashMap::new(),
            ema_fps: 60.0,
            theme_initialized: false,
            theme_is_light: true,
            theme_anim_from: 0.0,
            theme_anim_to: 0.0,
            theme_anim_elapsed: THEME_TRANSITION_SECS,
            theme_blend_t: 0.0,
            theme_icon_elapsed: THEME_ICON_SECS,
            theme_icon_to_dark: false,
            custom_color_remap: None,
            textures_prefetched: false,
            warmed_texture_screens: HashSet::new(),
            warmed_glyph_screens: HashSet::new(),
            warmed_glyph_target_size: (0, 0),
            dlg_arrow_default_key,
            dlg_arrow_alt_key,
            inline_block_cursor_active: false,
            clock: 0.0,
        }
    }

    fn extract_dialogue_arrow_keys(
        manifest: &UiManifest,
        ui_store_prefix: Option<&str>,
        baked_dir: &Path,
    ) -> (Option<TextureKey>, Option<TextureKey>) {
        fn make_key(rel: &str, ui_store_prefix: Option<&str>, baked_dir: &Path) -> TextureKey {
            if let Some(prefix) = ui_store_prefix {
                TextureKey::asset(&join_ui_rel(prefix, rel))
            } else {
                TextureKey::FilePath(baked_dir.join(rel).to_string_lossy().into_owned())
            }
        }
        fn walk(
            node: &CompiledNode,
            ui_store_prefix: Option<&str>,
            baked_dir: &Path,
            default_key: &mut Option<TextureKey>,
            alt_key: &mut Option<TextureKey>,
        ) {
            if default_key.is_some() && alt_key.is_some() {
                return;
            }
            if let Some(skin) = node.baked_skin.as_ref().filter(|s| !s.normal_png.is_empty()) {
                if default_key.is_none() && node.classes.iter().any(|c| c == "dlg-arrow-default") {
                    *default_key = Some(make_key(&skin.normal_png, ui_store_prefix, baked_dir));
                }
                if alt_key.is_none()
                    && node
                        .classes
                        .iter()
                        .any(|c| c.starts_with("dlg-arrow-") && c != "dlg-arrow-default")
                {
                    *alt_key = Some(make_key(&skin.normal_png, ui_store_prefix, baked_dir));
                }
            }
            for ch in &node.children {
                walk(ch, ui_store_prefix, baked_dir, default_key, alt_key);
                if default_key.is_some() && alt_key.is_some() {
                    return;
                }
            }
        }
        let mut default_key = None;
        let mut alt_key = None;
        if let Some(dlg) = manifest.screens.iter().find(|s| s.id == "dialogue") {
            for root in &dlg.nodes {
                walk(
                    root,
                    ui_store_prefix,
                    baked_dir,
                    &mut default_key,
                    &mut alt_key,
                );
            }
        }
        (default_key, alt_key)
    }

    pub(crate) fn skin_texture_key(&self, rel: &str) -> TextureKey {
        if let Some(prefix) = &self.ui_store_prefix {
            TextureKey::asset(&join_ui_rel(prefix, rel))
        } else {
            TextureKey::FilePath(self.baked_dir.join(rel).to_string_lossy().into_owned())
        }
    }

    pub(crate) fn ensure_resolved_texture(&self, key: &TextureKey, renderer: &mut SakiRenderer) {
        match key {
            TextureKey::FilePath(fp) => {
                renderer.ensure_file_texture(fp);
            }
            TextureKey::AssetThumb { path, max_dim } => {
                if Path::new(path).is_absolute() {
                    renderer.ensure_file_thumbnail(path, *max_dim);
                } else if let Some(store) = &self.asset_store {
                    renderer.ensure_asset_thumbnail(store.as_ref(), path, *max_dim);
                }
            }
            TextureKey::Asset(rel) => {
                if let Some(store) = &self.asset_store {
                    renderer.ensure_asset_texture(store.as_ref(), rel);
                }
            }
            _ => {}
        }
    }

    /// 编辑器直接跳行预览时清空旧对话模式的残留淡出缓存并同步当前模式，确保目标句首帧即 100% 清晰可见。
    pub fn clear_transient_dialogue_transitions(&mut self, state: &UiState) {
        self.leaving_nvl = None;
        self.adv_delay_after_nvl = 0.0;
        self.nvl_cached_entries.clear();
        self.nvl_cached_expected_lines.clear();
        self.last_dialogue_mode = DialogueVisualMode::from_state(state);
        self.dialogue_mode_elapsed = 10.0;
        self.last_speaker_text = state.dialogue.speaker.clone();
        self.speaker_wipe_t = 1.0;
    }

    /// 收集指定界面（或全部界面，`screen_filter == None`）的烘焙皮肤与静态图磁盘路径。
    /// 若提供 `vis_state`，则跳过当前不可见的条件分支节点（如未开启浅色主题时的第二张 4K 主菜单封面图及隐藏页签）。
    pub(crate) fn collect_ui_texture_paths_filtered(
        &self,
        screen_filter: Option<&str>,
        vis_state: Option<&UiState>,
    ) -> Vec<String> {
        if self.ui_store_prefix.is_some() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        fn walk(
            rt: &NativeUiRuntime,
            node: &CompiledNode,
            vis_state: Option<&UiState>,
            out: &mut Vec<String>,
            seen: &mut HashSet<String>,
        ) {
            if let (Some(st), Some(vis_expr)) = (vis_state, &node.binding.visible) {
                if !is_item_vis_expr(vis_expr) && !eval_visibility(vis_expr, st, None) {
                    return;
                }
            }
            if let Some(skin) = &node.baked_skin {
                for rel in [
                    Some(skin.normal_png.as_str()),
                    skin.hover_png.as_deref(),
                    skin.active_png.as_deref(),
                    skin.mask_png.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !rel.is_empty() {
                        let p = rt.baked_dir.join(rel).to_string_lossy().into_owned();
                        if seen.insert(p.clone()) {
                            out.push(p);
                        }
                    }
                }
            }
            let is_item_bound = node
                .binding
                .bind
                .as_deref()
                .is_some_and(|b| b.starts_with("item."));
            if !is_item_bound {
                for img_rel in [
                    node.image_src.as_deref(),
                    node.style.background_image.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(TextureKey::FilePath(p)) = rt.resolve_image_key(img_rel) {
                        if seen.insert(p.clone()) {
                            out.push(p);
                        }
                    }
                }
            }
            if node.binding.widget.as_deref() == Some("slider") {
                if let Some(TextureKey::FilePath(p)) = rt.find_optional_asset("images/range_star_thumb.png") {
                    if seen.insert(p.clone()) {
                        out.push(p);
                    }
                }
            }
            if node.binding.for_source.is_some() {
                if let Some(tpl) = node.children.first() {
                    walk(rt, tpl, vis_state, out, seen);
                }
            } else {
                for ch in &node.children {
                    walk(rt, ch, vis_state, out, seen);
                }
            }
        }
        let canon_filter = screen_filter.map(canonical_screen_id);
        for scr in &self.manifest.screens {
            if let Some(f) = canon_filter {
                if canonical_screen_id(&scr.id) != f {
                    continue;
                }
            }
            for n in &scr.nodes {
                walk(self, n, vis_state, &mut out, &mut seen);
            }
        }
        out
    }

    /// 收集所有界面烘焙皮肤与静态图路径（去重），供后台线程并行解码预热（磁盘文件路径模式）。
    pub fn collect_all_ui_texture_paths(&self) -> Vec<String> {
        self.collect_ui_texture_paths_filtered(None, None)
    }

    /// 收集指定界面（或全部界面，`screen_filter == None`）的烘焙皮肤与静态图逻辑资产路径。
    fn collect_ui_asset_paths_filtered(
        &self,
        screen_filter: Option<&str>,
        vis_state: Option<&UiState>,
    ) -> Vec<String> {
        let Some(prefix) = &self.ui_store_prefix else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        fn walk(
            rt: &NativeUiRuntime,
            prefix: &str,
            node: &CompiledNode,
            vis_state: Option<&UiState>,
            out: &mut Vec<String>,
            seen: &mut HashSet<String>,
        ) {
            if let (Some(st), Some(vis_expr)) = (vis_state, &node.binding.visible) {
                if !is_item_vis_expr(vis_expr) && !eval_visibility(vis_expr, st, None) {
                    return;
                }
            }
            if let Some(skin) = &node.baked_skin {
                for rel in [
                    Some(skin.normal_png.as_str()),
                    skin.hover_png.as_deref(),
                    skin.active_png.as_deref(),
                    skin.mask_png.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if !rel.is_empty() {
                        let p = join_ui_rel(prefix, rel);
                        if seen.insert(p.clone()) {
                            out.push(p);
                        }
                    }
                }
            }
            let is_item_bound = node
                .binding
                .bind
                .as_deref()
                .is_some_and(|b| b.starts_with("item."));
            if !is_item_bound {
                for img_rel in [
                    node.image_src.as_deref(),
                    node.style.background_image.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    if let Some(TextureKey::Asset(p)) = rt.resolve_image_key(img_rel) {
                        if seen.insert(p.clone()) {
                            out.push(p);
                        }
                    }
                }
            }
            if node.binding.widget.as_deref() == Some("slider") {
                if let Some(TextureKey::Asset(p)) =
                    rt.find_optional_asset("images/range_star_thumb.png")
                {
                    if seen.insert(p.clone()) {
                        out.push(p);
                    }
                }
            }
            if node.binding.for_source.is_some() {
                if let Some(tpl) = node.children.first() {
                    walk(rt, prefix, tpl, vis_state, out, seen);
                }
            } else {
                for ch in &node.children {
                    walk(rt, prefix, ch, vis_state, out, seen);
                }
            }
        }
        let canon_filter = screen_filter.map(canonical_screen_id);
        for scr in &self.manifest.screens {
            if let Some(f) = canon_filter {
                if canonical_screen_id(&scr.id) != f {
                    continue;
                }
            }
            for n in &scr.nodes {
                walk(self, prefix, n, vis_state, &mut out, &mut seen);
            }
        }
        out
    }

    /// 收集所有界面烘焙皮肤与静态图逻辑资产路径（`AssetStore` 纯数据模式）。
    pub fn collect_all_ui_asset_paths(&self) -> Vec<String> {
        self.collect_ui_asset_paths_filtered(None, None)
    }

    /// 按需预热当前活跃界面当前可见分支的烘焙皮肤（避免启动即解码 9 屏及隐藏主题封面造成数百 MB 闲置内存/显存占用）。
    pub fn warm_screen_textures(
        &mut self,
        screen_id: &str,
        state: Option<&UiState>,
        renderer: &mut SakiRenderer,
    ) {
        let cache_key = screen_tab_cache_key(screen_id, state);
        if self.textures_prefetched || !self.warmed_texture_screens.insert(cache_key) {
            return;
        }
        let canon_id = canonical_screen_id(screen_id);
        if self.ui_store_prefix.is_some() {
            if let Some(store) = self.asset_store.clone() {
                let asset_paths = self.collect_ui_asset_paths_filtered(Some(canon_id), state);
                if !asset_paths.is_empty() {
                    renderer.prefetch_asset_textures(store, asset_paths);
                }
            }
        } else {
            let paths = self.collect_ui_texture_paths_filtered(Some(canon_id), state);
            if !paths.is_empty() {
                renderer.prefetch_file_textures(paths);
            }
        }
    }

    /// 启动全界面烘焙皮肤与静态图后台多线程预解码（不阻塞主线程与冷启动）。
    pub fn start_warmup(&mut self, renderer: &mut SakiRenderer) {
        if self.textures_prefetched {
            return;
        }
        self.textures_prefetched = true;
        if self.ui_store_prefix.is_some() {
            if let Some(store) = self.asset_store.clone() {
                let asset_paths = self.collect_all_ui_asset_paths();
                if !asset_paths.is_empty() {
                    renderer.prefetch_asset_textures(store, asset_paths);
                }
            }
        } else {
            let paths = self.collect_all_ui_texture_paths();
            renderer.prefetch_file_textures(paths);
        }
    }

    /// 同步完成所有界面纹理与静态字形预热（供测试或无渐进预热场景使用）。
    pub fn warmup_all_sync(
        &mut self,
        target_size: (u32, u32),
        renderer: &mut SakiRenderer,
    ) {
        if self.ui_store_prefix.is_some() {
            if let Some(store) = self.asset_store.clone() {
                for rel in self.collect_all_ui_asset_paths() {
                    renderer.ensure_asset_texture(store.as_ref(), &rel);
                }
            }
        } else {
            let paths = self.collect_all_ui_texture_paths();
            for p in &paths {
                renderer.ensure_file_texture(p);
            }
        }
        self.textures_prefetched = true;
        let vt = renderer.current_viewport_transform(target_size.0, target_size.1);
        let pixel_scale = [vt.scale_x, vt.scale_y];
        self.warmed_glyph_target_size = target_size;
        let screen_ids: Vec<String> = self.manifest.screens.iter().map(|s| s.id.clone()).collect();
        for sid in screen_ids {
            self.warmup_screen_glyphs(&sid, None, pixel_scale);
        }
        for up in self.text.take_uploads() {
            renderer.update_glyph_atlas_region(up.x, up.y, up.w, up.h, &up.rgba);
        }
    }

    pub fn is_warmup_complete(&self, renderer: &SakiRenderer) -> bool {
        self.textures_prefetched
            && renderer.pending_prefetch_count() == 0
            && self.warmed_glyph_screens.len() >= self.manifest.screens.len()
    }

    pub(crate) fn warmup_next_screen_glyphs(&mut self, target_size: (u32, u32), pixel_scale: [f32; 2]) {
        if target_size != self.warmed_glyph_target_size {
            self.warmed_glyph_screens.clear();
            self.warmed_glyph_target_size = target_size;
        }
        let next_id = self
            .manifest
            .screens
            .iter()
            .find(|s| !self.warmed_glyph_screens.contains(&s.id))
            .map(|s| s.id.clone());
        let Some(sid) = next_id else {
            return;
        };
        self.warmup_screen_glyphs(&sid, None, pixel_scale);
    }

    pub(crate) fn warmup_screen_glyphs(
        &mut self,
        screen_id: &str,
        vis_state: Option<&UiState>,
        pixel_scale: [f32; 2],
    ) {
        let manifest = Arc::clone(&self.manifest);
        let target = canonical_screen_id(screen_id);
        let Some(screen) = manifest
            .screens
            .iter()
            .find(|s| s.id == screen_id || canonical_screen_id(&s.id) == target)
        else {
            return;
        };
        let baked_with_chrome = manifest.baked_with_chrome;
        let manifest_version = manifest.version;
        fn walk_nodes(
            text: &mut TextEngine,
            nodes: &[CompiledNode],
            vis_state: Option<&UiState>,
            pixel_scale: [f32; 2],
            baked_with_chrome: bool,
            manifest_version: u32,
        ) {
            for node in nodes {
                if let (Some(st), Some(vis_expr)) = (vis_state, &node.binding.visible) {
                    if !is_item_vis_expr(vis_expr) && !eval_visibility(vis_expr, st, None) {
                        continue;
                    }
                }
                let is_item_bound = node
                    .binding
                    .bind
                    .as_deref()
                    .is_some_and(|b| b.starts_with("item."));
                if node.tag != "img" && node.rect[2] > 1.0 && node.rect[3] > 1.0 {
                    let eff_line_h = if node.style.line_height > 4.0 {
                        node.style.line_height
                    } else {
                        node.style.font_size * node.style.line_height.max(1.2)
                    };
                    let inner_h =
                        (node.rect[3] - node.style.padding[0] - node.style.padding[2]).max(0.0);
                    let is_multiline_text_slot = matches!(
                        node.binding.bind.as_deref(),
                        Some("dialogue.text" | "dialogue.rich_text" | "custom.typewriter_preview")
                    ) || node.binding.widget.as_deref() == Some("typewriter")
                        || node.classes.iter().any(|c| c == "rev-text" || c == "hist-text");
                    let is_legacy_wrappable_block_bind = manifest_version < 3
                        && node.binding.bind.is_some()
                        && node.tag != "button"
                        && node.style.width_fixed
                        && !node.style.height_fixed
                        && !node.style.no_wrap
                        && !node.style.text_ellipsis;
                    let vcenter = if is_multiline_text_slot || is_legacy_wrappable_block_bind {
                        false
                    } else if baked_with_chrome {
                        node.style.v_center
                    } else {
                        node.style.v_center
                            || (node.binding.widget.as_deref() != Some("typewriter")
                                && inner_h <= eff_line_h * 1.6
                                && (node.tag == "button"
                                    || (!node.style.width_fixed
                                        && matches!(
                                            node.tag.as_str(),
                                            "span"
                                                | "a"
                                                | "h1"
                                                | "h2"
                                                | "h3"
                                                | "label"
                                                | "strong"
                                                | "small"
                                                | "output"
                                        )))
                                && node.children.is_empty())
                    };
                    let mut samples: Vec<&str> = Vec::new();
                    if !is_item_bound {
                        if let Some(txt) = &node.static_text {
                            if !txt.is_empty() {
                                samples.push(txt.as_str());
                            }
                        }
                    }
                    if let Some(bind) = node.binding.bind.as_deref() {
                        match bind {
                            "save.eyebrow" => {
                                samples.extend(["SAVE ARCHIVE", "LOAD ARCHIVE"]);
                            }
                            "save.mode_title" => {
                                samples.extend(["存档", "读档", "保存进度", "读取进度"]);
                            }
                            "save.page_label" => {
                                samples.push("第 1 页");
                            }
                            "save.footer_hint" => {
                                samples.extend([
                                    "选择一个栏位以覆盖进度",
                                    "选择一个栏位以读取进度",
                                ]);
                            }
                            "item.slot_label" => {
                                samples.extend([
                                    "NO. 01", "NO. 02", "NO. 03", "NO. 04", "NO. 05", "NO. 06",
                                    "档位 01", "档位 16",
                                ]);
                            }
                            "item.save_name" => {
                                samples.push("空存档位");
                            }
                            "item.timestamp" => {
                                samples.extend(["点击保存", "无存档"]);
                            }
                            "confirm.message" => {
                                samples.extend([
                                    "确定要返回主菜单吗？未保存的进度将会丢失。",
                                    "确定要退出游戏吗？",
                                    "确定要跳转到这句对话吗？当前进度会回退到该位置。",
                                ]);
                            }
                            "gallery.footer_hint" => {
                                samples.extend([
                                    "滚轮缩放 · 拖动位置 · 双击复原",
                                    "点击全屏预览 · 右键隐藏 UI 后滚轮缩放 · ← → 切差分",
                                    "点击曲目聆听 · 拖动进度条跳转 · 支持音色切换",
                                    "选择影片播放 · 支持拖动进度 · Esc 关闭预览",
                                ]);
                            }
                            _ => {}
                        }
                    }
                    for txt in samples {
                        let _ = text.layout_text(
                            txt,
                            node.rect,
                            node.style.padding,
                            &node.style.font_family,
                            node.style.font_size,
                            node.style.font_weight,
                            node.style.line_height,
                            node.style.letter_spacing,
                            &node.style.text_align,
                            node.style.color,
                            None,
                            None,
                            vcenter,
                            node.style.no_wrap,
                            pixel_scale,
                        );
                    }
                }
                if node.binding.for_source.is_some() {
                    if let Some(tpl) = node.children.first() {
                        walk_nodes(
                            text,
                            std::slice::from_ref(tpl),
                            vis_state,
                            pixel_scale,
                            baked_with_chrome,
                            manifest_version,
                        );
                    }
                } else {
                    walk_nodes(
                        text,
                        &node.children,
                        vis_state,
                        pixel_scale,
                        baked_with_chrome,
                        manifest_version,
                    );
                }
            }
        }
        walk_nodes(
            &mut self.text,
            &screen.nodes,
            vis_state,
            pixel_scale,
            baked_with_chrome,
            manifest_version,
        );
        self.warmed_glyph_screens
            .insert(screen_tab_cache_key(screen_id, vis_state));
    }

    /// 热重载 `ui_manifest.json`（开发模式重新烘焙后自动生效；`AssetStore` 独立模式跳过）。
    pub fn check_hot_reload(&mut self, renderer: &mut SakiRenderer) -> bool {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = renderer;
            false
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.ui_store_prefix.is_some() {
                return false;
            }
            let Some(manifest_path) = find_manifest_path_in_dir(&self.baked_dir) else {
                return false;
            };
            let path_changed = self.manifest_file_path.as_ref() != Some(&manifest_path);
            let mtime = fs::metadata(&manifest_path).and_then(|m| m.modified()).ok();
            if path_changed || (mtime.is_some() && mtime != self.manifest_mtime) {
                if let Ok((new_m, loaded_path)) = load_manifest_from_dir(&self.baked_dir) {
                    let loaded_mtime = fs::metadata(&loaded_path).and_then(|m| m.modified()).ok();
                    let (dlg_arrow_default_key, dlg_arrow_alt_key) =
                        Self::extract_dialogue_arrow_keys(
                            &new_m,
                            self.ui_store_prefix.as_deref(),
                            &self.baked_dir,
                        );
                    self.manifest = Arc::new(new_m);
                    self.dlg_arrow_default_key = dlg_arrow_default_key;
                    self.dlg_arrow_alt_key = dlg_arrow_alt_key;
                    self.manifest_file_path = Some(loaded_path);
                    self.manifest_mtime = loaded_mtime;
                    self.textures_prefetched = false;
                    self.warmed_texture_screens.clear();
                    self.warmed_glyph_screens.clear();
                    self.image_path_cache.clear();
                    renderer.invalidate_file_textures();
                    return true;
                }
            }
            false
        }
    }

    fn ui_asset_candidates(&self, raw: &str) -> Vec<String> {
        if let Some(prefix) = self.ui_store_prefix.as_deref().filter(|p| !p.is_empty()) {
            saki_assets::expand_asset_path_candidates(raw, &[prefix, "web_overlay"])
        } else {
            saki_assets::expand_asset_path_candidates(raw, &["web_overlay"])
        }
    }

    pub(crate) fn find_optional_asset(&self, rel: &str) -> Option<TextureKey> {
        let candidates = self.ui_asset_candidates(rel);
        if candidates.is_empty() {
            return None;
        }
        if self.ui_store_prefix.is_some() {
            for cand in &candidates {
                if self.known_store_files.contains(cand) {
                    return Some(TextureKey::asset(cand));
                }
            }
            if let Some(st) = &self.asset_store {
                for cand in &candidates {
                    if st.exists(cand) {
                        return Some(TextureKey::asset(cand));
                    }
                }
            }
            return None;
        }
        for root in &self.asset_roots {
            for cand in &candidates {
                let full = root.join(cand);
                if full.is_file() {
                    return Some(TextureKey::FilePath(full.to_string_lossy().into_owned()));
                }
            }
        }
        if let Some(st) = &self.asset_store {
            for cand in &candidates {
                if st.exists(cand) {
                    return Some(TextureKey::asset(cand));
                }
            }
        }
        None
    }

    pub(crate) fn find_optional_asset_cached(&mut self, rel: &str) -> Option<TextureKey> {
        let clean = rel.trim().trim_start_matches("./").trim_start_matches('/');
        let cache_key = format!("opt:{clean}");
        if let Some(cached) = self.image_path_cache.get(&cache_key) {
            return cached.clone();
        }
        let resolved = self.find_optional_asset(rel);
        self.image_path_cache.insert(cache_key, resolved.clone());
        resolved
    }

    pub(crate) fn resolve_image_key_cached(&mut self, rel: &str) -> Option<TextureKey> {
        let clean = rel.trim().trim_start_matches("./");
        if clean.starts_with("save_thumb://") {
            return Some(TextureKey::Named(clean.to_string()));
        }
        if let Some(cached) = self.image_path_cache.get(clean) {
            return cached.clone();
        }
        let resolved = self.resolve_image_key(rel);
        self.image_path_cache
            .insert(clean.to_string(), resolved.clone());
        resolved
    }

    pub(crate) fn resolve_image_key(&self, rel: &str) -> Option<TextureKey> {
        let clean = rel.trim().trim_start_matches("./");
        if clean.starts_with("save_thumb://") {
            return Some(TextureKey::Named(clean.to_string()));
        }
        if let Some(thumb_path) = clean.strip_prefix("thumb://") {
            let p = PathBuf::from(thumb_path);
            if p.is_absolute() && p.is_file() {
                return Some(saki_renderer::file_thumbnail_key(
                    &p.to_string_lossy(),
                    128,
                ));
            }
            let candidates = self.ui_asset_candidates(thumb_path);
            if candidates.is_empty() {
                return None;
            }
            if self.ui_store_prefix.is_some() {
                for cand in &candidates {
                    if self.known_store_files.contains(cand) {
                        return Some(saki_renderer::asset_thumbnail_key(cand, 128));
                    }
                }
                if let Some(st) = &self.asset_store {
                    for cand in &candidates {
                        if st.exists(cand) {
                            return Some(saki_renderer::asset_thumbnail_key(cand, 128));
                        }
                    }
                }
                return None;
            }
            for root in &self.asset_roots {
                for cand in &candidates {
                    let full = root.join(cand);
                    if full.is_file() {
                        return Some(saki_renderer::file_thumbnail_key(
                            &full.to_string_lossy(),
                            128,
                        ));
                    }
                }
            }
            if let Some(st) = &self.asset_store {
                for cand in &candidates {
                    if st.exists(cand) {
                        return Some(saki_renderer::asset_thumbnail_key(cand, 128));
                    }
                }
            }
            return None;
        }
        let candidates = self.ui_asset_candidates(clean);
        if self.ui_store_prefix.is_some() {
            for cand in &candidates {
                if self.known_store_files.contains(cand) {
                    return Some(TextureKey::asset(cand));
                }
            }
            if let Some(st) = &self.asset_store {
                for cand in &candidates {
                    if st.exists(cand) {
                        return Some(TextureKey::asset(cand));
                    }
                }
            }
            return Some(TextureKey::asset(clean));
        }
        let direct = PathBuf::from(clean);
        if direct.is_absolute() && direct.is_file() {
            return Some(TextureKey::FilePath(direct.to_string_lossy().into_owned()));
        }
        let norm_clean = saki_assets::normalize_logical_asset_path(clean);
        if !norm_clean.is_empty() {
            let p_baked = self.baked_dir.join(&norm_clean);
            if p_baked.is_file() {
                return Some(TextureKey::FilePath(p_baked.to_string_lossy().into_owned()));
            }
        }
        for root in &self.asset_roots {
            for cand in &candidates {
                let full = root.join(cand);
                if full.is_file() {
                    return Some(TextureKey::FilePath(full.to_string_lossy().into_owned()));
                }
            }
        }
        if let Some(st) = &self.asset_store {
            for cand in &candidates {
                if st.exists(cand) {
                    return Some(TextureKey::asset(cand));
                }
            }
        }
        Some(TextureKey::asset(clean))
    }
}

pub(crate) fn normalize_ui_prefix(prefix: &str) -> String {
    prefix
        .replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

pub(crate) fn join_ui_rel(prefix: &str, rel: &str) -> String {
    let clean_rel = rel.replace('\\', "/").trim_start_matches('/').to_string();
    if prefix.is_empty() || clean_rel.starts_with(&format!("{prefix}/")) {
        clean_rel
    } else {
        format!("{prefix}/{clean_rel}")
    }
}

pub(crate) fn canonical_font_alias(family: &str) -> &str {
    let clean = family.trim().trim_matches('"').trim_matches('\'');
    let low = clean.to_ascii_lowercase();
    if low.contains("feihua") {
        "FeiHua Song Ti"
    } else if low.contains("ikob") {
        "Happy Times at the IKOB"
    } else if low == "sourcehansanscn" || low == "sourcehansanscn-bold" {
        "SourceHanSansCN-Bold"
    } else if low == "chilljinshusongpro_soft" {
        "ChillJinshuSongPro_Soft"
    } else {
        family
    }
}

fn resolve_disk_font_path(manifest_path: &str, asset_roots: &[PathBuf]) -> Option<PathBuf> {
    let direct_candidates =
        saki_assets::expand_asset_path_candidates(manifest_path, FONT_SUB_PREFIXES);
    for root in asset_roots {
        for cand in &direct_candidates {
            let full = root.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    let norm = saki_assets::normalize_logical_asset_path(manifest_path);
    if let Some(fname) = Path::new(&norm).file_name().and_then(|s| s.to_str()) {
        if fname != norm {
            let fname_candidates =
                saki_assets::expand_asset_path_candidates(fname, FONT_SUB_PREFIXES);
            for root in asset_roots {
                for cand in &fname_candidates {
                    let full = root.join(cand);
                    if full.is_file() {
                        return Some(full);
                    }
                }
            }
        }
    }
    None
}

fn resolve_store_font_path(
    manifest_path: &str,
    ui_prefix: &str,
    known_files: &HashSet<String>,
    store: &dyn AssetStore,
) -> Option<String> {
    let exists_in_store = |cand: &str| known_files.contains(cand) || store.exists(cand);

    let mut sub_prefixes: Vec<String> = FONT_SUB_PREFIXES.iter().map(|s| (*s).to_string()).collect();
    if !ui_prefix.is_empty() {
        sub_prefixes.push(ui_prefix.to_string());
        sub_prefixes.push(join_ui_rel(ui_prefix, "fonts"));
    }
    let sub_refs: Vec<&str> = sub_prefixes.iter().map(|s| s.as_str()).collect();

    for cand in saki_assets::expand_asset_path_candidates(manifest_path, &sub_refs) {
        if exists_in_store(&cand) {
            return Some(cand);
        }
    }

    let norm = manifest_path.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    for anchor in ["assets/web_overlay/fonts/", "web_overlay/fonts/", "assets/fonts/", "fonts/"] {
        if let Some(pos) = lower.find(anchor) {
            let sub = &norm[pos..];
            for cand in saki_assets::expand_asset_path_candidates(sub, &sub_refs) {
                if exists_in_store(&cand) {
                    return Some(cand);
                }
            }
        }
    }

    let fname = Path::new(&norm).file_name()?.to_str()?;
    for cand in saki_assets::expand_asset_path_candidates(fname, &sub_refs) {
        if exists_in_store(&cand) {
            return Some(cand);
        }
    }

    let suffix = format!("/{fname}");
    known_files
        .iter()
        .find(|f| f.ends_with(&suffix) || *f == fname)
        .cloned()
}
