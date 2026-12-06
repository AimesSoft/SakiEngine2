use std::collections::HashMap;

use saki_renderer::UiDrawCommand;
use saki_ui_compiler::CompiledNode;
use saki_vm::{FlowchartNodeKind, FlowchartNodeView, UiState};

use crate::NativeUiRuntime;
use crate::anim::ease_out_back;
use crate::geom::{
    cubic_bezier, ellipsize_text_to_width, lerp_color, push_line_segment, rect_intersect,
};
use crate::theme::has_class;
use crate::types::{HitTarget, RenderCtx};

/// 绘制纯黑白灰虚线矩形边框（用于未解锁防剧透占位节点，零彩色）。
fn push_dashed_rect_border(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    stroke_w: f32,
    dash_len: f32,
    gap_len: f32,
    color: [f32; 4],
) {
    let [x, y, w, h] = rect;
    let step = (dash_len + gap_len).max(2.0);
    let draw_edge = |cmds: &mut Vec<UiDrawCommand>, p0: [f32; 2], p1: [f32; 2]| {
        let dx = p1[0] - p0[0];
        let dy = p1[1] - p0[1];
        let len = (dx * dx + dy * dy).sqrt();
        if len < 0.5 {
            return;
        }
        let ux = dx / len;
        let uy = dy / len;
        let mut t = 0.0f32;
        while t < len {
            let t_end = (t + dash_len).min(len);
            push_line_segment(
                cmds,
                [p0[0] + ux * t, p0[1] + uy * t],
                [p0[0] + ux * t_end, p0[1] + uy * t_end],
                stroke_w,
                color,
            );
            t += step;
        }
    };
    let inset = stroke_w * 0.5;
    let x0 = x + inset;
    let y0 = y + inset;
    let x1 = x + w - inset;
    let y1 = y + h - inset;
    draw_edge(cmds, [x0, y0], [x1, y0]);
    draw_edge(cmds, [x1, y0], [x1, y1]);
    draw_edge(cmds, [x1, y1], [x0, y1]);
    draw_edge(cmds, [x0, y1], [x0, y0]);
}

impl NativeUiRuntime {
    pub(crate) fn render_flowchart_canvas(
        &mut self,
        node: &CompiledNode,
        rect: [f32; 4],
        alpha: f32,
        ctx: RenderCtx,
        state: &UiState,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        if rect[2] <= 2.0 || rect[3] <= 2.0 || alpha <= 0.004 {
            return;
        }
        let is_mono = has_class(node, "fc-mono");
        if !self.flowchart_view_initialized
            || state.flowchart.reset_counter != self.flowchart_last_reset_counter
            || state.flowchart.chapter != self.flowchart_last_chapter
        {
            if is_mono && !state.flowchart.nodes.is_empty() {
                let mut min_x = f32::INFINITY;
                let mut min_y = f32::INFINITY;
                let mut max_x = f32::NEG_INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for n in &state.flowchart.nodes {
                    min_x = min_x.min(n.x);
                    min_y = min_y.min(n.y);
                    max_x = max_x.max(n.x + n.w);
                    max_y = max_y.max(n.y + n.h);
                }
                let bw = (max_x - min_x).max(280.0);
                let bh = (max_y - min_y).max(76.0);
                let pad_x = 96.0_f32.min(rect[2] * 0.16);
                let pad_y = 80.0_f32.min(rect[3] * 0.22);
                let fit_zoom = ((rect[2] - pad_x) / bw)
                    .min((rect[3] - pad_y) / bh)
                    .clamp(0.55, 1.08);
                self.flowchart_zoom = fit_zoom;
                let cx = (min_x + max_x) * 0.5;
                let cy = (min_y + max_y) * 0.5;
                self.flowchart_pan = [
                    (rect[2] * 0.5) / fit_zoom - cx,
                    (rect[3] * 0.5) / fit_zoom - cy,
                ];
            } else {
                self.flowchart_zoom = 1.25;
                let root_node = state
                    .flowchart
                    .nodes
                    .iter()
                    .find(|n| n.kind == FlowchartNodeKind::Chapter)
                    .or_else(|| state.flowchart.nodes.first());
                let (rx, ry, rw, rh) = root_node
                    .map(|n| (n.x, n.y, n.w, n.h))
                    .unwrap_or((0.0, 0.0, 280.0, 76.0));
                let root_cx = rx + rw * 0.5;
                let root_cy = ry + rh * 0.5;
                let target_sx = rect[0] + rect[2] * 0.24;
                let target_sy = rect[1] + rect[3] * 0.50;
                self.flowchart_pan = [
                    (target_sx - rect[0]) / self.flowchart_zoom - root_cx,
                    (target_sy - rect[1]) / self.flowchart_zoom - root_cy,
                ];
            }
            self.flowchart_last_reset_counter = state.flowchart.reset_counter;
            self.flowchart_last_chapter = state.flowchart.chapter.clone();
            self.flowchart_view_initialized = true;
        }

        let origin = [rect[0], rect[1]];
        let zoom = self.flowchart_zoom.clamp(0.2, 3.5);
        let pan = self.flowchart_pan;
        let to_screen = |wx: f32, wy: f32| -> [f32; 2] {
            [
                origin[0] + (wx + pan[0]) * zoom,
                origin[1] + (wy + pan[1]) * zoom,
            ]
        };

        let dark_t = if ctx.dark_sks { ctx.dark_sks_t } else { 0.0 };
        let primary_col = if is_mono {
            [0.95, 0.95, 0.95, 1.0]
        } else {
            lerp_color(
                [0.541, 0.392, 0.325, 1.0],
                [0.349, 0.467, 0.518, 1.0],
                dark_t,
            )
        };
        let edge_col = if is_mono {
            [0.92, 0.92, 0.92, 0.72 * alpha]
        } else {
            [primary_col[0], primary_col[1], primary_col[2], 0.72 * alpha]
        };
        let edge_locked_col = [0.56, 0.56, 0.56, 0.34 * alpha];
        let current_border_col = if is_mono {
            [1.0, 1.0, 1.0, 1.0]
        } else {
            lerp_color(
                [0.290, 0.212, 0.176, 1.0],
                [0.561, 0.690, 0.741, 1.0],
                dark_t,
            )
        };
        let small_bg_base = if is_mono {
            [0.07, 0.07, 0.07, 0.92]
        } else {
            lerp_color(
                [0.953, 0.949, 0.945, 0.94],
                [0.125, 0.161, 0.173, 0.94],
                dark_t,
            )
        };
        let small_text_base = if is_mono {
            [0.94, 0.94, 0.94, 1.0]
        } else {
            lerp_color(
                [0.290, 0.212, 0.176, 1.0],
                [0.890, 0.906, 0.910, 1.0],
                dark_t,
            )
        };
        // 未解锁节点一律采用纯无彩黑白灰暗框，彻底隔绝任何彩色渗透
        let locked_bg_base = [0.06, 0.06, 0.06, 0.62];
        let locked_border_base = [0.64, 0.64, 0.64, 0.44];
        let locked_title_col = [0.68, 0.68, 0.68, 0.78 * alpha];
        let locked_sub_col = [0.48, 0.48, 0.48, 0.58 * alpha];
        let corner_deco_col = if is_mono {
            [1.0, 1.0, 1.0, 0.88 * alpha]
        } else {
            [
                primary_col[0] * 0.72,
                primary_col[1] * 0.72,
                primary_col[2] * 0.72,
                0.55 * alpha,
            ]
        };

        cmds.push(UiDrawCommand::PushClip(rect));

        // 1. 绘制三次贝塞尔连线与末端箭头
        let node_map: HashMap<&str, &FlowchartNodeView> = state
            .flowchart
            .nodes
            .iter()
            .map(|n| (n.id.as_str(), n))
            .collect();
        let line_w = if is_mono {
            (1.6 * zoom).clamp(1.0, 3.0)
        } else {
            (2.2 * zoom).clamp(1.2, 4.5)
        };
        let arrow_len = (10.0 * zoom).clamp(5.0, 16.0);
        let wing_angle = 28.0_f32.to_radians();

        for edge in &state.flowchart.edges {
            let (Some(&from), Some(&to)) = (
                node_map.get(edge.from_id.as_str()),
                node_map.get(edge.to_id.as_str()),
            ) else {
                continue;
            };
            let this_edge_col = if from.unlocked && to.unlocked {
                edge_col
            } else {
                edge_locked_col
            };
            let p0 = to_screen(from.x + from.w, from.y + from.h * 0.5);
            let p3 = to_screen(to.x, to.y + to.h * 0.5);
            let c1 = [p0[0] + 50.0 * zoom, p0[1]];
            let c2 = [p3[0] - 50.0 * zoom, p3[1]];

            let mut prev = p0;
            const SEGMENTS: usize = 18;
            for i in 1..=SEGMENTS {
                let t = i as f32 / SEGMENTS as f32;
                let cur = cubic_bezier(p0, c1, c2, p3, t);
                push_line_segment(cmds, prev, cur, line_w, this_edge_col);
                prev = cur;
            }

            let mut dir_x = p3[0] - c2[0];
            let mut dir_y = p3[1] - c2[1];
            if dir_x * dir_x + dir_y * dir_y < 1e-4 {
                dir_x = p3[0] - p0[0];
                dir_y = p3[1] - p0[1];
            }
            let back_ang = dir_y.atan2(dir_x) + std::f32::consts::PI;
            for sign in [-1.0_f32, 1.0_f32] {
                let a = back_ang + sign * wing_angle;
                let tip = [p3[0] + arrow_len * a.cos(), p3[1] + arrow_len * a.sin()];
                push_line_segment(cmds, p3, tip, line_w, this_edge_col);
            }
        }

        // 2. 绘制节点卡片与注册交互命中区
        let font_family = if !node.style.font_family.trim().is_empty() {
            node.style.font_family.as_str()
        } else if is_mono {
            "Sarasa UI SC, IBM Plex Mono, SourceHanSansCN-Bold, PingFang SC"
        } else {
            "FeiHua Song Ti, SourceHanSansCN-Bold, PingFang SC"
        };
        let cull_pad = 24.0 * zoom.clamp(0.5, 2.0);
        let cull_rect = [
            rect[0] - cull_pad,
            rect[1] - cull_pad,
            rect[2] + cull_pad * 2.0,
            rect[3] + cull_pad * 2.0,
        ];

        for n in &state.flowchart.nodes {
            let tl = to_screen(n.x, n.y);
            let nrect = [tl[0], tl[1], n.w * zoom, n.h * zoom];
            if rect_intersect(nrect, cull_rect).is_none() {
                continue;
            }

            let uid = format!("fc_node/{}", n.id);
            // 仅已解锁且可点击的节点注册命中区，未解锁占位节点严格不可点击
            if n.unlocked && n.clickable && ctx.interactive {
                if let Some(hit_rect) = rect_intersect(nrect, rect) {
                    self.hit_targets.push(HitTarget {
                        node_uid: uid.clone(),
                        rect: hit_rect,
                        clip: Some(rect),
                        action: Some(format!("flowchart_jump:{}", n.id)),
                        widget: Some("button".into()),
                        model: None,
                        classes: vec!["fc-node".into()],
                        selected: n.is_current,
                        dropdown_meta: None,
                    });
                }
            }

            let hover_t = if n.unlocked && n.clickable && ctx.interactive {
                self.hover_blend.get(&uid).copied().unwrap_or(0.0)
            } else {
                0.0
            };

            let is_major = matches!(
                n.kind,
                FlowchartNodeKind::Chapter | FlowchartNodeKind::Branch | FlowchartNodeKind::Ending
            );
            let card_radius = if is_mono {
                0.0
            } else {
                (5.0 * zoom).clamp(2.0, 9.0)
            };

            if !n.unlocked {
                // 未解锁防剧透占位卡：纯无彩暗灰底 + 清晰虚线白灰框（与已解锁白框形成鲜明黑白对比）
                cmds.push(UiDrawCommand::Quad {
                    rect: nrect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [
                        locked_bg_base[0],
                        locked_bg_base[1],
                        locked_bg_base[2],
                        locked_bg_base[3] * alpha,
                    ],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: card_radius,
                    texture: None,
                });
                let dash_w = (1.25 * zoom).clamp(1.0, 2.2);
                let dash_len = (8.0 * zoom).clamp(4.0, 12.0);
                let gap_len = (5.5 * zoom).clamp(3.0, 9.0);
                push_dashed_rect_border(
                    cmds,
                    nrect,
                    dash_w,
                    dash_len,
                    gap_len,
                    [
                        locked_border_base[0],
                        locked_border_base[1],
                        locked_border_base[2],
                        locked_border_base[3] * alpha,
                    ],
                );
            } else {
                let border_w = if n.is_current {
                    if is_mono {
                        (2.2 * zoom).clamp(1.5, 3.6)
                    } else {
                        (3.0 * zoom).clamp(1.5, 5.0)
                    }
                } else {
                    (1.4 * zoom).clamp(1.0, 2.8)
                };
                let border_col = if is_mono {
                    [1.0, 1.0, 1.0, if n.is_current { 1.0 } else { 0.84 + 0.16 * hover_t }]
                } else if n.is_current {
                    current_border_col
                } else {
                    [primary_col[0], primary_col[1], primary_col[2], 0.85]
                };

                let fill_col = if is_mono {
                    if n.is_current {
                        [1.0, 1.0, 1.0, 0.96]
                    } else if is_major {
                        let base = 0.06 + 0.10 * hover_t;
                        [base, base, base, 0.94]
                    } else {
                        let base = 0.08 + 0.08 * hover_t;
                        [base, base, base, 0.90]
                    }
                } else if is_major {
                    let mut c = primary_col;
                    if hover_t > 0.01 {
                        c = lerp_color(c, [1.0, 1.0, 1.0, 1.0], 0.14 * hover_t);
                    }
                    c
                } else {
                    let mut c = small_bg_base;
                    if hover_t > 0.01 {
                        c = lerp_color(c, primary_col, 0.12 * hover_t);
                    }
                    c
                };

                let card_bg = [fill_col[0], fill_col[1], fill_col[2], fill_col[3] * alpha];
                let card_bd = [border_col[0], border_col[1], border_col[2], border_col[3] * alpha];
                cmds.push(UiDrawCommand::Quad {
                    rect: nrect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: card_bg,
                    border_color: card_bd,
                    border_width: border_w,
                    radius: card_radius,
                    texture: None,
                });

                if is_mono {
                    // 纯黑白工业切角方点装饰
                    let sq = (5.0 * zoom).clamp(3.0, 7.0);
                    let sq_col = if n.is_current {
                        [0.0, 0.0, 0.0, alpha]
                    } else {
                        corner_deco_col
                    };
                    cmds.push(UiDrawCommand::Quad {
                        rect: [nrect[0] + 5.0 * zoom, nrect[1] + 5.0 * zoom, sq, sq],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: sq_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                } else {
                    // 左上角切角斜线装饰（呼应原版切角卡感）
                    let notch = (9.0 * zoom).clamp(4.0, 14.0);
                    push_line_segment(
                        cmds,
                        [nrect[0] + notch, nrect[1] + 2.0],
                        [nrect[0] + 2.0, nrect[1] + notch],
                        (1.4 * zoom).clamp(1.0, 2.4),
                        corner_deco_col,
                    );
                }
            }

            let pad_x = (12.0 * zoom).clamp(6.0, 20.0);
            let max_text_w = (nrect[2] - pad_x * 2.0).max(12.0);
            // 无剧透防线：未解锁节点绝不暴露真实章节/分支/结局名，统一呈现抽象加密占位
            let safe_display_name = if n.unlocked {
                n.display_name.as_str()
            } else {
                saki_vm::LOCKED_FLOWCHART_PLACEHOLDER
            };
            if is_major {
                let title_sz = (15.5 * zoom).clamp(10.0, 26.0);
                let title_col = if !n.unlocked {
                    locked_title_col
                } else if is_mono && n.is_current {
                    [0.0, 0.0, 0.0, alpha]
                } else {
                    [0.98, 0.98, 0.98, alpha]
                };
                let title_txt = ellipsize_text_to_width(
                    &mut self.text,
                    safe_display_name,
                    font_family,
                    title_sz,
                    max_text_w,
                    ctx.pixel_scale,
                );
                let title_rect = [
                    nrect[0],
                    nrect[1] + nrect[3] * 0.13,
                    nrect[2],
                    nrect[3] * 0.44,
                ];
                let t_glyphs = self.text.layout_text(
                    &title_txt,
                    title_rect,
                    [0.0, pad_x, 0.0, pad_x],
                    font_family,
                    title_sz,
                    700,
                    (title_sz * 1.25).max(12.0),
                    0.0,
                    "center",
                    title_col,
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !t_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: t_glyphs });
                }

                let sub_raw = if n.unlocked {
                    n.type_label.clone()
                } else {
                    "ENCRYPTED".to_string()
                };
                if !sub_raw.is_empty() {
                    let sub_sz = (12.0 * zoom).clamp(8.5, 20.0);
                    let sub_col = if !n.unlocked {
                        locked_sub_col
                    } else if is_mono && n.is_current {
                        [0.18, 0.18, 0.18, 0.85 * alpha]
                    } else if is_mono {
                        [0.72, 0.72, 0.72, 0.86 * alpha]
                    } else {
                        [0.98, 0.97, 0.96, 0.82 * alpha]
                    };
                    let sub_txt = ellipsize_text_to_width(
                        &mut self.text,
                        &sub_raw,
                        font_family,
                        sub_sz,
                        max_text_w,
                        ctx.pixel_scale,
                    );
                    let sub_rect = [
                        nrect[0],
                        nrect[1] + nrect[3] * 0.56,
                        nrect[2],
                        nrect[3] * 0.34,
                    ];
                    let s_glyphs = self.text.layout_text(
                        &sub_txt,
                        sub_rect,
                        [0.0, pad_x, 0.0, pad_x],
                        font_family,
                        sub_sz,
                        500,
                        (sub_sz * 1.25).max(10.0),
                        0.0,
                        "center",
                        sub_col,
                        None,
                        None,
                        true,
                        true,
                        ctx.pixel_scale,
                    );
                    if !s_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: s_glyphs });
                    }
                }
            } else {
                let opt_sz = (13.0 * zoom).clamp(9.0, 22.0);
                let opt_col = if !n.unlocked {
                    locked_title_col
                } else {
                    [
                        small_text_base[0],
                        small_text_base[1],
                        small_text_base[2],
                        alpha,
                    ]
                };
                let opt_txt = ellipsize_text_to_width(
                    &mut self.text,
                    safe_display_name,
                    font_family,
                    opt_sz,
                    max_text_w,
                    ctx.pixel_scale,
                );
                let opt_glyphs = self.text.layout_text(
                    &opt_txt,
                    nrect,
                    [0.0, pad_x, 0.0, pad_x],
                    font_family,
                    opt_sz,
                    600,
                    (opt_sz * 1.25).max(11.0),
                    0.0,
                    "center",
                    opt_col,
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !opt_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: opt_glyphs });
                }
            }

            // 悬停右上角弹出播放徽章
            if n.unlocked && n.clickable && hover_t > 0.01 {
                let badge_scale = 0.85 + 0.30 * ease_out_back(hover_t);
                let base_d = 22.0 * zoom.clamp(0.75, 1.6);
                let badge_d = base_d * badge_scale;
                let badge_r = if is_mono { 0.0 } else { badge_d * 0.5 };
                let badge_rect = [
                    nrect[0] + nrect[2] - badge_d * 0.35,
                    nrect[1] - badge_d * 0.35,
                    badge_d,
                    badge_d,
                ];
                let badge_alpha = (hover_t.min(1.0) * alpha).clamp(0.0, 1.0);
                let (badge_bg, badge_bd, icon_col) = if is_mono {
                    (
                        [1.0, 1.0, 1.0, badge_alpha],
                        [0.0, 0.0, 0.0, 0.85 * badge_alpha],
                        [0.0, 0.0, 0.0, badge_alpha],
                    )
                } else {
                    let b = lerp_color(primary_col, [1.0, 1.0, 1.0, 1.0], 0.18);
                    (
                        [b[0], b[1], b[2], badge_alpha],
                        [1.0, 1.0, 1.0, 0.92 * badge_alpha],
                        [1.0, 1.0, 1.0, badge_alpha],
                    )
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: badge_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: badge_bg,
                    border_color: badge_bd,
                    border_width: 1.5,
                    radius: badge_r,
                    texture: None,
                });
                let icon_sz = (badge_d * 0.48).max(8.0);
                let icon_glyphs = self.text.layout_text(
                    "▶",
                    [
                        badge_rect[0] + 1.0,
                        badge_rect[1],
                        badge_rect[2],
                        badge_rect[3],
                    ],
                    [0.0; 4],
                    font_family,
                    icon_sz,
                    700,
                    badge_d,
                    0.0,
                    "center",
                    icon_col,
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !icon_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: icon_glyphs,
                    });
                }
            }
        }

        cmds.push(UiDrawCommand::PopClip);
    }
}
