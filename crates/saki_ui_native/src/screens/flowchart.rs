use std::collections::HashMap;
use std::path::Path;

use saki_renderer::{SakiRenderer, TextureKey, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::{FlowchartNodeKind, FlowchartNodeView, LOCKED_FLOWCHART_PLACEHOLDER, UiState};

use crate::NativeUiRuntime;
use crate::anim::ease_out_back;
use crate::geom::{
    compute_cover_uv, cubic_bezier, ellipsize_text_to_width, lerp_color, push_line_segment,
    rect_intersect,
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

    /// 解析流程图卡片缩略图路径：同时支持完整相对路径、绝对路径、无目录背景名与跨扩展名回退（webp/png/jpg/jpeg）。
    pub(crate) fn resolve_flowchart_preview_texture(
        &mut self,
        raw: &str,
        renderer: &mut SakiRenderer,
    ) -> Option<TextureKey> {
        let mut clean = raw.trim().replace('\\', "/");
        while let Some(stripped) = clean.strip_prefix("../") {
            clean = stripped.to_string();
        }
        let clean = clean.trim_start_matches("./").trim_start_matches('/');
        if clean.is_empty() {
            return None;
        }

        let stripped_assets = clean
            .strip_prefix("Assets/")
            .or_else(|| clean.strip_prefix("assets/"))
            .unwrap_or(clean);

        let mut candidates: Vec<String> = Vec::with_capacity(14);
        let mut push_unique = |cand: String| {
            if !cand.is_empty() && !candidates.iter().any(|c| c == &cand) {
                candidates.push(cand);
            }
        };

        push_unique(clean.to_string());
        push_unique(stripped_assets.to_string());
        if !stripped_assets.contains('/') {
            push_unique(format!("images/backgrounds/{stripped_assets}"));
            push_unique(format!("images/{stripped_assets}"));
        }

        // 无扩展名或扩展名不匹配时，依次尝试 webp / png / jpg / jpeg
        let (dir_prefix, file_name) = match stripped_assets.rsplit_once('/') {
            Some((d, f)) => (Some(d), f),
            None => (None, stripped_assets),
        };
        let stem = match file_name.rsplit_once('.') {
            Some((s, ext))
                if matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "webp" | "png" | "jpg" | "jpeg" | "bmp" | "avif"
                ) =>
            {
                s
            }
            _ => file_name,
        };
        if !stem.is_empty() {
            for ext in ["webp", "png", "jpg", "jpeg"] {
                if let Some(dir) = dir_prefix {
                    push_unique(format!("{dir}/{stem}.{ext}"));
                }
                push_unique(format!("images/backgrounds/{stem}.{ext}"));
                push_unique(format!("images/{stem}.{ext}"));
            }
        }

        for cand in &candidates {
            if let Some(key) = self.find_optional_asset_cached(cand) {
                self.ensure_resolved_texture(&key, renderer);
                return Some(key);
            }
            let direct = Path::new(cand);
            if direct.is_absolute() && direct.is_file() {
                let key = TextureKey::FilePath(direct.to_string_lossy().into_owned());
                self.ensure_resolved_texture(&key, renderer);
                return Some(key);
            }
            let p_baked = self.baked_dir.join(cand);
            if p_baked.is_file() {
                let key = TextureKey::FilePath(p_baked.to_string_lossy().into_owned());
                self.ensure_resolved_texture(&key, renderer);
                return Some(key);
            }
        }

        // 兜底走通用图像键解析（兼容 save_thumb:// 或逻辑资源键与单测环境）
        let fallback = self.resolve_image_key_cached(stripped_assets)?;
        self.ensure_resolved_texture(&fallback, renderer);
        Some(fallback)
    }

    /// 渲染卡片式剧情流程图（`cards_row` 序章横向大卡 / `cards_grid` 正篇 2×3 宽卡阵）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_flowchart_cards(
        &mut self,
        node: &CompiledNode,
        rect: [f32; 4],
        alpha: f32,
        ctx: RenderCtx,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        if rect[2] <= 4.0 || rect[3] <= 4.0 || alpha <= 0.004 {
            return;
        }
        let nodes = &state.flowchart.nodes;
        if nodes.is_empty() {
            return;
        }

        let mono_font = "IBM Plex Mono, SF Mono, JetBrains Mono, Consolas, Menlo, Sarasa UI SC";
        let sans_font = if !node.style.font_family.trim().is_empty() {
            node.style.font_family.as_str()
        } else {
            "Sarasa UI SC, PingFang SC, Microsoft YaHei, SourceHanSansCN-Bold"
        };

        let use_grid = match state.flowchart.active_layout.as_str() {
            "cards_grid" => true,
            "cards_row" => false,
            _ => nodes.len() > 3,
        };

        if use_grid {
            self.render_flowchart_cards_grid(
                rect, alpha, ctx, nodes, mono_font, sans_font, renderer, cmds,
            );
        } else {
            self.render_flowchart_cards_row(
                rect, alpha, ctx, nodes, mono_font, sans_font, renderer, cmds,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_flowchart_cards_row(
        &mut self,
        rect: [f32; 4],
        alpha: f32,
        ctx: RenderCtx,
        nodes: &[FlowchartNodeView],
        mono_font: &str,
        sans_font: &str,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [rx, ry, rw, rh] = rect;
        let pad_x = 4.0f32;
        let gap = 40.0f32;
        let col_count = nodes.len().max(1);
        let usable_w = (rw - pad_x * 2.0 - gap * (col_count as f32 - 1.0)).max(120.0);
        let card_w = (usable_w / col_count as f32).max(120.0);
        let card_h = 248.0f32.min((rh - 16.0).max(160.0));
        let card_y = (ry + (rh - card_h) * 0.5).round();

        // 底层贯穿水平轴线（中线 1px rgba(255,255,255,0.52) + 左右 7×7px 纯白方点）
        let axis_y = (card_y + card_h * 0.5).round();
        let axis_left = (rx + 20.0).round();
        let axis_right = (rx + rw - 20.0).round();
        if axis_right > axis_left {
            push_solid_quad(
                cmds,
                [axis_left, axis_y, axis_right - axis_left, 1.0],
                [1.0, 1.0, 1.0, 0.52 * alpha],
            );
        }
        push_solid_quad(
            cmds,
            [(axis_left - 16.0).max(rx), axis_y - 3.0, 7.0, 7.0],
            [1.0, 1.0, 1.0, alpha],
        );
        push_solid_quad(
            cmds,
            [(axis_right + 9.0).min(rx + rw - 7.0), axis_y - 3.0, 7.0, 7.0],
            [1.0, 1.0, 1.0, alpha],
        );

        let locked_bar_pairs: [(f32, f32); 4] = [
            (74.0, 28.0),
            (62.0, 36.0),
            (82.0, 22.0),
            (56.0, 44.0),
        ];

        for (idx, n) in nodes.iter().enumerate() {
            let cx = (rx + pad_x + idx as f32 * (card_w + gap)).round();
            let base_rect = [cx, card_y, card_w, card_h];
            let uid = format!("fc_card/{}", n.id);

            if ctx.interactive {
                if let Some(hit_rect) = rect_intersect(base_rect, rect) {
                    let mut classes = vec!["fc-card".into()];
                    if n.unlocked {
                        classes.push("hover-card-lift".into());
                    } else {
                        classes.push("is-locked".into());
                    }
                    self.hit_targets.push(HitTarget {
                        node_uid: uid.clone(),
                        rect: hit_rect,
                        clip: Some(rect),
                        action: Some(format!("flowchart_select:{}", n.id)),
                        widget: Some("button".into()),
                        model: None,
                        classes,
                        selected: n.is_selected,
                        dropdown_meta: None,
                    });
                }
            }

            let hover_t = if ctx.interactive {
                self.hover_sweep_t(&uid)
            } else {
                0.0
            };

            if !n.unlocked {
                // 未解锁加密卡（虚线边框 + -45deg 11px 斜纹暗纹 + 淡灰编号 + 居中 LOCKED // ---- + 双灰条）
                push_solid_quad(
                    cmds,
                    base_rect,
                    [6.0 / 255.0, 6.0 / 255.0, 6.0 / 255.0, 0.56 * alpha],
                );
                push_diag_hatch(cmds, base_rect, 11.0, [1.0, 1.0, 1.0, 0.028 * alpha]);
                let bd_a = (0.22 + 0.12 * hover_t) * alpha;
                push_dashed_rect_border(cmds, base_rect, 1.0, 6.0, 5.0, [1.0, 1.0, 1.0, bd_a]);

                let code_txt = if !n.code.is_empty() {
                    n.code.as_str()
                } else {
                    "--"
                };
                let code_glyphs = self.text.layout_text(
                    code_txt,
                    [cx + 14.0, card_y + 12.0, card_w - 28.0, 26.0],
                    [0.0; 4],
                    mono_font,
                    17.0,
                    600,
                    22.0,
                    0.6,
                    "left",
                    [1.0, 1.0, 1.0, 0.32 * alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !code_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: code_glyphs,
                    });
                }

                let locked_y = (card_y + card_h * 0.5 - 16.0).round();
                let lock_glyphs = self.text.layout_text(
                    LOCKED_FLOWCHART_PLACEHOLDER,
                    [cx + 12.0, locked_y, card_w - 24.0, 22.0],
                    [0.0; 4],
                    mono_font,
                    13.0,
                    500,
                    18.0,
                    1.6,
                    "center",
                    [1.0, 1.0, 1.0, 0.50 * alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !lock_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: lock_glyphs,
                    });
                }

                let (bw1, bw2) = locked_bar_pairs[idx % locked_bar_pairs.len()];
                let bars_total = bw1 + 6.0 + bw2;
                let bar_x = (cx + (card_w - bars_total) * 0.5).round();
                let bar_y = locked_y + 28.0;
                push_solid_quad(cmds, [bar_x, bar_y, bw1, 4.0], [1.0, 1.0, 1.0, 0.12 * alpha]);
                push_solid_quad(
                    cmds,
                    [bar_x + bw1 + 6.0, bar_y, bw2, 4.0],
                    [1.0, 1.0, 1.0, 0.12 * alpha],
                );
                continue;
            }

            // 已解锁 / 当前大视觉卡
            let lift_y = -3.0 * hover_t;
            let card_rect = [cx, (card_y + lift_y).round(), card_w, card_h];
            let [card_x, cur_y, cw, ch] = card_rect;

            let bg_col = if n.is_selected {
                [12.0 / 255.0, 12.0 / 255.0, 12.0 / 255.0, 0.92 * alpha]
            } else {
                let lum = (8.0 + 6.0 * hover_t) / 255.0;
                let a = (0.80 + 0.08 * hover_t) * alpha;
                [lum, lum, lum, a]
            };
            let (border_w, border_col) = if n.is_selected {
                (2.0f32, [1.0, 1.0, 1.0, alpha])
            } else {
                (1.0f32, [1.0, 1.0, 1.0, (0.34 + 0.66 * hover_t) * alpha])
            };

            cmds.push(UiDrawCommand::Quad {
                rect: card_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: bg_col,
                border_color: border_col,
                border_width: border_w,
                radius: 0.0,
                texture: None,
            });

            // 选中态右上外延 7×7px 纯白方点
            if n.is_selected {
                push_solid_quad(
                    cmds,
                    [card_x + cw - 1.0, cur_y - 6.0, 7.0, 7.0],
                    [1.0, 1.0, 1.0, alpha],
                );
            }

            // 上部媒体区（h = 146px，底边 1px rgba(255,255,255,0.24)）
            let media_h = 146.0f32.min((ch * 0.60).round());
            let media_rect = [
                card_x + border_w,
                cur_y + border_w,
                (cw - border_w * 2.0).max(16.0),
                (media_h - border_w).max(24.0),
            ];
            let zoom_t = if n.is_selected { 1.0 } else { hover_t };
            self.render_flowchart_card_media(
                media_rect,
                n,
                zoom_t,
                alpha,
                true,
                mono_font,
                ctx.pixel_scale,
                renderer,
                cmds,
            );
            push_solid_quad(
                cmds,
                [card_x + border_w, cur_y + media_h, (cw - border_w * 2.0).max(1.0), 1.0],
                [1.0, 1.0, 1.0, 0.24 * alpha],
            );

            // 下部文本区（padding: 13px 16px 14px）
            let body_x = card_x + 16.0;
            let body_w = (cw - 32.0).max(24.0);
            let body_top = cur_y + media_h + 13.0;
            let body_bottom = cur_y + ch - 14.0;
            let body_h = (body_bottom - body_top).max(40.0);

            let kicker_txt = if !n.kicker.is_empty() {
                n.kicker.as_str()
            } else {
                n.type_label.as_str()
            };
            if !kicker_txt.is_empty() {
                let k_glyphs = self.text.layout_text(
                    kicker_txt,
                    [body_x, body_top, body_w, 16.0],
                    [0.0; 4],
                    mono_font,
                    11.0,
                    400,
                    14.0,
                    1.0,
                    "left",
                    [166.0 / 255.0, 166.0 / 255.0, 166.0 / 255.0, alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !k_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: k_glyphs });
                }
            }

            let title_y = (body_top + body_h * 0.30).round();
            let title_str = ellipsize_text_to_width(
                &mut self.text,
                &n.display_name,
                sans_font,
                19.0,
                body_w,
                ctx.pixel_scale,
            );
            let t_glyphs = self.text.layout_text(
                &title_str,
                [body_x, title_y, body_w, 26.0],
                [0.0; 4],
                sans_font,
                19.0,
                600,
                23.0,
                1.0,
                "left",
                [1.0, 1.0, 1.0, alpha],
                None,
                None,
                true,
                true,
                ctx.pixel_scale,
            );
            if !t_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: t_glyphs });
            }

            let foot_y = (body_bottom - 16.0).round();
            let foot_col = [179.0 / 255.0, 179.0 / 255.0, 179.0 / 255.0, alpha];
            let status_txt = if n.is_current { "当前所在" } else { "已读" };
            let sl_glyphs = self.text.layout_text(
                status_txt,
                [body_x, foot_y, body_w * 0.5, 16.0],
                [0.0; 4],
                mono_font,
                11.0,
                400,
                14.0,
                0.6,
                "left",
                foot_col,
                None,
                None,
                true,
                true,
                ctx.pixel_scale,
            );
            if !sl_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: sl_glyphs });
            }
            if !n.node_tag.is_empty() {
                let sr_glyphs = self.text.layout_text(
                    &n.node_tag,
                    [body_x + body_w * 0.4, foot_y, body_w * 0.6, 16.0],
                    [0.0; 4],
                    mono_font,
                    11.0,
                    400,
                    14.0,
                    0.6,
                    "right",
                    foot_col,
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !sr_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: sr_glyphs });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_flowchart_cards_grid(
        &mut self,
        rect: [f32; 4],
        alpha: f32,
        ctx: RenderCtx,
        nodes: &[FlowchartNodeView],
        mono_font: &str,
        sans_font: &str,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [rx, ry, rw, rh] = rect;
        let cols = 3usize;
        let rows = nodes.len().div_ceil(cols).max(1);
        let pad_x = 2.0f32;
        let col_gap = 34.0f32;
        let row_gap = 28.0f32;

        let card_w = ((rw - pad_x * 2.0 - col_gap * (cols as f32 - 1.0)) / cols as f32).max(160.0);
        let max_card_h = ((rh - row_gap * (rows as f32 - 1.0)) / rows as f32).max(100.0);
        let card_h = 148.0f32.min(max_card_h);
        let total_h = rows as f32 * card_h + (rows as f32 - 1.0) * row_gap;
        let grid_top = (ry + (rh - total_h) * 0.5).round();

        // 1. 行间虚线转折连接桥（第 r 行右端 -> 第 r+1 行左端）
        let bridge_left = (rx + 20.0).round();
        let bridge_right = (rx + rw - 20.0).round();
        for r in 0..rows.saturating_sub(1) {
            let row0_axis_y = (grid_top + r as f32 * (card_h + row_gap) + card_h * 0.5).round();
            let row1_axis_y =
                (grid_top + (r + 1) as f32 * (card_h + row_gap) + card_h * 0.5).round();
            let bridge_y = (grid_top + r as f32 * (card_h + row_gap) + card_h + row_gap * 0.5)
                .round();
            let bridge_col = [1.0, 1.0, 1.0, 0.16 * alpha];
            push_dashed_h_line(cmds, bridge_left, bridge_right, bridge_y, 1.0, 6.0, 5.0, bridge_col);
            push_dashed_v_line(cmds, bridge_right, row0_axis_y, bridge_y, 1.0, 4.0, 4.0, bridge_col);
            push_dashed_v_line(cmds, bridge_left, bridge_y, row1_axis_y, 1.0, 4.0, 4.0, bridge_col);
            // 桥左右两端 5×5 空心方点
            for ex in [bridge_left, bridge_right - 5.0] {
                cmds.push(UiDrawCommand::Quad {
                    rect: [ex, bridge_y - 2.0, 5.0, 5.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [10.0 / 255.0, 10.0 / 255.0, 10.0 / 255.0, alpha],
                    border_color: [1.0, 1.0, 1.0, 0.34 * alpha],
                    border_width: 1.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        // 2. 每行中心水平轴线（已解锁卡之间 0.84 实线，连向/处于未解锁卡段 0.22 虚线）
        let axis_left = (rx + 16.0).round();
        let axis_right = (rx + rw - 16.0).round();
        let active_axis_col = [1.0, 1.0, 1.0, 0.84 * alpha];
        let locked_axis_col = [1.0, 1.0, 1.0, 0.22 * alpha];
        for r in 0..rows {
            let row_y = grid_top + r as f32 * (card_h + row_gap);
            let axis_y = (row_y + card_h * 0.5).round();
            let row_start = r * cols;
            let row_end = (row_start + cols).min(nodes.len());
            if row_start >= row_end {
                continue;
            }
            let row_slice = &nodes[row_start..row_end];
            let centers: Vec<f32> = (0..cols)
                .map(|c| rx + pad_x + c as f32 * (card_w + col_gap) + card_w * 0.5)
                .collect();

            // 左端点 -> 第一卡中心
            if row_slice[0].unlocked {
                push_solid_quad(
                    cmds,
                    [axis_left, axis_y, (centers[0] - axis_left).max(0.0), 1.0],
                    active_axis_col,
                );
            } else {
                push_dashed_h_line(cmds, axis_left, centers[0], axis_y, 1.0, 6.0, 5.0, locked_axis_col);
            }

            // 相邻卡中心之间
            for c in 0..(cols - 1) {
                let x0 = centers[c];
                let x1 = centers[c + 1];
                let u0 = row_slice.get(c).is_some_and(|n| n.unlocked);
                let u1 = row_slice.get(c + 1).is_some_and(|n| n.unlocked);
                if u0 && u1 {
                    push_solid_quad(cmds, [x0, axis_y, (x1 - x0).max(0.0), 1.0], active_axis_col);
                } else {
                    push_dashed_h_line(cmds, x0, x1, axis_y, 1.0, 6.0, 5.0, locked_axis_col);
                }
            }

            // 末卡中心 -> 右端点
            let last_unlocked = row_slice.last().is_some_and(|n| n.unlocked);
            let last_cx = centers[cols - 1];
            if last_unlocked && row_slice.len() == cols {
                push_solid_quad(
                    cmds,
                    [last_cx, axis_y, (axis_right - last_cx).max(0.0), 1.0],
                    active_axis_col,
                );
            } else {
                push_dashed_h_line(cmds, last_cx, axis_right, axis_y, 1.0, 6.0, 5.0, locked_axis_col);
            }
        }

        // 3. 逐卡绘制与命中区注册
        let locked_bar_pairs: [(f32, f32); 4] = [
            (74.0, 28.0),
            (62.0, 36.0),
            (82.0, 22.0),
            (56.0, 44.0),
        ];

        for (idx, n) in nodes.iter().enumerate() {
            let r = idx / cols;
            let c = idx % cols;
            let cx = (rx + pad_x + c as f32 * (card_w + col_gap)).round();
            let cy = (grid_top + r as f32 * (card_h + row_gap)).round();
            let base_rect = [cx, cy, card_w, card_h];
            let uid = format!("fc_card/{}", n.id);

            if ctx.interactive {
                if let Some(hit_rect) = rect_intersect(base_rect, rect) {
                    let mut classes = vec!["fc-card".into()];
                    if n.unlocked {
                        classes.push("hover-card-lift".into());
                    } else {
                        classes.push("is-locked".into());
                    }
                    self.hit_targets.push(HitTarget {
                        node_uid: uid.clone(),
                        rect: hit_rect,
                        clip: Some(rect),
                        action: Some(format!("flowchart_select:{}", n.id)),
                        widget: Some("button".into()),
                        model: None,
                        classes,
                        selected: n.is_selected,
                        dropdown_meta: None,
                    });
                }
            }

            let hover_t = if ctx.interactive {
                self.hover_sweep_t(&uid)
            } else {
                0.0
            };

            if !n.unlocked {
                // 未解锁防剧透加密宽卡
                push_solid_quad(
                    cmds,
                    base_rect,
                    [6.0 / 255.0, 6.0 / 255.0, 6.0 / 255.0, 0.56 * alpha],
                );
                push_diag_hatch(cmds, base_rect, 11.0, [1.0, 1.0, 1.0, 0.028 * alpha]);
                let bd_a = (0.22 + 0.12 * hover_t) * alpha;
                push_dashed_rect_border(cmds, base_rect, 1.0, 6.0, 5.0, [1.0, 1.0, 1.0, bd_a]);

                let code_txt = if !n.code.is_empty() {
                    n.code.as_str()
                } else {
                    "--"
                };
                let num_x = cx + 22.0;
                let num_w = (self
                    .text
                    .measure_text_width(code_txt, mono_font, 36.0, ctx.pixel_scale)
                    + 6.0)
                    .clamp(44.0, 88.0);
                let num_glyphs = self.text.layout_text(
                    code_txt,
                    [num_x, cy + (card_h - 42.0) * 0.5, num_w, 42.0],
                    [0.0; 4],
                    mono_font,
                    36.0,
                    600,
                    38.0,
                    -0.5,
                    "left",
                    [1.0, 1.0, 1.0, 0.32 * alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !num_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: num_glyphs });
                }

                // 1×46px 竖隔线
                let div_x = (num_x + num_w + 18.0).round();
                let div_y = (cy + (card_h - 46.0) * 0.5).round();
                push_solid_quad(cmds, [div_x, div_y, 1.0, 46.0], [1.0, 1.0, 1.0, 0.16 * alpha]);

                // 右侧 LOCKED // ---- + 双灰条
                let meta_x = div_x + 19.0;
                let meta_w = (cx + card_w - 14.0 - meta_x).max(40.0);
                let meta_y = (cy + card_h * 0.5 - 16.0).round();
                let lock_glyphs = self.text.layout_text(
                    LOCKED_FLOWCHART_PLACEHOLDER,
                    [meta_x, meta_y, meta_w, 20.0],
                    [0.0; 4],
                    mono_font,
                    13.0,
                    500,
                    16.0,
                    1.5,
                    "left",
                    [1.0, 1.0, 1.0, 0.50 * alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !lock_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun {
                        glyphs: lock_glyphs,
                    });
                }

                let (bw1, bw2) = locked_bar_pairs[idx % locked_bar_pairs.len()];
                let max_b1 = bw1.min((meta_w - 16.0).max(20.0));
                let max_b2 = bw2.min((meta_w - max_b1 - 6.0).max(0.0));
                let bar_y = meta_y + 25.0;
                push_solid_quad(
                    cmds,
                    [meta_x, bar_y, max_b1, 4.0],
                    [1.0, 1.0, 1.0, 0.12 * alpha],
                );
                if max_b2 >= 6.0 {
                    push_solid_quad(
                        cmds,
                        [meta_x + max_b1 + 6.0, bar_y, max_b2, 4.0],
                        [1.0, 1.0, 1.0, 0.12 * alpha],
                    );
                }
                continue;
            }

            // 已解锁 / 当前宽卡（h = 148px）
            let lift_y = -2.0 * hover_t;
            let card_rect = [cx, (cy + lift_y).round(), card_w, card_h];
            let [card_x, cur_y, cw, ch] = card_rect;

            let bg_col = if n.is_selected {
                [12.0 / 255.0, 12.0 / 255.0, 12.0 / 255.0, 0.92 * alpha]
            } else {
                let lum = (8.0 + 6.0 * hover_t) / 255.0;
                let a = (0.78 + 0.10 * hover_t) * alpha;
                [lum, lum, lum, a]
            };
            let (border_w, border_col) = if n.is_selected || n.is_current {
                (2.0f32, [1.0, 1.0, 1.0, alpha])
            } else {
                (1.0f32, [1.0, 1.0, 1.0, (0.34 + 0.66 * hover_t) * alpha])
            };

            cmds.push(UiDrawCommand::Quad {
                rect: card_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: bg_col,
                border_color: border_col,
                border_width: border_w,
                radius: 0.0,
                texture: None,
            });

            // 选中态右上外延 7×7px 纯白方点
            if n.is_selected {
                push_solid_quad(
                    cmds,
                    [card_x + cw - 1.0, cur_y - 6.0, 7.0, 7.0],
                    [1.0, 1.0, 1.0, alpha],
                );
            }

            // 左区 158px 宽缩略图（border-right: 1px solid rgba(255,255,255,0.24)）
            let thumb_w = 158.0f32.min((cw * 0.44).round());
            let thumb_rect = [
                card_x + border_w,
                cur_y + border_w,
                (thumb_w - border_w).max(40.0),
                (ch - border_w * 2.0).max(40.0),
            ];
            let zoom_t = if n.is_selected { 1.0 } else { hover_t };
            self.render_flowchart_card_media(
                thumb_rect,
                n,
                zoom_t,
                alpha,
                false,
                mono_font,
                ctx.pixel_scale,
                renderer,
                cmds,
            );
            push_solid_quad(
                cmds,
                [card_x + thumb_w, cur_y + border_w, 1.0, (ch - border_w * 2.0).max(1.0)],
                [1.0, 1.0, 1.0, 0.24 * alpha],
            );

            // 右区信息（padding: 13px 15px 12px）
            let info_x = card_x + thumb_w + 15.0;
            let info_w = (card_x + cw - 15.0 - info_x).max(40.0);
            let info_top = cur_y + 13.0;
            let info_bottom = cur_y + ch - 12.0;

            // 顶行：左 kicker + 右 PASSED / CURRENT 胶囊
            let pill_w = if n.is_current { 84.0f32 } else { 60.0f32 };
            let pill_h = 19.0f32;
            let pill_x = (info_x + info_w - pill_w).round();
            let pill_y = (info_top - 1.0).round();
            self.render_flowchart_state_chip(
                [pill_x, pill_y, pill_w, pill_h],
                n.is_current,
                false,
                alpha,
                mono_font,
                ctx.pixel_scale,
                cmds,
            );

            let kicker_txt = if !n.kicker.is_empty() {
                n.kicker.as_str()
            } else {
                n.type_label.as_str()
            };
            if !kicker_txt.is_empty() {
                let k_w = (info_w - pill_w - 6.0).max(24.0);
                let k_ellip = ellipsize_text_to_width(
                    &mut self.text,
                    kicker_txt,
                    mono_font,
                    11.0,
                    k_w,
                    ctx.pixel_scale,
                );
                let k_glyphs = self.text.layout_text(
                    &k_ellip,
                    [info_x, info_top, k_w, 18.0],
                    [0.0; 4],
                    mono_font,
                    11.0,
                    400,
                    15.0,
                    0.8,
                    "left",
                    [179.0 / 255.0, 179.0 / 255.0, 179.0 / 255.0, alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !k_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: k_glyphs });
                }
            }

            // 中行：17px 600 #ffffff 标题
            let title_y = (cur_y + ch * 0.5 - 12.0).round();
            let title_str = ellipsize_text_to_width(
                &mut self.text,
                &n.display_name,
                sans_font,
                17.0,
                info_w,
                ctx.pixel_scale,
            );
            let t_glyphs = self.text.layout_text(
                &title_str,
                [info_x, title_y, info_w, 24.0],
                [0.0; 4],
                sans_font,
                17.0,
                600,
                22.0,
                0.8,
                "left",
                [1.0, 1.0, 1.0, alpha],
                None,
                None,
                true,
                true,
                ctx.pixel_scale,
            );
            if !t_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: t_glyphs });
            }

            // 底行：11px mono #b3b3b3（当前所在 :: #[current] 或 已读 :: {node_tag}）
            let sub_txt = if n.is_current {
                "当前所在 :: #[current]".to_string()
            } else if !n.node_tag.is_empty() {
                format!("已读 :: {}", n.node_tag)
            } else {
                "已读".to_string()
            };
            let sub_ellip = ellipsize_text_to_width(
                &mut self.text,
                &sub_txt,
                mono_font,
                11.0,
                info_w,
                ctx.pixel_scale,
            );
            let s_glyphs = self.text.layout_text(
                &sub_ellip,
                [info_x, (info_bottom - 16.0).round(), info_w, 16.0],
                [0.0; 4],
                mono_font,
                11.0,
                400,
                14.0,
                0.6,
                "left",
                [179.0 / 255.0, 179.0 / 255.0, 179.0 / 255.0, alpha],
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
    }

    #[allow(clippy::too_many_arguments)]
    fn render_flowchart_card_media(
        &mut self,
        media_rect: [f32; 4],
        n: &FlowchartNodeView,
        zoom_t: f32,
        alpha: f32,
        show_badge_chip: bool,
        mono_font: &str,
        pixel_scale: [f32; 2],
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [mx, my, mw, mh] = media_rect;
        cmds.push(UiDrawCommand::PushClip(media_rect));
        push_solid_quad(
            cmds,
            media_rect,
            [6.0 / 255.0, 6.0 / 255.0, 6.0 / 255.0, alpha],
        );

        let kind = n
            .preview_kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if n.preview_image.is_some() {
                    "image"
                } else if n.preview_badge.is_some() {
                    "badge"
                } else {
                    "terminal"
                }
            });

        match kind {
            "image" => {
                if let Some(raw_img) = n.preview_image.as_deref() {
                    if let Some(tex_key) = self.resolve_flowchart_preview_texture(raw_img, renderer)
                    {
                        let scale = 1.0 + 0.04 * zoom_t.clamp(0.0, 1.0);
                        let sw = mw * scale;
                        let sh = mh * scale;
                        let sx = mx - (sw - mw) * 0.5;
                        let sy = my - (sh - mh) * 0.5;
                        let uv = renderer
                            .texture_size(&tex_key)
                            .map(|(tw, th)| compute_cover_uv(tw as f32, th as f32, sw, sh))
                            .unwrap_or([0.0, 0.0, 1.0, 1.0]);
                        let bright = 0.84 + 0.12 * zoom_t.clamp(0.0, 1.0);
                        cmds.push(UiDrawCommand::Quad {
                            rect: [sx, sy, sw, sh],
                            uv,
                            color: [bright, bright, bright, alpha],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: Some(tex_key),
                        });
                    }
                }
                // `.fc-pnode-shade` 顶部 + 底部双段暗黑渐变遮罩（0.44 -> 0.12 -> 0.62）
                let mid_h = (mh * 0.48).round();
                cmds.push(UiDrawCommand::VerticalGradient {
                    rect: [mx, my, mw, mid_h],
                    top_color: [0.0, 0.0, 0.0, 0.44 * alpha],
                    bottom_color: [0.0, 0.0, 0.0, 0.12 * alpha],
                });
                cmds.push(UiDrawCommand::VerticalGradient {
                    rect: [mx, my + mid_h, mw, (mh - mid_h).max(1.0)],
                    top_color: [0.0, 0.0, 0.0, 0.12 * alpha],
                    bottom_color: [0.0, 0.0, 0.0, 0.62 * alpha],
                });
            }
            "badge" => {
                // 24px 细方格网（rgba(255,255,255,0.05)）
                let grid_col = [1.0, 1.0, 1.0, 0.05 * alpha];
                let mut gx = mx + 24.0;
                while gx < mx + mw {
                    push_solid_quad(cmds, [gx.round(), my, 1.0, mh], grid_col);
                    gx += 24.0;
                }
                let mut gy = my + 24.0;
                while gy < my + mh {
                    push_solid_quad(cmds, [mx, gy.round(), mw, 1.0], grid_col);
                    gy += 24.0;
                }
                // 居中水平 1px 线
                let mid_y = (my + mh * 0.5).round();
                push_solid_quad(cmds, [mx, mid_y, mw, 1.0], [1.0, 1.0, 1.0, 0.28 * alpha]);

                // 居中纯白反相徽章盒（26px 700 mono #000 + 右上内角 4×4 黑点）
                let badge_txt = n
                    .preview_badge
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("00:00:00");
                let badge_font_sz = if mw < 190.0 { 16.0 } else { 26.0 };
                let badge_ls = if mw < 190.0 { 1.2 } else { 2.8 };
                let measured = self
                    .text
                    .measure_text_width(badge_txt, mono_font, badge_font_sz, pixel_scale);
                let char_cnt = badge_txt.chars().count();
                let ls_extra = if char_cnt > 1 {
                    badge_ls * (char_cnt - 1) as f32
                } else {
                    0.0
                };
                let pad_h = if mw < 190.0 { 16.0 } else { 38.0 };
                let bw = (measured + ls_extra + pad_h).clamp(80.0, (mw - 12.0).max(80.0));
                let bh = if mw < 190.0 { 32.0 } else { 44.0 };
                let bx = (mx + (mw - bw) * 0.5).round();
                let by = (my + (mh - bh) * 0.5).round();
                push_solid_quad(cmds, [bx, by, bw, bh], [1.0, 1.0, 1.0, alpha]);
                push_solid_quad(
                    cmds,
                    [bx + bw - 8.0, by + 4.0, 4.0, 4.0],
                    [0.0, 0.0, 0.0, alpha],
                );
                let b_glyphs = self.text.layout_text(
                    badge_txt,
                    [bx + 2.0, by, bw - 4.0, bh],
                    [0.0; 4],
                    mono_font,
                    badge_font_sz,
                    700,
                    bh,
                    badge_ls,
                    "center",
                    [0.0, 0.0, 0.0, alpha],
                    None,
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !b_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: b_glyphs });
                }
            }
            _ => {
                // "terminal"：3px 周期极细扫描线（rgba(255,255,255,0.03)）+ 左侧 14px 留白渲染最多 3 行
                let scan_col = [1.0, 1.0, 1.0, 0.03 * alpha];
                let mut sy = my;
                while sy < my + mh {
                    push_solid_quad(cmds, [mx, sy.round(), mw, 1.0], scan_col);
                    sy += 3.0;
                }
                let lines = &n.preview_lines;
                let line_step = 20.0f32;
                let start_y = (my + 44.0).min(my + mh - 56.0).max(my + 32.0);
                let text_w = (mw - 24.0).max(24.0);
                for (li, raw_line) in lines.iter().take(3).enumerate() {
                    let line_a = if li == 1 { 0.88 } else { 0.78 };
                    let line_str = ellipsize_text_to_width(
                        &mut self.text,
                        raw_line,
                        mono_font,
                        11.5,
                        text_w,
                        pixel_scale,
                    );
                    let ly = start_y + li as f32 * line_step;
                    let g = self.text.layout_text(
                        &line_str,
                        [mx + 14.0, ly, text_w, 18.0],
                        [0.0; 4],
                        mono_font,
                        11.5,
                        400,
                        16.0,
                        0.4,
                        "left",
                        [1.0, 1.0, 1.0, line_a * alpha],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !g.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: g });
                    }
                }
            }
        }

        // 左上纯白反相编号牌 `.fc-num-slab`（#ffffff 底 + 17px 700 mono #000 + 右上内角 4×4 黑点）
        let code_txt = if !n.code.is_empty() {
            n.code.as_str()
        } else {
            "--"
        };
        let code_w = self
            .text
            .measure_text_width(code_txt, mono_font, 17.0, pixel_scale);
        let slab_w = (code_w + 24.0).clamp(38.0, (mw - 12.0).max(38.0)).round();
        let slab_h = 27.0f32;
        push_solid_quad(cmds, [mx, my, slab_w, slab_h], [1.0, 1.0, 1.0, alpha]);
        push_solid_quad(
            cmds,
            [mx + slab_w - 7.0, my + 3.0, 4.0, 4.0],
            [0.0, 0.0, 0.0, alpha],
        );
        let slab_glyphs = self.text.layout_text(
            code_txt,
            [mx + 10.0, my + 2.0, slab_w - 18.0, slab_h - 4.0],
            [0.0; 4],
            mono_font,
            17.0,
            700,
            20.0,
            0.5,
            "left",
            [0.0, 0.0, 0.0, alpha],
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !slab_glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun {
                glyphs: slab_glyphs,
            });
        }

        // 右上状态标牌 `.fc-badge-chip`（仅 cards_row 绘在媒体区右上角；cards_grid 绘在右区顶行）
        if show_badge_chip {
            let chip_w = if n.is_current { 86.0f32 } else { 62.0f32 };
            let chip_h = 20.0f32;
            let chip_x = (mx + mw - chip_w - 8.0).round();
            let chip_y = (my + 8.0).round();
            self.render_flowchart_state_chip(
                [chip_x, chip_y, chip_w, chip_h],
                n.is_current,
                true,
                alpha,
                mono_font,
                pixel_scale,
                cmds,
            );
        }

        cmds.push(UiDrawCommand::PopClip);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_flowchart_state_chip(
        &mut self,
        chip_rect: [f32; 4],
        is_current: bool,
        media_overlay: bool,
        alpha: f32,
        mono_font: &str,
        pixel_scale: [f32; 2],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [cx, cy, cw, ch] = chip_rect;
        if is_current {
            self.flowchart_cards_breathing_active = true;
            push_solid_quad(cmds, chip_rect, [1.0, 1.0, 1.0, alpha]);
            // 右上内角 4×4 黑点
            push_solid_quad(cmds, [cx + cw - 7.0, cy + 3.0, 4.0, 4.0], [0.0, 0.0, 0.0, alpha]);
            // 左侧呼吸 5×5 黑点（1.6s 周期，opacity 0.25..1.0, scale 0.75..1.0）
            let wave = 0.5 + 0.5 * (self.clock * std::f32::consts::TAU / 1.6).cos();
            let dot_a = (0.25 + 0.75 * wave) * alpha;
            let dot_s = (3.75 + 1.25 * wave).round();
            let dot_x = cx + 8.0 + (5.0 - dot_s) * 0.5;
            let dot_y = cy + (ch - dot_s) * 0.5;
            push_solid_quad(cmds, [dot_x, dot_y, dot_s, dot_s], [0.0, 0.0, 0.0, dot_a]);

            let g = self.text.layout_text(
                "CURRENT",
                [cx + 17.0, cy, cw - 25.0, ch],
                [0.0; 4],
                mono_font,
                10.5,
                700,
                ch,
                0.8,
                "left",
                [0.0, 0.0, 0.0, alpha],
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !g.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: g });
            }
        } else {
            let (bg_a, bd_a, fg_l) = if media_overlay {
                (0.80, 0.56, 1.0)
            } else {
                (0.0, 0.42, 0.90)
            };
            cmds.push(UiDrawCommand::Quad {
                rect: chip_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, bg_a * alpha],
                border_color: [1.0, 1.0, 1.0, bd_a * alpha],
                border_width: 1.0,
                radius: 0.0,
                texture: None,
            });
            let g = self.text.layout_text(
                "PASSED",
                chip_rect,
                [0.0; 4],
                mono_font,
                10.5,
                600,
                ch,
                0.9,
                "center",
                [fg_l, fg_l, fg_l, alpha],
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !g.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: g });
            }
        }
    }
}

#[inline]
fn push_solid_quad(cmds: &mut Vec<UiDrawCommand>, rect: [f32; 4], color: [f32; 4]) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.001 {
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

fn push_diag_hatch(cmds: &mut Vec<UiDrawCommand>, rect: [f32; 4], period: f32, color: [f32; 4]) {
    if rect[2] <= 2.0 || rect[3] <= 2.0 || color[3] <= 0.002 {
        return;
    }
    cmds.push(UiDrawCommand::PushClip(rect));
    let step = (period * std::f32::consts::SQRT_2).max(4.0);
    let max_span = rect[2] + rect[3];
    let mut d = 0.0f32;
    while d <= max_span {
        push_line_segment(cmds, [rect[0] + d, rect[1]], [rect[0], rect[1] + d], 1.0, color);
        d += step;
    }
    cmds.push(UiDrawCommand::PopClip);
}

#[allow(clippy::too_many_arguments)]
fn push_dashed_h_line(
    cmds: &mut Vec<UiDrawCommand>,
    x0: f32,
    x1: f32,
    y: f32,
    h: f32,
    dash: f32,
    gap: f32,
    color: [f32; 4],
) {
    if x1 <= x0 + 0.5 || color[3] <= 0.001 {
        return;
    }
    let step = (dash + gap).max(2.0);
    let mut x = x0;
    while x < x1 {
        let seg_w = dash.min(x1 - x);
        push_solid_quad(cmds, [x.round(), y.round(), seg_w, h], color);
        x += step;
    }
}

#[allow(clippy::too_many_arguments)]
fn push_dashed_v_line(
    cmds: &mut Vec<UiDrawCommand>,
    x: f32,
    y0: f32,
    y1: f32,
    w: f32,
    dash: f32,
    gap: f32,
    color: [f32; 4],
) {
    if y1 <= y0 + 0.5 || color[3] <= 0.001 {
        return;
    }
    let step = (dash + gap).max(2.0);
    let mut y = y0;
    while y < y1 {
        let seg_h = dash.min(y1 - y);
        push_solid_quad(cmds, [x.round(), y.round(), w, seg_h], color);
        y += step;
    }
}
