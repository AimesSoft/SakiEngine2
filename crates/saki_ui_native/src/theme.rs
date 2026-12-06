use saki_renderer::UiDrawCommand;
use saki_ui_compiler::CompiledNode;

use crate::geom::lerp_color;

/// 声明式原生 UI 运行期语义色重映射表。
///
/// 支持分别映射「表面填充（`surface`）」「边框（`border`）」「文字（`text`）」，
/// 避免同一原色（例如 `#FAF8F2` 既当卡片底又当强调按钮上的反色字）在深色/黑白灰主题下产生语义冲突；
/// 同时对 160ms hover 过渡的中间插值帧执行源色线段投影插值，确保动画全程零闪烁、零脏色。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomColorRemap {
    /// 表面/背景/单边分隔线/滚动条等无纹理 `Quad.color` 映射表：`(src_rgb, dst_rgb)`。
    pub surface: Vec<([u8; 3], [u8; 3])>,
    /// 边框 `Quad.border_color` 映射表：`(src_rgb, dst_rgb)`（为空时自动回退查询 `surface`）。
    pub border: Vec<([u8; 3], [u8; 3])>,
    /// 文字 `GlyphQuad.color` 映射表：`(src_rgb, dst_rgb)`。
    pub text: Vec<([u8; 3], [u8; 3])>,
}

impl CustomColorRemap {
    /// 使用同一张 RGB 映射表同时作用于表面、边框与文字。
    pub fn from_uniform(pairs: Vec<([u8; 3], [u8; 3])>) -> Self {
        Self {
            surface: pairs.clone(),
            border: pairs.clone(),
            text: pairs,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.surface.is_empty() && self.border.is_empty() && self.text.is_empty()
    }

    pub fn remap_surface(&self, rgba: [f32; 4]) -> [f32; 4] {
        remap_rgb_with_table(rgba, &self.surface)
    }

    pub fn remap_border(&self, rgba: [f32; 4]) -> [f32; 4] {
        let table = if self.border.is_empty() {
            &self.surface
        } else {
            &self.border
        };
        remap_rgb_with_table(rgba, table)
    }

    pub fn remap_text(&self, rgba: [f32; 4]) -> [f32; 4] {
        remap_rgb_with_table(rgba, &self.text)
    }

    /// 原地重映射整帧 `UiDrawCommand` 的表面、边框与文字颜色（跳过带纹理 `Quad.color` 防止图标/图片偏色）。
    pub fn apply_to_draw_commands(&self, cmds: &mut [UiDrawCommand]) {
        if self.is_empty() {
            return;
        }
        for cmd in cmds {
            match cmd {
                UiDrawCommand::Quad {
                    color,
                    border_color,
                    border_width,
                    texture,
                    ..
                } => {
                    if texture.is_none() && color[3] > 0.001 {
                        *color = self.remap_surface(*color);
                    }
                    if *border_width > 0.0 && border_color[3] > 0.001 {
                        *border_color = self.remap_border(*border_color);
                    }
                }
                UiDrawCommand::GlyphRun { glyphs } => {
                    for g in glyphs.iter_mut() {
                        if g.color[3] > 0.001 {
                            g.color = self.remap_text(g.color);
                        }
                    }
                }
                UiDrawCommand::MaskedBackdrop {
                    tint,
                    border_color,
                    border_width,
                    ..
                } => {
                    if tint[3] > 0.001 {
                        *tint = self.remap_surface(*tint);
                    }
                    if *border_width > 0.0 && border_color[3] > 0.001 {
                        *border_color = self.remap_border(*border_color);
                    }
                }
                UiDrawCommand::VerticalGradient {
                    top_color,
                    bottom_color,
                    ..
                } => {
                    if top_color[3] > 0.001 {
                        *top_color = self.remap_surface(*top_color);
                    }
                    if bottom_color[3] > 0.001 {
                        *bottom_color = self.remap_surface(*bottom_color);
                    }
                }
                _ => {}
            }
        }
    }
}

#[inline]
fn rgb_u8_to_f32(rgb: [u8; 3]) -> [f32; 3] {
    [
        rgb[0] as f32 / 255.0,
        rgb[1] as f32 / 255.0,
        rgb[2] as f32 / 255.0,
    ]
}

fn remap_rgb_with_table(c: [f32; 4], table: &[([u8; 3], [u8; 3])]) -> [f32; 4] {
    if c[3] <= 0.001 || table.is_empty() {
        return c;
    }

    // 1. 精确点匹配（容忍 8-bit / CSS 浮点量化误差）
    const EXACT_MAX_D2: f32 = 0.0006;
    let mut best_exact: Option<(usize, f32)> = None;
    for (i, &(src, _)) in table.iter().enumerate() {
        let s = rgb_u8_to_f32(src);
        let dr = c[0] - s[0];
        let dg = c[1] - s[1];
        let db = c[2] - s[2];
        let d2 = dr * dr + dg * dg + db * db;
        if d2 <= EXACT_MAX_D2 && best_exact.is_none_or(|(_, bd)| d2 < bd) {
            best_exact = Some((i, d2));
        }
    }
    if let Some((idx, _)) = best_exact {
        let dst = rgb_u8_to_f32(table[idx].1);
        return [dst[0], dst[1], dst[2], c[3]];
    }

    // 2. 160ms hover 过渡中间帧：在所有已知源色对的线段上寻找共线投影并同步插值目标色
    const SEG_MAX_PERP_D2: f32 = 0.0006;
    let mut best_seg: Option<(usize, usize, f32, f32, f32)> = None; // (i, j, t, perp_d2, seg_len2)
    for i in 0..table.len() {
        let si = rgb_u8_to_f32(table[i].0);
        for j in (i + 1)..table.len() {
            let sj = rgb_u8_to_f32(table[j].0);
            let vx = sj[0] - si[0];
            let vy = sj[1] - si[1];
            let vz = sj[2] - si[2];
            let len2 = vx * vx + vy * vy + vz * vz;
            if len2 <= 0.0004 {
                continue;
            }
            let wx = c[0] - si[0];
            let wy = c[1] - si[1];
            let wz = c[2] - si[2];
            let t = ((wx * vx + wy * vy + wz * vz) / len2).clamp(0.0, 1.0);
            let px = si[0] + vx * t;
            let py = si[1] + vy * t;
            let pz = si[2] + vz * t;
            let perp_d2 = (c[0] - px) * (c[0] - px)
                + (c[1] - py) * (c[1] - py)
                + (c[2] - pz) * (c[2] - pz);
            if perp_d2 <= SEG_MAX_PERP_D2 {
                let better = match best_seg {
                    None => true,
                    Some((_, _, _, best_d2, best_len2)) => {
                        perp_d2 + 1e-5 < best_d2
                            || ((perp_d2 - best_d2).abs() <= 1e-5 && len2 < best_len2)
                    }
                };
                if better {
                    best_seg = Some((i, j, t, perp_d2, len2));
                }
            }
        }
    }
    if let Some((i, j, t, _, _)) = best_seg {
        let di = rgb_u8_to_f32(table[i].1);
        let dj = rgb_u8_to_f32(table[j].1);
        return [
            di[0] + (dj[0] - di[0]) * t,
            di[1] + (dj[1] - di[1]) * t,
            di[2] + (dj[2] - di[2]) * t,
            c[3],
        ];
    }

    c
}

pub(crate) fn lerp_sks_dark_color(c: [f32; 4], is_text: bool, dark_t: f32) -> [f32; 4] {
    let t = dark_t.clamp(0.0, 1.0);
    if t <= 0.001 || c[3] <= 0.001 {
        return c;
    }
    let target = remap_sks_dark_color(c, is_text);
    if t >= 0.999 {
        return target;
    }
    lerp_color(c, target, t)
}

pub(crate) fn remap_sks_dark_color(c: [f32; 4], is_text: bool) -> [f32; 4] {
    if c[3] <= 0.001 {
        return c;
    }
    if c[0] > 0.97 && c[1] > 0.97 && c[2] > 0.97 {
        return c;
    }
    const PALETTE: &[([f32; 3], [f32; 3], [f32; 3])] = &[
        // (light_rgb, dark_surface_or_border_rgb, dark_text_rgb)
        // #F3F2F1 -> #181A1B
        ([0.953, 0.949, 0.945], [0.094, 0.102, 0.106], [0.094, 0.102, 0.106]),
        // #EFE9E7 -> #20292C
        ([0.937, 0.914, 0.906], [0.125, 0.161, 0.173], [0.125, 0.161, 0.173]),
        // #8A6453 -> #597784（文字在深底提亮至 #8FA9B4 确保高对比清晰可读）
        ([0.541, 0.392, 0.325], [0.349, 0.467, 0.518], [0.561, 0.663, 0.706]),
        // #4A362D -> #8FA9B4
        ([0.290, 0.212, 0.176], [0.561, 0.663, 0.706], [0.561, 0.663, 0.706]),
        // #B9998A -> #304047
        ([0.725, 0.600, 0.541], [0.188, 0.251, 0.278], [0.561, 0.663, 0.706]),
        // #584841 -> #E3E7E8
        ([0.345, 0.282, 0.255], [0.890, 0.906, 0.910], [0.890, 0.906, 0.910]),
        // #8C7B73 -> #ACB5B9
        ([0.549, 0.482, 0.451], [0.675, 0.710, 0.725], [0.675, 0.710, 0.725]),
    ];
    let mut best_idx = None;
    let mut best_d2 = 0.004f32;
    for (i, &(light, _, _)) in PALETTE.iter().enumerate() {
        let dr = c[0] - light[0];
        let dg = c[1] - light[1];
        let db = c[2] - light[2];
        let d2 = dr * dr + dg * dg + db * db;
        if d2 < best_d2 {
            best_d2 = d2;
            best_idx = Some(i);
        }
    }
    if let Some(i) = best_idx {
        if i == 2 && is_text && c[3] < 0.95 {
            return [0.690, 0.765, 0.800, c[3].clamp(0.0, 1.0).powf(0.55)];
        }
        let dst = if is_text { PALETTE[i].2 } else { PALETTE[i].1 };
        return [dst[0], dst[1], dst[2], c[3]];
    }
    c
}

pub(crate) fn has_class(node: &CompiledNode, name: &str) -> bool {
    node.classes.iter().any(|c| c == name)
}

pub(crate) fn has_any_class(node: &CompiledNode, names: &[&str]) -> bool {
    node.classes.iter().any(|c| names.contains(&c.as_str()))
}

pub(crate) fn is_backdrop_node(node: &CompiledNode) -> bool {
    has_any_class(
        node,
        &[
            "ov-backdrop",
            "ov-panel",
            "ov-tint",
            "cfm-backdrop",
            "cfm-backdrop-tint",
            "mm-bg",
            "mm-bg-light",
            "mm-bg-dark",
        ],
    )
}

pub(crate) fn is_sks_dark_icon_node(node: &CompiledNode) -> bool {
    node.tag == "svg"
        || has_any_class(
            node,
            &[
                "st-card-icon",
                "g-dropdown-arrow",
                "g-dd-lead-icon",
                "ov-close",
                "st-col-divider",
            ],
        )
}

pub(crate) fn is_hidden_scrollbar_list(node: &CompiledNode) -> bool {
    has_any_class(
        node,
        &[
            "gal-sticker-grid",
            "gal-art-grid",
            "gal-track-list",
            "sl-grid",
            "rev-list",
            "st-col",
        ],
    )
}

pub(crate) fn is_mm_theme_icon_node(node: &CompiledNode) -> bool {
    has_any_class(
        node,
        &[
            "mm-icon-front-light",
            "mm-icon-front-dark",
            "mm-icon-shadow-light",
            "mm-icon-shadow-dark",
        ],
    )
}

pub(crate) fn is_ov_cfm_back_svg(node: &CompiledNode) -> bool {
    has_any_class(
        node,
        &[
            "ov-back-svg",
            "cfm-back-svg",
            "ov-back-svg-inner",
            "cfm-back-svg-inner",
        ],
    )
}

pub(crate) fn is_tooltip_node(node: &CompiledNode) -> bool {
    node.binding.part.as_deref() == Some("tooltip") || has_class(node, "qm-tooltip")
}

pub(crate) fn is_switch_class(classes: &[String]) -> bool {
    classes.iter().any(|c| {
        matches!(
            c.as_str(),
            "settings-page-tab"
                | "seg-btn"
                | "gallery-seg-btn"
                | "gallery-filter-btn"
                | "gallery-extra-btn"
        )
    })
}

#[cfg(test)]
mod custom_remap_tests {
    use saki_renderer::{GlyphQuad, TextureKey, UiDrawCommand};

    use super::CustomColorRemap;

    #[test]
    fn custom_remap_separates_surface_border_and_text_contexts() {
        let remap = CustomColorRemap {
            surface: vec![
                ([0xFA, 0xF8, 0xF2], [0x22, 0x29, 0x27]),
                ([0xEF, 0xEC, 0xE2], [0x2A, 0x35, 0x32]),
                ([0x2C, 0x72, 0x82], [0x4D, 0xA8, 0xBF]),
            ],
            border: vec![([0x2B, 0x45, 0x3F], [0x34, 0x47, 0x42])],
            text: vec![
                ([0xFA, 0xF8, 0xF2], [0x0F, 0x17, 0x16]),
                ([0x1E, 0x35, 0x30], [0xE8, 0xEF, 0xEA]),
            ],
        };

        let mut cmds = vec![
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, 100.0, 40.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0xFA as f32 / 255.0, 0xF8 as f32 / 255.0, 0xF2 as f32 / 255.0, 1.0],
                border_color: [0x2B as f32 / 255.0, 0x45 as f32 / 255.0, 0x3F as f32 / 255.0, 1.0],
                border_width: 1.0,
                radius: 0.0,
                texture: None,
            },
            UiDrawCommand::Quad {
                rect: [0.0, 0.0, 36.0, 36.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, 1.0],
                border_color: [0x2B as f32 / 255.0, 0x45 as f32 / 255.0, 0x3F as f32 / 255.0, 1.0],
                border_width: 1.0,
                radius: 0.0,
                texture: Some(TextureKey::Named("proj_icon".into())),
            },
            UiDrawCommand::GlyphRun {
                glyphs: vec![GlyphQuad {
                    rect: [0.0, 0.0, 12.0, 14.0],
                    uv: [0.0, 0.0, 0.1, 0.1],
                    color: [0xFA as f32 / 255.0, 0xF8 as f32 / 255.0, 0xF2 as f32 / 255.0, 0.9],
                    blur: 0.0,
                }],
            },
        ];

        remap.apply_to_draw_commands(&mut cmds);

        match &cmds[0] {
            UiDrawCommand::Quad { color, border_color, .. } => {
                assert!((color[0] - 0x22 as f32 / 255.0).abs() < 1e-4);
                assert!((color[1] - 0x29 as f32 / 255.0).abs() < 1e-4);
                assert!((border_color[0] - 0x34 as f32 / 255.0).abs() < 1e-4);
            }
            _ => unreachable!(),
        }
        // 带纹理 Quad.color 不应被重映射，仅边框重映射
        match &cmds[1] {
            UiDrawCommand::Quad { color, border_color, .. } => {
                assert_eq!(*color, [1.0, 1.0, 1.0, 1.0]);
                assert!((border_color[0] - 0x34 as f32 / 255.0).abs() < 1e-4);
            }
            _ => unreachable!(),
        }
        // 同源色 #FAF8F2 在文字上下文映射为反色字并保留 alpha
        match &cmds[2] {
            UiDrawCommand::GlyphRun { glyphs } => {
                assert!((glyphs[0].color[0] - 0x0F as f32 / 255.0).abs() < 1e-4);
                assert!((glyphs[0].color[3] - 0.9).abs() < 1e-4);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn custom_remap_interpolates_hover_transition_midpoints() {
        let remap = CustomColorRemap {
            surface: vec![
                ([0xEF, 0xEC, 0xE2], [0x2A, 0x35, 0x32]),
                ([0x2C, 0x72, 0x82], [0x4D, 0xA8, 0xBF]),
            ],
            border: vec![],
            text: vec![],
        };
        let a = [0xEF as f32 / 255.0, 0xEC as f32 / 255.0, 0xE2 as f32 / 255.0, 1.0];
        let b = [0x2C as f32 / 255.0, 0x72 as f32 / 255.0, 0x82 as f32 / 255.0, 1.0];
        let mid = [
            (a[0] + b[0]) * 0.5,
            (a[1] + b[1]) * 0.5,
            (a[2] + b[2]) * 0.5,
            1.0,
        ];
        let out = remap.remap_surface(mid);
        let da = [0x2A as f32 / 255.0, 0x35 as f32 / 255.0, 0x32 as f32 / 255.0];
        let db = [0x4D as f32 / 255.0, 0xA8 as f32 / 255.0, 0xBF as f32 / 255.0];
        assert!((out[0] - (da[0] + db[0]) * 0.5).abs() < 1e-3);
        assert!((out[1] - (da[1] + db[1]) * 0.5).abs() < 1e-3);
        assert!((out[2] - (da[2] + db[2]) * 0.5).abs() < 1e-3);
    }
}
