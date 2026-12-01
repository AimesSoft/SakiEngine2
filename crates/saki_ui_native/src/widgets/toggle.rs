use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::anim::{ease_out_back, ease_out_cubic};
use crate::geom::lerp_color;
use crate::theme::lerp_sks_dark_color;
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

impl NativeUiRuntime {
    pub(super) fn render_toggle_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let ctx = args.ctx;

        let on = args
            .eff_model_str
            .map(|m| state.resolve_bool(m))
            .unwrap_or(false);
        let target_f = if on { 1.0f32 } else { 0.0f32 };
        let (mut start_pos, mut anim_elapsed, prev_target) = *self
            .toggle_anim
            .entry(args.uid.to_string())
            .or_insert((target_f, 0.28, on));
        if prev_target != on {
            let prev_f = if prev_target { 1.0 } else { 0.0 };
            let prev_t = (anim_elapsed / 0.28).clamp(0.0, 1.0);
            start_pos = (start_pos + (prev_f - start_pos) * ease_out_back(prev_t)).clamp(0.0, 1.0);
            anim_elapsed = 0.0;
            self.toggle_anim
                .insert(args.uid.to_string(), (start_pos, anim_elapsed, on));
        }
        let anim_t = (anim_elapsed / 0.28).clamp(0.0, 1.0);
        let slide_pos = start_pos + (target_f - start_pos) * ease_out_back(anim_t);
        let color_pos = slide_pos.clamp(0.0, 1.0);
        let hov_ease = ease_out_cubic(args.own_hover_t);

        if node.style.border_radius <= 0.5 {
            // 纯直角方形双框开关（1:1 对标原版 GameStyleSwitch + 280ms 弹性滑块 + 悬停微缩放与主题光晕）
            let primary = lerp_sks_dark_color(
                if node.style.color[3] > 0.1 {
                    node.style.color
                } else if node.style.border_color[3] > 0.1 {
                    node.style.border_color
                } else {
                    [0.541, 0.392, 0.325, 1.0]
                },
                false,
                ctx.dark_sks_t,
            );
            let prim_luma = 0.2126 * primary[0] + 0.7152 * primary[1] + 0.0722 * primary[2];
            let is_dark_theme = !ctx.dark_sks && prim_luma > 0.62;
            let sw_scale = 1.0 + 0.05 * hov_ease;
            let sw_w = rect[2] * sw_scale;
            let sw_h = rect[3] * sw_scale;
            let sw_rect = [
                rect[0] + (rect[2] - sw_w) * 0.5,
                rect[1] + (rect[3] - sw_h) * 0.5,
                sw_w,
                sw_h,
            ];

            if hov_ease > 0.01 {
                let glow_pad = 10.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        sw_rect[0] - glow_pad,
                        sw_rect[1] - glow_pad,
                        sw_rect[2] + glow_pad * 2.0,
                        sw_rect[3] + glow_pad * 2.0,
                    ],
                    color: [primary[0], primary[1], primary[2], 0.26 * hov_ease * alpha],
                    power: 2.1,
                });
            }

            let base_bg = if node.style.background[3] > 0.15 {
                let raw_bg = lerp_sks_dark_color(node.style.background, false, ctx.dark_sks_t);
                [raw_bg[0], raw_bg[1], raw_bg[2], raw_bg[3] * alpha]
            } else {
                let light_bg = if is_dark_theme {
                    [0.14, 0.12, 0.11, 0.72 * alpha]
                } else {
                    [0.96, 0.94, 0.92, 0.76 * alpha]
                };
                if ctx.dark_sks {
                    lerp_color(light_bg, [0.125, 0.161, 0.173, 0.78 * alpha], ctx.dark_sks_t)
                } else {
                    light_bg
                }
            };
            let tint_off = 0.05 + 0.11 * hov_ease;
            let tint_on = 0.18 + 0.08 * hov_ease;
            let tint_a = tint_off + (tint_on - tint_off) * color_pos;
            let tint_bg = [primary[0], primary[1], primary[2], tint_a * alpha];

            let border_a = (0.50 + 0.35 * color_pos + 0.38 * hov_ease).min(0.88) * alpha;
            let border_col = [primary[0], primary[1], primary[2], border_a];
            let bw = node.style.border_width.max(1.33);
            // 外框底板
            cmds.push(UiDrawCommand::Quad {
                rect: sw_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: base_bg,
                border_color: border_col,
                border_width: bw,
                radius: 0.0,
                texture: None,
            });
            // 开/关态内部底色叠加
            cmds.push(UiDrawCommand::Quad {
                rect: [
                    sw_rect[0] + bw,
                    sw_rect[1] + bw,
                    (sw_rect[2] - bw * 2.0).max(1.0),
                    (sw_rect[3] - bw * 2.0).max(1.0),
                ],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: tint_bg,
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            // 内部正方形滑块（允许 ease_out_back 轻微弹性过冲）
            let pad = (sw_rect[3] * 0.125).clamp(2.5, 5.0);
            let knob = (sw_rect[3] - pad * 2.0).max(10.0).min(sw_rect[2] * 0.48);
            let kx_off = sw_rect[0] + pad;
            let kx_on = sw_rect[0] + sw_rect[2] - pad - knob;
            let kx = kx_off + (kx_on - kx_off) * slide_pos;
            let ky = sw_rect[1] + (sw_rect[3] - knob) * 0.5;
            let light_knob = if is_dark_theme {
                [0.11, 0.10, 0.09, alpha]
            } else {
                [0.99, 0.98, 0.97, alpha]
            };
            let knob_bg = if ctx.dark_sks {
                lerp_color(light_knob, [0.094, 0.102, 0.106, alpha], ctx.dark_sks_t)
            } else {
                light_knob
            };
            // 滑块微投影
            cmds.push(UiDrawCommand::Quad {
                rect: [kx, ky + 1.2, knob, knob],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.18 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            cmds.push(UiDrawCommand::Quad {
                rect: [kx, ky, knob, knob],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: knob_bg,
                border_color: [
                    primary[0],
                    primary[1],
                    primary[2],
                    (0.55 + 0.33 * color_pos) * alpha,
                ],
                border_width: 1.33,
                radius: 0.0,
                texture: None,
            });
            // 居中实心小方块（开态高亮主色，关态淡灰棕，随 color_pos 平滑插值）
            let core = (knob * 0.45).max(4.0);
            let cx = kx + (knob - core) * 0.5;
            let cy = ky + (knob - core) * 0.5;
            let core_col = [
                primary[0],
                primary[1],
                primary[2],
                (0.30 + 0.58 * color_pos) * alpha,
            ];
            cmds.push(UiDrawCommand::Quad {
                rect: [cx, cy, core, core],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: core_col,
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        } else {
            let pill_w = 42.0f32.min(rect[2]);
            let pill_h = 22.0f32.min(rect[3]);
            let px = rect[0] + (rect[2] - pill_w) * 0.5;
            let py = rect[1] + (rect[3] - pill_h) * 0.5;
            let bg = lerp_color(
                [1.0, 1.0, 1.0, 0.16 * alpha],
                [0.38, 0.72, 1.0, alpha],
                color_pos,
            );
            cmds.push(UiDrawCommand::Quad {
                rect: [px, py, pill_w, pill_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: bg,
                border_color: [1.0, 1.0, 1.0, (0.28 + 0.20 * hov_ease) * alpha],
                border_width: 1.0,
                radius: pill_h * 0.5,
                texture: None,
            });
            let knob = pill_h - 6.0;
            let kx_off = px + 3.0;
            let kx_on = px + pill_w - knob - 3.0;
            let kx = kx_off + (kx_on - kx_off) * slide_pos;
            cmds.push(UiDrawCommand::Quad {
                rect: [kx, py + 3.0, knob, knob],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: knob * 0.5,
                texture: None,
            });
        }
    }
}
