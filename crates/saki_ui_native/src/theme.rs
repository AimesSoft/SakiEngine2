use saki_ui_compiler::CompiledNode;

use crate::geom::lerp_color;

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
