use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::text::TextEngine;

/// 判断当前是否处于独占全屏的脚本演出画布（如开场共鸣等待画布、零点时钟切换演出），
/// 独占模式下不叠画常规 ADV 对话框与 QuickMenu。
pub(crate) fn is_exclusive_script_canvas(state: &UiState) -> bool {
    state.script_canvas.as_ref().is_some_and(|cv| {
        matches!(
            cv.id.as_str(),
            "builtin.magnetic_wait" | "builtin.clock_shift"
        )
    })
}

impl NativeUiRuntime {
    /// 渲染当前活跃的脚本自定义画布；若存在已注册的脚本画布实现并完成渲染则返回 `true`。
    pub(crate) fn render_script_canvas(
        &mut self,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) -> bool {
        let Some(cv) = state.script_canvas.as_ref() else {
            return false;
        };
        match cv.id.as_str() {
            "builtin.magnetic_wait" => {
                self.render_magnetic_wait_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            "builtin.clock_shift" => {
                self.render_clock_shift_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            _ => false,
        }
    }

    /// `builtin.magnetic_wait` 通用共鸣等待画布演出：底层深炭暗纸+纤维+磁环+阻尼磁针 + 可选双行自定义文案。
    fn render_magnetic_wait_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
            if (edge1 - edge0).abs() <= f32::EPSILON {
                return if value < edge0 { 0.0 } else { 1.0 };
            }
            let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }

        saki_renderer::push_magnetic_wait_backdrop_in_rect(cmds, full_rect, cv.progress, cv.elapsed);

        let w = 1280.0f32;
        let h = 720.0f32;
        let unit = w.min(h);
        let p = cv.progress.clamp(0.0, 1.0);
        let lang = state.settings.script_language.as_str();
        let is_en = lang.eq_ignore_ascii_case("en");
        fn lookup_line<'a>(state: &'a UiState, lang: &str, base: &str) -> &'a str {
            if !lang.is_empty() {
                let localized_key = format!("{base}.{lang}");
                if let Some(val) = state.custom.get(&localized_key).map(String::as_str) {
                    if !val.is_empty() {
                        return val;
                    }
                }
            }
            state
                .custom
                .get(base)
                .map(String::as_str)
                .unwrap_or("")
        }
        let line1 = lookup_line(state, lang, "magnetic_wait.line1");
        let line2 = lookup_line(state, lang, "magnetic_wait.line2");

        let departure = 1.0 - smooth_step(0.82, 0.93, p);
        let op1 = smooth_step(0.28, 0.41, p) * departure * 0.88;
        let op2 = smooth_step(0.43, 0.57, p) * departure * 0.92;
        let damp = 1.0 - smooth_step(0.28, 0.62, p);
        let tear1 = (cv.elapsed * 11.0 + 0.4).sin() * 2.2 * damp;
        let tear2 = (cv.elapsed * 9.5 + 1.9).sin() * 2.0 * damp;

        let font_family = state
            .custom
            .get("magnetic_wait.font")
            .map(String::as_str)
            .unwrap_or("");
        let base_rgb = [226.0 / 255.0, 222.0 / 255.0, 210.0 / 255.0];

        let draw_poetic_line = |text_engine: &mut TextEngine,
                                cmds: &mut Vec<UiDrawCommand>,
                                txt: &str,
                                x: f32,
                                y: f32,
                                max_w: f32,
                                font_size: f32,
                                op: f32,
                                tear: f32| {
            if txt.is_empty() || op <= 0.004 {
                return;
            }
            let dy = (1.0 - op) * 6.0;
            let line_h = font_size * 1.38;
            let letter_spacing = font_size * 0.135;
            if tear.abs() > 0.15 {
                let ghost = text_engine.layout_text(
                    txt,
                    [x + tear * 1.4, y + dy, max_w, line_h + 16.0],
                    [0.0; 4],
                    font_family,
                    font_size,
                    400,
                    line_h,
                    letter_spacing,
                    "left",
                    [base_rgb[0], base_rgb[1], base_rgb[2], op * 0.20],
                    None,
                    None,
                    false,
                    false,
                    pixel_scale,
                );
                if !ghost.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: ghost });
                }
            }
            let glyphs = text_engine.layout_text(
                txt,
                [x + tear * 0.35, y + dy, max_w, line_h + 16.0],
                [0.0; 4],
                font_family,
                font_size,
                400,
                line_h,
                letter_spacing,
                "left",
                [base_rgb[0], base_rgb[1], base_rgb[2], op],
                Some([0.0, 0.0, 0.0, 0.52 * op]),
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        };

        let size1 = if is_en { unit * 0.046 } else { unit * 0.057 };
        let size2 = if is_en { unit * 0.049 } else { unit * 0.062 };
        draw_poetic_line(
            &mut self.text,
            cmds,
            line1,
            w * 0.205,
            h * 0.365,
            w * 0.74,
            size1,
            op1,
            tear1,
        );
        draw_poetic_line(
            &mut self.text,
            cmds,
            line2,
            w * 0.465,
            h * 0.595,
            w * 0.48,
            size2,
            op2,
            tear2,
        );
    }

    /// `builtin.clock_shift` 极简全屏零点切换演出（纯 Rust + wgpu 实时排版动效，零外部素材）：
    /// 1. `0.00..0.28` 纯黑静默淡入，居中呈现等宽冷白 `from`（默认 `23:59:58`）与极细水平标尺线；
    /// 2. `0.28..0.52` 变动位利落纵滑步进至 `pre`（默认 `23:59:59`），随后静默停驻蓄势；
    /// 3. `0.52..0.64` 零点黑白反相瞬切（两拍极简黑白明暗翻转 + 水平横切线与微位移残影），切换为 `to`（默认 `00:00:00`）；
    /// 4. `0.64..0.86` 绝对静止的纯黑背景与冷白 `00:00:00` 留白定格；
    /// 5. `0.86..1.00` 平滑隐没至纯黑，衔接下一幕。
    fn render_clock_shift_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
            if (edge1 - edge0).abs() <= f32::EPSILON {
                return if value < edge0 { 0.0 } else { 1.0 };
            }
            let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }

        fn ease_out_cubic(t: f32) -> f32 {
            let x = 1.0 - t.clamp(0.0, 1.0);
            1.0 - x * x * x
        }

        fn lookup_param<'a>(
            state: &'a UiState,
            canvas_id: &str,
            key: &str,
            default: &'a str,
        ) -> &'a str {
            let full_key = format!("canvas.{canvas_id}.{key}");
            state
                .custom
                .get(&full_key)
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default)
        }

        fn push_quad(cmds: &mut Vec<UiDrawCommand>, rect: [f32; 4], color: [f32; 4]) {
            if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.0005 {
                return;
            }
            cmds.push(UiDrawCommand::Quad {
                rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color,
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        let [fx, fy, fw, fh] = full_rect;
        if !fx.is_finite() || !fy.is_finite() || !fw.is_finite() || !fh.is_finite() {
            return;
        }

        let p = if cv.progress.is_finite() {
            cv.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let duration = if cv.duration.is_finite() && cv.duration > 0.01 {
            cv.duration
        } else {
            3.8
        };
        let elapsed = if cv.elapsed.is_finite() && cv.elapsed > 0.0 {
            cv.elapsed
        } else {
            p * duration
        };

        let from_str = lookup_param(state, &cv.id, "from", "23:59:58");
        let pre_str = lookup_param(state, &cv.id, "pre", "23:59:59");
        let to_str = lookup_param(state, &cv.id, "to", "00:00:00");
        let font_family = lookup_param(
            state,
            &cv.id,
            "font",
            "SF Mono, Menlo, JetBrains Mono, Consolas, Courier New",
        );

        let from_chars: Vec<char> = from_str.chars().collect();
        let pre_chars: Vec<char> = pre_str.chars().collect();
        let to_chars: Vec<char> = to_str.chars().collect();
        let slot_count = from_chars
            .len()
            .max(pre_chars.len())
            .max(to_chars.len())
            .max(1);

        let char_at = |chars: &[char], idx: usize, fallback: char| -> char {
            chars.get(idx).copied().unwrap_or(fallback)
        };
        let is_separator = |ch: char| matches!(ch, ':' | '.' | '-' | '/' | ' ');

        // 1. 阶段时序与黑白反相极性切换
        let enter_alpha = smooth_step(0.0, 0.11, p);
        let exit_alpha = 1.0 - smooth_step(0.86, 0.99, p);
        let master_alpha = (enter_alpha * exit_alpha).clamp(0.0, 1.0);

        let invert_beat1 = (0.520..0.558).contains(&p);
        let invert_beat2 = (0.592..0.616).contains(&p);
        let is_inverted = invert_beat1 || invert_beat2;

        // 反相期间的背景/前景高对比纯色
        let bg_rgb = if invert_beat1 {
            [244.0 / 255.0, 246.0 / 255.0, 249.0 / 255.0]
        } else if invert_beat2 {
            [232.0 / 255.0, 236.0 / 255.0, 242.0 / 255.0]
        } else {
            [5.0 / 255.0, 6.0 / 255.0, 8.0 / 255.0]
        };
        let fg_rgb = if is_inverted {
            [7.0 / 255.0, 8.0 / 255.0, 11.0 / 255.0]
        } else if p >= 0.520 {
            // 00:00:00 之后略微更清冷纯净的白
            [242.0 / 255.0, 246.0 / 255.0, 252.0 / 255.0]
        } else {
            [232.0 / 255.0, 235.0 / 255.0, 240.0 / 255.0]
        };

        // 铺满 full_rect 的极简纯色底板（16:10 / 超宽视口无黑边）
        push_quad(cmds, full_rect, [bg_rgb[0], bg_rgb[1], bg_rgb[2], 1.0]);

        // 非反相状态下极克制的中心漫射微光，避免纯死灰但绝无复古光晕感
        if !is_inverted && master_alpha > 0.01 {
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [640.0 - 460.0, 360.0 - 220.0, 920.0, 440.0],
                color: [
                    210.0 / 255.0,
                    220.0 / 255.0,
                    236.0 / 255.0,
                    (0.038 * master_alpha).clamp(0.0, 0.05),
                ],
                power: 2.6,
            });
        }

        // 2. 等宽居中槽位排版（数字切换时零横向晃动）
        let cx = 640.0f32;
        let cy = 360.0f32;
        let mut raw_widths: Vec<f32> = Vec::with_capacity(slot_count);
        let mut raw_total = 0.0f32;
        let raw_gap = 6.0f32;
        for i in 0..slot_count {
            let tc = char_at(&to_chars, i, '0');
            let fc = char_at(&from_chars, i, tc);
            let slot_w = if is_separator(tc) && is_separator(fc) {
                44.0
            } else {
                84.0
            };
            raw_widths.push(slot_w);
            raw_total += slot_w;
            if i + 1 < slot_count {
                raw_total += raw_gap;
            }
        }
        let max_total_w = 960.0f32;
        let layout_scale = if raw_total > max_total_w {
            max_total_w / raw_total
        } else {
            1.0
        };
        let total_w = raw_total * layout_scale;
        let slot_gap = raw_gap * layout_scale;
        let start_x = cx - total_w * 0.5;

        let digit_size = (112.0 * layout_scale).clamp(48.0, 120.0);
        let sep_size = (96.0 * layout_scale).clamp(40.0, 104.0);
        let slot_h = (136.0 * layout_scale).clamp(64.0, 148.0);
        let slot_y = cy - slot_h * 0.5;

        // 3. 零点瞬切阶段的极简横切线与单色微位移
        let cut_shear_x = if invert_beat1 {
            let k = 1.0 - ((p - 0.520) / 0.038).clamp(0.0, 1.0);
            -11.0 * k
        } else if invert_beat2 {
            let k = 1.0 - ((p - 0.592) / 0.024).clamp(0.0, 1.0);
            5.5 * k
        } else if (0.558..0.592).contains(&p) {
            let k = 1.0 - ((p - 0.558) / 0.034).clamp(0.0, 1.0);
            4.0 * k
        } else {
            0.0
        };

        // 3a. 底部极细水平标尺线（进场轻描，定格后悄然隐去）
        let rule_draw = smooth_step(0.04, 0.19, p);
        let rule_fade = 1.0 - smooth_step(0.72, 0.84, p);
        let rule_alpha = (rule_draw * rule_fade * master_alpha * 0.24).clamp(0.0, 0.30);
        if rule_alpha > 0.004 && !is_inverted {
            let rule_w = (total_w * 0.88) * ease_out_cubic(rule_draw);
            push_quad(
                cmds,
                [cx - rule_w * 0.5, cy + slot_h * 0.56, rule_w, 1.0],
                [fg_rgb[0], fg_rgb[1], fg_rgb[2], rule_alpha],
            );
        }

        // 3b. 00:00:00 瞬切时的极简单色横切脉冲线（在 0.520..0.635 期间出现，绝无花哨彩条）
        if (0.520..0.635).contains(&p) {
            if is_inverted {
                // 反相帧：两条极细黑色横切线
                let line_a = if invert_beat1 { 0.34 } else { 0.22 };
                push_quad(
                    cmds,
                    [fx, cy - slot_h * 0.52, fw, 1.0],
                    [fg_rgb[0], fg_rgb[1], fg_rgb[2], line_a],
                );
                push_quad(
                    cmds,
                    [fx, cy + slot_h * 0.52, fw, 1.0],
                    [fg_rgb[0], fg_rgb[1], fg_rgb[2], line_a],
                );
            } else if (0.558..0.592).contains(&p) {
                // 回到黑底瞬间：中心一道极细白线向两侧全宽展开并衰减
                let t = ((p - 0.558) / 0.034).clamp(0.0, 1.0);
                let sweep_w = fw * ease_out_cubic(t);
                let sweep_a = ((1.0 - t) * 0.72 * master_alpha).clamp(0.0, 0.78);
                push_quad(
                    cmds,
                    [cx - sweep_w * 0.5, cy, sweep_w, 1.5],
                    [1.0, 1.0, 1.0, sweep_a],
                );
            }
        }

        // 4. 逐槽位排版渲染（含 23:59:58 -> 23:59:59 变动位利落纵滑 + 零点单色微残影）
        let pre_tick_t = ((p - 0.280) / 0.045).clamp(0.0, 1.0);
        let in_pre_tick = (0.280..0.325).contains(&p);
        let ghost_alpha_scale = if invert_beat1 {
            0.22 * (1.0 - ((p - 0.520) / 0.038).clamp(0.0, 1.0))
        } else if (0.558..0.592).contains(&p) {
            0.18 * (1.0 - ((p - 0.558) / 0.034).clamp(0.0, 1.0))
        } else if invert_beat2 {
            0.14 * (1.0 - ((p - 0.592) / 0.024).clamp(0.0, 1.0))
        } else {
            0.0
        };

        let mut cur_x = start_x;
        let mut char_buf = [0u8; 4];

        for i in 0..slot_count {
            let slot_w = raw_widths[i] * layout_scale;
            let fc = char_at(&from_chars, i, '0');
            let pc = char_at(&pre_chars, i, fc);
            let tc = char_at(&to_chars, i, pc);
            let is_sep = is_separator(tc) && is_separator(fc);

            let font_size = if is_sep { sep_size } else { digit_size };
            let line_h = font_size * 1.1;

            // 冒号在切换前轻微呼吸，00:00:00 定格后绝对静止
            let sep_dim = if is_sep && p < 0.520 {
                0.78 + 0.22 * (elapsed * std::f32::consts::TAU * 0.5).cos().abs()
            } else if is_sep {
                0.86
            } else {
                1.0
            };

            let base_alpha = (master_alpha * sep_dim).clamp(0.0, 1.0);
            if base_alpha > 0.004 {
                if in_pre_tick && fc != pc {
                    // 23:59:58 -> 23:59:59 变动位利落垂直切换（旧字微上隐，新字由下定格）
                    let eased = ease_out_cubic(pre_tick_t);
                    let slide = 18.0 * layout_scale;

                    let old_alpha = ((1.0 - eased) * base_alpha).clamp(0.0, 1.0);
                    if old_alpha > 0.004 {
                        let old_str = fc.encode_utf8(&mut char_buf);
                        let old_glyphs = self.text.layout_text(
                            old_str,
                            [cur_x, slot_y - slide * eased, slot_w, slot_h],
                            [0.0; 4],
                            font_family,
                            font_size,
                            400,
                            line_h,
                            0.0,
                            "center",
                            [fg_rgb[0], fg_rgb[1], fg_rgb[2], old_alpha],
                            None,
                            None,
                            true,
                            true,
                            pixel_scale,
                        );
                        if !old_glyphs.is_empty() {
                            cmds.push(UiDrawCommand::GlyphRun { glyphs: old_glyphs });
                        }
                    }

                    let new_alpha = (eased * base_alpha).clamp(0.0, 1.0);
                    if new_alpha > 0.004 {
                        let new_str = pc.encode_utf8(&mut char_buf);
                        let new_glyphs = self.text.layout_text(
                            new_str,
                            [cur_x, slot_y + slide * (1.0 - eased), slot_w, slot_h],
                            [0.0; 4],
                            font_family,
                            font_size,
                            400,
                            line_h,
                            0.0,
                            "center",
                            [fg_rgb[0], fg_rgb[1], fg_rgb[2], new_alpha],
                            None,
                            None,
                            true,
                            true,
                            pixel_scale,
                        );
                        if !new_glyphs.is_empty() {
                            cmds.push(UiDrawCommand::GlyphRun { glyphs: new_glyphs });
                        }
                    }
                } else {
                    let ch = if p < 0.280 {
                        fc
                    } else if p < 0.520 {
                        pc
                    } else {
                        tc
                    };
                    let ch_str = ch.encode_utf8(&mut char_buf);

                    // 零点瞬切瞬间的一道单色水平错位残影（纯黑白电影剪辑感）
                    if ghost_alpha_scale > 0.005 {
                        let ghost_dx = -cut_shear_x * 1.85;
                        let ghost_glyphs = self.text.layout_text(
                            ch_str,
                            [cur_x + ghost_dx, slot_y, slot_w, slot_h],
                            [0.0; 4],
                            font_family,
                            font_size,
                            400,
                            line_h,
                            0.0,
                            "center",
                            [
                                fg_rgb[0],
                                fg_rgb[1],
                                fg_rgb[2],
                                (base_alpha * ghost_alpha_scale).clamp(0.0, 0.35),
                            ],
                            None,
                            None,
                            true,
                            true,
                            pixel_scale,
                        );
                        if !ghost_glyphs.is_empty() {
                            cmds.push(UiDrawCommand::GlyphRun {
                                glyphs: ghost_glyphs,
                            });
                        }
                    }

                    let glyphs = self.text.layout_text(
                        ch_str,
                        [cur_x + cut_shear_x, slot_y, slot_w, slot_h],
                        [0.0; 4],
                        font_family,
                        font_size,
                        400,
                        line_h,
                        0.0,
                        "center",
                        [fg_rgb[0], fg_rgb[1], fg_rgb[2], base_alpha],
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
            }

            cur_x += slot_w + slot_gap;
        }

        // 5. 末段彻底隐没至纯黑，确保与后续场景零跳变衔接
        if p > 0.92 {
            let fade_black = smooth_step(0.92, 1.0, p);
            push_quad(cmds, full_rect, [0.0, 0.0, 0.0, fade_black]);
        }
    }
}
