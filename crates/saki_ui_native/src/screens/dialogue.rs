use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::anim::{ease_out_cubic, ease_out_expo_soft};
use crate::geom::compute_contain_rect;
use crate::particles::ParticleSystem;
use crate::text;

impl NativeUiRuntime {
    /// 渲染开场工作室 Logo（纯黑全屏底 + `object-fit: contain` Logo）。
    pub(crate) fn render_studio_splash(
        &mut self,
        state: &UiState,
        full_rect: [f32; 4],
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let Some(splash) = state.splash.as_ref() else {
            return;
        };
        let bg_a = splash.bg_alpha.clamp(0.0, 1.0);
        if bg_a <= 0.002 {
            return;
        }
        cmds.push(UiDrawCommand::Quad {
            rect: full_rect,
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, bg_a],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        let logo_a = (splash.logo_alpha * bg_a).clamp(0.0, 1.0);
        if logo_a <= 0.002 {
            return;
        }
        if let Some(tex_key) = self.resolve_image_key_cached(&splash.logo_path) {
            self.ensure_resolved_texture(&tex_key, renderer);
            let dst_rect = renderer
                .texture_size(&tex_key)
                .map(|(tw, th)| compute_contain_rect(tw as f32, th as f32, 1280.0, 720.0))
                .unwrap_or([0.0, 0.0, 1280.0, 720.0]);
            cmds.push(UiDrawCommand::Quad {
                rect: dst_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, logo_a],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(tex_key),
            });
        }
    }

    /// `.sks` 工程原版级累积式 NVL / NVLM / NVLN 渲染（绘于对话屏节点与 QuickMenu 下方）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_sks_nvl_overlay(
        &mut self,
        mode: &str,
        state: &UiState,
        opacity: f32,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        if !state.dialogue.visible || opacity <= 0.005 {
            return;
        }
        let entries = &state.dialogue.nvl_entries;
        if entries.is_empty() {
            return;
        }
        let is_nvlm = mode == "nvlm";
        let is_nvln = mode == "nvln";
        let [fx, fy, fw, fh] = full_rect;

        // 1. nvl 与 nvlm 全幅 0.70 暗色遮罩（nvln 无遮罩），外扩至 full_rect 消除非 16:9 边缘缝隙
        if !is_nvln {
            cmds.push(UiDrawCommand::Quad {
                rect: full_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.70 * opacity],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 2. nvlm 上下纯黑 #000000 电影黑边（带 400ms 缓动滑入，从 full_rect 顶/底无缝延展至 86.4px / 633.6px 内缘）
        if is_nvlm {
            let bar_h = 86.4f32;
            let bar_ease = if state.dialogue.skip_mode {
                1.0
            } else {
                ease_out_cubic((self.dialogue_mode_elapsed / 0.40).clamp(0.0, 1.0))
            };
            let top_bar_h = (bar_h - fy).max(bar_h);
            let full_bottom = fy + fh;
            let bot_inner_y = 720.0 - bar_h;
            let bot_bar_h = (full_bottom - bot_inner_y).max(bar_h);
            cmds.push(UiDrawCommand::Quad {
                rect: [fx, fy - top_bar_h * (1.0 - bar_ease), fw, top_bar_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, opacity],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            cmds.push(UiDrawCommand::Quad {
                rect: [fx, full_bottom - bot_bar_h * bar_ease, fw, bot_bar_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, opacity],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 3. 左对齐累积正文内容区几何与字体
        let left = 146.0f32;
        let width = 1107.0f32;
        let top: f32 = if is_nvlm { 153.07 } else { 66.67 };
        let bottom_pad: f32 = if is_nvlm { 126.40 } else { 40.0 };
        let view_h = (720.0f32 - top - bottom_pad).max(40.0);
        let font_size = 20.0f32;
        let line_height = 32.0f32;
        let para_gap = 10.67f32;
        let font_family = if state.settings.dialogue_font == "chill_jinshu" {
            "ChillJinshuSongPro_Soft"
        } else {
            "SourceHanSansCN-Bold, PingFang SC"
        };

        // 4. 逐条测量每条累积文本在 width=1120 下的真实折行高度
        let mut measured_heights: Vec<f32> = Vec::with_capacity(entries.len());
        let mut display_lines: Vec<String> = Vec::with_capacity(entries.len());
        for (idx, entry) in entries.iter().enumerate() {
            let is_last = idx + 1 == entries.len();
            let raw_body = if !entry.rich_text.is_empty() {
                entry.rich_text.as_str()
            } else {
                entry.text.as_str()
            };
            let full_line = if entry.who.is_empty() {
                raw_body.to_string()
            } else {
                format!("{}: {}", entry.who, raw_body)
            };
            let vis_line = if is_last {
                let body_vis = text::slice_rich_text_by_chars(raw_body, entry.visible_chars);
                if entry.who.is_empty() {
                    body_vis
                } else {
                    format!("{}: {}", entry.who, body_vis)
                }
            } else {
                full_line.clone()
            };
            let h = self
                .text
                .measure_wrapped_height(
                    &full_line,
                    width,
                    font_family,
                    font_size,
                    400,
                    line_height,
                    0.0,
                    pixel_scale,
                )
                .max(line_height);
            measured_heights.push(h);
            display_lines.push(vis_line);
        }

        let total_h: f32 = measured_heights.iter().sum::<f32>()
            + para_gap * (entries.len().saturating_sub(1) as f32);
        let scroll_y = (total_h - view_h).max(0.0);

        // 5. 在内容裁剪区内逐条绘出纯白左对齐累积行（仅最后一条应用打字机推进与续读提示）
        cmds.push(UiDrawCommand::PushClip([left, top, width, view_h]));
        let mut cur_y = top - scroll_y;
        let last_idx = entries.len() - 1;
        for (idx, (line, &h)) in display_lines
            .iter()
            .zip(measured_heights.iter())
            .enumerate()
        {
            let is_last = idx == last_idx;
            if cur_y + h >= top - 4.0 && cur_y <= top + view_h + 4.0 && !line.is_empty() {
                let char_blur = if is_last
                    && state.settings.typewriter_blur
                    && !state.dialogue.skip_mode
                {
                    let who_prefix_chars = if entries[idx].who.is_empty() {
                        0
                    } else {
                        entries[idx].who.chars().count() + 2
                    };
                    self.dialogue_tw_fade.fade_state(self.clock, who_prefix_chars)
                } else {
                    None
                };
                let (glyphs, caret_pos) = self.text.layout_text_with_caret(
                    line,
                    [left, cur_y, width, h + 12.0],
                    [0.0; 4],
                    font_family,
                    font_size,
                    400,
                    line_height,
                    0.0,
                    "left",
                    [1.0, 1.0, 1.0, opacity],
                    Some([0.0, 0.0, 0.0, 0.55 * opacity]),
                    char_blur,
                    false,
                    false,
                    pixel_scale,
                );
                let cue_anchor = if is_last && state.dialogue.typewriter_done {
                    caret_pos.map(|[cx, cy, ch]| {
                        (
                            (cx + 2.0).min(left + width - 36.0),
                            cy + ch * 0.5,
                        )
                    })
                } else {
                    None
                };
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
                if let Some((anchor_x, center_y)) = cue_anchor {
                    self.emit_sks_dialogue_next_arrow(
                        anchor_x,
                        center_y,
                        font_size * 0.7,
                        [1.0, 1.0, 1.0, opacity],
                        state.dialogue.use_default_arrow,
                        true,
                        pixel_scale,
                        renderer,
                        cmds,
                    );
                }
            }
            cur_y += h + para_gap;
        }
        cmds.push(UiDrawCommand::PopClip);
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn emit_sks_dialogue_next_arrow(
        &mut self,
        anchor_x: f32,
        center_y: f32,
        font_size: f32,
        color: [f32; 4],
        use_default_arrow: bool,
        drop_shadow: bool,
        pixel_scale: [f32; 2],
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        if use_default_arrow {
            let size = font_size * 1.6;
            let breath_dx = ((self.clock / 2.4) * std::f32::consts::TAU).sin() * 4.0;
            let rect = [anchor_x + breath_dx, center_y - size * 0.5, size, size];
            if let Some(key) = self.dlg_arrow_default_key.clone() {
                self.ensure_resolved_texture(&key, renderer);
                if drop_shadow {
                    cmds.push(UiDrawCommand::Quad {
                        rect: [rect[0] + 1.0, rect[1] + 1.0, rect[2], rect[3]],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, (color[3] * 0.45).clamp(0.0, 1.0)],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: Some(key.clone()),
                    });
                }
                cmds.push(UiDrawCommand::Quad {
                    rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: Some(key),
                });
            } else {
                let fallback_fs = (font_size * 1.15).max(14.0);
                let glow = drop_shadow.then_some([0.0, 0.0, 0.0, (color[3] * 0.45).clamp(0.0, 1.0)]);
                let glyphs = self.text.layout_text(
                    "›",
                    rect,
                    [0.0; 4],
                    "SourceHanSansCN-Bold, PingFang SC",
                    fallback_fs,
                    700,
                    fallback_fs + 2.0,
                    0.0,
                    "center",
                    color,
                    glow,
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        } else {
            let base_size = font_size * 1.6 * 0.75;
            let cycle_val = (self.clock / 2.4).fract() * 4.0;
            let step_idx = cycle_val.floor();
            let step_p = cycle_val - step_idx;
            let (rot_p, scale_p) = if step_p < 0.4 {
                let t = (step_p / 0.4).clamp(0.0, 1.0);
                let rot = 1.0 - (1.0 - t).powi(3);
                let scale = if t < 0.3 {
                    1.0 + (t / 0.3) * 0.2
                } else if t < 0.7 {
                    1.2 - ((t - 0.3) / 0.4) * 0.35
                } else {
                    let bt = (t - 0.7) / 0.3;
                    0.85 + (1.0 - (1.0 - bt).powi(3)) * 0.15
                };
                (rot, scale)
            } else {
                (1.0, 1.0)
            };
            let angle = (step_idx + rot_p) * std::f32::consts::FRAC_PI_2;
            let size = base_size * scale_p;
            let center_x = anchor_x + 2.0 + base_size * 0.6;
            let rect = [center_x - size * 0.5, center_y - size * 0.5, size, size];
            if let Some(key) = self.dlg_arrow_alt_key.clone() {
                self.ensure_resolved_texture(&key, renderer);
                if drop_shadow {
                    cmds.push(UiDrawCommand::RotatedQuad {
                        rect: [rect[0] + 1.0, rect[1] + 1.0, rect[2], rect[3]],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, (color[3] * 0.45).clamp(0.0, 1.0)],
                        rotation_rad: angle,
                        texture: Some(key.clone()),
                    });
                }
                cmds.push(UiDrawCommand::RotatedQuad {
                    rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color,
                    rotation_rad: angle,
                    texture: Some(key),
                });
            } else {
                let fallback_fs = (font_size * 1.05).max(14.0);
                let glow = drop_shadow.then_some([0.0, 0.0, 0.0, (color[3] * 0.45).clamp(0.0, 1.0)]);
                let glyphs = self.text.layout_text(
                    "↻",
                    rect,
                    [0.0; 4],
                    "SourceHanSansCN-Bold, PingFang SC",
                    fallback_fs,
                    700,
                    fallback_fs + 2.0,
                    0.0,
                    "center",
                    color,
                    glow,
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        }
    }

    pub(crate) fn render_nvlm_cinema_overlay(
        &mut self,
        state: &UiState,
        opacity: f32,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        if state.dialogue.nvl_mode.as_deref() != Some("nvlm")
            || !state.dialogue.visible
            || opacity <= 0.005
        {
            return;
        }
        let [fx, fy, fw, fh] = full_rect;
        let bar_h = 88.0f32;
        let top_bar_h = (bar_h - fy).max(bar_h);
        let bot_inner_y = 720.0 - bar_h;
        let bot_bar_h = (fy + fh - bot_inner_y).max(bar_h);
        cmds.push(UiDrawCommand::Quad {
            rect: [fx, fy, fw, top_bar_h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.96 * opacity],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        cmds.push(UiDrawCommand::Quad {
            rect: [fx, bot_inner_y, fw, bot_bar_h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.96 * opacity],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });

        let subtitle = if text::has_rich_size_tag(&state.dialogue.rich_text) {
            text::slice_rich_text_by_chars(&state.dialogue.rich_text, state.dialogue.visible_chars)
        } else {
            state.dialogue.text.clone()
        };
        if subtitle.is_empty() {
            return;
        }
        let (display, speaker_prefix_chars) = if !state.dialogue.speaker.is_empty()
            && !subtitle.starts_with('「')
            && !subtitle.starts_with('“')
        {
            let prefix_len = state.dialogue.speaker.chars().count() + 1;
            (format!("{}：{}", state.dialogue.speaker, subtitle), prefix_len)
        } else {
            (subtitle, 0)
        };
        let char_blur = if state.settings.typewriter_blur && !state.dialogue.skip_mode {
            self.dialogue_tw_fade
                .fade_state(self.clock, speaker_prefix_chars)
        } else {
            None
        };
        let rect = [84.0, 720.0 - bar_h + 6.0, 1112.0, bar_h - 12.0];
        let glyphs = self.text.layout_text(
            &display,
            rect,
            [4.0, 16.0, 4.0, 16.0],
            "FeiHua Song Ti, PingFang SC",
            24.0,
            400,
            34.0,
            0.8,
            "center",
            [0.97, 0.97, 0.99, opacity],
            Some([0.0, 0.0, 0.0, 0.72 * opacity]),
            char_blur,
            true,
            false,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }

    pub(crate) fn render_nvl_float_overlay(
        &mut self,
        state: &UiState,
        opacity: f32,
        pixel_scale: [f32; 2],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity <= 0.005 {
            return;
        }
        let Some(mode) = state.dialogue.nvl_mode.as_deref() else {
            return;
        };
        if !matches!(mode, "nvl3" | "nvl4" | "nvl5") {
            return;
        }
        let Some(entry) = state.dialogue.nvl_entries.last() else {
            return;
        };
        let vis: String = entry.text.chars().take(entry.visible_chars).collect();
        if vis.is_empty() {
            return;
        }
        let (color, glow) = match mode {
            "nvl4" => ([1.0, 0.0, 0.0, 1.0], Some([0.55, 0.0, 0.0, 0.45])),
            "nvl5" => ([1.0, 1.0, 1.0, 1.0], Some([0.0, 0.0, 0.0, 0.65])),
            _ => ([0.04, 0.04, 0.06, 1.0], Some([1.0, 1.0, 1.0, 0.28])),
        };
        let t = (self.nvl_float_elapsed / 0.38).clamp(0.0, 1.0);
        let ease = ease_out_expo_soft(t);
        let alpha = (if state.dialogue.skip_mode { 1.0 } else { ease }) * opacity;
        let dy = if state.dialogue.skip_mode {
            0.0
        } else {
            (1.0 - ease) * 14.0
        };
        let char_count = entry.text.chars().count().clamp(4, 24) as f32;
        let box_w = (char_count * 29.0 + 48.0).clamp(220.0, 720.0);
        let box_h: f32 = 120.0;
        let h1 = state
            .dialogue
            .nvl_float_seed
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            ^ 0xbf58_476d_1ce4_e5b9;
        let h2 = h1
            .wrapping_mul(0x94d0_49bb_1331_11eb)
            ^ (h1 >> 27);
        let fx = ((h1 & 0xffff) as f32) / 65535.0;
        let fy = ((h2 & 0xffff) as f32) / 65535.0;
        let max_left = (1280.0 - box_w - 96.0).max(96.0);
        let max_top = (720.0 - box_h - 110.0).max(84.0);
        let left = 96.0 + fx * (max_left - 96.0);
        let top = 84.0 + fy * (max_top - 84.0) + dy;
        let rect = [left, top, box_w, box_h];
        let glyphs = self.text.layout_text(
            &vis,
            rect,
            [0.0, 8.0, 0.0, 8.0],
            "FeiHua Song Ti, PingFang SC",
            26.0,
            400,
            40.0,
            1.2,
            "left",
            [color[0], color[1], color[2], color[3] * alpha],
            glow.map(|g| [g[0], g[1], g[2], g[3] * alpha]),
            None,
            false,
            false,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }

    pub(crate) fn render_web_text_overlay(
        &mut self,
        state: &UiState,
        opacity: f32,
        pixel_scale: [f32; 2],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity <= 0.005 {
            return;
        }
        let Some(text) = state.dialogue.web_text.as_deref().filter(|s| !s.is_empty()) else {
            return;
        };
        let preset = state
            .dialogue
            .web_text_preset
            .as_deref()
            .unwrap_or("whisper");
        let dur = state.dialogue.web_text_duration.max(0.3);
        let p = (state.dialogue.web_text_elapsed / dur).clamp(0.0, 1.0);
        let (font_size, base_col, peak, rise_end, hold_end, glow_col) = match preset {
            "near" => (
                46.0f32,
                [0.902, 0.922, 0.965, 1.0],
                0.68f32,
                0.58f32,
                0.78f32,
                Some([0.68, 0.75, 0.88, 0.26]),
            ),
            "shout" => (
                54.0f32,
                [1.0, 1.0, 1.0, 1.0],
                1.0f32,
                0.48f32,
                0.76f32,
                Some([0.835, 0.875, 1.0, 0.45]),
            ),
            _ => (
                42.0f32,
                [0.867, 0.890, 0.937, 1.0],
                0.34f32,
                0.62f32,
                0.76f32,
                Some([0.0, 0.0, 0.0, 0.35]),
            ),
        };
        let alpha = (if p < rise_end {
            ease_out_cubic(p / rise_end.max(0.01)) * peak
        } else if p <= hold_end {
            peak
        } else {
            (1.0 - (p - hold_end) / (1.0 - hold_end).max(0.01)).clamp(0.0, 1.0) * peak
        }) * opacity;
        if alpha <= 0.005 {
            return;
        }
        let rect = [180.0, 260.0, 920.0, 144.0];
        let glyphs = self.text.layout_text(
            text,
            rect,
            [0.0, 12.0, 0.0, 12.0],
            "FeiHua Song Ti, PingFang SC",
            font_size,
            400,
            font_size * 1.35,
            font_size * 0.13,
            "center",
            [base_col[0], base_col[1], base_col[2], alpha],
            glow_col.map(|g| [g[0], g[1], g[2], g[3] * alpha]),
            None,
            true,
            false,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }

    /// 隐藏 UI 舞台缩放时在左上角绘制倍率指示胶囊（1:1 对齐原引擎样式，纯视觉不拦截点击）。
    pub(crate) fn render_scene_zoom_indicator(
        &mut self,
        state: &UiState,
        pixel_scale: [f32; 2],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let t = self.zoom_indicator_t.clamp(0.0, 1.0);
        if t <= 0.005 {
            return;
        }
        let eased = ease_out_cubic(t);
        let alpha = eased;
        // 160ms 平滑淡入/淡出 + 轻弹性缩放（0.88 -> 1.00）
        let scale = 0.88 + 0.12 * eased + (eased * std::f32::consts::PI).sin() * 0.025 * (1.0 - eased);

        let base_w = 104.0f32;
        let base_h = 34.0f32;
        // 1280×720 下对应原引擎 1920×1080 左上角 (100, 20) 的等比视觉位置
        let base_x = 68.0f32;
        let base_y = 18.0f32;
        let w = base_w * scale;
        let h = base_h * scale;
        let x = base_x + (base_w - w) * 0.5;
        let y = base_y + (base_h - h) * 0.5;
        let radius = 8.0 * scale;

        let dark_t = if state.is_sks_project {
            self.theme_blend_t.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let lerp_c = |a: [f32; 4], b: [f32; 4], f: f32| -> [f32; 4] {
            [
                a[0] + (b[0] - a[0]) * f,
                a[1] + (b[1] - a[1]) * f,
                a[2] + (b[2] - a[2]) * f,
                a[3] + (b[3] - a[3]) * f,
            ]
        };
        let bg_rgb = lerp_c([0.97, 0.96, 0.94, 0.90], [0.10, 0.11, 0.15, 0.90], dark_t);
        let border_rgb = lerp_c([0.28, 0.36, 0.56, 0.30], [0.76, 0.83, 0.96, 0.30], dark_t);
        let fg_rgb = lerp_c([0.14, 0.18, 0.28, 0.96], [0.94, 0.95, 0.98, 0.96], dark_t);

        // 柔和阴影
        cmds.push(UiDrawCommand::Quad {
            rect: [x, y + 3.0 * scale, w, h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.18 * alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius,
            texture: None,
        });
        // 圆角半透明胶囊底框 + 1px 主题主色细边框（alpha 0.30）
        cmds.push(UiDrawCommand::Quad {
            rect: [x, y, w, h],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [bg_rgb[0], bg_rgb[1], bg_rgb[2], bg_rgb[3] * alpha],
            border_color: [
                border_rgb[0],
                border_rgb[1],
                border_rgb[2],
                border_rgb[3] * alpha,
            ],
            border_width: 1.0,
            radius,
            texture: None,
        });

        // 左侧放大镜矢量图标（圆环 + 45° 手柄）
        let icon_color = [fg_rgb[0], fg_rgb[1], fg_rgb[2], 0.88 * alpha];
        let lens_d = 11.5 * scale;
        let lens_x = x + 13.0 * scale;
        let lens_y = y + (h - lens_d) * 0.5 - 1.0 * scale;
        cmds.push(UiDrawCommand::Quad {
            rect: [lens_x, lens_y, lens_d, lens_d],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0; 4],
            border_color: icon_color,
            border_width: (1.7 * scale).max(1.2),
            radius: lens_d * 0.5,
            texture: None,
        });
        let handle_len = 5.4 * scale;
        let handle_thick = (1.8 * scale).max(1.2);
        let hx = lens_x + lens_d * 0.86;
        let hy = lens_y + lens_d * 0.86;
        cmds.push(UiDrawCommand::RotatedQuad {
            rect: [hx, hy, handle_len, handle_thick],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: icon_color,
            rotation_rad: std::f32::consts::FRAC_PI_4,
            texture: None,
        });

        // 右侧倍率数字（如 `1.50×`、`3.00×`）
        let zoom_val = if self.zoom_indicator_last_value.is_finite()
            && self.zoom_indicator_last_value > 0.0
        {
            self.zoom_indicator_last_value
        } else {
            1.0
        };
        let label = format!("{zoom_val:.2}×");
        let text_rect = [x + 28.0 * scale, y, w - 34.0 * scale, h];
        let glyphs = self.text.layout_text(
            &label,
            text_rect,
            [0.0, 2.0, 0.0, 2.0],
            "SourceHanSansCN-Bold, PingFang SC",
            (14.5 * scale).max(10.0),
            600,
            (18.0 * scale).max(12.0),
            0.3,
            "center",
            [fg_rgb[0], fg_rgb[1], fg_rgb[2], fg_rgb[3] * alpha],
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }

    pub(crate) fn tick_and_emit_particles(&mut self, preset: &str, dt: f32, cmds: &mut Vec<UiDrawCommand>) {
        let need_new = self
            .particles
            .as_ref()
            .map(|p| p.preset() != preset)
            .unwrap_or(true);
        if need_new {
            self.particles = Some(ParticleSystem::new(preset));
        }
        if let Some(ps) = self.particles.as_mut() {
            ps.tick(dt);
            ps.emit_draw_commands(cmds);
        }
        self.particles_emitted_this_frame = true;
    }
}
