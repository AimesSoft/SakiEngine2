use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::anim::ease_out_cubic;
use crate::geom::lerp_color;
use crate::theme::{has_class, lerp_sks_dark_color};
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

impl NativeUiRuntime {
    pub(super) fn render_slider_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let eff_scale = args.eff_scale;
        let own_hover_t = args.own_hover_t;
        let ctx = args.ctx;

        let ratio = args
            .eff_model_str
            .map(|m| state.resolve_f32(m))
            .unwrap_or(0.5)
            .clamp(0.0, 1.0);
        if has_class(node, "slider-matrix") {
            // 20 格硬切黑白方块矩阵滑块（354px 精确 20×12px + 19×6px；常规高 24px、每第 5 格 28px；
            // 前沿/变更活跃格触发 220ms 底部锁定 scaleY(1.0 -> 1.26 -> 1.0) 弹跳动画 + 内嵌 4×4 黑点同步上跳）
            const CELLS: usize = 20;
            let is_drag = self
                .dragging_slider
                .as_ref()
                .is_some_and(|(du, _, _, _)| du == args.uid);
            let glow_t = if is_drag { 1.0 } else { own_hover_t };
            let (cell_w, gap) = if (rect[2] - 354.0).abs() <= 6.0 {
                (12.0f32, 6.0f32)
            } else {
                let g = ((rect[2] * 0.017).round()).clamp(2.0, 6.0);
                let cw = ((rect[2] - g * (CELLS as f32 - 1.0)) / (CELLS as f32)).max(3.0);
                (cw.round().max(3.0), g)
            };
            let total_w = cell_w * (CELLS as f32) + gap * (CELLS as f32 - 1.0);
            let start_x = rect[0] + ((rect[2] - total_w) * 0.5).max(0.0);
            let bottom_y = (rect[1] + rect[3] - 2.0).round();
            let base_h = if rect[3] >= 28.0 {
                24.0f32
            } else {
                (rect[3] - 4.0).clamp(12.0, 24.0)
            };
            let major_h = if rect[3] >= 28.0 {
                28.0f32
            } else {
                (base_h + 4.0).min(rect[3].max(16.0))
            };
            let filled_count = if ratio > 0.001 {
                ((ratio * CELLS as f32).round() as usize).clamp(1, CELLS)
            } else {
                0
            };
            let frontier = filled_count.checked_sub(1);

            // 更新 220ms 弹跳状态（首帧仅初始化不弹跳，变化时点亮全部翻转格与新前沿格）
            let ripple = self
                .matrix_slider_ripples
                .entry(args.uid.to_string())
                .or_default();
            match ripple.last_filled {
                None => {
                    ripple.last_filled = Some(filled_count);
                }
                Some(prev) if prev != filled_count => {
                    let lo = prev.min(filled_count);
                    let hi = prev.max(filled_count).min(CELLS);
                    for idx in lo..hi {
                        ripple.cell_anim[idx] = 0.0001;
                    }
                    if let Some(f_idx) = frontier {
                        ripple.cell_anim[f_idx] = 0.0001;
                    }
                    ripple.last_filled = Some(filled_count);
                }
                _ => {}
            }
            let cell_anim = ripple.cell_anim;

            for i in 0..CELLS {
                let is_major = (i + 1) % 5 == 0;
                let base_cell_h = if is_major { major_h } else { base_h };
                let anim_t = cell_anim[i];
                let scale_y = if anim_t > 0.0 && anim_t < 0.22 {
                    let p = (anim_t / 0.22).clamp(0.0, 1.0);
                    if p < 0.42 {
                        1.0 + 0.26 * ease_out_cubic(p / 0.42)
                    } else {
                        1.26 - 0.26 * ease_out_cubic((p - 0.42) / 0.58)
                    }
                } else {
                    1.0
                };
                let draw_h = (base_cell_h * scale_y).round();
                let cx = (start_x + (i as f32) * (cell_w + gap)).round();
                let cy = (bottom_y - draw_h).round();
                let filled = i < filled_count;
                let (fill_col, bd_col) = if filled {
                    ([1.0, 1.0, 1.0, alpha], [1.0, 1.0, 1.0, alpha])
                } else {
                    (
                        [0.0, 0.0, 0.0, 0.48 * alpha],
                        [1.0, 1.0, 1.0, (0.30 + 0.24 * glow_t) * alpha],
                    )
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: [cx, cy, cell_w, draw_h],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: fill_col,
                    border_color: bd_col,
                    border_width: 1.0,
                    radius: 0.0,
                    texture: None,
                });
                if frontier == Some(i) {
                    let dot_s = 4.0f32.min((cell_w - 4.0).max(2.0));
                    cmds.push(UiDrawCommand::Quad {
                        rect: [cx + 3.0, cy + 3.0, dot_s, dot_s],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
            return;
        }
        let star_opt = self.find_optional_asset_cached("images/range_star_thumb.png");
        if let Some(star_key) = star_opt {
            // 1:1 复刻原版 style.03-settings.css input[type="range"]：
            // 轨道左右各缩进 15px（半星宽），高度 2px，左实白右淡白+微蓝紫金，滑块 30x30 星标
            let thumb_sz = 30.0f32;
            let half = thumb_sz * 0.5;
            let track_x = rect[0] + half;
            let track_w = (rect[2] - thumb_sz).max(20.0);
            let track_y = rect[1] + rect[3] * 0.5 - 1.0;

            // 未填充右轨道
            cmds.push(UiDrawCommand::Quad {
                rect: [track_x, track_y, track_w, 2.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.933, 0.918, 0.980, 0.22 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 1.0,
                texture: None,
            });
            // 蓝紫微光底轨叠加
            cmds.push(UiDrawCommand::Quad {
                rect: [track_x, track_y, track_w, 2.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.494, 0.604, 1.0, 0.14 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 1.0,
                texture: None,
            });
            // 已填充左轨道
            let fill_w = (track_w * ratio).max(0.0);
            if fill_w > 0.5 {
                cmds.push(UiDrawCommand::Quad {
                    rect: [track_x, track_y, fill_w, 2.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.933, 0.918, 0.980, 0.88 * alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 1.0,
                    texture: None,
                });
            }

            let thumb_cx = track_x + track_w * ratio;
            let thumb_cy = rect[1] + rect[3] * 0.5;
            // 星标柔和辉光（常驻淡光 + 悬停/拖拽增亮）
            let is_drag = self
                .dragging_slider
                .as_ref()
                .is_some_and(|(du, _, _, _)| du == args.uid);
            let glow_t = if is_drag { 1.0 } else { own_hover_t };
            let halo = 36.0 + 10.0 * glow_t;
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [thumb_cx - halo * 0.5, thumb_cy - halo * 0.5, halo, halo],
                color: [0.93, 0.92, 1.0, (0.16 + 0.24 * glow_t) * alpha],
                power: 2.2,
            });
            let draw_sz = thumb_sz * (1.0 + 0.06 * glow_t);
            cmds.push(UiDrawCommand::Quad {
                rect: [
                    thumb_cx - draw_sz * 0.5,
                    thumb_cy - draw_sz * 0.5,
                    draw_sz,
                    draw_sz,
                ],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, (0.90 + 0.10 * glow_t) * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: Some(star_key),
            });
        } else if node.style.border_radius <= 0.5 {
            // 直角主题自适应滑块（对标 GameStyleSlider：浅面色底轨 + 半透主色边框 + 主色渐变填充 + 双圈圆形手柄）
            let primary = lerp_sks_dark_color(
                if node.style.border_color[3] > 0.1 {
                    node.style.border_color
                } else if node.style.color[3] > 0.1 {
                    node.style.color
                } else {
                    [0.541, 0.392, 0.325, 1.0]
                },
                false,
                ctx.dark_sks_t,
            );
            let prim_luma = 0.2126 * primary[0] + 0.7152 * primary[1] + 0.0722 * primary[2];
            let is_dark_theme = !ctx.dark_sks && prim_luma > 0.62;
            let light_surface = if is_dark_theme {
                [0.14, 0.12, 0.11, 0.78 * alpha]
            } else {
                [0.96, 0.94, 0.92, 0.88 * alpha]
            };
            let surface_col = if ctx.dark_sks {
                lerp_color(light_surface, [0.125, 0.161, 0.173, 0.85 * alpha], ctx.dark_sks_t)
            } else {
                light_surface
            };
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
            let is_drag = self
                .dragging_slider
                .as_ref()
                .is_some_and(|(du, _, _, _)| du == args.uid);
            let glow_t = if is_drag { 1.0 } else { own_hover_t };
            let glow_ease = ease_out_cubic(glow_t);

            let half = 15.0f32.min(rect[2] * 0.25);
            let track_x = rect[0] + half;
            let track_w = (rect[2] - half * 2.0).max(20.0);
            let track_h = 10.5f32.min((rect[3] * 0.34).max(7.0));
            let track_y = rect[1] + (rect[3] - track_h) * 0.5;

            // 底轨：浅面色底 + 半透主色直角描边（悬停/拖拽时提亮加粗 1.33 -> 1.8px）
            cmds.push(UiDrawCommand::Quad {
                rect: [track_x, track_y, track_w, track_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: surface_col,
                border_color: [
                    primary[0],
                    primary[1],
                    primary[2],
                    (0.36 + 0.42 * glow_ease) * alpha,
                ],
                border_width: 1.33 + 0.47 * glow_ease,
                radius: 0.0,
                texture: None,
            });

            // 已填充左段：精确整数首尾拼接的平滑渐变（零重叠、零暗缝）
            let inner_w = (track_w - 2.0).max(0.0);
            let fill_w = (inner_w * ratio).max(0.0);
            if fill_w > 0.5 {
                let fill_h = (track_h - 2.0).max(2.0);
                let start_x = (track_x + 1.0).round();
                let end_x = (track_x + 1.0 + fill_w).round();
                let span_px = (end_x - start_x).max(1.0);
                let steps = (span_px as usize).clamp(1, 48);
                for i in 0..steps {
                    let x0 = start_x + (span_px * (i as f32) / (steps as f32)).round();
                    let x1 = start_x + (span_px * ((i + 1) as f32) / (steps as f32)).round();
                    let sw = x1 - x0;
                    if sw <= 0.0 {
                        continue;
                    }
                    let t = (i as f32 + 0.5) / (steps as f32);
                    let seg_a = (0.56 + 0.34 * t) * alpha;
                    cmds.push(UiDrawCommand::Quad {
                        rect: [x0, track_y + 1.0, sw, fill_h],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [primary[0], primary[1], primary[2], seg_a],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }

            // 立体双圈圆形手柄：外阴影 + 主色外环 + 浅底 + 中心主色实心圆点（1.0 -> 1.16 放大 + 柔和外光晕 + 圆点脉冲）
            let thumb_cx = track_x + track_w * ratio;
            let thumb_cy = rect[1] + rect[3] * 0.5;
            let thumb_d = 21.5 * eff_scale[1] * (1.0 + 0.16 * glow_ease);
            if glow_ease > 0.02 {
                let halo = thumb_d + 18.0 * glow_ease + 8.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [thumb_cx - halo * 0.5, thumb_cy - halo * 0.5, halo, halo],
                    color: [primary[0], primary[1], primary[2], 0.38 * glow_ease * alpha],
                    power: 2.1,
                });
            }
            // 柔和投影
            cmds.push(UiDrawCommand::Quad {
                rect: [
                    thumb_cx - thumb_d * 0.5,
                    thumb_cy - thumb_d * 0.5 + 1.6,
                    thumb_d,
                    thumb_d,
                ],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.22 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: thumb_d * 0.5,
                texture: None,
            });
            // 外圈
            cmds.push(UiDrawCommand::Quad {
                rect: [
                    thumb_cx - thumb_d * 0.5,
                    thumb_cy - thumb_d * 0.5,
                    thumb_d,
                    thumb_d,
                ],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: knob_bg,
                border_color: [
                    primary[0],
                    primary[1],
                    primary[2],
                    (0.92 + 0.08 * glow_ease) * alpha,
                ],
                border_width: 2.0 + 0.4 * glow_ease,
                radius: thumb_d * 0.5,
                texture: None,
            });
            // 中心实心圆点（悬停/拖拽时放大并带柔和呼吸脉冲）
            let dot_pulse = if glow_ease > 0.02 {
                1.0 + 0.06 * (self.clock * 5.0).sin() * glow_ease
            } else {
                1.0
            };
            let dot_d = 10.5 * eff_scale[1] * (1.0 + 0.14 * glow_ease) * dot_pulse;
            cmds.push(UiDrawCommand::Quad {
                rect: [
                    thumb_cx - dot_d * 0.5,
                    thumb_cy - dot_d * 0.5,
                    dot_d,
                    dot_d,
                ],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [
                    primary[0],
                    primary[1],
                    primary[2],
                    (0.88 + 0.10 * glow_ease) * alpha,
                ],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: dot_d * 0.5,
                texture: None,
            });
        } else {
            // 通用项目圆角滑块（供启动器及圆角风主题使用）
            let track_y = rect[1] + rect[3] * 0.5 - 2.0;
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0], track_y, rect[2], 4.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 0.18 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 2.0,
                texture: None,
            });
            let fill_w = (rect[2] * ratio).max(4.0);
            let accent = if node.style.color[3] > 0.1 {
                node.style.color
            } else {
                [0.81, 0.69, 1.0, 1.0]
            };
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0], track_y, fill_w, 4.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [accent[0], accent[1], accent[2], 0.92 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 2.0,
                texture: None,
            });
            let thumb_x = rect[0] + rect[2] * ratio - 8.0;
            let thumb_y = rect[1] + rect[3] * 0.5 - 8.0;
            cmds.push(UiDrawCommand::Quad {
                rect: [thumb_x, thumb_y, 16.0, 16.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.96, 0.93, 1.0, alpha],
                border_color: [accent[0], accent[1], accent[2], alpha],
                border_width: 2.0,
                radius: 8.0,
                texture: None,
            });
        }
    }
}
