use saki_renderer::{SakiRenderer, UiBlurStyle, UiCompositeLayer, UiDrawCommand};
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::geom::{compute_contain_rect, compute_cover_uv};

impl NativeUiRuntime {
    pub(crate) fn render_gallery_character_stage(
        &mut self,
        rect: [f32; 4],
        alpha: f32,
        fullscreen: bool,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let g = &state.gallery;
        cmds.push(UiDrawCommand::PushClip(rect));

        // 1. 场景背景（含 GPU 实时模糊）或时段氛围渐变
        if let Some(scene_var) = g.active_character_scene_variant() {
            if let Some(tex_key) = self.resolve_image_key_cached(&scene_var.path) {
                self.ensure_resolved_texture(&tex_key, renderer);
                let uv = renderer
                    .texture_size(&tex_key)
                    .map(|(tw, th)| compute_cover_uv(tw as f32, th as f32, rect[2], rect[3]))
                    .unwrap_or([0.0, 0.0, 1.0, 1.0]);
                if g.char_scene_blur > 0.5 {
                    self.gal_stage_bg_trans.reset();
                    cmds.push(UiDrawCommand::BlurredTexture {
                        rect,
                        uv,
                        texture: tex_key,
                        blur_uv: (g.char_scene_blur / 100.0).clamp(0.0, 1.0) * 0.045,
                        brightness: -0.04,
                        saturation: 1.0,
                        alpha,
                        style: if g.char_scene_blur_style == "frosted" {
                            UiBlurStyle::FrostedGlass
                        } else {
                            UiBlurStyle::Gaussian
                        },
                    });
                } else {
                    let bg_layers = vec![UiCompositeLayer {
                        texture: tex_key.clone(),
                        is_multiply: false,
                        y_offset: 0.0,
                    }];
                    let (from_layers, to_layers, blend_t) =
                        self.gal_stage_bg_trans.step_and_resolve(
                            self.last_frame_dt,
                            "stage_bg",
                            &scene_var.path,
                            bg_layers,
                            0.30,
                            true,
                            self.frame_seq,
                        );
                    if !from_layers.is_empty() {
                        cmds.push(UiDrawCommand::CompositeBlend {
                            rect,
                            uv,
                            from_layers,
                            to_layers,
                            blend_t,
                            alpha,
                        });
                    } else {
                        cmds.push(UiDrawCommand::Quad {
                            rect,
                            uv,
                            color: [1.0, 1.0, 1.0, alpha],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: Some(tex_key),
                        });
                    }
                }
            }
        } else if state.is_sks_project && !fullscreen {
            self.gal_stage_bg_trans.reset();
            // SKS 角色鉴赏中心舞台：暗灰青色底板 + 青色径向微光渐晕
            cmds.push(UiDrawCommand::Quad {
                rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [16.0 / 255.0, 22.0 / 255.0, 30.0 / 255.0, 0.24 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    rect[0] + rect[2] * 0.12,
                    rect[1] + rect[3] * 0.05,
                    rect[2] * 0.76,
                    rect[3] * 0.76,
                ],
                color: [78.0 / 255.0, 192.0 / 255.0, 202.0 / 255.0, 0.24 * alpha],
                power: 1.8,
            });
        } else if !state.is_sks_project || fullscreen {
            self.gal_stage_bg_trans.reset();
            let (top_color, bottom_color) = match g.char_time.as_str() {
                "dusk" => (
                    [0.27, 0.18, 0.16, 0.96 * alpha],
                    [0.10, 0.07, 0.11, 0.98 * alpha],
                ),
                "night" => (
                    [0.06, 0.08, 0.15, 0.98 * alpha],
                    [0.02, 0.025, 0.055, 0.99 * alpha],
                ),
                _ => (
                    [0.16, 0.21, 0.30, 0.96 * alpha],
                    [0.07, 0.10, 0.16, 0.98 * alpha],
                ),
            };
            cmds.push(UiDrawCommand::VerticalGradient {
                rect,
                top_color,
                bottom_color,
            });
        }

        // 2. 统一构造角色多图层立绘（SKS [pose, expr(with y_offset), hat] 与非 SKS 多图层）并经 CompositeBlend 交叉淡化
        let mut char_rect = [0.0f32; 4];
        let mut ui_layers: Vec<UiCompositeLayer> = Vec::new();
        if state.is_sks_project {
            if let Some(ch) = g.active_character() {
                let outfit = ch
                    .outfits
                    .get(g.char_outfit)
                    .or_else(|| ch.outfits.first());
                let expr = ch
                    .expressions
                    .get(g.char_expression)
                    .or_else(|| ch.expressions.first());
                let nat_w = if ch.size[0] > 0 { ch.size[0] as f32 } else { 1080.0 };
                let nat_h = if ch.size[1] > 0 { ch.size[1] as f32 } else { 1920.0 };
                let fit = compute_contain_rect(nat_w, nat_h, rect[2], rect[3]);
                let zoom = if fullscreen {
                    (g.char_zoom * g.viewer_zoom).clamp(0.5, 4.0)
                } else {
                    g.char_zoom.clamp(0.5, 3.5)
                };
                let pan = if fullscreen {
                    [g.char_pan[0] + g.viewer_pan[0], g.char_pan[1] + g.viewer_pan[1]]
                } else {
                    g.char_pan
                };
                let draw_w = fit[2] * zoom;
                let draw_h = fit[3] * zoom;
                let draw_x = rect[0] + (rect[2] - draw_w) * 0.5 + pan[0];
                let draw_y = rect[1] + (rect[3] - draw_h) * 0.5 + pan[1];
                char_rect = [draw_x, draw_y, draw_w, draw_h];
                let y_offset = outfit.map(|o| o.y_offset).unwrap_or(0.0);

                let layer_specs: [(&str, f32); 3] = [
                    (outfit.map(|o| o.path.as_str()).unwrap_or(""), 0.0),
                    (expr.map(|e| e.path.as_str()).unwrap_or(""), y_offset),
                    (
                        outfit.and_then(|o| o.overlay_path.as_deref()).unwrap_or(""),
                        0.0,
                    ),
                ];
                for (path, layer_y_off) in layer_specs {
                    if path.is_empty() {
                        continue;
                    }
                    if let Some(tex_key) = self.resolve_image_key_cached(path) {
                        self.ensure_resolved_texture(&tex_key, renderer);
                        ui_layers.push(UiCompositeLayer {
                            texture: tex_key,
                            is_multiply: false,
                            y_offset: layer_y_off,
                        });
                    }
                }
            }
        } else {
            // 2b. 多图层立绘零接缝 GPU 预合成（含姿势/服装/表情/眼部细节/腮红眼泪/时段乘算光影 + 动态运动 + 缩放平移）
            let layers = g.active_character_layers();
            if !layers.is_empty() {
                let (nat_w, nat_h) = g
                    .active_character()
                    .map(|c| {
                        (
                            if c.size[0] > 0 { c.size[0] as f32 } else { 2062.0 },
                            if c.size[1] > 0 { c.size[1] as f32 } else { 3998.0 },
                        )
                    })
                    .unwrap_or((2062.0, 3998.0));
                let aspect = nat_w / nat_h.max(1.0);
                let (motion_x, motion_y, breath_scale) = match g.char_motion.as_str() {
                    "vertical" => (0.0, (self.clock * 2.2).sin() * 10.0, 1.0),
                    "horizontal" => ((self.clock * 1.8).sin() * 14.0, 0.0, 1.0),
                    "breath" => (0.0, 0.0, 1.0 + (self.clock * 2.1).sin() * 0.012),
                    _ => (0.0, 0.0, 1.0),
                };
                let zoom = if fullscreen {
                    (g.char_zoom * g.viewer_zoom * breath_scale).clamp(0.5, 4.0)
                } else {
                    (g.char_zoom * breath_scale).clamp(0.5, 3.5)
                };
                let pan = if fullscreen {
                    [g.char_pan[0] + g.viewer_pan[0], g.char_pan[1] + g.viewer_pan[1]]
                } else {
                    g.char_pan
                };
                let base_h = rect[3] * 1.24;
                let draw_h = base_h * zoom;
                let draw_w = draw_h * aspect;
                let draw_x = rect[0] + (rect[2] - draw_w) * 0.5 + pan[0] + motion_x;
                let draw_y =
                    rect[1] + rect[3] * 0.04 + (base_h - draw_h) * 0.16 + pan[1] + motion_y;
                char_rect = [draw_x, draw_y, draw_w, draw_h];
                for (path, is_multiply) in layers {
                    if path.is_empty() {
                        continue;
                    }
                    if let Some(tex_key) = self.resolve_image_key_cached(&path) {
                        self.ensure_resolved_texture(&tex_key, renderer);
                        ui_layers.push(UiCompositeLayer {
                            texture: tex_key,
                            is_multiply,
                            y_offset: 0.0,
                        });
                    }
                }
            }
        }

        if !ui_layers.is_empty() {
            let ch_id = g.active_character().map(|c| c.id.as_str()).unwrap_or("");
            let extras_snap = g.char_extras.join(",");
            let variant_key = format!(
                "{}:{ch_id}:{}:{}:{}:{}:{extras_snap}",
                g.char_pose, g.char_outfit, g.char_expression, g.char_time, g.char_detail
            );
            let (from_layers, to_layers, blend_t) = self.gal_char_trans.step_and_resolve(
                self.last_frame_dt,
                "char_stage",
                &variant_key,
                ui_layers,
                0.30,
                true,
                self.frame_seq,
            );
            cmds.push(UiDrawCommand::CompositeBlend {
                rect: char_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                from_layers,
                to_layers,
                blend_t,
                alpha,
            });
        }

        cmds.push(UiDrawCommand::PopClip);
    }

    pub(crate) fn render_gallery_viewer_canvas(
        &mut self,
        rect: [f32; 4],
        alpha: f32,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let g = &state.gallery;
        cmds.push(UiDrawCommand::Quad {
            rect,
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.02, 0.024, 0.036, 0.98 * alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        match g.viewer_kind.as_deref() {
            Some("cg") => {
                let layers = g.active_viewer_cg_layers();
                if !layers.is_empty() {
                    let base_aspect = 16.0f32 / 9.0f32;
                    let rect_aspect = rect[2] / rect[3].max(1.0);
                    let (base_w, base_h) = if base_aspect > rect_aspect {
                        (rect[2], rect[2] / base_aspect)
                    } else {
                        (rect[3] * base_aspect, rect[3])
                    };
                    let zoom = g.viewer_zoom.clamp(1.0, 3.0);
                    let draw_w = base_w * zoom;
                    let draw_h = base_h * zoom;
                    let draw_x = rect[0] + (rect[2] - draw_w) * 0.5 + g.viewer_pan[0];
                    let draw_y = rect[1] + (rect[3] - draw_h) * 0.5 + g.viewer_pan[1];
                    let mut ui_layers = Vec::with_capacity(layers.len());
                    for (path, is_multiply) in &layers {
                        if let Some(tex_key) = self.resolve_image_key_cached(path) {
                            self.ensure_resolved_texture(&tex_key, renderer);
                            ui_layers.push(UiCompositeLayer {
                                texture: tex_key,
                                is_multiply: *is_multiply,
                                y_offset: 0.0,
                            });
                        }
                    }
                    if !ui_layers.is_empty() {
                        let cg_id = g.active_viewer_cg().map(|c| c.id.as_str()).unwrap_or("");
                        let scope_key = format!("cg:{cg_id}");
                        let variant_key = format!("variant:{}", g.viewer_variant);
                        let (from_layers, to_layers, blend_t) =
                            self.gal_viewer_trans.step_and_resolve(
                                self.last_frame_dt,
                                &scope_key,
                                &variant_key,
                                ui_layers,
                                0.30,
                                true,
                                self.frame_seq,
                            );
                        cmds.push(UiDrawCommand::PushClip(rect));
                        cmds.push(UiDrawCommand::CompositeBlend {
                            rect: [draw_x, draw_y, draw_w, draw_h],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            from_layers,
                            to_layers,
                            blend_t,
                            alpha,
                        });
                        cmds.push(UiDrawCommand::PopClip);
                    }
                }
            }
            Some("background") => {
                if let Some(bg) = g.active_viewer_background() {
                    let var_opt = g.active_viewer_background_variant();
                    let bg_path = var_opt
                        .map(|v| v.path.as_str())
                        .filter(|p| !p.is_empty())
                        .unwrap_or(bg.path.as_str());
                    if let Some(tex_key) = self.resolve_image_key_cached(bg_path) {
                        self.ensure_resolved_texture(&tex_key, renderer);
                        let (tw, th) = renderer
                            .texture_size(&tex_key)
                            .map(|(w, h)| (w as f32, h as f32))
                            .unwrap_or((1920.0, 1080.0));
                        let fit = compute_contain_rect(tw, th, rect[2], rect[3]);
                        let zoom = g.viewer_zoom.clamp(1.0, 3.0);
                        let draw_w = fit[2] * zoom;
                        let draw_h = fit[3] * zoom;
                        let draw_x = rect[0] + (rect[2] - draw_w) * 0.5 + g.viewer_pan[0];
                        let draw_y = rect[1] + (rect[3] - draw_h) * 0.5 + g.viewer_pan[1];
                        let scope_key = format!("background:{}", bg.id);
                        let variant_key = var_opt
                            .map(|v| format!("variant:{}:{}", v.id, v.path))
                            .unwrap_or_else(|| format!("base:{}", bg.path));
                        let ui_layers = vec![UiCompositeLayer {
                            texture: tex_key,
                            is_multiply: false,
                            y_offset: 0.0,
                        }];
                        let (from_layers, to_layers, blend_t) =
                            self.gal_viewer_trans.step_and_resolve(
                                self.last_frame_dt,
                                &scope_key,
                                &variant_key,
                                ui_layers,
                                0.18,
                                false,
                                self.frame_seq,
                            );
                        cmds.push(UiDrawCommand::PushClip(rect));
                        cmds.push(UiDrawCommand::CompositeBlend {
                            rect: [draw_x, draw_y, draw_w, draw_h],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            from_layers,
                            to_layers,
                            blend_t,
                            alpha,
                        });
                        cmds.push(UiDrawCommand::PopClip);
                    }
                }
            }
            Some("sticker") => {
                self.gal_viewer_trans.reset();
                if let Some(st) = g.active_viewer_sticker() {
                    if let Some(tex_key) = self.resolve_image_key_cached(&st.path) {
                        self.ensure_resolved_texture(&tex_key, renderer);
                        let (tw, th) = renderer
                            .texture_size(&tex_key)
                            .map(|(w, h)| (w as f32, h as f32))
                            .unwrap_or((400.0, 400.0));
                        let max_box = rect[2].min(rect[3]).min(460.0);
                        let fit = compute_contain_rect(tw, th, max_box, max_box);
                        let zoom = g.viewer_zoom.clamp(1.0, 3.0);
                        let draw_w = fit[2] * zoom;
                        let draw_h = fit[3] * zoom;
                        let draw_x = rect[0] + (rect[2] - draw_w) * 0.5 + g.viewer_pan[0];
                        let draw_y = rect[1] + (rect[3] - draw_h) * 0.5 + g.viewer_pan[1];
                        cmds.push(UiDrawCommand::PushClip(rect));
                        cmds.push(UiDrawCommand::Quad {
                            rect: [draw_x, draw_y, draw_w, draw_h],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, alpha],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: Some(tex_key),
                        });
                        cmds.push(UiDrawCommand::PopClip);
                    }
                }
            }
            Some("portrait") => {
                self.gal_viewer_trans.reset();
                self.render_gallery_character_stage(rect, alpha, true, state, renderer, cmds);
            }
            Some("film") => {
                self.gal_viewer_trans.reset();
                cmds.push(UiDrawCommand::VideoRect { rect, alpha });
            }
            _ => {}
        }
    }
}
