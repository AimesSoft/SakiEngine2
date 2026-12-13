//! SakiEngine2 Web/WASM 游戏运行时（`wasm32-unknown-unknown` + `wgpu` WebGPU/WebGL2 + `liberika` `erika_web`）。
//!
//! 特点：
//! - 100% 复用桌面引擎核心（`saki_vm` / `saki_ui_native` / `saki_renderer` / `saki_audio` / `saki_assets`）；
//! - 启动前由前端加载页把分块 `.sakipak` 全部预下载并持久化至浏览器 Cache API，运行时零网络等待；
//! - 存档同步通过 `MemorySaveStorage` + 变更队列异步刷盘到浏览器 IndexedDB；
//! - 音频通过 `saki_audio` 软件混音直接推送给 Web Audio `AudioWorkletNode`；
//! - 视频通过事件桥直连 `liberika`（`erika_web`）WebCodecs/WebGL2 硬件播放器。

#[cfg(target_arch = "wasm32")]
mod web_impl {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use base64::Engine as _;
    use js_sys::{Array, Uint8Array};
    use serde::{Deserialize, Serialize};
    use wasm_bindgen::prelude::*;
    use web_sys::HtmlCanvasElement;
    use web_time::Instant;
    use saki_assets::{
        AssetStore, MemoryAssetStore, MemorySaveStorage, SaveMutation, SharedMemorySaveStorage,
    };
    use saki_audio::AudioEngine;
    use saki_renderer::SakiRenderer;
    use saki_scene::{VIRTUAL_HEIGHT, VIRTUAL_WIDTH};
    use saki_ui_native::{CustomUiData, NativeUiRuntime};
    use saki_vm::{
        ActiveScreen, GameVm, GraphicsBackendChoice, HiddenUiGestureAction, HiddenUiGestureState,
        MultiTouchAction, MultiTouchTracker, TouchPhaseKind, UiCommand, UiEvent,
    };

    const SAKI_RUNTIME_STAMP: &str = concat!(
        "SAKI_RUNTIME_STAMP_V1{ver=",
        env!("CARGO_PKG_VERSION"),
        ";src=",
        env!("SAKI_ENGINE_SRC_HASH"),
        ";git=",
        env!("SAKI_ENGINE_GIT_REV"),
        "}"
    );

    #[wasm_bindgen]
    pub fn saki_runtime_build_fingerprint() -> String {
        SAKI_RUNTIME_STAMP.to_string()
    }

    #[derive(Deserialize)]
    struct VideoEntryArg {
        logical_path: String,
        url: String,
    }

    #[derive(Serialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum WebVideoCmd {
        Open {
            url: String,
            looping: bool,
            volume: f32,
        },
        Pause,
        Resume,
        Seek {
            secs: f64,
        },
        SetLooping {
            looping: bool,
        },
        SetVolume {
            volume: f32,
        },
        Stop,
        CinematicOpen {
            url: String,
            looping: bool,
            start_secs: f64,
            playback_rate: f64,
        },
        CinematicStop,
    }

    #[derive(Serialize)]
    #[serde(tag = "mode", rename_all = "snake_case")]
    enum WebVideoLayout {
        Hidden,
        Fullscreen,
        Rect { rect: [f32; 4] },
    }

    #[derive(Serialize)]
    struct WebSaveMutationDto {
        op: &'static str,
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        data_b64: Option<String>,
    }

    #[derive(Serialize)]
    struct WebFrameReport {
        cursor_pointer: bool,
        fullscreen: Option<bool>,
        title: Option<String>,
        video_cmds: Vec<WebVideoCmd>,
        video_layout: WebVideoLayout,
        cinematic_visible: bool,
        cinematic_opacity: f32,
        capture_scene_thumb: bool,
        save_mutations: Vec<WebSaveMutationDto>,
        in_game: bool,
        screen: String,
        backend: String,
    }

    #[wasm_bindgen]
    pub struct WebGameRuntime {
        vm: GameVm,
        ui: NativeUiRuntime,
        custom_ui: CustomUiData,
        renderer: SakiRenderer,
        surface: wgpu::Surface<'static>,
        surface_config: wgpu::SurfaceConfiguration,
        save_store: Arc<MemorySaveStorage>,
        pending_commands: Vec<UiCommand>,
        pending_video_cmds: Vec<WebVideoCmd>,
        pending_fullscreen: Option<bool>,
        last_video_volume: f32,
        last_cinematic_nonce: u64,
        cinematic_active: bool,
        last_anime_video_nonce: u64,
        anime_video_active: bool,
        ctrl_held: bool,
        super_held: bool,
        hold_skip_sent: bool,
        pointer_pos: [f32; 2],
        hidden_ui_gesture: HiddenUiGestureState,
        touch_tracker: MultiTouchTracker,
        gallery_dragging: bool,
        gallery_last_ptr: [f32; 2],
        last_stage_click: Option<Instant>,
        last_splash_click: Option<Instant>,
        cached_scene_thumb: Option<Vec<u8>>,
        last_thumb_pc: Option<usize>,
        active_backend_name: String,
    }

    async fn init_web_wgpu(
        canvas: HtmlCanvasElement,
        preferred_backend: &str,
    ) -> Result<
        (
            wgpu::Surface<'static>,
            wgpu::SurfaceConfiguration,
            SakiRenderer,
            String,
        ),
        String,
    > {
        let width = canvas.width().max(1);
        let height = canvas.height().max(1);

        let candidates: Vec<(wgpu::Backends, &str)> = match preferred_backend.trim().to_ascii_lowercase().as_str() {
            "webgl" | "webgl2" | "gl" => vec![(wgpu::Backends::GL, "WebGL2")],
            "webgpu" => vec![(wgpu::Backends::BROWSER_WEBGPU, "WebGPU")],
            _ => vec![
                (wgpu::Backends::BROWSER_WEBGPU, "WebGPU"),
                (wgpu::Backends::GL, "WebGL2"),
            ],
        };

        let mut last_err = String::new();
        for (backends, label) in candidates {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends,
                ..wgpu::InstanceDescriptor::new_without_display_handle()
            });
            let surface = match instance.create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
            {
                Ok(s) => s,
                Err(e) => {
                    last_err = format!("{label} create_surface 失败: {e}");
                    continue;
                }
            };
            let adapter = match instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                })
                .await
            {
                Ok(a) => a,
                Err(e) => {
                    last_err = format!("{label} request_adapter 失败: {e}");
                    continue;
                }
            };
            let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
            let (device, queue) = match adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("saki_web_device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: limits,
                    memory_hints: wgpu::MemoryHints::Performance,
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                })
                .await
            {
                Ok(pair) => pair,
                Err(e) => {
                    last_err = format!("{label} request_device 失败: {e}");
                    continue;
                }
            };

            let label_for_err = label.to_string();
            device.on_uncaptured_error(Arc::new(move |err: wgpu::Error| {
                web_sys::console::error_1(&JsValue::from_str(&format!(
                    "[saki_web_runtime][{label_for_err} uncaptured error] {err}"
                )));
            }));

            let caps = surface.get_capabilities(&adapter);
            let format = caps
                .formats
                .iter()
                .copied()
                .find(|f| !f.is_srgb())
                .or_else(|| caps.formats.first().copied())
                .unwrap_or(wgpu::TextureFormat::Rgba8Unorm);

            let alpha_mode = caps
                .alpha_modes
                .iter()
                .copied()
                .find(|m| *m == wgpu::CompositeAlphaMode::PreMultiplied)
                .or_else(|| caps.alpha_modes.first().copied())
                .unwrap_or(wgpu::CompositeAlphaMode::Auto);

            let config = wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                width,
                height,
                present_mode: wgpu::PresentMode::AutoVsync,
                alpha_mode,
                view_formats: vec![],
                desired_maximum_frame_latency: 2,
            };
            surface.configure(&device, &config);

            let backend_name = label.to_string();
            let mut renderer = SakiRenderer::from_parts(
                instance,
                adapter,
                device,
                queue,
                backend_name.clone(),
                format,
            )
            .map_err(|e| format!("初始化 SakiRenderer 失败: {e}"))?;
            renderer.external_video_underlay = true;
            renderer.set_texture_budget_bytes(160 * 1024 * 1024);
            return Ok((surface, config, renderer, backend_name));
        }

        Err(format!("WebGPU 与 WebGL2 均不可用: {last_err}"))
    }

    #[wasm_bindgen]
    impl WebGameRuntime {
        /// 异步创建 Web 游戏运行时：接收已下载的全部分块 `.sakipak`、流式视频清单与 IndexedDB 预水合存档。
        pub async fn create(
            canvas: HtmlCanvasElement,
            chunks: Array,
            videos_json: String,
            initial_saves_json: String,
            audio_sample_rate: u32,
            preferred_backend: Option<String>,
        ) -> Result<WebGameRuntime, JsValue> {
            std::panic::set_hook(Box::new(|info| {
                web_sys::console::error_1(&JsValue::from_str(&format!(
                    "[saki_web_runtime panic] {info}"
                )));
            }));
            let mut asset_store = MemoryAssetStore::new();
            for i in 0..chunks.length() {
                let val = chunks.get(i);
                let arr = Uint8Array::new(&val);
                let bytes = arr.to_vec();
                asset_store
                    .add_sakipak_chunk(bytes)
                    .map_err(|e| JsValue::from_str(&format!("解析分块 #{i} 失败: {e}")))?;
            }

            if !videos_json.trim().is_empty() {
                let videos: Vec<VideoEntryArg> = serde_json::from_str(&videos_json)
                    .map_err(|e| JsValue::from_str(&format!("解析视频清单失败: {e}")))?;
                for v in videos {
                    let _ = asset_store.register_media_uri(&v.logical_path, v.url);
                }
            }

            let mut initial_saves = BTreeMap::<String, Vec<u8>>::new();
            if !initial_saves_json.trim().is_empty() {
                if let Ok(map) = serde_json::from_str::<BTreeMap<String, String>>(&initial_saves_json)
                {
                    for (name, b64) in map {
                        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            initial_saves.insert(name, raw);
                        }
                    }
                }
            }

            let save_store = Arc::new(MemorySaveStorage::new(initial_saves));
            let assets_arc: Arc<dyn AssetStore> = Arc::new(asset_store);
            let audio = AudioEngine::new_software(audio_sample_rate.max(8_000));

            let mut vm = GameVm::load_from_store(
                Arc::clone(&assets_arc),
                Box::new(SharedMemorySaveStorage(Arc::clone(&save_store))),
                audio,
            )
            .map_err(|e| JsValue::from_str(&format!("加载游戏虚拟机失败: {e:#}")))?;

            let mut ui = NativeUiRuntime::load_from_store(assets_arc.as_ref(), "ui_baked")
                .map_err(|e| JsValue::from_str(&format!("加载纯数据 UI 失败: {e:#}")))?;
            ui.attach_asset_store(Arc::clone(&assets_arc));

            let (surface, surface_config, mut renderer, active_backend_name) =
                init_web_wgpu(canvas, preferred_backend.as_deref().unwrap_or("auto"))
                    .await
                    .map_err(|e| JsValue::from_str(&e))?;

            vm.ui.settings.active_backend_name = active_backend_name.clone();
            vm.ui.settings.supported_backends = vec![GraphicsBackendChoice::Auto];
            vm.ui.settings.graphics_backend = GraphicsBackendChoice::Auto;

            if let Some(logo_path) = vm.ui.splash.as_ref().map(|s| s.logo_path.clone()) {
                renderer.ensure_asset_texture(vm.assets.as_ref(), &logo_path);
            }
            ui.warm_screen_textures(vm.ui.screen.as_str(), Some(&vm.ui), &mut renderer);

            let mut rt = WebGameRuntime {
                vm,
                ui,
                custom_ui: CustomUiData::default(),
                renderer,
                surface,
                surface_config,
                save_store,
                pending_commands: Vec::new(),
                pending_video_cmds: Vec::new(),
                pending_fullscreen: None,
                last_video_volume: -1.0,
                last_cinematic_nonce: 0,
                cinematic_active: false,
                last_anime_video_nonce: 0,
                anime_video_active: false,
                ctrl_held: false,
                super_held: false,
                hold_skip_sent: false,
                pointer_pos: [640.0, 360.0],
                hidden_ui_gesture: HiddenUiGestureState::new(),
                touch_tracker: MultiTouchTracker::new(),
                gallery_dragging: false,
                gallery_last_ptr: [640.0, 360.0],
                last_stage_click: None,
                last_splash_click: None,
                cached_scene_thumb: None,
                last_thumb_pc: None,
                active_backend_name,
            };
            rt.pump_vm_events();
            Ok(rt)
        }

        pub fn game_title(&self) -> String {
            self.vm.ui.game_title.clone()
        }

        pub fn active_backend(&self) -> String {
            self.active_backend_name.clone()
        }

        pub fn on_resize(&mut self, phys_width: u32, phys_height: u32) {
            let w = phys_width.max(1);
            let h = phys_height.max(1);
            if self.surface_config.width != w || self.surface_config.height != h {
                self.surface_config.width = w;
                self.surface_config.height = h;
                self.surface
                    .configure(&self.renderer.device, &self.surface_config);
            }
        }

        /// 由 Web Audio 音频回调直接拉取混音后的立体声交错浮点 PCM（`L, R, L, R...`）。
        pub fn render_audio(&self, output_interleaved: &mut [f32]) {
            self.vm.audio.render_mixed_stereo(output_interleaved);
        }

        /// 缓存最近一帧纯净剧情画面的 640×360 PNG 字节，用于存档位缩略图。
        pub fn set_cached_scene_thumbnail(&mut self, png_bytes: &[u8]) {
            if !png_bytes.is_empty() {
                self.cached_scene_thumb = Some(png_bytes.to_vec());
            }
        }

        /// 由前端 `liberika` (`erika_web`) 视频播放器上报当前进度与状态。
        pub fn on_video_progress(&mut self, pos_secs: f32, dur_secs: f32, playing: bool) {
            self.vm
                .update_gallery_film_progress(pos_secs, dur_secs, playing);
        }

        /// 由前端 `liberika` (`erika_web`) 在影片播放结束或出错时回调。
        pub fn on_video_ended(&mut self) {
            self.vm.on_video_ended();
            self.pump_vm_events();
        }

        pub fn on_pointer_move(&mut self, vx: f32, vy: f32) {
            self.pointer_pos = [vx, vy];
            if self.vm.ui.is_splash_blocking() {
                return;
            }
            let nx = (vx / VIRTUAL_WIDTH) * 2.0 - 1.0;
            let ny = (vy / VIRTUAL_HEIGHT) * 2.0 - 1.0;
            self.vm.scene.set_mouse_position(nx, ny);
            if self.vm.ui.screen == ActiveScreen::Dialogue
                && self.vm.ui.dialogue.hidden
                && self.hidden_ui_gesture.is_pointer_down()
            {
                if let HiddenUiGestureAction::Pan { dx, dy } =
                    self.hidden_ui_gesture.on_pointer_move([vx, vy])
                {
                    self.vm.handle_hidden_ui_drag(dx, dy);
                }
                return;
            }
            if self.gallery_dragging && self.vm.ui.screen == ActiveScreen::Gallery {
                let dx = vx - self.gallery_last_ptr[0];
                let dy = vy - self.gallery_last_ptr[1];
                self.gallery_last_ptr = [vx, vy];
                self.pending_commands.push(UiCommand::GalleryPanCamera(dx, dy));
            }
            self.ui.on_pointer_move(vx, vy, &mut self.pending_commands);
            self.flush_ui_sounds();
        }

        pub fn on_pointer_down(&mut self, vx: f32, vy: f32, button: u8) {
            self.pointer_pos = [vx, vy];
            if self.vm.ui.is_splash_blocking() {
                if button == 0 {
                    let now = Instant::now();
                    let doubled = self
                        .last_splash_click
                        .is_some_and(|prev| now.duration_since(prev).as_millis() < 400);
                    self.last_splash_click = Some(now);
                    if doubled {
                        self.pending_commands.push(UiCommand::SkipSplash);
                    }
                }
                return;
            }
            match button {
                0 => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.dialogue.hidden
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.vm.cancel_hidden_ui_fling();
                        self.hidden_ui_gesture.on_pointer_down([vx, vy]);
                        return;
                    }
                    let consumed = self.ui.on_pointer_down(vx, vy, &mut self.pending_commands);
                    self.flush_ui_sounds();
                    if !consumed && self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.pending_commands.push(UiCommand::Advance);
                    } else if !consumed && self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    } else if !consumed
                        && self.vm.ui.screen == ActiveScreen::Gallery
                        && self.ui.is_pointer_in_gallery_stage(vx, vy)
                    {
                        let now = Instant::now();
                        let is_dbl = self
                            .last_stage_click
                            .is_some_and(|prev| now.duration_since(prev).as_millis() <= 320);
                        self.last_stage_click = Some(now);
                        if is_dbl {
                            self.pending_commands.push(UiCommand::GalleryResetCamera);
                            self.gallery_dragging = false;
                        } else {
                            self.gallery_dragging = true;
                            self.gallery_last_ptr = [vx, vy];
                        }
                    }
                }
                2 => {
                    if self.ui.close_open_dropdown() {
                        return;
                    }
                    if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::ConfirmCancel);
                    } else if self.vm.ui.screen == ActiveScreen::Gallery
                        && self.vm.ui.gallery.viewer_kind.is_some()
                    {
                        self.pending_commands.push(UiCommand::GalleryToggleViewerUi);
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.hidden_ui_gesture.reset();
                        if self.vm.ui.dialogue.hidden {
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands.push(UiCommand::ToggleHideUi);
                        }
                    } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                        self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::CloseOverlay);
                    }
                }
                _ => {}
            }
        }

        pub fn on_pointer_up(&mut self, vx: f32, vy: f32, button: u8) {
            self.pointer_pos = [vx, vy];
            if self.vm.ui.is_splash_blocking() {
                return;
            }
            if button == 0 {
                if self.hidden_ui_gesture.is_pointer_down() {
                    match self.hidden_ui_gesture.on_pointer_up([vx, vy]) {
                        HiddenUiGestureAction::ExitHiddenUi => {
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        }
                        HiddenUiGestureAction::Fling { vx, vy } => {
                            self.vm.handle_hidden_ui_fling(vx, vy);
                        }
                        HiddenUiGestureAction::Pan { .. } | HiddenUiGestureAction::None => {}
                    }
                    return;
                }
                self.gallery_dragging = false;
                self.ui
                    .on_pointer_up(vx, vy, &self.vm.ui, &mut self.pending_commands);
                self.flush_ui_sounds();
            }
        }

        pub fn on_scroll(&mut self, delta_y: f32) {
            if self.vm.ui.is_splash_blocking() {
                return;
            }
            if self.vm.ui.screen == ActiveScreen::Dialogue
                && self.vm.ui.confirm.is_none()
                && !self.vm.ui.video_playing
                && self.vm.ui.dialogue.hidden
            {
                self.vm
                    .handle_hidden_ui_scroll(self.pointer_pos[0], self.pointer_pos[1], delta_y);
                return;
            }
            if self.vm.ui.screen == ActiveScreen::Dialogue
                && self.vm.ui.confirm.is_none()
                && !self.vm.ui.video_playing
                && !self.vm.ui.dialogue.hidden
            {
                if delta_y > 0.2 {
                    if self.vm.ui.settings.mouse_wheel_mode == "rollback" {
                        self.pending_commands.push(UiCommand::Rollback);
                    } else {
                        self.pending_commands
                            .push(UiCommand::OpenScreen(ActiveScreen::History));
                    }
                } else if delta_y < -0.2 {
                    self.pending_commands.push(UiCommand::Advance);
                }
            } else if self.vm.ui.screen == ActiveScreen::Gallery
                && self
                    .ui
                    .is_pointer_in_gallery_stage(self.pointer_pos[0], self.pointer_pos[1])
            {
                self.pending_commands
                    .push(UiCommand::GalleryZoomCamera(delta_y * 0.14));
            } else {
                self.ui.on_scroll(delta_y);
            }
        }

        pub fn on_pinch(
            &mut self,
            vx: f32,
            vy: f32,
            scale_factor: f32,
            pan_dx: f32,
            pan_dy: f32,
        ) {
            self.pointer_pos = [vx, vy];
            if self.vm.ui.is_splash_blocking() {
                return;
            }
            if self.vm.ui.screen == ActiveScreen::Dialogue
                && self.vm.ui.confirm.is_none()
                && !self.vm.ui.video_playing
                && self.vm.ui.dialogue.hidden
            {
                self.hidden_ui_gesture.reset();
                self.vm
                    .handle_hidden_ui_pinch(vx, vy, scale_factor, pan_dx, pan_dy);
            }
        }

        pub fn on_pointer_cancel(&mut self) {
            self.hidden_ui_gesture.reset();
            self.gallery_dragging = false;
            self.ui.cancel_drag();
        }

        /// Web 触屏多点触控入口：`phase` 为 `0=Started, 1=Moved, 2=Ended, 3=Cancelled`。
        pub fn on_touch(&mut self, id: u32, phase: u8, vx: f32, vy: f32) {
            let kind = match phase {
                0 => TouchPhaseKind::Started,
                1 => TouchPhaseKind::Moved,
                2 => TouchPhaseKind::Ended,
                3 => TouchPhaseKind::Cancelled,
                _ => return,
            };
            match self.touch_tracker.on_touch(id as u64, kind, [vx, vy]) {
                MultiTouchAction::PointerDown { pos } => self.on_pointer_down(pos[0], pos[1], 0),
                MultiTouchAction::PointerMove { pos } => self.on_pointer_move(pos[0], pos[1]),
                MultiTouchAction::PointerUp { pos } => self.on_pointer_up(pos[0], pos[1], 0),
                MultiTouchAction::CancelPointer => self.on_pointer_cancel(),
                MultiTouchAction::Pinch {
                    anchor,
                    scale_factor,
                    pan_dx,
                    pan_dy,
                } => {
                    self.on_pinch(anchor[0], anchor[1], scale_factor, pan_dx, pan_dy);
                }
                MultiTouchAction::None => {}
            }
        }

        pub fn on_focus(&mut self, focused: bool) {
            if !focused {
                self.ctrl_held = false;
                self.super_held = false;
                if self.touch_tracker.reset() {
                    self.on_pointer_cancel();
                } else {
                    self.hidden_ui_gesture.reset();
                }
                self.sync_hold_skip();
            }
        }

        pub fn on_key(
            &mut self,
            key: &str,
            pressed: bool,
            ctrl: bool,
            _shift: bool,
            alt: bool,
            meta: bool,
        ) {
            self.ctrl_held = ctrl;
            self.super_held = meta;
            if key == "Control" || key == "Meta" {
                self.sync_hold_skip();
                return;
            }
            self.sync_hold_skip();
            if !pressed {
                return;
            }
            let has_cmd_mod = ctrl || meta || alt;
            if self.vm.ui.is_splash_blocking() {
                if key == "F11" {
                    let next = !self.vm.ui.settings.fullscreen;
                    self.pending_commands.push(UiCommand::SetFullscreen(next));
                }
                return;
            }
            match key {
                " " | "Enter" if !has_cmd_mod => {
                    if self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    } else if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(saki_vm::UiSoundKind::Confirm);
                        self.pending_commands.push(UiCommand::ConfirmAccept);
                    } else if self.vm.ui.screen == ActiveScreen::Gallery {
                        if self.vm.ui.gallery.viewer_kind.as_deref() == Some("film") {
                            self.pending_commands.push(UiCommand::GalleryFilmTogglePause);
                        } else if self.vm.ui.gallery.tab == "music" {
                            self.pending_commands.push(UiCommand::GalleryMusicTogglePause);
                        }
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.dialogue.hidden {
                            self.hidden_ui_gesture.reset();
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands.push(UiCommand::Advance);
                        }
                    }
                }
                "ArrowLeft" if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Gallery {
                        match self.vm.ui.gallery.viewer_kind.as_deref() {
                            Some("cg" | "background") => {
                                self.pending_commands.push(UiCommand::GalleryCgDiffDelta(-1))
                            }
                            Some("portrait") => self
                                .pending_commands
                                .push(UiCommand::GalleryStepExpression(-1)),
                            Some("film") => {
                                let dur = self.vm.ui.gallery.film_duration.max(1.0);
                                let next =
                                    ((self.vm.ui.gallery.film_position - 5.0) / dur).clamp(0.0, 1.0);
                                self.pending_commands.push(UiCommand::GalleryFilmSeek(next));
                            }
                            _ => {}
                        }
                    }
                }
                "ArrowRight" if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Gallery {
                        match self.vm.ui.gallery.viewer_kind.as_deref() {
                            Some("cg" | "background") => {
                                self.pending_commands.push(UiCommand::GalleryCgDiffDelta(1))
                            }
                            Some("portrait") => self
                                .pending_commands
                                .push(UiCommand::GalleryStepExpression(1)),
                            Some("film") => {
                                let dur = self.vm.ui.gallery.film_duration.max(1.0);
                                let next =
                                    ((self.vm.ui.gallery.film_position + 5.0) / dur).clamp(0.0, 1.0);
                                self.pending_commands.push(UiCommand::GalleryFilmSeek(next));
                            }
                            _ => {}
                        }
                    }
                }
                "ArrowDown" if !has_cmd_mod => {
                    if self.vm.ui.confirm.is_some() || self.vm.ui.video_playing {
                        return;
                    }
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.pending_commands.push(UiCommand::Advance);
                    } else {
                        self.ui.on_scroll_first(-2.5);
                    }
                }
                "ArrowUp" if !has_cmd_mod => {
                    if self.vm.ui.confirm.is_some() || self.vm.ui.video_playing {
                        return;
                    }
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.settings.mouse_wheel_mode == "rollback" {
                            self.pending_commands.push(UiCommand::Rollback);
                        } else {
                            self.pending_commands
                                .push(UiCommand::OpenScreen(ActiveScreen::History));
                        }
                    } else {
                        self.ui.on_scroll_first(2.5);
                    }
                }
                "Tab" if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::ToggleSkip);
                    }
                }
                "Escape" => {
                    if self.ui.close_open_dropdown() {
                        return;
                    }
                    if self.vm.ui.video_playing {
                        self.pending_commands.push(UiCommand::SkipVideo);
                    } else if self.vm.ui.confirm.is_some() {
                        self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::ConfirmCancel);
                    } else if self.vm.ui.screen == ActiveScreen::Dialogue {
                        if self.vm.ui.dialogue.hidden {
                            self.hidden_ui_gesture.reset();
                            self.pending_commands.push(UiCommand::ExitHiddenUi);
                        } else {
                            self.pending_commands
                                .push(UiCommand::OpenScreen(ActiveScreen::Settings));
                        }
                    } else if self.vm.ui.screen != ActiveScreen::MainMenu {
                        self.vm.play_ui_sound(saki_vm::UiSoundKind::Cancel);
                        self.pending_commands.push(UiCommand::CloseOverlay);
                    }
                }
                "PageUp" if !has_cmd_mod => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::Rollback);
                    }
                }
                "F5" => {
                    if self.vm.ui.in_game {
                        self.pending_commands.push(UiCommand::QuickSave);
                    }
                }
                "F9" => {
                    self.pending_commands.push(UiCommand::QuickLoad);
                }
                "F11" => {
                    let next = !self.vm.ui.settings.fullscreen;
                    self.pending_commands.push(UiCommand::SetFullscreen(next));
                }
                k if !has_cmd_mod && k.eq_ignore_ascii_case("a") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands.push(UiCommand::ToggleAuto);
                    }
                }
                k if !has_cmd_mod && k.eq_ignore_ascii_case("l") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue
                        && self.vm.ui.confirm.is_none()
                        && !self.vm.ui.video_playing
                    {
                        self.pending_commands
                            .push(UiCommand::OpenScreen(ActiveScreen::History));
                    }
                }
                k if !has_cmd_mod && k.eq_ignore_ascii_case("h") => {
                    if self.vm.ui.screen == ActiveScreen::Dialogue {
                        self.hidden_ui_gesture.reset();
                        self.pending_commands.push(UiCommand::ToggleHideUi);
                    } else if self.vm.ui.screen == ActiveScreen::Gallery
                        && self.vm.ui.gallery.viewer_kind.is_some()
                    {
                        self.pending_commands.push(UiCommand::GalleryToggleViewerUi);
                    }
                }
                _ => {}
            }
        }

        /// 推进一帧逻辑、渲染至 Web Canvas 并返回给前端壳层的同步状态 JSON。
        pub fn tick_and_render(&mut self, dt_secs: f32) -> String {
            let dt = dt_secs.clamp(0.001, 0.05);
            self.hidden_ui_gesture.tick(dt);
            if !self.vm.ui.dialogue.hidden || self.vm.ui.screen != ActiveScreen::Dialogue {
                self.hidden_ui_gesture.reset();
            }

            let queued = std::mem::take(&mut self.pending_commands);
            for cmd in queued {
                let need_shot = matches!(cmd, UiCommand::SaveSlot(_) | UiCommand::QuickSave)
                    || (matches!(cmd, UiCommand::ClickSaveSlot(_))
                        && self.vm.ui.screen == ActiveScreen::Save)
                    || (matches!(cmd, UiCommand::ConfirmAccept)
                        && self.vm.ui.confirm.as_ref().is_some_and(|c| {
                            c.confirm_action.starts_with("save_slot:")
                                || c.confirm_action.starts_with("click_save_slot:")
                        }));
                let shot = if need_shot {
                    self.cached_scene_thumb.clone()
                } else {
                    None
                };
                self.vm.dispatch(cmd, shot.as_deref());
            }
            self.pump_vm_events();

            self.vm.tick(dt);
            self.pump_vm_events();
            self.sync_hold_skip();

            if self.cinematic_active && self.vm.scene.cinematic_video.is_none() {
                self.cinematic_active = false;
                if !self.anime_video_active {
                    self.pending_video_cmds.push(WebVideoCmd::CinematicStop);
                }
            }
            let wants_anime_video = self
                .vm
                .scene
                .anime_overlay
                .as_ref()
                .is_some_and(|a| a.is_video && !a.finished);
            if self.anime_video_active && !wants_anime_video {
                self.anime_video_active = false;
                if !self.cinematic_active {
                    self.pending_video_cmds.push(WebVideoCmd::CinematicStop);
                }
            }

            // 同步视频有效音量给前端 liberika Player
            let eff_video_vol = self.effective_video_volume();
            if (eff_video_vol - self.last_video_volume).abs() > 0.005 {
                self.last_video_volume = eff_video_vol;
                self.pending_video_cmds.push(WebVideoCmd::SetVolume {
                    volume: eff_video_vol,
                });
            }

            let target_size = (self.surface_config.width, self.surface_config.height);
            let frame_out = self.ui.build_frame(
                dt,
                target_size,
                &self.vm.ui,
                &self.custom_ui,
                &mut self.renderer,
            );

            match self.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(frame)
                | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                    let view = frame
                        .texture
                        .create_view(&wgpu::TextureViewDescriptor::default());
                    self.renderer.render_frame(
                        &view,
                        target_size,
                        Some(&self.vm.scene),
                        Some(self.vm.assets.as_ref()),
                        self.vm.ui.video_playing,
                        &frame_out.draw_commands,
                    );
                    frame.present();
                }
                wgpu::CurrentSurfaceTexture::Lost | wgpu::CurrentSurfaceTexture::Outdated => {
                    self.surface
                        .configure(&self.renderer.device, &self.surface_config);
                }
                _ => {}
            }

            let gallery_film_open = self.vm.ui.screen == ActiveScreen::Gallery
                && self.vm.ui.gallery.viewer_kind.as_deref() == Some("film");
            let video_layout = if self.vm.ui.video_playing {
                WebVideoLayout::Fullscreen
            } else if gallery_film_open {
                if let Some(rect) = self.renderer.last_video_rect {
                    WebVideoLayout::Rect { rect }
                } else {
                    WebVideoLayout::Hidden
                }
            } else {
                WebVideoLayout::Hidden
            };

            let (cinematic_visible, cinematic_opacity) = self
                .vm
                .scene
                .cinematic_video
                .as_ref()
                .map(|cv| {
                    let op = cv.effective_opacity();
                    (self.cinematic_active && !self.vm.ui.video_playing && op > 0.002, op)
                })
                .filter(|(vis, _)| *vis)
                .unwrap_or_else(|| {
                    let anime_vis = self.anime_video_active
                        && wants_anime_video
                        && !self.vm.ui.video_playing;
                    (anime_vis, if anime_vis { 1.0 } else { 0.0 })
                });

            let capture_scene_thumb = self.vm.ui.in_game
                && self.vm.ui.screen == ActiveScreen::Dialogue
                && !self.vm.ui.video_playing
                && self.last_thumb_pc != Some(self.vm.current_pc());
            if capture_scene_thumb {
                self.last_thumb_pc = Some(self.vm.current_pc());
            }

            let save_mutations: Vec<WebSaveMutationDto> = self
                .save_store
                .take_mutations()
                .into_iter()
                .map(|m| match m {
                    SaveMutation::Write { name, data } => WebSaveMutationDto {
                        op: "write",
                        name,
                        data_b64: Some(base64::engine::general_purpose::STANDARD.encode(data)),
                    },
                    SaveMutation::Delete { name } => WebSaveMutationDto {
                        op: "delete",
                        name,
                        data_b64: None,
                    },
                })
                .collect();

            let report = WebFrameReport {
                cursor_pointer: !self.vm.ui.is_splash_blocking() && self.ui.has_hovered_target(),
                fullscreen: self.pending_fullscreen.take(),
                title: None,
                video_cmds: std::mem::take(&mut self.pending_video_cmds),
                video_layout,
                cinematic_visible,
                cinematic_opacity,
                capture_scene_thumb,
                save_mutations,
                in_game: self.vm.ui.in_game,
                screen: self.vm.ui.screen.as_str().to_string(),
                backend: self.active_backend_name.clone(),
            };

            serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
        }
    }

    impl WebGameRuntime {
        fn flush_ui_sounds(&mut self) {
            for sfx in self.ui.take_ui_sounds() {
                self.vm.play_ui_sound(sfx);
            }
        }

        fn effective_video_volume(&self) -> f32 {
            let v = self.vm.audio.volumes();
            if v.muted {
                return 0.0;
            }
            let gallery_scale = if self.vm.ui.screen == ActiveScreen::Gallery
                && self.vm.ui.gallery.viewer_kind.as_deref() == Some("film")
            {
                self.vm.ui.gallery.film_volume
            } else {
                1.0
            };
            (saki_audio::perceptual_volume_gain(v.master)
                * saki_audio::perceptual_volume_gain(v.music)
                * gallery_scale)
            .clamp(0.0, 1.0)
        }

        fn sync_hold_skip(&mut self) {
            let in_dialogue_ctx = self.vm.ui.screen == ActiveScreen::Dialogue
                && self.vm.ui.confirm.is_none()
                && !self.vm.ui.video_playing
                && !self.vm.ui.dialogue.hidden;
            let want_skip = (self.ctrl_held || self.super_held) && in_dialogue_ctx;
            if want_skip != self.hold_skip_sent {
                self.hold_skip_sent = want_skip;
                self.pending_commands.push(UiCommand::SetHoldSkip(want_skip));
            }
        }

        fn pump_vm_events(&mut self) {
            let events = self.vm.take_events();
            for ev in events {
                match ev {
                    UiEvent::QuitRequested => {
                        self.vm.flush_persistent();
                        self.vm.show_toast("网页版直接关闭标签页即可退出");
                    }
                    UiEvent::ToggleFullscreen(fs) => {
                        self.pending_fullscreen = Some(fs);
                    }
                    UiEvent::SetAspectRatio(_) => {
                        // 网页版画布宽高比由浏览器视口与舞台投影自适应管理
                    }
                    UiEvent::RequestBackendSwitch(_) => {
                        self.vm.show_toast("网页版由浏览器自动管理 WebGPU / WebGL2 后端");
                    }
                    UiEvent::PlayVideo { path, looping } => {
                        let vol = self.effective_video_volume();
                        self.last_video_volume = vol;
                        self.pending_video_cmds.push(WebVideoCmd::Open {
                            url: path,
                            looping,
                            volume: vol,
                        });
                    }
                    UiEvent::PauseVideo => {
                        self.pending_video_cmds.push(WebVideoCmd::Pause);
                    }
                    UiEvent::ResumeVideo => {
                        self.pending_video_cmds.push(WebVideoCmd::Resume);
                    }
                    UiEvent::SeekVideo(secs) => {
                        self.pending_video_cmds.push(WebVideoCmd::Seek { secs });
                    }
                    UiEvent::SetVideoLooping(looping) => {
                        self.pending_video_cmds
                            .push(WebVideoCmd::SetLooping { looping });
                    }
                    UiEvent::StopVideo => {
                        self.pending_video_cmds.push(WebVideoCmd::Stop);
                    }
                    UiEvent::PlayCinematicVideo {
                        path,
                        looping,
                        start_secs,
                        playback_rate,
                        nonce,
                    } => {
                        if self.cinematic_active && self.last_cinematic_nonce == nonce {
                            continue;
                        }
                        self.cinematic_active = true;
                        self.last_cinematic_nonce = nonce;
                        self.pending_video_cmds.push(WebVideoCmd::CinematicOpen {
                            url: path,
                            looping,
                            start_secs,
                            playback_rate,
                        });
                    }
                    UiEvent::StopCinematicVideo => {
                        self.cinematic_active = false;
                        if !self.anime_video_active {
                            self.pending_video_cmds.push(WebVideoCmd::CinematicStop);
                        }
                    }
                    UiEvent::PlayAnimeVideo {
                        path,
                        looping,
                        keep: _,
                        nonce,
                    } => {
                        if self.anime_video_active && self.last_anime_video_nonce == nonce {
                            continue;
                        }
                        self.anime_video_active = true;
                        self.last_anime_video_nonce = nonce;
                        if !self.cinematic_active {
                            self.pending_video_cmds.push(WebVideoCmd::CinematicOpen {
                                url: path,
                                looping,
                                start_secs: 0.0,
                                playback_rate: 1.0,
                            });
                        }
                    }
                    UiEvent::StopAnimeVideo => {
                        if self.anime_video_active {
                            self.anime_video_active = false;
                            if !self.cinematic_active {
                                self.pending_video_cmds.push(WebVideoCmd::CinematicStop);
                            }
                        }
                    }
                }
            }
        }
    }
}
