use saki_renderer::UiDrawCommand;
use saki_ui_compiler::CompiledNode;

use crate::text::{TextEngine, TextRenderOptions};
use crate::theme::{is_hidden_scrollbar_list, lerp_sks_dark_color};

pub(crate) fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

pub(crate) fn rect_intersect(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = (a[0] + a[2]).min(b[0] + b[2]);
    let y1 = (a[1] + a[3]).min(b[1] + b[3]);
    if x1 > x0 + 0.5 && y1 > y0 + 0.5 {
        Some([x0, y0, x1 - x0, y1 - y0])
    } else {
        None
    }
}

pub(crate) fn cubic_bezier(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2], t: f32) -> [f32; 2] {
    let u = 1.0 - t;
    let uu = u * u;
    let tt = t * t;
    let uuu = uu * u;
    let ttt = tt * t;
    [
        uuu * p0[0] + 3.0 * uu * t * p1[0] + 3.0 * u * tt * p2[0] + ttt * p3[0],
        uuu * p0[1] + 3.0 * uu * t * p1[1] + 3.0 * u * tt * p2[1] + ttt * p3[1],
    ]
}

pub(crate) fn push_line_segment(
    cmds: &mut Vec<UiDrawCommand>,
    p0: [f32; 2],
    p1: [f32; 2],
    thickness: f32,
    color: [f32; 4],
) {
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let len = (dx * dx + dy * dy).sqrt();
    if len < 0.5 || color[3] <= 0.002 {
        return;
    }
    let cx = (p0[0] + p1[0]) * 0.5;
    let cy = (p0[1] + p1[1]) * 0.5;
    let draw_len = len + thickness * 0.35;
    cmds.push(UiDrawCommand::RotatedQuad {
        rect: [cx - draw_len * 0.5, cy - thickness * 0.5, draw_len, thickness],
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        rotation_rad: dy.atan2(dx),
        texture: None,
    });
}

pub(crate) fn ellipsize_text_to_width(
    text_engine: &mut TextEngine,
    raw: &str,
    font_family: &str,
    font_size: f32,
    max_w: f32,
    pixel_scale: [f32; 2],
) -> String {
    if raw.is_empty() || max_w <= 8.0 {
        return String::new();
    }
    if text_engine.measure_text_width(raw, font_family, font_size, pixel_scale) <= max_w {
        return raw.to_string();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if text_engine.measure_text_width(&cand, font_family, font_size, pixel_scale) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        let mut out: String = chars[..lo].iter().collect();
        out.push('…');
        out
    }
}

/// 基于真实 `font_weight` 与 `letter_spacing` 精确二分截断单行文本并拼接 `"…"`，
/// 严格保证返回字符串实测宽度 `<= max_w`（极窄容不下 `"…"` 时返回空串）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn ellipsize_styled_text_to_width(
    text_engine: &mut TextEngine,
    raw: &str,
    font_family: &str,
    font_size: f32,
    font_weight: u16,
    letter_spacing: f32,
    max_w: f32,
    pixel_scale: [f32; 2],
) -> String {
    if raw.is_empty() || max_w <= 2.0 {
        return String::new();
    }
    let opts = TextRenderOptions::plain();
    if text_engine.measure_styled_text_width(
        raw,
        font_family,
        font_size,
        font_weight,
        letter_spacing,
        pixel_scale,
        opts,
    ) <= max_w
    {
        return raw.to_string();
    }
    let ellipsis_w = text_engine.measure_styled_text_width(
        "…",
        font_family,
        font_size,
        font_weight,
        letter_spacing,
        pixel_scale,
        opts,
    );
    if ellipsis_w > max_w {
        return String::new();
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if text_engine.measure_styled_text_width(
            &cand,
            font_family,
            font_size,
            font_weight,
            letter_spacing,
            pixel_scale,
            opts,
        ) <= max_w
        {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        let prefix: String = chars[..lo].iter().collect();
        let mut out = prefix.trim_end().to_string();
        out.push('…');
        out
    }
}

/// 对定高或裁剪多行文本按可用高度折算最大可见行数，在末行末尾二分截断并拼接 `"…"`。
#[allow(clippy::too_many_arguments)]
pub(crate) fn ellipsize_multiline_to_height(
    text_engine: &mut TextEngine,
    raw: &str,
    max_w: f32,
    max_h: f32,
    font_family: &str,
    font_size: f32,
    font_weight: u16,
    line_height: f32,
    letter_spacing: f32,
    pixel_scale: [f32; 2],
) -> String {
    if raw.is_empty() || max_w <= 4.0 || max_h <= 2.0 {
        return String::new();
    }
    let eff_line_h = if line_height > 4.0 {
        line_height
    } else {
        font_size * line_height.max(1.2)
    };
    let max_lines = ((max_h + 1.0) / eff_line_h.max(1.0)).floor().max(1.0) as usize;
    let allowed_h = max_lines as f32 * eff_line_h + 0.5;
    let full_h = text_engine.measure_wrapped_height(
        raw,
        max_w,
        font_family,
        font_size,
        font_weight,
        line_height,
        letter_spacing,
        pixel_scale,
    );
    if full_h <= allowed_h {
        return raw.to_string();
    }
    if max_lines == 1 {
        let first_line = raw.lines().next().unwrap_or(raw);
        return ellipsize_styled_text_to_width(
            text_engine,
            first_line,
            font_family,
            font_size,
            font_weight,
            letter_spacing,
            max_w,
            pixel_scale,
        );
    }
    let chars: Vec<char> = raw.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let prefix: String = chars[..mid].iter().collect();
        let trimmed = prefix.trim_end_matches(['\n', '\r']);
        let mut cand = String::with_capacity(trimmed.len() + 3);
        cand.push_str(trimmed);
        cand.push('…');
        let h = text_engine.measure_wrapped_height(
            &cand,
            max_w,
            font_family,
            font_size,
            font_weight,
            line_height,
            letter_spacing,
            pixel_scale,
        );
        if h <= allowed_h {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        let prefix: String = chars[..lo].iter().collect();
        let mut out = prefix.trim_end().to_string();
        out.push('…');
        out
    }
}

pub(crate) fn compute_contain_rect(tex_w: f32, tex_h: f32, box_w: f32, box_h: f32) -> [f32; 4] {
    if tex_w <= 0.0 || tex_h <= 0.0 || box_w <= 0.0 || box_h <= 0.0 {
        return [0.0, 0.0, box_w, box_h];
    }
    let scale = (box_w / tex_w).min(box_h / tex_h);
    let draw_w = tex_w * scale;
    let draw_h = tex_h * scale;
    [(box_w - draw_w) * 0.5, (box_h - draw_h) * 0.5, draw_w, draw_h]
}

pub(crate) fn draw_chevron(cmds: &mut Vec<UiDrawCommand>, cx: f32, cy: f32, up: bool, color: [f32; 4]) {
    // 5 层纯像素阶梯实心小三角（宽 9px 高 5px），跨平台零字体缺字风险
    let rows: &[(f32, f32)] = if up {
        &[(1.0, -2.0), (3.0, -1.0), (5.0, 0.0), (7.0, 1.0), (9.0, 2.0)]
    } else {
        &[(9.0, -2.0), (7.0, -1.0), (5.0, 0.0), (3.0, 1.0), (1.0, 2.0)]
    };
    for &(w, dy) in rows {
        cmds.push(UiDrawCommand::Quad {
            rect: [(cx - w * 0.5).round(), (cy + dy).round(), w, 1.2],
            uv: [0.0, 0.0, 1.0, 1.0],
            color,
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
    }
}

pub(crate) fn is_full_canvas_rect(rect: [f32; 4]) -> bool {
    rect[0].abs() <= 2.0
        && rect[1].abs() <= 2.0
        && (rect[2] - 1280.0).abs() <= 2.0
        && (rect[3] - 720.0).abs() <= 2.0
}

pub(crate) fn is_vertical_flow_child(children: &[CompiledNode], idx: usize) -> bool {
    let ch = &children[idx];
    if is_full_canvas_rect(ch.rect) || ch.rect[3] <= 0.0 {
        return false;
    }
    let prev_ok = children[..idx]
        .iter()
        .filter(|p| !is_full_canvas_rect(p.rect))
        .all(|p| p.rect[1] + p.rect[3] <= ch.rect[1] + 1.0);
    let next_ok = children[idx + 1..]
        .iter()
        .filter(|n| !is_full_canvas_rect(n.rect))
        .all(|n| n.rect[1] >= ch.rect[1] + ch.rect[3] - 1.0);
    prev_ok && next_ok
}

/// 判定节点是否属于单行水平排布的流式兄弟项（严格从左到右不重叠且 Y 轴明显共行，
/// 用于在条件显隐节点隐藏时实时向左折叠空位，同时安全排除同位叠放的互斥徽章与多行网格）。
pub(crate) fn is_horizontal_flow_child(children: &[CompiledNode], idx: usize) -> bool {
    let ch = &children[idx];
    if is_full_canvas_rect(ch.rect) || ch.rect[2] <= 0.0 || ch.rect[3] <= 0.0 {
        return false;
    }
    let ch_y0 = ch.rect[1];
    let ch_y1 = ch.rect[1] + ch.rect[3];
    let mut has_sibling = false;
    for (i, other) in children.iter().enumerate() {
        if i == idx
            || is_full_canvas_rect(other.rect)
            || other.rect[2] <= 0.0
            || other.rect[3] <= 0.0
        {
            continue;
        }
        has_sibling = true;
        let oy0 = other.rect[1];
        let oy1 = other.rect[1] + other.rect[3];
        let overlap_y = ch_y1.min(oy1) - ch_y0.max(oy0);
        let min_h = ch.rect[3].min(other.rect[3]);
        if overlap_y < min_h * 0.45 {
            return false;
        }
        if i < idx {
            if other.rect[0] + other.rect[2] > ch.rect[0] + 1.0 {
                return false;
            }
        } else if other.rect[0] < ch.rect[0] + ch.rect[2] - 1.0 {
            return false;
        }
    }
    has_sibling
}

/// 计算单行水平流式兄弟项被隐藏时应折叠的水平步距（含与下一项之间的原始 gap）。
pub(crate) fn horizontal_flow_stride(children: &[CompiledNode], idx: usize) -> f32 {
    let ch = &children[idx];
    if let Some(next) = children[idx + 1..]
        .iter()
        .find(|n| !is_full_canvas_rect(n.rect) && n.rect[2] > 0.0 && n.rect[3] > 0.0)
    {
        let stride = next.rect[0] - ch.rect[0];
        if stride > 0.0 {
            return stride;
        }
    }
    ch.rect[2].max(0.0)
}

pub(crate) fn compute_cover_uv(tex_w: f32, tex_h: f32, box_w: f32, box_h: f32) -> [f32; 4] {
    if tex_w <= 0.0 || tex_h <= 0.0 || box_w <= 0.0 || box_h <= 0.0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let tex_ar = tex_w / tex_h;
    let box_ar = box_w / box_h;
    if (tex_ar - box_ar).abs() < 0.005 {
        [0.0, 0.0, 1.0, 1.0]
    } else if tex_ar > box_ar {
        let keep = (box_ar / tex_ar).clamp(0.01, 1.0);
        let pad = (1.0 - keep) * 0.5;
        [pad, 0.0, 1.0 - pad, 1.0]
    } else {
        let keep = (tex_ar / box_ar).clamp(0.01, 1.0);
        let pad = (1.0 - keep) * 0.5;
        [0.0, pad, 1.0, 1.0 - pad]
    }
}

pub(crate) fn lerp_color(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    if a[3] <= 0.001 && b[3] > 0.001 {
        return [b[0], b[1], b[2], b[3] * t];
    }
    if b[3] <= 0.001 {
        return [a[0], a[1], a[2], a[3] * (1.0 - t)];
    }
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
        a[3] + (b[3] - a[3]) * t,
    ]
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn draw_scrollbar_thumb(
    rect: [f32; 4],
    node_h: f32,
    total_scroll_span: f32,
    scroll_y: f32,
    max_scroll: f32,
    alpha: f32,
    dark_sks_t: f32,
    is_sks_project: bool,
    node: &CompiledNode,
    tpl: Option<&CompiledNode>,
    cmds: &mut Vec<UiDrawCommand>,
) {
    if max_scroll <= 1.0 {
        return;
    }
    if is_sks_project && is_hidden_scrollbar_list(node) {
        return;
    }
    let thumb_h =
        ((node_h / total_scroll_span.max(node_h).max(1.0)) * rect[3]).clamp(24.0, rect[3]);
    let scroll_frac = (scroll_y / max_scroll).clamp(0.0, 1.0);
    let thumb_y = rect[1] + scroll_frac * (rect[3] - thumb_h);

    // 直角风格滚动条（border_radius <= 0.5）：3px 宽、radius=0.0 纯直角轨道（0.06）+ 滑块（0.44）
    if node.style.border_radius <= 0.5 {
        let bar_x = (rect[0] + rect[2] - 4.0).round();
        cmds.push(UiDrawCommand::Quad {
            rect: [bar_x, rect[1], 3.0, rect[3]],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 0.06 * alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        cmds.push(UiDrawCommand::Quad {
            rect: [bar_x, thumb_y.round(), 3.0, thumb_h.round()],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 0.44 * alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        return;
    }

    let raw_thumb_col = if node.style.border_color[3] > 0.1 {
        [
            node.style.border_color[0],
            node.style.border_color[1],
            node.style.border_color[2],
            0.45 * alpha,
        ]
    } else if node.style.border_bottom_color[3] > 0.1 {
        [
            node.style.border_bottom_color[0],
            node.style.border_bottom_color[1],
            node.style.border_bottom_color[2],
            0.45 * alpha,
        ]
    } else if let Some(t) = tpl.filter(|t| t.style.border_bottom_color[3] > 0.05) {
        [
            t.style.border_bottom_color[0],
            t.style.border_bottom_color[1],
            t.style.border_bottom_color[2],
            0.42 * alpha,
        ]
    } else if node.style.color[3] > 0.1 {
        [
            node.style.color[0],
            node.style.color[1],
            node.style.color[2],
            0.36 * alpha,
        ]
    } else if is_sks_project {
        [0.541, 0.392, 0.325, 0.36 * alpha]
    } else {
        [0.85, 0.88, 1.0, 0.32 * alpha]
    };
    let thumb_col = lerp_sks_dark_color(raw_thumb_col, false, dark_sks_t);
    cmds.push(UiDrawCommand::Quad {
        rect: [rect[0] + rect[2] - 6.0, thumb_y, 4.0, thumb_h],
        uv: [0.0, 0.0, 1.0, 1.0],
        color: thumb_col,
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 2.0,
        texture: None,
    });
}
