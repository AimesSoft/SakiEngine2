use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::text::TextEngine;

/// 判断当前是否处于独占全屏的脚本演出画布（如开场共鸣等待画布、辉光管世界线时钟），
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

    /// `builtin.clock_shift` 通用辉光管世界线时钟演出（纯 Rust 程序化绘制，零外部素材）：
    /// 1. `0.00..0.22` 平静走秒 `from`（默认 `23:59:58`），暖辉光橙 + 极轻微电源呼吸颤动；
    /// 2. `0.22..0.40` 临门一秒 `pre`（默认 `23:59:59`），变化管位爆发微光脉冲与轻微抖动；
    /// 3. `0.40..0.72` 世界线变动式高速乱跳（28Hz 确定性哈希 + 红青 RGB 色散 + 故障撕裂光条 + 画面微震），
    ///    随后在 `0.55..0.72` 从左至右逐管“咔哒”咬合锁死为 `to`（末位在 `0.70` 处略停一拍狠狠锁死）；
    /// 4. `0.72..0.88` 凌厉冷白闪光 + 瞬间翻转为冷冽月白/冰青辉光死寂定格 `to`（默认 `00:00:00`）；
    /// 5. `0.88..1.00` 余晖熄灭并平滑淡入纯黑，无缝衔接下一场景。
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

        fn hash_u32(mut x: u32) -> u32 {
            x ^= x >> 16;
            x = x.wrapping_mul(0x7feb_352d);
            x ^= x >> 15;
            x = x.wrapping_mul(0x846c_a68b);
            x ^= x >> 16;
            x
        }

        fn hash01(seed: u32) -> f32 {
            (hash_u32(seed) & 0x00ff_ffff) as f32 / 16_777_216.0
        }

        fn lerp(a: f32, b: f32, t: f32) -> f32 {
            a + (b - a) * t.clamp(0.0, 1.0)
        }

        fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
            let k = t.clamp(0.0, 1.0);
            [
                lerp(a[0], b[0], k),
                lerp(a[1], b[1], k),
                lerp(a[2], b[2], k),
            ]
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

        fn push_quad(
            cmds: &mut Vec<UiDrawCommand>,
            rect: [f32; 4],
            color: [f32; 4],
            border_color: [f32; 4],
            border_width: f32,
            radius: f32,
        ) {
            if rect[2] <= 0.0 || rect[3] <= 0.0 {
                return;
            }
            if color[3] <= 0.0005 && border_color[3] <= 0.0005 {
                return;
            }
            cmds.push(UiDrawCommand::Quad {
                rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color,
                border_color,
                border_width,
                radius,
                texture: None,
            });
        }

        let [fx, fy, fw, fh] = full_rect;
        if !fx.is_finite() || !fy.is_finite() || !fw.is_finite() || !fh.is_finite() {
            return;
        }

        let w = 1280.0f32;
        let h = 720.0f32;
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

        // 确定数字槽位（用于逐位锁死排程）与 pre 阶段变化位
        let mut digit_slots: Vec<usize> = Vec::with_capacity(slot_count);
        let mut changed_on_pre: Vec<bool> = vec![false; slot_count];
        let mut any_changed_on_pre = false;
        for i in 0..slot_count {
            let fc = char_at(&from_chars, i, '0');
            let pc = char_at(&pre_chars, i, fc);
            let tc = char_at(&to_chars, i, pc);
            if !is_separator(tc) && !is_separator(fc) {
                digit_slots.push(i);
            }
            if fc != pc {
                changed_on_pre[i] = true;
                any_changed_on_pre = true;
            }
        }
        if !any_changed_on_pre {
            if let Some(&last_digit) = digit_slots.last() {
                changed_on_pre[last_digit] = true;
            }
        }

        // 为每个槽位分配阶段 3B (0.55..0.72) 的锁死时间点：
        // 前 N-1 个数字位从左到右均匀咬合在 0.55..0.665，最后一位刻意停顿一拍至 0.700 狠狠锁死。
        let mut lock_times = vec![0.700f32; slot_count];
        let digit_n = digit_slots.len();
        for (order, &slot_idx) in digit_slots.iter().enumerate() {
            lock_times[slot_idx] = if digit_n <= 1 {
                0.700
            } else if order + 1 == digit_n {
                0.700
            } else {
                let frac = order as f32 / (digit_n - 1) as f32;
                0.550 + frac * 0.115
            };
        }
        for i in 0..slot_count {
            let tc = char_at(&to_chars, i, '0');
            if is_separator(tc) {
                let left_lock = (0..i)
                    .rev()
                    .find(|&j| !is_separator(char_at(&to_chars, j, '0')))
                    .map(|j| lock_times[j])
                    .unwrap_or(0.60);
                lock_times[i] = (left_lock + 0.015).min(0.685);
            }
        }

        // 五段式包络与色温状态
        let enter = smooth_step(0.0, 0.055, p);
        let exit_glow = 1.0 - smooth_step(0.88, 0.992, p);
        let exit_body = 1.0 - smooth_step(0.90, 0.998, p);
        let master_glow = (enter * exit_glow).clamp(0.0, 1.0);
        let master_body = (enter * exit_body).clamp(0.0, 1.0);

        let is_locked_cold = p >= 0.72;
        let in_chaos = p >= 0.40 && p < 0.72;

        // 电源微颤（仅在 0.00..0.72 有效；0.72 冷白定格后绝对死寂）
        let power_flicker = if is_locked_cold {
            1.0
        } else {
            1.0 + 0.022 * (elapsed * 19.0).sin() + 0.012 * (elapsed * 47.0 + 1.1).sin()
        };

        // 28Hz 确定性乱跳节拍
        let chaos_tick = (elapsed * 28.0).floor().max(0.0) as u32;
        let unlocked_digit_count = if in_chaos {
            digit_slots
                .iter()
                .filter(|&&idx| p < lock_times[idx])
                .count()
        } else {
            0
        };
        let chaos_ratio = if in_chaos && digit_n > 0 {
            let base = if p < 0.55 {
                1.0
            } else {
                (unlocked_digit_count as f32 / digit_n as f32).clamp(0.18, 1.0)
            };
            base * smooth_step(0.40, 0.425, p)
        } else {
            0.0
        };

        // 阶段 2 临门一秒微震 + 阶段 3 世界线变动全局微震
        let pre_pulse = if p >= 0.22 && p < 0.40 {
            (-(p - 0.22) * 32.0).exp()
        } else {
            0.0
        };
        let pre_anticipation = if p >= 0.355 && p < 0.40 {
            smooth_step(0.355, 0.40, p) * 0.35
        } else {
            0.0
        };

        let (global_shake_x, global_shake_y) = if is_locked_cold {
            (0.0, 0.0)
        } else if in_chaos {
            let sx = (hash01(chaos_tick.wrapping_mul(37) ^ 0x1a2b) * 2.0 - 1.0)
                * 4.8
                * chaos_ratio;
            let sy = (hash01(chaos_tick.wrapping_mul(53) ^ 0x9c4d) * 2.0 - 1.0)
                * 2.8
                * chaos_ratio;
            (sx, sy)
        } else if pre_pulse > 0.02 {
            let sx = ((elapsed * 95.0).sin()) * 1.4 * pre_pulse;
            let sy = ((elapsed * 130.0).cos()) * 1.1 * pre_pulse;
            (sx, sy)
        } else if pre_anticipation > 0.01 {
            let sx = (elapsed * 78.0).sin() * 1.2 * pre_anticipation;
            let sy = (elapsed * 61.0).cos() * 0.6 * pre_anticipation;
            (sx, sy)
        } else {
            (0.0, 0.0)
        };

        // 颜色体系：暖辉光橙 (#FF781E) <-> 冷冽月白/冰青 (#CFE6FF)
        let warm_ambient = [1.0, 120.0 / 255.0, 30.0 / 255.0];
        let warm_halo = [1.0, 132.0 / 255.0, 38.0 / 255.0];
        let warm_core = [1.0, 238.0 / 255.0, 206.0 / 255.0];

        let cold_ambient = [207.0 / 255.0, 230.0 / 255.0, 1.0];
        let cold_halo = [132.0 / 255.0, 198.0 / 255.0, 1.0];
        let cold_core = [245.0 / 255.0, 250.0 / 255.0, 1.0];

        let ambient_rgb = if is_locked_cold {
            cold_ambient
        } else {
            warm_ambient
        };

        // ==================== 1. 极深黑曜石底板（无缝铺满 full_rect） ====================
        let obsidian = [7.0 / 255.0, 8.0 / 255.0, 11.0 / 255.0, 1.0];
        push_quad(cmds, full_rect, obsidian, [0.0; 4], 0.0, 0.0);

        // 顶部/底部深蓝黑渐变空气感
        cmds.push(UiDrawCommand::VerticalGradient {
            rect: full_rect,
            top_color: [10.0 / 255.0, 12.0 / 255.0, 17.0 / 255.0, 0.72 * master_body],
            bottom_color: [4.0 / 255.0, 5.0 / 255.0, 7.0 / 255.0, 0.85 * master_body],
        });

        // ==================== 2. 中心多层同心椭圆氛围光晕 ====================
        let cx = w * 0.5 + global_shake_x * 0.45;
        let cy = h * 0.5 - 8.0 + global_shake_y * 0.45;
        let glow_boost = if is_locked_cold {
            1.12
        } else {
            power_flicker * (1.0 + chaos_ratio * 0.28 + pre_pulse * 0.16)
        };
        let outer_glow_alpha = (0.19 * master_glow * glow_boost).clamp(0.0, 0.42);
        let mid_glow_alpha = (0.28 * master_glow * glow_boost).clamp(0.0, 0.55);
        let core_glow_alpha = (0.16 * master_glow * glow_boost).clamp(0.0, 0.40);

        cmds.push(UiDrawCommand::RadialGlow {
            rect: [cx - 540.0, cy - 260.0, 1080.0, 520.0],
            color: [ambient_rgb[0], ambient_rgb[1], ambient_rgb[2], outer_glow_alpha],
            power: 2.35,
        });
        cmds.push(UiDrawCommand::RadialGlow {
            rect: [cx - 380.0, cy - 165.0, 760.0, 330.0],
            color: [ambient_rgb[0], ambient_rgb[1], ambient_rgb[2], mid_glow_alpha],
            power: 1.85,
        });
        // 紧密包裹整排辉光管的平滑内层径向辉光（避免硬边矩形轮廓）
        cmds.push(UiDrawCommand::RadialGlow {
            rect: [cx - 480.0, cy - 132.0, 960.0, 264.0],
            color: [
                ambient_rgb[0],
                ambient_rgb[1],
                ambient_rgb[2],
                (core_glow_alpha * 0.72).clamp(0.0, 0.36),
            ],
            power: 2.1,
        });

        // ==================== 3. 计算辉光管阵列布局（1280x720 居中不拉伸） ====================
        let base_digit_w = 104.0f32;
        let base_colon_w = 54.0f32;
        let base_gap = 14.0f32;
        let base_tube_h = 198.0f32;

        let raw_widths: Vec<f32> = (0..slot_count)
            .map(|i| {
                let ch = char_at(&to_chars, i, char_at(&from_chars, i, '0'));
                if is_separator(ch) {
                    base_colon_w
                } else {
                    base_digit_w
                }
            })
            .collect();
        let raw_total_w: f32 =
            raw_widths.iter().sum::<f32>() + base_gap * (slot_count.saturating_sub(1) as f32);
        let layout_scale = (1060.0 / raw_total_w.max(1.0)).min(1.0);

        let gap = base_gap * layout_scale;
        let tube_h = base_tube_h * layout_scale;
        let total_w = raw_total_w * layout_scale;
        let start_x = (w - total_w) * 0.5 + global_shake_x;
        let tube_y = (h - tube_h) * 0.5 - 12.0 + global_shake_y;

        // 辉光管共享金属仪器底座横梁（Divergence Meter Chassis Rail）
        let rail_pad_x = 34.0 * layout_scale;
        let rail_x = start_x - rail_pad_x;
        let rail_w = total_w + rail_pad_x * 2.0;
        let rail_y = tube_y + tube_h + 8.0 * layout_scale;
        let rail_h = 30.0 * layout_scale;

        // 底座下方地面柔光投影
        cmds.push(UiDrawCommand::RadialGlow {
            rect: [rail_x - 30.0, rail_y + rail_h - 10.0, rail_w + 60.0, 76.0],
            color: [
                ambient_rgb[0],
                ambient_rgb[1],
                ambient_rgb[2],
                (0.14 * master_glow).clamp(0.0, 0.30),
            ],
            power: 2.2,
        });
        // 主金属横梁
        push_quad(
            cmds,
            [rail_x, rail_y, rail_w, rail_h],
            [18.0 / 255.0, 21.0 / 255.0, 27.0 / 255.0, 0.96 * master_body],
            [56.0 / 255.0, 64.0 / 255.0, 78.0 / 255.0, 0.32 * master_body],
            1.0,
            7.0 * layout_scale,
        );
        // 底座顶面受光高光线（反映辉光管的暖橙或冷白色调）
        push_quad(
            cmds,
            [rail_x + 12.0, rail_y + 1.0, rail_w - 24.0, 1.5],
            [
                lerp(0.45, ambient_rgb[0], 0.55),
                lerp(0.48, ambient_rgb[1], 0.55),
                lerp(0.55, ambient_rgb[2], 0.55),
                (0.36 * master_glow).clamp(0.0, 0.55),
            ],
            [0.0; 4],
            0.0,
            1.0,
        );

        // ==================== 4. 逐支渲染玻璃辉光管（Nixie Tubes） ====================
        let nixie_font = "SF Mono, Menlo, JetBrains Mono, Consolas, Courier New";
        let digit_font_size = (118.0 * layout_scale).clamp(48.0, 128.0);
        let colon_font_size = (92.0 * layout_scale).clamp(38.0, 100.0);

        let mut cur_x = start_x;
        for i in 0..slot_count {
            let tube_w = raw_widths[i] * layout_scale;
            let from_c = char_at(&from_chars, i, '0');
            let pre_c = char_at(&pre_chars, i, from_c);
            let to_c = char_at(&to_chars, i, pre_c);
            let is_colon = is_separator(to_c) && is_separator(from_c);

            // 计算该槽位在当前时间点应显示的字符、锁死状态、局部闪烁与抖动
            let display_char: char;
            let mut slot_jitter_x = 0.0f32;
            let mut slot_jitter_y = 0.0f32;
            let mut slot_flash = 0.0f32;
            let mut slot_chroma = 0.0f32;
            let mut slot_cold_mix = 0.0f32;
            let slot_brightness: f32;

            if p < 0.22 {
                display_char = from_c;
                slot_brightness = power_flicker;
            } else if p < 0.40 {
                display_char = pre_c;
                slot_brightness = power_flicker;
                if changed_on_pre[i] {
                    slot_flash = pre_pulse * 0.72;
                    slot_jitter_y = ((elapsed * 140.0).sin()) * 2.6 * pre_pulse;
                    slot_jitter_x = ((elapsed * 110.0).cos()) * 1.4 * pre_pulse;
                }
            } else if p < 0.72 {
                let lock_p = lock_times[i];
                if p < lock_p {
                    // 高速乱滚中
                    let slot_seed = chaos_tick
                        .wrapping_mul(131)
                        .wrapping_add((i as u32 + 1).wrapping_mul(9973))
                        ^ 0x51a7_3c19;
                    if is_colon {
                        display_char = to_c;
                        // 冒号高频随机闪烁
                        let blink = hash01(slot_seed ^ 0x3311);
                        slot_brightness = if blink > 0.32 { 1.15 } else { 0.16 };
                    } else {
                        let d = (hash_u32(slot_seed) % 10) as u8;
                        display_char = (b'0' + d) as char;
                        slot_brightness = 0.88 + 0.30 * hash01(slot_seed ^ 0x7719);
                    }
                    slot_chroma = (3.6 + 3.6 * hash01(slot_seed ^ 0x44f1)) * chaos_ratio.max(0.45);
                    slot_jitter_x = (hash01(slot_seed ^ 0x11aa) * 2.0 - 1.0) * 3.2;
                    slot_jitter_y = (hash01(slot_seed ^ 0x22bb) * 2.0 - 1.0) * 2.4;
                } else {
                    // 刚“咔哒”咬合锁死至 to_c
                    display_char = to_c;
                    let since_lock = (p - lock_p).max(0.0);
                    // 末位在 0.70 锁死时爆发更强一记
                    let is_last_digit = digit_slots.last().copied() == Some(i);
                    let flash_gain = if is_last_digit { 1.25 } else { 0.95 };
                    slot_flash = (-(since_lock) * 52.0).exp() * flash_gain;
                    // 咬合瞬间 2px 垂直机械回弹
                    slot_jitter_y = -2.4 * (-(since_lock) * 65.0).exp();
                    // 锁死后透出一丝即将转为冷白的金属锐光
                    slot_cold_mix = 0.28 + 0.22 * smooth_step(lock_p, 0.72, p);
                    slot_brightness = 1.05 + slot_flash * 0.45;
                }
            } else {
                // 0.72..1.00：冷白死寂定格 to_c，零抖动、零色散、零闪烁
                display_char = to_c;
                slot_cold_mix = 1.0;
                slot_brightness = 1.0;
                slot_flash = (-(p - 0.72) * 28.0).exp() * 0.65;
            }

            let tx = cur_x + slot_jitter_x;
            let ty = tube_y + slot_jitter_y;
            let tube_radius = (tube_w * 0.26).clamp(10.0, 28.0);

            let tube_halo_rgb = lerp_rgb(warm_halo, cold_halo, slot_cold_mix);
            let tube_core_rgb = lerp_rgb(warm_core, cold_core, slot_cold_mix);
            let active_glow = (master_glow * slot_brightness).clamp(0.0, 1.8);

            // 4a. 单管背后的柔和空气光晕
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    tx - tube_w * 0.45,
                    ty - tube_h * 0.22,
                    tube_w * 1.9,
                    tube_h * 1.44,
                ],
                color: [
                    tube_halo_rgb[0],
                    tube_halo_rgb[1],
                    tube_halo_rgb[2],
                    ((0.18 + slot_flash * 0.34) * master_glow).clamp(0.0, 0.62),
                ],
                power: 2.1,
            });

            // 4b. 顶部玻璃排气尖嘴（Nixie glass exhaust tip）
            let tip_w = (tube_w * 0.20).clamp(9.0, 20.0);
            let tip_h = (10.0 * layout_scale).clamp(6.0, 11.0);
            push_quad(
                cmds,
                [tx + (tube_w - tip_w) * 0.5, ty - tip_h + 2.0, tip_w, tip_h],
                [24.0 / 255.0, 28.0 / 255.0, 36.0 / 255.0, 0.78 * master_body],
                [150.0 / 255.0, 170.0 / 255.0, 200.0 / 255.0, 0.20 * master_body],
                1.0,
                tip_w * 0.45,
            );

            // 4c. 底部金属基座与陶瓷绝缘环（Socket）
            let sock_h = 16.0 * layout_scale;
            let sock_y = ty + tube_h - 4.0 * layout_scale;
            push_quad(
                cmds,
                [tx + 3.0 * layout_scale, sock_y, tube_w - 6.0 * layout_scale, sock_h],
                [22.0 / 255.0, 25.0 / 255.0, 32.0 / 255.0, 0.98 * master_body],
                [82.0 / 255.0, 92.0 / 255.0, 110.0 / 255.0, 0.35 * master_body],
                1.0,
                4.0 * layout_scale,
            );
            // 底座上方一圈陶瓷环受光边线
            push_quad(
                cmds,
                [
                    tx + 8.0 * layout_scale,
                    sock_y + 1.5,
                    tube_w - 16.0 * layout_scale,
                    2.0,
                ],
                [
                    tube_halo_rgb[0],
                    tube_halo_rgb[1],
                    tube_halo_rgb[2],
                    ((0.26 + slot_flash * 0.35) * master_glow).clamp(0.0, 0.72),
                ],
                [0.0; 4],
                0.0,
                1.0,
            );

            // 4d. 圆角深玻管腔底色 + 玻璃外轮廓边框
            let border_tint = lerp_rgb([0.38, 0.36, 0.35], [0.58, 0.72, 0.88], slot_cold_mix);
            push_quad(
                cmds,
                [tx, ty, tube_w, tube_h],
                [11.0 / 255.0, 12.0 / 255.0, 16.0 / 255.0, 0.94 * master_body],
                [
                    border_tint[0],
                    border_tint[1],
                    border_tint[2],
                    ((0.24 + slot_flash * 0.42) * master_body).clamp(0.0, 0.82),
                ],
                1.4,
                tube_radius,
            );

            // 4e. 管腔内部玻璃立体垂直渐层
            let inner_pad = 5.0 * layout_scale;
            let inner_x = tx + inner_pad;
            let inner_y = ty + inner_pad;
            let inner_w = (tube_w - inner_pad * 2.0).max(4.0);
            let inner_h = (tube_h - inner_pad * 2.0 - 4.0 * layout_scale).max(4.0);
            cmds.push(UiDrawCommand::VerticalGradient {
                rect: [inner_x, inner_y, inner_w, inner_h * 0.55],
                top_color: [1.0, 1.0, 1.0, 0.055 * master_body],
                bottom_color: [0.0, 0.0, 0.0, 0.0],
            });

            // 4f. 管内气体放电局部柔光
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    tx + tube_w * 0.04,
                    ty + tube_h * 0.12,
                    tube_w * 0.92,
                    tube_h * 0.76,
                ],
                color: [
                    tube_halo_rgb[0],
                    tube_halo_rgb[1],
                    tube_halo_rgb[2],
                    ((0.26 + slot_flash * 0.44) * active_glow).clamp(0.0, 0.78),
                ],
                power: 1.65,
            });

            // 4g. 管内极淡横纹金属阳极网影 + 两侧灯丝支柱线
            let mesh_step = (11.0 * layout_scale).max(7.0);
            let mut my = ty + 18.0 * layout_scale;
            let mesh_end = ty + tube_h - 18.0 * layout_scale;
            let mesh_color = [
                lerp(0.60, tube_halo_rgb[0], 0.25),
                lerp(0.56, tube_halo_rgb[1], 0.25),
                lerp(0.52, tube_halo_rgb[2], 0.25),
                0.065 * master_body,
            ];
            while my < mesh_end {
                push_quad(
                    cmds,
                    [tx + 8.0 * layout_scale, my, tube_w - 16.0 * layout_scale, 1.0],
                    mesh_color,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
                my += mesh_step;
            }
            // 两侧细微金属电极立柱
            let rod_color = [0.45, 0.48, 0.54, 0.11 * master_body];
            push_quad(
                cmds,
                [
                    tx + 12.0 * layout_scale,
                    ty + 20.0 * layout_scale,
                    1.0,
                    tube_h - 32.0 * layout_scale,
                ],
                rod_color,
                [0.0; 4],
                0.0,
                0.0,
            );
            push_quad(
                cmds,
                [
                    tx + tube_w - 13.0 * layout_scale,
                    ty + 20.0 * layout_scale,
                    1.0,
                    tube_h - 32.0 * layout_scale,
                ],
                rod_color,
                [0.0; 4],
                0.0,
                0.0,
            );

            // 4h. 左右玻璃管壁微妙高光边线
            push_quad(
                cmds,
                [
                    tx + 4.5 * layout_scale,
                    ty + tube_radius * 0.72,
                    2.0 * layout_scale,
                    tube_h - tube_radius * 1.44,
                ],
                [0.85, 0.92, 1.0, (0.19 * master_body).clamp(0.0, 0.28)],
                [0.0; 4],
                0.0,
                1.0,
            );
            push_quad(
                cmds,
                [
                    tx + tube_w - 6.0 * layout_scale,
                    ty + tube_radius * 0.80,
                    1.2 * layout_scale,
                    tube_h - tube_radius * 1.60,
                ],
                [0.75, 0.85, 1.0, (0.11 * master_body).clamp(0.0, 0.20)],
                [0.0; 4],
                0.0,
                0.8,
            );

            // 4i. 背景暗灭灯丝残影（未点亮的 '8' 字多层阴极丝）
            let glyph_rect = [tx, ty + 4.0 * layout_scale, tube_w, tube_h - 10.0 * layout_scale];
            let font_size = if is_colon {
                colon_font_size
            } else {
                digit_font_size
            };
            let line_h = font_size * 1.08;

            if master_body > 0.01 {
                let ghost_str = if is_colon { ":" } else { "8" };
                let ghost_rgb = lerp_rgb([0.55, 0.30, 0.14], [0.42, 0.52, 0.64], slot_cold_mix);
                let ghost_glyphs = self.text.layout_text(
                    ghost_str,
                    glyph_rect,
                    [0.0; 4],
                    nixie_font,
                    font_size,
                    500,
                    line_h,
                    0.0,
                    "center",
                    [ghost_rgb[0], ghost_rgb[1], ghost_rgb[2], 0.095 * master_body],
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

            // 4j. 发光数字本体（外层辉光 + 可选 RGB 色散重影 + 高亮度灯丝核心）
            if active_glow > 0.008 && display_char != ' ' {
                let mut ch_buf = [0u8; 4];
                let ch_str = display_char.encode_utf8(&mut ch_buf);

                // 红/青 RGB 色散偏移重影（阶段 3 乱跳未锁死槽位）
                if slot_chroma > 0.35 {
                    let chroma_a = (0.48 * master_glow).clamp(0.0, 0.65);
                    let red_glyphs = self.text.layout_text(
                        ch_str,
                        [
                            glyph_rect[0] - slot_chroma,
                            glyph_rect[1] - slot_chroma * 0.15,
                            glyph_rect[2],
                            glyph_rect[3],
                        ],
                        [0.0; 4],
                        nixie_font,
                        font_size,
                        600,
                        line_h,
                        0.0,
                        "center",
                        [1.0, 42.0 / 255.0, 72.0 / 255.0, chroma_a],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !red_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: red_glyphs });
                    }
                    let cyan_glyphs = self.text.layout_text(
                        ch_str,
                        [
                            glyph_rect[0] + slot_chroma,
                            glyph_rect[1] + slot_chroma * 0.15,
                            glyph_rect[2],
                            glyph_rect[3],
                        ],
                        [0.0; 4],
                        nixie_font,
                        font_size,
                        600,
                        line_h,
                        0.0,
                        "center",
                        [38.0 / 255.0, 242.0 / 255.0, 1.0, chroma_a],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !cyan_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun {
                            glyphs: cyan_glyphs,
                        });
                    }
                }

                // 外层柔光辉光叠层（微扩字号 + 柔和偏置，还原辉光管氖气弥散感）
                let halo_a = ((0.30 + slot_flash * 0.32) * active_glow).clamp(0.0, 0.72);
                let halo_size = (font_size * 1.045).clamp(40.0, 140.0);
                let halo_glyphs = self.text.layout_text(
                    ch_str,
                    glyph_rect,
                    [0.0; 4],
                    nixie_font,
                    halo_size,
                    700,
                    halo_size * 1.08,
                    0.0,
                    "center",
                    [tube_halo_rgb[0], tube_halo_rgb[1], tube_halo_rgb[2], halo_a],
                    Some([
                        tube_halo_rgb[0],
                        tube_halo_rgb[1],
                        tube_halo_rgb[2],
                        (halo_a * 0.85).clamp(0.0, 0.85),
                    ]),
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !halo_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: halo_glyphs,
                    });
                }

                // 中层饱和辉光字形（左右 ±1.6px 轻微扩散）
                let mid_a = ((0.34 + slot_flash * 0.25) * active_glow).clamp(0.0, 0.78);
                for dx in [-1.6f32, 1.6f32] {
                    let spread_glyphs = self.text.layout_text(
                        ch_str,
                        [
                            glyph_rect[0] + dx * layout_scale,
                            glyph_rect[1],
                            glyph_rect[2],
                            glyph_rect[3],
                        ],
                        [0.0; 4],
                        nixie_font,
                        font_size,
                        600,
                        line_h,
                        0.0,
                        "center",
                        [tube_halo_rgb[0], tube_halo_rgb[1], tube_halo_rgb[2], mid_a],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !spread_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun {
                            glyphs: spread_glyphs,
                        });
                    }
                }

                // 内部高亮度灯丝核心字形（锁死闪爆瞬间冲白）
                let core_rgb = lerp_rgb(tube_core_rgb, [1.0, 1.0, 1.0], (slot_flash * 0.9).clamp(0.0, 1.0));
                let core_a = (active_glow.min(1.0) * 0.98).clamp(0.0, 1.0);
                let core_glyphs = self.text.layout_text(
                    ch_str,
                    glyph_rect,
                    [0.0; 4],
                    nixie_font,
                    font_size,
                    600,
                    line_h,
                    0.0,
                    "center",
                    [core_rgb[0], core_rgb[1], core_rgb[2], core_a],
                    Some([
                        tube_halo_rgb[0],
                        tube_halo_rgb[1],
                        tube_halo_rgb[2],
                        (0.92 * core_a).clamp(0.0, 0.95),
                    ]),
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !core_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: core_glyphs,
                    });
                }
            }

            // 4k. 锁死瞬间由灯丝核心向四周爆发的通透径向闪光
            if slot_flash > 0.04 && master_glow > 0.01 {
                let flash_rgb = lerp_rgb([1.0, 0.94, 0.84], [0.92, 0.97, 1.0], slot_cold_mix.max(0.45));
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        tx - tube_w * 0.12,
                        ty + tube_h * 0.06,
                        tube_w * 1.24,
                        tube_h * 0.88,
                    ],
                    color: [
                        flash_rgb[0],
                        flash_rgb[1],
                        flash_rgb[2],
                        (slot_flash * 0.52 * master_glow).clamp(0.0, 0.65),
                    ],
                    power: 1.85,
                });
            }

            // 4l. 前层玻璃镜面高光掠影
            push_quad(
                cmds,
                [
                    tx + tube_w * 0.14,
                    ty + 14.0 * layout_scale,
                    (tube_w * 0.08).clamp(4.0, 9.0),
                    tube_h * 0.34,
                ],
                [1.0, 1.0, 1.0, 0.055 * master_body],
                [0.0; 4],
                0.0,
                4.0,
            );

            cur_x += tube_w + gap;
        }

        // ==================== 5. 细腻全屏水平 CRT 扫描线 + 暗角 ====================
        let scan_step = 5.0f32;
        let scan_alpha = (0.14 * master_body).clamp(0.0, 0.16);
        if scan_alpha > 0.005 {
            let mut sy = fy;
            let end_y = fy + fh;
            while sy < end_y {
                push_quad(
                    cmds,
                    [fx, sy, fw, 1.5],
                    [0.0, 0.0, 0.0, scan_alpha],
                    [0.0; 4],
                    0.0,
                    0.0,
                );
                sy += scan_step;
            }
        }

        cmds.push(UiDrawCommand::Vignette {
            rect: full_rect,
            color: [0.0, 0.0, 0.0, 0.64],
        });

        // ==================== 6. 阶段 3 水平故障撕裂光条（Glitch Bars） ====================
        if in_chaos && chaos_ratio > 0.05 {
            let bar_count: u32 = if p < 0.55 { 6 } else { 4 };
            for b in 0..bar_count {
                let seed = chaos_tick
                    .wrapping_mul(257)
                    .wrapping_add(b.wrapping_mul(4099))
                    ^ 0x71e3_9b21;
                // 集中在画面中段 18%..82% 高度，增强时钟周围的撕裂张力
                let bar_y = fy + fh * (0.16 + hash01(seed ^ 0x101) * 0.68);
                let bar_h = 2.0 + hash01(seed ^ 0x202) * 7.5;
                let bar_w = fw * (0.28 + hash01(seed ^ 0x303) * 0.72);
                let bar_x = fx + hash01(seed ^ 0x404) * (fw - bar_w);
                let palette_pick = hash_u32(seed ^ 0x505) % 4;
                let bar_rgb = match palette_pick {
                    0 => [1.0, 0.55, 0.18],    // 暖辉光橙撕裂
                    1 => [0.16, 0.94, 1.0],    // 电青色散条
                    2 => [1.0, 0.20, 0.34],    // 猩红干扰条
                    _ => [0.92, 0.96, 1.0],    // 高亮白撕裂
                };
                let bar_a =
                    (0.14 + hash01(seed ^ 0x606) * 0.24) * chaos_ratio * master_glow;
                push_quad(
                    cmds,
                    [bar_x, bar_y, bar_w, bar_h],
                    [bar_rgb[0], bar_rgb[1], bar_rgb[2], bar_a.clamp(0.0, 0.42)],
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }
        }

        // ==================== 7. 阶段 4 强白闪（0.72 瞬间爆发，指数衰减） ====================
        if p >= 0.72 {
            let flash_dt = (p - 0.72).max(0.0);
            let flash_alpha = (0.68 * (-flash_dt * 34.0).exp() * exit_glow).clamp(0.0, 0.72);
            if flash_alpha > 0.004 {
                push_quad(
                    cmds,
                    full_rect,
                    [236.0 / 255.0, 246.0 / 255.0, 1.0, flash_alpha],
                    [0.0; 4],
                    0.0,
                    0.0,
                );
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [cx - 640.0, cy - 360.0, 1280.0, 720.0],
                    color: [1.0, 1.0, 1.0, (flash_alpha * 0.85).clamp(0.0, 0.75)],
                    power: 1.6,
                });
            }
        }

        // ==================== 8. 阶段 5 末段平滑归黑衔接下一场景 ====================
        if p > 0.92 {
            let fade_black = smooth_step(0.92, 1.0, p);
            push_quad(
                cmds,
                full_rect,
                [0.0, 0.0, 0.0, fade_black],
                [0.0; 4],
                0.0,
                0.0,
            );
        }
    }
}
