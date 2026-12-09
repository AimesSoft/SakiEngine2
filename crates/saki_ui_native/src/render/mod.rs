mod chrome;
mod list_layout;
mod text_node;

use saki_renderer::{SakiRenderer, UiCompositeLayer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::anim::{
    ease_in_out, ease_out_back, ease_out_cubic, ease_out_quart, ease_s1_expo, eval_builtin_anim,
    eval_logo_reveal, eval_wipe_stagger_frac,
};
use crate::bindings::{build_list_items, eval_visibility, interpolate_item_template};
use crate::geom::{
    compute_cover_uv, draw_scrollbar_thumb, horizontal_flow_stride, is_full_canvas_rect,
    is_horizontal_flow_child, is_vertical_flow_child, point_in_rect, rect_intersect,
};
use crate::input::{normalize_keycap_name, parse_keycap_spec};
use crate::render::chrome::ChromeRenderArgs;
use crate::render::list_layout::ListLayoutArgs;
use crate::render::text_node::TextNodeRenderArgs;
use crate::theme::{
    has_any_class, has_class, is_mm_theme_icon_node, is_tooltip_node, lerp_sks_dark_color,
};
use crate::types::{
    CustomListItem, CustomUiData, DialogueVisualMode, DropdownMeta, HitTarget, MagneticBarRail,
    NodeLayoutDelta, RenderCtx, TabGliderState, THEME_ICON_SECS,
};
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

fn root_screen_key(uid_prefix: &str) -> &str {
    uid_prefix.split('/').next().unwrap_or(uid_prefix)
}

fn extract_node_keycap_spec(node: &CompiledNode) -> Option<(String, String)> {
    for raw in [
        node.binding.action.as_deref(),
        node.binding.custom_hook.as_deref(),
        node.binding.part.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(parsed) = parse_keycap_spec(raw) {
            return Some(parsed);
        }
        if let Some((k, act)) = raw.split_once(':') {
            if has_any_class(node, &["keycap-test", "s1-keycap-block"]) && !k.trim().is_empty() {
                return Some((normalize_keycap_name(k), act.trim().to_string()));
            }
        }
    }
    if !has_any_class(node, &["keycap-test", "s1-keycap-block"]) {
        return None;
    }
    let mut texts: Vec<String> = Vec::new();
    fn collect_texts(n: &CompiledNode, out: &mut Vec<String>) {
        if let Some(t) = n.static_text.as_deref() {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        for c in &n.children {
            collect_texts(c, out);
        }
    }
    collect_texts(node, &mut texts);
    if texts.is_empty() {
        return None;
    }
    let key = normalize_keycap_name(&texts[0]);
    if key.is_empty() {
        return None;
    }
    let action = texts.get(1).cloned().unwrap_or_else(|| key.clone());
    Some((key, action))
}

fn find_selected_tab_rect(
    rail_node: &CompiledNode,
    origin: [f32; 2],
    scale: [f32; 2],
    offset: [f32; 2],
    state: &UiState,
    custom: &CustomUiData,
    item_ctx: Option<&CustomListItem>,
) -> Option<[f32; 4]> {
    // 1. 若当前节点自身或某子节点是 data-saki-for 列表（如 flowchart_chapters），定位其中 selected 项的水平矩形
    if let Some(for_src) = rail_node.binding.for_source.as_deref() {
        let items = build_list_items(for_src, state, custom);
        if let Some(tpl) = rail_node.children.first() {
            let tpl_w = tpl.rect[2].max(80.0);
            let gap = 12.0f32;
            let start_x = rail_node.rect[0] + offset[0] + rail_node.style.padding[3];
            let start_y = rail_node.rect[1] + offset[1] + rail_node.style.padding[0];
            if let Some((idx, _)) = items.iter().enumerate().find(|(_, it)| it.selected) {
                let ux = start_x + idx as f32 * (tpl_w + gap);
                return Some([
                    origin[0] + ux * scale[0],
                    origin[1] + start_y * scale[1],
                    tpl_w * scale[0],
                    tpl.rect[3].max(32.0) * scale[1],
                ]);
            }
        }
    }
    // 2. 遍历子节点寻找带 binding.selected 且当前求值为 true 的 Tab 节点
    for ch in &rail_node.children {
        if ch.binding.visible.as_deref().is_some_and(|v| !eval_visibility(v, state, item_ctx)) {
            continue;
        }
        let is_tab_sel = ch
            .binding
            .selected
            .as_deref()
            .is_some_and(|e| eval_visibility(e, state, item_ctx));
        if is_tab_sel && ch.rect[2] > 1.0 {
            return Some([
                origin[0] + (ch.rect[0] + offset[0]) * scale[0],
                origin[1] + (ch.rect[1] + offset[1]) * scale[1],
                ch.rect[2] * scale[0],
                ch.rect[3] * scale[1],
            ]);
        }
        if let Some(found) =
            find_selected_tab_rect(ch, origin, scale, offset, state, custom, item_ctx)
        {
            return Some(found);
        }
    }
    None
}

fn is_dialogue_screen_uid(uid_prefix: &str) -> bool {
    uid_prefix == "dialogue"
        || uid_prefix.starts_with("dialogue/")
        || uid_prefix == "under/dialogue"
        || uid_prefix.starts_with("under/dialogue/")
        || uid_prefix == "leave/dialogue"
        || uid_prefix.starts_with("leave/dialogue/")
}

fn is_dialogue_content_leaf(node: &CompiledNode) -> bool {
    matches!(
        node.binding.bind.as_deref(),
        Some("dialogue.text" | "dialogue.rich_text" | "dialogue.speaker" | "dialogue.binary_id")
    ) || node.binding.widget.as_deref() == Some("typewriter")
}

fn node_contains_dialogue_content(node: &CompiledNode) -> bool {
    is_dialogue_content_leaf(node) || node.children.iter().any(node_contains_dialogue_content)
}

fn is_transparent_fullscreen_wrapper(node: &CompiledNode) -> bool {
    node.tag == "section"
        || (node.rect[2] >= 1279.0
            && node.rect[3] >= 719.0
            && node.style.background[3] < 0.01
            && node.style.border_width <= 0.01
            && node.baked_skin.is_none()
            && node.image_src.is_none()
            && node.binding.visible.is_none())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WidthSizingMode {
    Auto,
    Fixed,
    LegacyUnknown,
}

#[inline]
fn node_width_sizing_mode(node: &CompiledNode) -> WidthSizingMode {
    if node.style.width_fixed {
        WidthSizingMode::Fixed
    } else if node.style.width_auto {
        WidthSizingMode::Auto
    } else {
        WidthSizingMode::LegacyUnknown
    }
}

#[inline]
fn is_dynamic_speaker_badge_node(node: &CompiledNode) -> bool {
    node.binding.bind.as_deref() == Some("dialogue.speaker")
        && node.baked_skin.is_none()
        && node.style.background[3] > 0.5
}

/// 兼容旧版清单（`LegacyUnknown`）：识别包裹动态说话人名牌的容器盒（如 `.dlg-speaker-wrap`），
/// 使缺少 `width_auto`/`out_of_flow` 标记的旧清单父盒也能随实测角色名撑宽并传递正确的 `avail_h_bounds`。
fn is_legacy_speaker_badge_wrapper(node: &CompiledNode, depth: usize) -> bool {
    if depth > 2
        || node.children.is_empty()
        || node.children.len() > 3
        || is_full_canvas_rect(node.rect)
        || node.style.width_fixed
        || node.style.overflow_scroll
        || node.baked_skin.as_ref().is_some_and(|s| s.slice9.is_none())
        || node.children.iter().any(|ch| {
            matches!(
                ch.binding.bind.as_deref(),
                Some("dialogue.text" | "dialogue.rich_text" | "custom.typewriter_preview")
            )
        })
    {
        return false;
    }
    node.children.iter().any(|ch| {
        is_dynamic_speaker_badge_node(ch)
            || (node_width_sizing_mode(ch) == WidthSizingMode::LegacyUnknown
                && is_legacy_speaker_badge_wrapper(ch, depth + 1))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HorizontalAnchor {
    Left,
    Center,
    Right,
}

#[inline]
fn node_horizontal_anchor(node: &CompiledNode) -> HorizontalAnchor {
    if node.style.right_anchored {
        HorizontalAnchor::Right
    } else if node.style.center_anchored {
        HorizontalAnchor::Center
    } else if matches!(node.style.text_align.as_str(), "right" | "end") {
        HorizontalAnchor::Right
    } else {
        HorizontalAnchor::Left
    }
}

fn is_node_conditionally_hidden(
    node: &CompiledNode,
    state: &UiState,
    item_ctx: Option<&CustomListItem>,
) -> bool {
    node.binding.visible.as_deref().is_some_and(|v| {
        let t = v.trim();
        t != "custom.tw_cursor"
            && t != "main_menu.is_light"
            && t != "main_menu.is_dark"
            && !eval_visibility(v, state, item_ctx)
    })
}

fn nodes_share_horizontal_row(a: &CompiledNode, b: &CompiledNode) -> bool {
    if a.rect[2] <= 0.0 || a.rect[3] <= 0.0 || b.rect[2] <= 0.0 || b.rect[3] <= 0.0 {
        return false;
    }
    let ay0 = a.rect[1];
    let ay1 = a.rect[1] + a.rect[3];
    let by0 = b.rect[1];
    let by1 = b.rect[1] + b.rect[3];
    let overlap_y = ay1.min(by1) - ay0.max(by0);
    let min_h = a.rect[3].min(b.rect[3]).max(1.0);
    overlap_y >= min_h * 0.25
}

impl NativeUiRuntime {
    /// 第一层自适应宽预测：递归计算 `width_auto` 胶囊/标牌（支持 1–3 层嵌套）在当前动态文本下所需的屏幕宽度。
    /// 返回 `Some((needed_screen_w, has_dynamic_content))`；排除非九宫格 `baked_skin`、定宽节点与多行正文段落。
    #[allow(clippy::too_many_arguments)]
    fn predict_auto_width_screen(
        &mut self,
        node: &CompiledNode,
        eff_scale: [f32; 2],
        pixel_scale: [f32; 2],
        state: &UiState,
        item_ctx: Option<&CustomListItem>,
        depth: usize,
        allow_legacy_unknown: bool,
    ) -> Option<(f32, bool)> {
        if depth > 3
            || is_full_canvas_rect(node.rect)
            || is_node_conditionally_hidden(node, state, item_ctx)
        {
            return None;
        }
        let baked_w = node.rect[2] * eff_scale[0];
        if node.style.width_fixed {
            return Some((baked_w, false));
        }
        if !allow_legacy_unknown && node_width_sizing_mode(node) != WidthSizingMode::Auto {
            return None;
        }
        if node
            .baked_skin
            .as_ref()
            .is_some_and(|s| s.slice9.is_none())
        {
            return Some((baked_w, false));
        }
        if node.binding.for_source.is_some()
            || matches!(
                node.binding.widget.as_deref(),
                Some(
                    "slider"
                        | "toggle"
                        | "checkbox"
                        | "dropdown"
                        | "input"
                        | "typewriter"
                        | "flowchart_cards"
                        | "flowchart_canvas"
                        | "scroll"
                )
            )
            || matches!(
                node.binding.bind.as_deref(),
                Some("dialogue.text" | "dialogue.rich_text" | "custom.typewriter_preview")
            )
        {
            return Some((baked_w, false));
        }

        let mut best_w = baked_w;
        let mut has_dyn = false;
        if let Some(txt) = self.resolve_node_text(node, state, item_ctx) {
            if !txt.is_empty() {
                let scaled_fs = node.style.font_size * eff_scale[1];
                let eff_lh = if node.style.line_height > 4.0 {
                    node.style.line_height * eff_scale[1]
                } else {
                    scaled_fs * node.style.line_height.max(1.2)
                };
                let inner_h = (node.rect[3] - node.style.padding[0] - node.style.padding[2])
                    .max(0.0)
                    * eff_scale[1];
                let is_multiline_para =
                    txt.contains('\n') || (!node.style.no_wrap && inner_h > eff_lh * 1.65);
                if !is_multiline_para {
                    let font_family = Self::resolve_node_font_family(node, state);
                    let eff_ls = node.style.letter_spacing * eff_scale[0];
                    let opts = if crate::text::has_rich_size_tag(&txt) {
                        crate::text::TextRenderOptions::rich()
                    } else {
                        crate::text::TextRenderOptions::plain()
                    };
                    let measured = self.text.measure_styled_text_width(
                        &txt,
                        font_family,
                        scaled_fs,
                        node.style.font_weight,
                        eff_ls,
                        pixel_scale,
                        opts,
                    );
                    let h_pad = if is_dynamic_speaker_badge_node(node) {
                        (node.style.padding[1] * eff_scale[0]).max(6.0)
                            + (node.style.padding[3] * eff_scale[0]).max(6.0)
                    } else {
                        (node.style.padding[1] + node.style.padding[3]) * eff_scale[0]
                    };
                    let needed = (measured + h_pad + 2.0).ceil();
                    if needed > best_w {
                        best_w = needed;
                    }
                    if node.binding.bind.is_some() {
                        has_dyn = true;
                    }
                }
            }
        }

        let mut flow_children: Vec<&CompiledNode> = node
            .children
            .iter()
            .filter(|ch| {
                !ch.style.out_of_flow
                    && !is_full_canvas_rect(ch.rect)
                    && ch.rect[2] > 0.0
                    && ch.rect[3] > 0.0
                    && !is_node_conditionally_hidden(ch, state, item_ctx)
            })
            .collect();
        if !flow_children.is_empty() {
            flow_children.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));
            let single_row = flow_children.len() == 1
                || flow_children.windows(2).all(|w| {
                    nodes_share_horizontal_row(w[0], w[1])
                        && w[0].rect[0] + w[0].rect[2] <= w[1].rect[0] + 2.0
                });
            if single_row {
                let first = flow_children[0];
                let last = flow_children[flow_children.len() - 1];
                let left_inset = (first.rect[0] - node.rect[0])
                    .max(node.style.padding[3])
                    .max(0.0)
                    * eff_scale[0];
                let right_inset = ((node.rect[0] + node.rect[2]) - (last.rect[0] + last.rect[2]))
                    .max(node.style.padding[1])
                    .max(0.0)
                    * eff_scale[0];
                let mut child_w_sum = 0.0f32;
                let mut gaps_sum = 0.0f32;
                let mut children_has_dyn = false;
                for (i, fc) in flow_children.iter().enumerate() {
                    let fc_baked_w = fc.rect[2] * eff_scale[0];
                    if let Some((cw, cdyn)) = self.predict_auto_width_screen(
                        fc,
                        eff_scale,
                        pixel_scale,
                        state,
                        item_ctx,
                        depth + 1,
                        true,
                    ) {
                        child_w_sum += cw.max(fc_baked_w);
                        children_has_dyn |= cdyn;
                    } else {
                        child_w_sum += fc_baked_w;
                    }
                    if i + 1 < flow_children.len() {
                        let next = flow_children[i + 1];
                        let gap = (next.rect[0] - (fc.rect[0] + fc.rect[2])).max(0.0);
                        gaps_sum += gap * eff_scale[0];
                    }
                }
                if children_has_dyn {
                    let row_needed = (left_inset + child_w_sum + gaps_sum + right_inset).ceil();
                    has_dyn = true;
                    best_w = best_w.max(row_needed);
                }
            } else if depth <= 1 && node.style.width_auto && flow_children.len() <= 4 {
                let mut max_row_w = baked_w;
                let mut children_has_dyn = false;
                for fc in &flow_children {
                    let fc_baked_w = fc.rect[2] * eff_scale[0];
                    if let Some((cw, cdyn)) = self.predict_auto_width_screen(
                        fc,
                        eff_scale,
                        pixel_scale,
                        state,
                        item_ctx,
                        depth + 1,
                        true,
                    ) {
                        if cdyn {
                            children_has_dyn = true;
                            let left_i = (fc.rect[0] - node.rect[0])
                                .max(node.style.padding[3])
                                .max(0.0)
                                * eff_scale[0];
                            let right_i = ((node.rect[0] + node.rect[2])
                                - (fc.rect[0] + fc.rect[2]))
                                .max(node.style.padding[1])
                                .max(0.0)
                                * eff_scale[0];
                            max_row_w = max_row_w.max((left_i + cw.max(fc_baked_w) + right_i).ceil());
                        }
                    }
                }
                if children_has_dyn {
                    has_dyn = true;
                    best_w = best_w.max(max_row_w);
                }
            }
        }

        Some((best_w, has_dyn))
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_node(
        &mut self,
        node: &CompiledNode,
        uid_prefix: &str,
        mut ctx: RenderCtx,
        state: &UiState,
        custom: &CustomUiData,
        item_ctx: Option<&CustomListItem>,
        is_list_item_root: bool,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> NodeLayoutDelta {
        if state.is_sks_project && has_class(node, "dlg-next-arrow") {
            return NodeLayoutDelta::default();
        }
        // 在对白屏处于停顿/切景转场（`dialogue.visible == false`）期间，兜底隐藏所有承载对白正文或说话人的面板子树
        // （保留全屏点击区 `advance`、快捷菜单栏与 NVL 离场淡出通道，避免仅绑定 `!dialogue.hidden` 的皮肤透出旧台词或空框）。
        let is_nvl_vis_node = matches!(
            node.binding.visible.as_deref().map(str::trim),
            Some("dialogue.is_nvl_veil" | "dialogue.is_nvl2")
        );
        if is_dialogue_screen_uid(uid_prefix)
            && !state.dialogue.visible
            && !is_nvl_vis_node
            && !is_transparent_fullscreen_wrapper(node)
            && node_contains_dialogue_content(node)
        {
            return NodeLayoutDelta::default();
        }
        let mut nvl_enter_alpha_mul = 1.0f32;
        let mut override_anim_elapsed: Option<f32> = None;
        let mut theme_alpha_mul = 1.0f32;
        let mut theme_rot_rad = 0.0f32;

        if let Some(vis_expr) = &node.binding.visible {
            let trimmed = vis_expr.trim();
            if trimmed == "custom.tw_cursor" {
                let typing = self.is_tw_preview_typing(state);
                let blink_on = ((self.clock * 2.2) as i32 % 2) == 0;
                if !(typing && blink_on) {
                    return NodeLayoutDelta::default();
                }
            }
            let is_nvl_panel = trimmed == "dialogue.is_nvl_veil" || trimmed == "dialogue.is_nvl2";
            let is_adv_panel = trimmed == "dialogue.is_adv";
            let is_theme_vis = trimmed == "main_menu.is_light" || trimmed == "main_menu.is_dark";
            let is_visible_now = if trimmed == "custom.tw_cursor" {
                true
            } else {
                eval_visibility(vis_expr, state, item_ctx)
            };

            if is_theme_vis {
                let is_dark_node = trimmed == "main_menu.is_dark";
                let t = self.theme_blend_t.clamp(0.0, 1.0);
                if !is_visible_now {
                    ctx.interactive = false;
                }
                if has_class(node, "mm-bg-light") {
                    if t >= 0.999 {
                        return NodeLayoutDelta::default();
                    }
                    theme_alpha_mul = 1.0;
                } else if has_class(node, "mm-bg-dark") {
                    if t <= 0.001 {
                        return NodeLayoutDelta::default();
                    }
                    theme_alpha_mul = t;
                } else if ctx.in_mm_theme_btn && is_mm_theme_icon_node(node) {
                    let icon_p = ease_out_cubic(
                        (self.theme_icon_elapsed / THEME_ICON_SECS).clamp(0.0, 1.0),
                    );
                    if is_dark_node == self.theme_icon_to_dark {
                        theme_alpha_mul = icon_p;
                        if icon_p < 0.999 {
                            theme_rot_rad = (1.0 - icon_p) * -std::f32::consts::TAU;
                        }
                    } else {
                        if icon_p >= 0.999 {
                            return NodeLayoutDelta::default();
                        }
                        theme_alpha_mul = 1.0 - icon_p;
                        theme_rot_rad = (1.0 - icon_p) * std::f32::consts::TAU;
                    }
                } else {
                    theme_alpha_mul = if is_dark_node { t } else { 1.0 - t };
                    if theme_alpha_mul < 0.005 {
                        return NodeLayoutDelta::default();
                    }
                }
            } else if !is_visible_now {
                // NVL / NVL2 退出淡出过渡（NVL_EXIT_MS = 500ms）
                if is_nvl_panel && ctx.interactive {
                    let target_mode = if trimmed == "dialogue.is_nvl2" {
                        DialogueVisualMode::Nvl2
                    } else {
                        DialogueVisualMode::NvlVeil
                    };
                    if let Some(lv) = self.leaving_nvl.clone() {
                        if lv.mode == target_mode {
                            let p = (lv.elapsed / lv.duration).clamp(0.0, 1.0);
                            let exit_alpha = (1.0 - ease_out_cubic(p)).clamp(0.0, 1.0);
                            if exit_alpha > 0.008 {
                                let mut leaving_state = state.clone();
                                leaving_state.dialogue.visible = true;
                                leaving_state.dialogue.nvl_mode = Some(
                                    if target_mode == DialogueVisualMode::Nvl2 {
                                        "nvl2".into()
                                    } else {
                                        "nvl".into()
                                    },
                                );
                                leaving_state.dialogue.nvl_entries = lv.entries;
                                leaving_state.dialogue.nvl_expected_line_count =
                                    lv.expected_lines.len();
                                leaving_state.dialogue.nvl_expected_lines = lv.expected_lines;
                                let mut exit_ctx = ctx;
                                exit_ctx.alpha_mul *= exit_alpha;
                                exit_ctx.anim_elapsed = 10.0;
                                exit_ctx.interactive = false;
                                exit_ctx.skip_root_particles = false;
                                self.render_node(
                                    node,
                                    &format!("{uid_prefix}/nvl_leave"),
                                    exit_ctx,
                                    &leaving_state,
                                    custom,
                                    item_ctx,
                                    is_list_item_root,
                                    renderer,
                                    cmds,
                                );
                            }
                        }
                    }
                }
                return NodeLayoutDelta::default();
            }

            // ADV 面板在刚退出 NVL 的前半程暂缓显现，避免与淡出中的 NVL 叠字，随后重播入场动效
            if is_adv_panel && ctx.interactive {
                if self.adv_delay_after_nvl > 0.0 {
                    return NodeLayoutDelta::default();
                }
                override_anim_elapsed = Some(self.dialogue_mode_elapsed);
            }

            // NVL / NVL2 进入淡入过渡（560ms ease-out，对齐 CEF nvl-mask-enter / nvl-panel-enter）
            if is_nvl_panel && ctx.interactive {
                let t = (self.dialogue_mode_elapsed / 0.56).clamp(0.0, 1.0);
                nvl_enter_alpha_mul = ease_out_cubic(t);
                // 避免节点自带的 340ms fade-in 再次叠加乘法导致淡入过暗
                override_anim_elapsed = Some(10.0);
            }
        }

        // NVL 文本列表带 80ms 轻微延迟淡入（对齐 CEF nvl-text-enter 540ms ease 100ms delay）
        if node.binding.for_source.as_deref() == Some("nvl_entries") && ctx.interactive {
            let t = ((self.dialogue_mode_elapsed - 0.08) / 0.46).clamp(0.0, 1.0);
            nvl_enter_alpha_mul *= ease_out_cubic(t);
        }

        let uid = format!("{uid_prefix}/{}", node.id);

        // 若是设置/帮助/鉴赏/存读档/回顾/流程分页组或带 wipe-stagger/.s1-block-wipe，改用 tab_elapsed 驱动错峰揭幕
        let has_wipe_class = has_class(node, "s1-block-wipe");
        let has_wipe_anim = has_wipe_class
            || node
                .binding
                .anim
                .as_deref()
                .is_some_and(|a| a.split_whitespace().any(|t| t == "wipe-stagger"));
        let is_tab_group = node.binding.visible.as_deref().is_some_and(|v| {
            v.contains("settings.tab")
                || v.contains("settings.help_tab")
                || v.contains("gallery.tab")
                || v.contains("history.is_")
                || v.contains("flowchart.chapter")
        });
        let local_elapsed = if let Some(ov) = override_anim_elapsed {
            ov
        } else if (is_tab_group || has_wipe_anim) && ctx.interactive {
            self.tab_elapsed
        } else {
            ctx.anim_elapsed
        };

        let (mut anim_dx, mut anim_dy, mut anim_scale, mut anim_alpha) = eval_builtin_anim(
            node.binding.anim.as_deref(),
            local_elapsed,
            self.clock,
            ctx.stagger_index,
        );
        // 支持仅靠 .s1-block-wipe 类名触发 340ms wipe-stagger（避免与 data-saki-anim="wipe-stagger" 叠加双算）
        let wipe_clip_frac = eval_wipe_stagger_frac(
            node.binding.anim.as_deref(),
            has_wipe_class,
            local_elapsed,
            ctx.stagger_index,
        );
        if has_wipe_class
            && !node
                .binding
                .anim
                .as_deref()
                .is_some_and(|a| a.split_whitespace().any(|t| t == "wipe-stagger"))
        {
            if let Some(e) = wipe_clip_frac {
                anim_dx += (1.0 - e) * 22.0;
                anim_alpha *= e;
            }
        }
        // Confirm 四角 .modal-corner-* 240ms 向心锁角（从 ±18px 锁入至 0）
        if has_any_class(
            node,
            &[
                "modal-corner-tl",
                "modal-corner-tr",
                "modal-corner-bl",
                "modal-corner-br",
            ],
        ) {
            let lock_t = (local_elapsed / 0.24).clamp(0.0, 1.0);
            let inv = 1.0 - ease_s1_expo(lock_t);
            if has_class(node, "modal-corner-tl") {
                anim_dx -= 18.0 * inv;
                anim_dy -= 18.0 * inv;
            } else if has_class(node, "modal-corner-tr") {
                anim_dx += 18.0 * inv;
                anim_dy -= 18.0 * inv;
            } else if has_class(node, "modal-corner-bl") {
                anim_dx -= 18.0 * inv;
                anim_dy += 18.0 * inv;
            } else if has_class(node, "modal-corner-br") {
                anim_dx += 18.0 * inv;
                anim_dy += 18.0 * inv;
            }
        }

        // 子节点级粒子槽（如主菜单 `.mm-fireflies` 或显式 `data-saki-particles`）：按声明 Z 序绘制在底图之上、按钮之下
        if !self.particles_emitted_this_frame && !uid_prefix.starts_with("leave/") {
            let child_preset = if ctx.skip_root_particles {
                None
            } else {
                node.binding.particles.as_deref()
            }
            .or_else(|| {
                if state.is_sks_project && has_class(node, "mm-fireflies") {
                    Some("fireflies")
                } else {
                    None
                }
            });
            if let Some(preset) = child_preset {
                self.tick_and_emit_particles(preset, self.last_frame_dt, cmds);
            }
        }

        let resolved_action = node
            .binding
            .action
            .as_deref()
            .map(|a| interpolate_item_template(a, item_ctx));
        // 兼容流程图章节下拉触发器（`custom:toggle_dd:fc_ch` 或 `model="flowchart.chapter"`）
        let eff_widget_str: Option<&str> =
            if resolved_action.as_deref() == Some("custom:toggle_dd:fc_ch") {
                Some("dropdown")
            } else {
                node.binding.widget.as_deref()
            };
        let eff_model_str: Option<&str> =
            if resolved_action.as_deref() == Some("custom:toggle_dd:fc_ch") {
                Some("flowchart.chapter")
            } else {
                node.binding.model.as_deref()
            };
        let keycap_spec = extract_node_keycap_spec(node);
        let is_hist_row_fx = has_class(node, "hist-row-fx");
        let is_disabled_node = has_any_class(node, &["is-disabled", "disabled", "is-empty-load"]);
        let is_interactive_node = !node.style.pointer_events_none
            && !is_disabled_node
            && (resolved_action.is_some()
                || keycap_spec.is_some()
                || is_hist_row_fx
                || matches!(
                    eff_widget_str,
                    Some("button" | "slider" | "toggle" | "checkbox" | "dropdown" | "input")
                ));
        let is_own_interactive = !node.style.pointer_events_none
            && !is_disabled_node
            && (node.binding.action.is_some()
                || keycap_spec.is_some()
                || is_hist_row_fx
                || eff_widget_str.is_some());

        let own_hover_t = if ctx.interactive {
            self.hover_linear_t(&uid)
        } else {
            0.0
        };
        let own_hover_sweep_t = if ctx.interactive {
            self.hover_sweep_t(&uid)
        } else {
            0.0
        };
        let eff_hover_t = if is_own_interactive {
            own_hover_t
        } else {
            own_hover_t.max(ctx.inherited_hover_t)
        };

        // 45ms 按压下沉缩放（.hover-invert-sweep / .hover-invert-fast）
        let press_t = if ctx.interactive
            && has_any_class(node, &["hover-invert-sweep", "hover-invert-fast"])
        {
            self.press_anim.get(&uid).copied().unwrap_or(0.0)
        } else {
            0.0
        };
        if press_t > 0.001 {
            anim_dy += 1.5 * press_t;
            anim_scale *= 1.0 - 0.03 * press_t;
        }

        // 操作页键帽 190ms 反相按压态（dy +2px + 整卡反相白底黑字 / 键帽黑底白字）
        let own_keycap_inverted = keycap_spec
            .as_ref()
            .is_some_and(|(k, _)| self.keycap_flash.contains_key(k));
        let eff_keycap_inverted = own_keycap_inverted || ctx.keycap_inverted;
        if own_keycap_inverted {
            anim_dy += 2.0;
            ctx.keycap_inverted = true;
        }

        // 回顾行内右侧跳转按钮滑入（.hist-jump-reveal）：非 hover 隐藏，hover 160ms 从右滑入展开
        let is_hist_jump_reveal = has_class(node, "hist-jump-reveal");
        let hist_jump_t = if is_hist_jump_reveal {
            let t = own_hover_t.max(ctx.inherited_hover_t);
            if t <= 0.005 {
                return NodeLayoutDelta::default();
            }
            anim_dx += (1.0 - t) * 8.0;
            anim_alpha *= t;
            Some(t)
        } else {
            None
        };

        // 确认弹窗显式 Ok(()) 滑出标签（.confirm-ok-tag）
        if has_class(node, "confirm-ok-tag") {
            let t = own_hover_t.max(ctx.inherited_hover_t);
            if t <= 0.005 {
                return NodeLayoutDelta::default();
            }
            anim_dx += (1.0 - t) * -10.0;
            anim_alpha *= t;
        }

        let dropdown_is_open = eff_widget_str == Some("dropdown")
            && self
                .open_dropdown
                .as_ref()
                .is_some_and(|d| d.uid == uid);
        let own_selected = dropdown_is_open
            || node
                .binding
                .selected
                .as_deref()
                .map(|e| eval_visibility(e, state, item_ctx))
                .unwrap_or_else(|| {
                    if is_list_item_root && item_ctx.map(|i| i.selected).unwrap_or(false) {
                        return true;
                    }
                    if state.is_sks_project {
                        if let Some(act) = resolved_action.as_deref() {
                            if let Some(cid) = act.strip_prefix("custom:gal_char:") {
                                return state
                                    .gallery
                                    .active_character()
                                    .is_some_and(|c| c.id == cid);
                            }
                            if let Some(pid) = act.strip_prefix("custom:gal_pose:") {
                                return state
                                    .gallery
                                    .active_character()
                                    .and_then(|c| c.outfits.get(state.gallery.char_outfit))
                                    .is_some_and(|o| o.id == pid);
                            }
                            if let Some(eid) = act.strip_prefix("custom:gal_expr:") {
                                return state
                                    .gallery
                                    .active_character()
                                    .and_then(|c| {
                                        c.expressions.get(state.gallery.char_expression)
                                    })
                                    .is_some_and(|e| e.id == eid);
                            }
                        }
                    }
                    false
                });
        let is_selected = own_selected || ctx.inherited_selected;

        let (tooltip_override_opacity, tip_dx) =
            if is_tooltip_node(node) && node.style.opacity <= 0.004 {
                let ease = ease_out_cubic(ctx.sibling_hover_t);
                (Some(ease), -4.0 * (1.0 - ease))
            } else {
                (None, 0.0)
            };

        // QuickMenu 自动隐藏水平收缩位移（仅传统左缘 .qm-bar；带 .auto-hide-fade 的底栏走自身热区平滑淡隐）
        let qm_dx = if has_class(node, "qm-bar")
            && !has_class(node, "auto-hide-fade")
            && self.qm_slide_t > 0.001
        {
            -64.0 * ease_in_out(self.qm_slide_t)
        } else {
            0.0
        };

        // 窗口模式浮层（1088×576 居中，scale = 0.85 × 0.80, origin = 96 × 72）
        let entering_windowed_panel = ctx.windowed_overlay
            && (ctx.scale[0] - 1.0).abs() < 0.001
            && (ctx.scale[1] - 1.0).abs() < 0.001
            && has_class(node, "ov-panel");
        let base_eff_origin = if entering_windowed_panel {
            [96.0, 72.0]
        } else {
            ctx.origin
        };
        let base_eff_scale = if entering_windowed_panel {
            [0.85, 0.80]
        } else {
            ctx.scale
        };
        let in_windowed_panel =
            (base_eff_scale[0] - 1.0).abs() > 0.001 || (base_eff_scale[1] - 1.0).abs() > 0.001;

        // 悬停位移（例如 `.choice-action:hover` 右滑 +6px，`.hover-card-lift` 平滑上浮 -2.5px）
        let hover_dx = node.style.hover_translate[0] * eff_hover_t;
        let card_lift_dy = if has_class(node, "hover-card-lift") && !is_disabled_node {
            -2.5 * own_hover_t
        } else {
            0.0
        };
        let hover_dy = node.style.hover_translate[1] * eff_hover_t + card_lift_dy;

        // `.tab-glider-macro` 同步水平平移到当前屏滑动白块 cur_x + 20.0（与白块共享 310ms 曲线）
        let macro_dx = if has_class(node, "tab-glider-macro") {
            let scr_key = root_screen_key(uid_prefix);
            if let Some(&glider_x) = self.last_screen_glider_x.get(scr_key) {
                let raw_screen_x = base_eff_origin[0]
                    + (node.rect[0] + ctx.offset[0] + anim_dx) * base_eff_scale[0];
                (glider_x + 20.0 - raw_screen_x) / base_eff_scale[0].max(0.01)
            } else {
                0.0
            }
        } else {
            0.0
        };

        let unscaled_x =
            node.rect[0] + ctx.offset[0] + anim_dx + hover_dx + tip_dx + qm_dx + macro_dx;
        let unscaled_y = node.rect[1] + ctx.offset[1] + anim_dy + hover_dy;

        // `.mm-corner-btn` 悬停弹性缩放（200ms ease_out_back 1.0 -> 1.15，围绕按钮中心缩放自身与子树）
        let corner_hover_s = if has_class(node, "mm-corner-btn") && own_hover_t > 0.001 {
            1.0 + 0.15 * ease_out_back(own_hover_t)
        } else {
            1.0
        };
        let (eff_origin, eff_scale) = if (corner_hover_s - 1.0).abs() > 0.001 {
            let pre_x = base_eff_origin[0] + unscaled_x * base_eff_scale[0];
            let pre_y = base_eff_origin[1] + unscaled_y * base_eff_scale[1];
            let pre_w = ctx.pill_width_override.unwrap_or(node.rect[2]) * base_eff_scale[0];
            let pre_h = ctx.item_height_override.unwrap_or(node.rect[3]) * base_eff_scale[1];
            let cx = pre_x + pre_w * 0.5;
            let cy = pre_y + pre_h * 0.5;
            (
                [
                    cx * (1.0 - corner_hover_s) + base_eff_origin[0] * corner_hover_s,
                    cy * (1.0 - corner_hover_s) + base_eff_origin[1] * corner_hover_s,
                ],
                [
                    base_eff_scale[0] * corner_hover_s,
                    base_eff_scale[1] * corner_hover_s,
                ],
            )
        } else {
            (base_eff_origin, base_eff_scale)
        };

        let base_x = eff_origin[0] + unscaled_x * eff_scale[0];
        let base_y = eff_origin[1] + unscaled_y * eff_scale[1];
        let base_w = ctx.pill_width_override.unwrap_or(node.rect[2]) * eff_scale[0];
        let base_h = ctx.item_height_override.unwrap_or(node.rect[3]) * eff_scale[1];
        let mut rect = if (anim_scale - 1.0).abs() > 0.001 {
            let sw = base_w * anim_scale;
            let sh = base_h * anim_scale;
            [
                base_x + (base_w - sw) * 0.5,
                base_y + (base_h - sh) * 0.5,
                sw,
                sh,
            ]
        } else {
            [base_x, base_y, base_w, base_h]
        };

        // TypewriterPreview 容器宽/高保底，确保多行循环语录清晰折行不被 14.5px 行内 span 截断
        if node.binding.bind.as_deref() == Some("custom.typewriter_preview") {
            rect[2] = rect[2].max(510.0 * eff_scale[0]);
            rect[3] = rect[3].max(58.0 * eff_scale[1]);
        }

        // 第一层：自适应包裹盒动态撑宽（`width_auto` 胶囊/标牌/名牌/Toast，支持 1–3 层嵌套与安全水平边界夹紧）
        let baked_rect = rect;
        let mut expanded_self = false;
        let sizing_mode = node_width_sizing_mode(node);
        let is_legacy_speaker_wrap = sizing_mode == WidthSizingMode::LegacyUnknown
            && is_legacy_speaker_badge_wrapper(node, 0);
        let can_auto_expand = sizing_mode == WidthSizingMode::Auto
            || is_legacy_speaker_wrap
            || (sizing_mode == WidthSizingMode::LegacyUnknown
                && ctx.in_expanded_auto_box
                && node.children.is_empty()
                && node.binding.bind.is_some());
        if can_auto_expand && ctx.pill_width_override.is_none() {
            if let Some((needed_w, has_dyn)) = self.predict_auto_width_screen(
                node,
                eff_scale,
                ctx.pixel_scale,
                state,
                item_ctx,
                0,
                ctx.in_expanded_auto_box || is_legacy_speaker_wrap,
            ) {
                if has_dyn && needed_w > rect[2] + 0.5 {
                    let raw_expand = needed_w - rect[2];
                    let (min_x, max_x) = match ctx.avail_h_bounds {
                        Some([lo, hi]) => (lo.min(rect[0]), hi.max(rect[0] + rect[2])),
                        None => {
                            let scr_lo = (ctx.full_rect[0] + 16.0).min(rect[0]);
                            let scr_hi = (ctx.full_rect[0] + ctx.full_rect[2] - 16.0)
                                .max(rect[0] + rect[2]);
                            (scr_lo, scr_hi)
                        }
                    };
                    let max_allowed_w = (max_x - min_x).max(rect[2]);
                    match node_horizontal_anchor(node) {
                        HorizontalAnchor::Left => {
                            let avail_w = (max_x - rect[0]).max(rect[2]);
                            rect[2] = (rect[2] + raw_expand).min(avail_w);
                        }
                        HorizontalAnchor::Right => {
                            let baked_right = rect[0] + rect[2];
                            let target_w = (rect[2] + raw_expand).min(max_allowed_w);
                            let ideal_x = baked_right - target_w;
                            rect[0] = ideal_x.clamp(min_x, (max_x - target_w).max(min_x));
                            rect[2] = target_w;
                        }
                        HorizontalAnchor::Center => {
                            let target_w = (rect[2] + raw_expand).min(max_allowed_w);
                            let actual_expand = target_w - rect[2];
                            let ideal_x = rect[0] - actual_expand * 0.5;
                            rect[0] = ideal_x.clamp(min_x, (max_x - target_w).max(min_x));
                            rect[2] = target_w;
                        }
                    }
                    if rect[2] > baked_rect[2] + 0.5 {
                        expanded_self = true;
                    }
                }
            }
        }

        // 说话人名牌动态宽度（兼容旧清单 `LegacyUnknown`）：对带不透明背景的 dialogue.speaker 按实测宽动态扩张
        let is_speaker_badge = has_class(node, "dlg-speaker")
            || node.binding.bind.as_deref() == Some("dialogue.speaker");
        let is_dynamic_speaker_badge = is_dynamic_speaker_badge_node(node);
        if is_dynamic_speaker_badge
            && sizing_mode != WidthSizingMode::Fixed
            && !state.dialogue.speaker.is_empty()
        {
            let font_family = Self::resolve_node_font_family(node, state);
            let measured_w = self.text.measure_styled_text_width(
                &state.dialogue.speaker,
                font_family,
                node.style.font_size * eff_scale[1],
                node.style.font_weight,
                node.style.letter_spacing * eff_scale[0],
                ctx.pixel_scale,
                crate::text::TextRenderOptions::plain(),
            );
            let h_pad = (node.style.padding[1] * eff_scale[0]).max(6.0)
                + (node.style.padding[3] * eff_scale[0]).max(6.0);
            let mut needed_w = (measured_w + h_pad + 2.0).ceil();
            let max_x = match ctx.avail_h_bounds {
                Some([_, hi])
                    if sizing_mode != WidthSizingMode::LegacyUnknown
                        || ctx.in_expanded_auto_box
                        || hi > rect[0] + rect[2] + 1.0 =>
                {
                    hi
                }
                _ => (ctx.full_rect[0] + ctx.full_rect[2] - 16.0).max(rect[0] + rect[2]),
            };
            needed_w = needed_w.min((max_x - rect[0]).max(rect[2]));
            rect[2] = rect[2].max(needed_w);
            if rect[2] > baked_rect[2] + 0.5 {
                expanded_self = true;
            }
        }

        // Toast 动态宽度自适应（兼容旧清单 `LegacyUnknown`）：防止较长提示文案贴死或溢出右框线
        if let Some(toast_state) = &state.toast {
            if !toast_state.message.is_empty() {
                let toast_child = node
                    .children
                    .iter()
                    .find(|c| c.binding.bind.as_deref() == Some("toast.message"));
                if let Some(tc) = toast_child {
                    let measured_w = self.text.measure_styled_text_width(
                        &toast_state.message,
                        &tc.style.font_family,
                        tc.style.font_size * eff_scale[1],
                        tc.style.font_weight,
                        tc.style.letter_spacing * eff_scale[0],
                        ctx.pixel_scale,
                        crate::text::TextRenderOptions::plain(),
                    );
                    let h_pad = ((node.style.padding[1] + node.style.padding[3]) * eff_scale[0]).max(24.0);
                    let needed_w = (measured_w + h_pad + 4.0).ceil();
                    if needed_w > rect[2] {
                        let delta = needed_w - rect[2];
                        if rect[0] + rect[2] > 900.0 {
                            rect[0] = (rect[0] - delta).max(16.0);
                        }
                        rect[2] = needed_w;
                        expanded_self = true;
                    }
                } else if node.binding.bind.as_deref() == Some("toast.message") {
                    let measured_w = self.text.measure_styled_text_width(
                        &toast_state.message,
                        &node.style.font_family,
                        node.style.font_size * eff_scale[1],
                        node.style.font_weight,
                        node.style.letter_spacing * eff_scale[0],
                        ctx.pixel_scale,
                        crate::text::TextRenderOptions::plain(),
                    );
                    let needed_w = (measured_w + 4.0).ceil();
                    if needed_w > rect[2] {
                        let delta = needed_w - rect[2];
                        if rect[0] + rect[2] > 900.0 {
                            rect[0] = (rect[0] - delta).max(28.0);
                        }
                        rect[2] = needed_w;
                        expanded_self = true;
                    }
                }
            }
        }

        let inv_sx = 1.0 / eff_scale[0].max(0.01);
        let left_shift_unscaled = (rect[0] - baked_rect[0]) * inv_sx;
        let right_shift_unscaled = ((rect[0] + rect[2]) - (baked_rect[0] + baked_rect[2])) * inv_sx;

        // `.auto-hide-fade` 对话底栏自身热区（外扩 16px）自动半隐（0.34 <-> 1.0）
        let auto_hide_mul = if has_class(node, "auto-hide-fade") && !uid_prefix.starts_with("leave/")
        {
            let hotzone = [rect[0] - 16.0, rect[1] - 16.0, rect[2] + 32.0, rect[3] + 32.0];
            let in_hotzone = point_in_rect(self.mouse_pos[0], self.mouse_pos[1], hotzone);
            let should_dim = state.settings.auto_hide_quick_menu
                && !in_hotzone
                && !state.dialogue.auto_mode
                && !state.dialogue.skip_mode;
            let target = if should_dim { 0.34f32 } else { 1.0f32 };
            let cur = self.auto_hide_fade_alpha.entry(uid.clone()).or_insert(target);
            let step = (self.last_frame_dt.max(0.0) / 0.18).clamp(0.0, 1.0);
            *cur += (target - *cur) * step;
            if (*cur - target).abs() < 0.004 {
                *cur = target;
            }
            *cur
        } else {
            1.0
        };
        // `.audio-mute-dim` 静音态整体降暗 0.32
        let mute_dim_mul = if has_class(node, "audio-mute-dim") && state.settings.all_muted {
            0.32
        } else {
            1.0
        };

        let base_opacity = tooltip_override_opacity.unwrap_or_else(|| {
            if is_selected {
                node.style.active_opacity.unwrap_or(node.style.opacity)
            } else {
                node.style.opacity
            }
        });
        let alpha = (base_opacity
            * anim_alpha
            * nvl_enter_alpha_mul
            * theme_alpha_mul
            * auto_hide_mul
            * mute_dim_mul
            * ctx.alpha_mul)
            .clamp(0.0, 1.0);
        if alpha <= 0.004 {
            return NodeLayoutDelta::default();
        }

        // 注册交互命中区域（离场中的屏幕不注册命中区）
        if ctx.interactive && is_interactive_node {
            if let Some(kc) = keycap_spec {
                self.keycap_targets.insert(uid.clone(), kc);
            }
            let dropdown_meta = if eff_widget_str == Some("dropdown") {
                let maybe_remap = |c: [f32; 4], is_text: bool| {
                    lerp_sks_dark_color(c, is_text, ctx.dark_sks_t)
                };
                Some(DropdownMeta {
                    font_family: if node.style.font_family.is_empty() {
                        "FeiHua Song Ti, PingFang SC".into()
                    } else {
                        node.style.font_family.clone()
                    },
                    font_size: (node.style.font_size * eff_scale[1]).max(11.0),
                    font_weight: node.style.font_weight,
                    border_radius: node.style.border_radius,
                    background: maybe_remap(node.style.background, false),
                    border_color: maybe_remap(node.style.border_color, false),
                    color: maybe_remap(node.style.color, true),
                    hover_color: node.style.hover_color.map(|c| maybe_remap(c, true)),
                    active_color: node.style.active_color.map(|c| maybe_remap(c, true)),
                })
            } else {
                None
            };
            self.hit_targets.push(HitTarget {
                node_uid: uid.clone(),
                rect,
                clip: ctx.clip,
                action: resolved_action,
                widget: eff_widget_str.map(str::to_string),
                model: eff_model_str.map(str::to_string),
                classes: node.classes.clone(),
                selected: own_selected,
                dropdown_meta,
            });
        }

        // 原生卡片式剧情流程图（`data-saki-widget="flowchart_cards"` 或 `.fc-canvas` 处于 `cards_row` / `cards_grid` 布局）
        let is_flowchart_canvas = node.binding.part.as_deref() == Some("flowchart-canvas")
            || has_class(node, "fc-canvas");
        let is_flowchart_cards = eff_widget_str == Some("flowchart_cards")
            || (is_flowchart_canvas
                && matches!(
                    state.flowchart.active_layout.as_str(),
                    "cards_row" | "cards_grid"
                ));
        if is_flowchart_cards {
            self.render_flowchart_cards(node, rect, alpha, ctx, state, renderer, cmds);
            return NodeLayoutDelta::default();
        }

        // 原生交互式剧情流程图画布（`.fc-canvas` / `part="flowchart-canvas"`）
        if is_flowchart_canvas {
            if ctx.interactive {
                self.flowchart_canvas_rect = Some(rect);
            }
            self.render_flowchart_canvas(node, rect, alpha, ctx, state, cmds);
            return NodeLayoutDelta::default();
        }

        // 特殊装饰部位：选项左竖条（.choice-action::before，悬停时纵向展开 0.54 -> 1.0 且亮起）
        if node.binding.part.as_deref() == Some("choice-bar") {
            let scale_y = 0.54 + 0.46 * eff_hover_t;
            let bar_h = rect[3] * scale_y;
            let bar_y = rect[1] + (rect[3] - bar_h) * 0.5;
            let bar_a = (0.32 + 0.68 * eff_hover_t) * alpha;
            if eff_hover_t > 0.05 && !state.is_sks_project {
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [rect[0] - 8.0, bar_y - 6.0, 20.0, bar_h + 12.0],
                    color: [0.49, 0.60, 1.0, 0.48 * eff_hover_t * alpha],
                    power: 2.0,
                });
            }
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0], bar_y, rect[2], bar_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.96, 0.84, 0.42, bar_a],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 1.0,
                texture: None,
            });
            return NodeLayoutDelta::default();
        }

        // 鉴赏档案专用原生 GPU 合成舞台部位（同时兼容 `.gal-char-figure` 与 `.gal-np-cover` 类名）
        let effective_part = node.binding.part.as_deref().or_else(|| {
            if state.is_sks_project {
                if has_class(node, "gal-char-figure") {
                    return Some("gallery-character-stage");
                }
                if has_class(node, "gal-np-cover") {
                    return Some("gallery-music-cover");
                }
            }
            None
        });
        let is_sks_char_figure_shortcut = state.is_sks_project
            && node.binding.part.is_none()
            && has_class(node, "gal-char-figure");
        if let Some(part) = effective_part {
            match part {
                "gallery-character-stage" => {
                    if ctx.interactive {
                        self.gallery_stage_rect = Some(rect);
                    }
                    self.render_gallery_character_stage(rect, alpha, false, state, renderer, cmds);
                    if is_sks_char_figure_shortcut {
                        return NodeLayoutDelta::default();
                    }
                }
                "gallery-viewer-canvas" => {
                    self.gallery_viewer_rendered_this_frame = true;
                    if ctx.interactive {
                        self.hit_targets.clear();
                        self.scroll_regions.clear();
                        if matches!(
                            state.gallery.viewer_kind.as_deref(),
                            Some("cg" | "portrait" | "background" | "sticker")
                        ) {
                            self.gallery_stage_rect = Some(rect);
                        }
                    }
                    self.render_gallery_viewer_canvas(rect, alpha, state, renderer, cmds);
                }
                "gallery-music-cover" => {
                    self.render_gallery_music_cover_part(node, rect, alpha, state, renderer, cmds);
                    return NodeLayoutDelta::default();
                }
                _ => {}
            }
        }

        // 说话人名块 / wipe-stagger 块级揭幕 / logo-reveal / hist-jump-reveal 裁剪统一成对管理
        let mut extra_clips = 0usize;
        let speaker_wipe_clip = is_speaker_badge
            && state.settings.speaker_animation
            && self.speaker_wipe_t < 0.999
            && !uid_prefix.starts_with("leave/");
        if speaker_wipe_clip {
            let clip_w = (rect[2] * ease_out_quart(self.speaker_wipe_t)).max(0.0);
            cmds.push(UiDrawCommand::PushClip([rect[0], rect[1], clip_w, rect[3]]));
            extra_clips += 1;
        }
        if let Some(wf) = wipe_clip_frac {
            if wf < 0.999 && !uid_prefix.starts_with("leave/") {
                let clip_w = (rect[2] * wf).max(0.0);
                cmds.push(UiDrawCommand::PushClip([
                    rect[0] - 4.0,
                    rect[1] - 12.0,
                    clip_w + 8.0,
                    rect[3] + 24.0,
                ]));
                extra_clips += 1;
            }
        }
        if let Some(jt) = hist_jump_t {
            if jt < 0.999 {
                let clip_w = (rect[2] * jt).max(0.0);
                let clip_x = rect[0] + rect[2] - clip_w;
                cmds.push(UiDrawCommand::PushClip([
                    clip_x - 2.0,
                    rect[1] - 4.0,
                    clip_w + 6.0,
                    rect[3] + 8.0,
                ]));
                extra_clips += 1;
            }
        }
        let logo_reveal_eval = if !uid_prefix.starts_with("leave/") {
            eval_logo_reveal(node.binding.anim.as_deref(), local_elapsed)
        } else {
            None
        };
        if let Some((reveal_frac, _)) = logo_reveal_eval {
            if reveal_frac < 0.999 {
                cmds.push(UiDrawCommand::PushClip([
                    rect[0],
                    rect[1] - 4.0,
                    (rect[2] * reveal_frac).max(0.0),
                    rect[3] + 8.0,
                ]));
                extra_clips += 1;
            }
        }

        // 节点外观与装饰绘制（阴影、外发光、烘焙皮肤/背景/毛玻璃/四边边线/图片/指示条/下划线）
        self.render_node_chrome(
            &ChromeRenderArgs {
                node,
                rect,
                alpha,
                own_hover_t,
                own_hover_sweep_t,
                eff_hover_t,
                own_selected,
                is_selected,
                theme_rot_rad,
                entering_windowed_panel,
                in_windowed_panel,
                is_speaker_badge,
                is_interactive_node,
                is_list_item_root,
                eff_widget_str,
                effective_part,
                item_ctx,
                ctx,
            },
            state,
            renderer,
            cmds,
        );

        // 专用原生控件绘制：Slider / Toggle / Input / Dropdown / AudioMeter / AspectWireframe
        let widget_args = WidgetRenderArgs {
            node,
            uid: &uid,
            rect,
            eff_scale,
            alpha,
            own_hover_t,
            dropdown_is_open,
            eff_model_str,
            ctx,
        };
        if self.render_widget_control(eff_widget_str, &widget_args, state, custom, renderer, cmds) {
            for _ in 0..extra_clips {
                cmds.push(UiDrawCommand::PopClip);
            }
            return NodeLayoutDelta::default();
        }

        // `.hover-invert-sweep` / `.hover-invert-sweep-menu` 方向感知纯白反相横扫裁剪框（退场线性零拖尾）
        let own_invert_clip = if has_any_class(
            node,
            &["hover-invert-sweep", "hover-invert-sweep-menu"],
        ) && !is_selected
            && !is_disabled_node
            && own_hover_sweep_t > 0.005
        {
            let sweep_w = (rect[2] * own_hover_sweep_t).clamp(0.0, rect[2]);
            if sweep_w > 0.5 {
                Some([rect[0], rect[1], sweep_w, rect[3]])
            } else {
                None
            }
        } else {
            None
        };
        let eff_invert_clip = own_invert_clip.or(ctx.inherited_hover_invert_clip);

        // 动态/静态文本绘制
        let mut text_ctx = ctx;
        if has_class(node, "hover-invert-fast") && !is_selected && !is_disabled_node {
            text_ctx.inherited_hover_color = Some([0.0, 0.0, 0.0, 1.0]);
        } else if has_class(node, "hover-brighten") && !is_disabled_node {
            text_ctx.inherited_hover_color = Some([1.0, 1.0, 1.0, 1.0]);
        }
        self.render_node_text(
            &TextNodeRenderArgs {
                node,
                rect,
                eff_scale,
                alpha,
                eff_hover_t,
                is_selected,
                is_speaker_badge,
                is_dynamic_speaker_badge,
                eff_widget_str,
                item_ctx,
                hover_invert_clip: eff_invert_clip,
                ctx: text_ctx,
            },
            state,
            renderer,
            cmds,
        );

        // 顶部 S1 滑动白块容器（`.tab-glider-rail`）：
        // 在子 Tab 绘制之前绘制 310ms 滑动纯白块 + 4 处标志微几何 + 440ms 切线光束脉冲，
        // 并将 slab 裁剪框注入子树上下文实现实时像素级刀切文字反色！
        let mut glider_invert_clip = ctx.tab_glider_invert_clip;
        let child_offset_pre = [
            ctx.offset[0] + anim_dx + hover_dx + tip_dx + qm_dx + macro_dx,
            ctx.offset[1] + anim_dy + hover_dy,
        ];
        if has_class(node, "tab-glider-rail") && !uid_prefix.starts_with("leave/") {
            if let Some(tab_rect) = find_selected_tab_rect(
                node,
                eff_origin,
                eff_scale,
                child_offset_pre,
                state,
                custom,
                item_ctx,
            ) {
                let dt = self.last_frame_dt.max(0.0);
                let frame_seq = self.frame_seq;
                let entry = self
                    .tab_gliders
                    .entry(uid.clone())
                    .or_insert_with(|| TabGliderState::new(tab_rect[0], tab_rect[2], frame_seq));
                if !entry.initialized {
                    *entry = TabGliderState::new(tab_rect[0], tab_rect[2], frame_seq);
                } else {
                    if (tab_rect[0] - entry.target_x).abs() > 0.5
                        || (tab_rect[2] - entry.target_w).abs() > 0.5
                    {
                        entry.start_x = entry.cur_x;
                        entry.start_w = entry.cur_w;
                        entry.target_x = tab_rect[0];
                        entry.target_w = tab_rect[2];
                        entry.elapsed = 0.0;
                        entry.duration = 0.31;
                        entry.pulse_elapsed = 0.0;
                    }
                    if entry.last_frame_seq != frame_seq {
                        entry.last_frame_seq = frame_seq;
                        entry.elapsed = (entry.elapsed + dt).min(entry.duration);
                        entry.pulse_elapsed = (entry.pulse_elapsed + dt).min(1.0);
                        let e = ease_s1_expo((entry.elapsed / entry.duration).clamp(0.0, 1.0));
                        entry.cur_x = entry.start_x + (entry.target_x - entry.start_x) * e;
                        entry.cur_w = entry.start_w + (entry.target_w - entry.start_w) * e;
                    }
                }
                let cur_x = entry.cur_x;
                let cur_w = entry.cur_w;
                let pulse_elapsed = entry.pulse_elapsed;
                let scr_key = root_screen_key(uid_prefix).to_string();
                self.last_screen_glider_x.insert(scr_key, cur_x);

                let slab_x = (cur_x - 4.0).round();
                let slab_w = (cur_w + 8.0).round();
                let (slab_y, slab_h, cutline_y) = if rect[3] >= 110.0 {
                    let cy = (rect[1] + 84.0).round();
                    ((cy - 38.0).round(), 58.0f32, cy)
                } else {
                    let sy = (rect[1] + 22.0).round();
                    let sh = 58.0f32.min(rect[3].max(44.0));
                    (sy, sh, (sy + 38.0).round())
                };
                let slab_rect = [slab_x, slab_y, slab_w, slab_h];
                glider_invert_clip = Some(slab_rect);

                // 切线 440ms 脉冲光束（220×3px 渐变纯白横扫）
                if pulse_elapsed < 0.44 {
                    let p = ease_s1_expo((pulse_elapsed / 0.44).clamp(0.0, 1.0));
                    let env = ((p / 0.18).min(1.0) * (1.0 - ((p - 0.82) / 0.18).max(0.0)))
                        .clamp(0.0, 1.0);
                    let beam_w = 220.0f32;
                    let beam_x = rect[0] - 120.0 + p * (rect[2] + 240.0);
                    cmds.push(UiDrawCommand::PushClip([
                        rect[0],
                        cutline_y - 2.0,
                        rect[2],
                        5.0,
                    ]));
                    const PULSE_SEGS: [(f32, f32, f32); 5] = [
                        (0.00, 0.25, 0.18),
                        (0.25, 0.55, 0.62),
                        (0.55, 0.85, 1.00),
                        (0.85, 0.94, 0.55),
                        (0.94, 1.00, 0.14),
                    ];
                    for &(f0, f1, w_a) in &PULSE_SEGS {
                        let sx = beam_x + beam_w * f0;
                        let sw = (beam_w * (f1 - f0)).max(1.0);
                        cmds.push(UiDrawCommand::Quad {
                            rect: [sx, cutline_y - 1.0, sw, 3.0],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, (w_a * env * alpha).clamp(0.0, 1.0)],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: None,
                        });
                    }
                    cmds.push(UiDrawCommand::PopClip);
                }

                // 滑动纯白主块
                cmds.push(UiDrawCommand::Quad {
                    rect: slab_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 微几何 1：左上内角 5×5 黑点 (+6, +6)
                cmds.push(UiDrawCommand::Quad {
                    rect: [slab_x + 6.0, slab_y + 6.0, 5.0, 5.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 微几何 2：右下内角 5×5 黑点 (w-12, h-11)
                cmds.push(UiDrawCommand::Quad {
                    rect: [slab_x + slab_w - 12.0, slab_y + slab_h - 11.0, 5.0, 5.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 微几何 3：右上外延 9×9 白点 (w, -9)
                cmds.push(UiDrawCommand::Quad {
                    rect: [slab_x + slab_w, slab_y - 9.0, 9.0, 9.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 微几何 4：左沿切线黑缺口 14×2 (0, cutline_y - slab_y)
                let notch_y = slab_y + (cutline_y - slab_y).clamp(0.0, (slab_h - 2.0).max(0.0));
                cmds.push(UiDrawCommand::Quad {
                    rect: [slab_x, notch_y, 14.0, 2.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        // 列表容器 `data-saki-for` 动态展开
        if let Some(for_src) = &node.binding.for_source {
            let mut list_ctx = ctx;
            list_ctx.tab_glider_invert_clip = glider_invert_clip;
            list_ctx.keycap_inverted = eff_keycap_inverted;
            let delta = self.render_for_list(
                &ListLayoutArgs {
                    node,
                    for_src,
                    uid: &uid,
                    rect,
                    unscaled_x,
                    unscaled_y,
                    eff_origin,
                    eff_scale,
                    alpha,
                    local_elapsed,
                    eff_widget_str,
                    ctx: list_ctx,
                },
                state,
                custom,
                renderer,
                cmds,
            );
            for _ in 0..extra_clips {
                cmds.push(UiDrawCommand::PopClip);
            }
            return NodeLayoutDelta {
                dx: right_shift_unscaled.max(0.0),
                dy: delta,
            };
        }

        // 普通滚动容器 / `overflow_hidden` 非全屏裁剪容器 / 子节点递归（向下传播交互容器的 hover/selected 发光与文字颜色）
        let is_scroll = node.style.overflow_scroll || eff_widget_str == Some("scroll");
        let is_overflow_clip = !is_scroll
            && node.style.overflow_hidden
            && !is_full_canvas_rect(node.rect)
            && rect[2] > 1.0
            && rect[3] > 1.0;
        let scroll_y = if is_scroll {
            self.scroll_offsets.get(&uid).copied().unwrap_or(0.0)
        } else {
            0.0
        };

        if is_scroll || is_overflow_clip {
            cmds.push(UiDrawCommand::PushClip(rect));
        }

        let child_clip = if is_scroll || is_overflow_clip {
            ctx.clip
                .map_or(Some(rect), |prev| rect_intersect(prev, rect).or(Some(rect)))
        } else {
            ctx.clip
        };
        let child_offset = [
            ctx.offset[0] + anim_dx + hover_dx + tip_dx + qm_dx + macro_dx,
            ctx.offset[1] + anim_dy + hover_dy - scroll_y,
        ];
        let propagate_hover = is_interactive_node || ctx.inherited_hover_t > 0.0;
        let child_hover_t = if propagate_hover { eff_hover_t } else { 0.0 };
        let child_hover_col = if is_interactive_node {
            if has_class(node, "hover-invert-fast") && !is_selected {
                Some([0.0, 0.0, 0.0, 1.0])
            } else if has_class(node, "hover-brighten") {
                node.style.hover_color.or(Some([1.0, 1.0, 1.0, 1.0]))
            } else {
                node.style.hover_color.or(ctx.inherited_hover_color)
            }
        } else {
            ctx.inherited_hover_color
        };
        let child_hover_glow = if is_interactive_node {
            node.style.hover_text_glow.or(ctx.inherited_hover_text_glow)
        } else {
            ctx.inherited_hover_text_glow
        };
        let child_sel = if is_interactive_node {
            own_selected
        } else {
            ctx.inherited_selected
        };
        let child_active_col = if is_interactive_node {
            node.style.active_color.or(ctx.inherited_active_color)
        } else {
            ctx.inherited_active_color
        };
        let child_active_glow = if is_interactive_node {
            node.style
                .active_text_glow
                .or(ctx.inherited_active_text_glow)
        } else {
            ctx.inherited_active_text_glow
        };

        let has_tooltip_child = node.children.iter().any(is_tooltip_node);
        let sibling_hover_t = if has_tooltip_child && ctx.interactive {
            let mut max_h = own_hover_t;
            for ch in &node.children {
                let ch_interactive = !ch.style.pointer_events_none
                    && (ch.binding.action.is_some()
                        || matches!(
                            ch.binding.widget.as_deref(),
                            Some(
                                "button" | "slider" | "toggle" | "checkbox" | "dropdown" | "input"
                            )
                        ));
                if ch_interactive {
                    let ch_uid = format!("{uid}/{}", ch.id);
                    let hv = self.hover_linear_t(&ch_uid);
                    if hv > max_h {
                        max_h = hv;
                    }
                }
            }
            max_h
        } else {
            0.0
        };

        let child_in_qm = ctx.in_quick_menu || has_class(node, "qm-btn");
        let child_in_mm_theme_btn = ctx.in_mm_theme_btn || has_class(node, "mm-theme-btn");
        let has_stagger_children = is_tab_group
            || node.children.iter().any(|ch| {
                has_class(ch, "s1-block-wipe")
                    || ch.binding.anim.as_deref().is_some_and(|a| {
                        a.contains("wipe-stagger") || a.contains("item-stagger") || a.contains("stagger")
                    })
            });
        let track_flow_dy = is_scroll
            || has_class(node, "gal-char-controls")
            || node.children.iter().any(|ch| ch.binding.for_source.is_some());
        let track_flow_dx = node.children.len() >= 2
            && node.children.iter().any(|ch| ch.binding.visible.is_some());

        // 为流内子节点计算当前容器的内容区水平范围 `[parent_content_min_x, parent_content_max_x]`
        let (eff_pad_l_unscaled, eff_pad_r_unscaled) = if expanded_self {
            let mut min_l = f32::INFINITY;
            let mut max_r = f32::NEG_INFINITY;
            for ch in &node.children {
                if !ch.style.out_of_flow
                    && !is_full_canvas_rect(ch.rect)
                    && ch.rect[2] > 0.0
                    && ch.rect[3] > 0.0
                    && !is_node_conditionally_hidden(ch, state, item_ctx)
                {
                    min_l = min_l.min(ch.rect[0]);
                    max_r = max_r.max(ch.rect[0] + ch.rect[2]);
                }
            }
            let pl = if min_l.is_finite() {
                (min_l - node.rect[0]).max(node.style.padding[3]).max(0.0)
            } else {
                node.style.padding[3].max(0.0)
            };
            let pr = if max_r.is_finite() {
                ((node.rect[0] + node.rect[2]) - max_r)
                    .max(node.style.padding[1])
                    .max(0.0)
            } else {
                node.style.padding[1].max(0.0)
            };
            (pl, pr)
        } else {
            (node.style.padding[3].max(0.0), node.style.padding[1].max(0.0))
        };
        let parent_content_min_x = rect[0] + eff_pad_l_unscaled * eff_scale[0];
        let parent_content_max_x = (rect[0] + rect[2] - eff_pad_r_unscaled * eff_scale[0])
            .max(parent_content_min_x);
        let parent_baked_right = node.rect[0] + node.rect[2];

        let mut flow_dy = 0.0f32;
        let mut flow_dx = 0.0f32;
        let mut expand_flow_dx = 0.0f32;
        let mut prev_flow_child_idx: Option<usize> = None;
        let mut prev_flow_rendered_right: Vec<(usize, f32)> = Vec::new();

        for (ci, ch) in node.children.iter().enumerate() {
            let cond_hidden = is_node_conditionally_hidden(ch, state, item_ctx);
            let cur_flow_dy = if track_flow_dy { flow_dy } else { 0.0 };
            let is_h_flow = track_flow_dx && is_horizontal_flow_child(&node.children, ci);
            let cur_flow_dx = if is_h_flow { flow_dx } else { 0.0 };

            let (parent_exp_dx, child_avail_h_bounds) = if ch.style.out_of_flow {
                // 脱离文档流装饰节点（如 `.modal-title-cut` 右上角 4×4 黑点）同步贴紧撑宽后的父盒边角
                let ch_baked_right = ch.rect[0] + ch.rect[2];
                let is_left_pinned = ch.rect[0] <= node.rect[0] + 4.0 && !ch.style.right_anchored;
                let is_right_pinned = ch.style.right_anchored
                    || (!is_left_pinned && ch_baked_right >= parent_baked_right - 8.0);
                let exp_dx = if is_right_pinned {
                    right_shift_unscaled
                } else if ch.style.center_anchored {
                    (left_shift_unscaled + right_shift_unscaled) * 0.5
                } else {
                    left_shift_unscaled
                };
                let bounds = if is_scroll || is_overflow_clip {
                    Some([rect[0], rect[0] + rect[2]])
                } else {
                    let scr_lo = (ctx.full_rect[0] + 16.0).min(rect[0]);
                    let scr_hi = (ctx.full_rect[0] + ctx.full_rect[2] - 16.0).max(rect[0] + rect[2]);
                    Some([scr_lo, scr_hi])
                };
                (exp_dx, bounds)
            } else {
                // 流内子节点：按同排左侧已渲染兄弟与右侧停靠墙/紧密流式兄弟计算安全水平边界 `[avail_min_x, avail_max_x]`
                if let Some(pi) = prev_flow_child_idx {
                    let prev = &node.children[pi];
                    let same_row = nodes_share_horizontal_row(prev, ch);
                    let orig_gap = ch.rect[0] - (prev.rect[0] + prev.rect[2]);
                    let is_tight_next = same_row
                        && !ch.style.right_anchored
                        && orig_gap >= -2.0
                        && orig_gap <= 24.0;
                    if !is_tight_next {
                        expand_flow_dx = 0.0;
                    }
                } else {
                    expand_flow_dx = 0.0;
                }

                let mut avail_min_x = parent_content_min_x;
                let mut avail_max_x = parent_content_max_x;

                for &(pi, p_right) in &prev_flow_rendered_right {
                    let prev = &node.children[pi];
                    if nodes_share_horizontal_row(prev, ch)
                        && prev.rect[0] + prev.rect[2] <= ch.rect[0] + 2.0
                    {
                        let orig_gap = (ch.rect[0] - (prev.rect[0] + prev.rect[2])).max(0.0);
                        let min_gap = orig_gap.min(12.0) * eff_scale[0];
                        avail_min_x = avail_min_x.max(p_right + min_gap);
                    }
                }

                // 枚举同排右侧可见流内兄弟，区分“停靠墙兄弟”与“同排紧密可顺推兄弟”
                let mut right_sibs: Vec<&CompiledNode> = node.children[ci + 1..]
                    .iter()
                    .filter(|sib| {
                        !sib.style.out_of_flow
                            && !is_full_canvas_rect(sib.rect)
                            && sib.rect[2] > 0.0
                            && sib.rect[3] > 0.0
                            && !is_node_conditionally_hidden(sib, state, item_ctx)
                            && nodes_share_horizontal_row(ch, sib)
                            && sib.rect[0] >= ch.rect[0] + ch.rect[2] - 2.0
                    })
                    .collect();
                right_sibs.sort_by(|a, b| a.rect[0].total_cmp(&b.rect[0]));

                let mut chain_prev_right = ch.rect[0] + ch.rect[2];
                let mut downstream_w = 0.0f32;
                let mut hit_wall = false;
                for sib in right_sibs {
                    let orig_gap = (sib.rect[0] - chain_prev_right).max(0.0);
                    let is_wall =
                        sib.style.right_anchored || sib.style.width_fixed || orig_gap > 24.0;
                    if is_wall {
                        let sib_screen_x = eff_origin[0]
                            + (sib.rect[0] + child_offset[0] + left_shift_unscaled) * eff_scale[0];
                        let min_gap = orig_gap.min(12.0) * eff_scale[0];
                        avail_max_x = avail_max_x.min(sib_screen_x - min_gap - downstream_w);
                        hit_wall = true;
                        break;
                    } else {
                        downstream_w += (orig_gap + sib.rect[2]) * eff_scale[0];
                        chain_prev_right = sib.rect[0] + sib.rect[2];
                    }
                }
                if !hit_wall && downstream_w > 0.0 {
                    avail_max_x = avail_max_x.min(parent_content_max_x - downstream_w);
                }

                let base_ch_right_screen = eff_origin[0]
                    + (ch.rect[0]
                        + ch.rect[2]
                        + child_offset[0]
                        + left_shift_unscaled
                        + cur_flow_dx)
                        * eff_scale[0];
                let max_push_dx = (avail_max_x - base_ch_right_screen).max(0.0) * inv_sx;
                let applied_expand_dx = expand_flow_dx.clamp(0.0, max_push_dx);
                let exp_dx = left_shift_unscaled + applied_expand_dx;
                let bounds = if avail_max_x >= avail_min_x {
                    Some([avail_min_x, avail_max_x])
                } else {
                    Some([avail_min_x, avail_min_x])
                };
                (exp_dx, bounds)
            };

            let cur_child_offset = [
                child_offset[0] + cur_flow_dx + parent_exp_dx,
                child_offset[1] + cur_flow_dy,
            ];
            let ch_is_deferred_tooltip = is_tooltip_node(ch) && ch.style.opacity <= 0.004;
            if ch_is_deferred_tooltip {
                if sibling_hover_t <= 0.004 {
                    continue;
                }
                let child_ctx = ctx.for_deferred_tooltip(
                    cur_child_offset,
                    eff_origin,
                    eff_scale,
                    alpha,
                    local_elapsed,
                    if has_stagger_children { ci } else { ctx.stagger_index },
                    child_in_mm_theme_btn,
                    sibling_hover_t,
                    child_in_qm,
                );
                let mut tip_cmds = Vec::new();
                self.render_node(
                    ch,
                    &uid,
                    child_ctx,
                    state,
                    custom,
                    item_ctx,
                    false,
                    renderer,
                    &mut tip_cmds,
                );
                self.deferred_tooltips.extend(tip_cmds);
                continue;
            }
            let child_pill_w = ctx.pill_width_override.and_then(|pw| {
                if ch.children.is_empty()
                    && (ch.binding.bind.is_some() || ch.static_text.is_some())
                {
                    let inset = (ch.rect[0] - node.rect[0]).max(0.0);
                    Some((pw - inset * 2.0).max(16.0))
                } else {
                    None
                }
            });
            let mut child_ctx = ctx.for_child(
                cur_child_offset,
                eff_origin,
                eff_scale,
                child_clip,
                alpha,
                local_elapsed,
                if has_stagger_children { ci } else { ctx.stagger_index },
                child_in_mm_theme_btn,
                child_in_qm,
            );
            child_ctx.inherited_hover_t = child_hover_t;
            child_ctx.inherited_hover_color = child_hover_col;
            child_ctx.inherited_hover_text_glow = child_hover_glow;
            child_ctx.inherited_hover_invert_clip = eff_invert_clip;
            child_ctx.tab_glider_invert_clip = glider_invert_clip;
            child_ctx.keycap_inverted = eff_keycap_inverted;
            child_ctx.inherited_selected = child_sel;
            child_ctx.inherited_active_color = child_active_col;
            child_ctx.inherited_active_text_glow = child_active_glow;
            child_ctx.sibling_hover_t = sibling_hover_t;
            child_ctx.pill_width_override = child_pill_w;
            child_ctx.avail_h_bounds = child_avail_h_bounds;
            child_ctx.in_expanded_auto_box = expanded_self;
            let is_flow_hidden =
                track_flow_dy && cond_hidden && is_vertical_flow_child(&node.children, ci);
            let is_h_flow_hidden = is_h_flow && cond_hidden;
            let ch_delta = self.render_node(
                ch, &uid, child_ctx, state, custom, item_ctx, false, renderer, cmds,
            );
            if track_flow_dy {
                if is_flow_hidden {
                    flow_dy -= ch.rect[3];
                } else {
                    flow_dy += ch_delta.dy;
                }
            }
            if is_h_flow_hidden {
                flow_dx -= horizontal_flow_stride(&node.children, ci);
            }
            if !ch.style.out_of_flow && !cond_hidden && !is_full_canvas_rect(ch.rect) {
                let ch_rendered_right = eff_origin[0]
                    + (ch.rect[0] + ch.rect[2] + cur_child_offset[0] + ch_delta.dx) * eff_scale[0];
                prev_flow_rendered_right.push((ci, ch_rendered_right));
                prev_flow_child_idx = Some(ci);
                if ch_delta.dx > 0.0 {
                    expand_flow_dx += ch_delta.dx;
                }
            }
        }

        // 磁吸底沿滑动标尺（`.magnetic-bar`）：仅在子节点绘制完、hit_targets 完备后执行一遍，
        // 180ms 指数阻尼平滑滑动并纳入 has_active_animations 保活！
        if has_class(node, "magnetic-bar") && !uid_prefix.starts_with("leave/") {
            let bar_prefix = format!("{uid}/");
            let hovered_target = self.hovered_uid.as_deref().and_then(|h_uid| {
                if h_uid.starts_with(&bar_prefix) {
                    self.hit_targets
                        .iter()
                        .rev()
                        .find(|t| t.node_uid == h_uid)
                        .map(|t| [t.rect[0], t.rect[2]])
                } else {
                    None
                }
            });
            let active_target = hovered_target.or_else(|| {
                self.hit_targets
                    .iter()
                    .find(|t| t.node_uid.starts_with(&bar_prefix) && t.selected)
                    .map(|t| [t.rect[0], t.rect[2]])
            });
            let dt = self.last_frame_dt.clamp(0.0, 0.05);
            let k = 1.0 - (-dt / 0.055).exp();
            let rail = self
                .magnetic_bar_rails
                .entry(uid.clone())
                .or_insert(MagneticBarRail {
                    cur_x: rect[0],
                    cur_w: 0.0,
                    cur_a: 0.0,
                    target_x: rect[0],
                    target_w: 0.0,
                    target_a: 0.0,
                });
            if let Some([tx, tw]) = active_target {
                rail.target_x = tx;
                rail.target_w = tw;
                rail.target_a = 1.0;
                if rail.cur_a <= 0.01 || rail.cur_w <= 0.5 {
                    rail.cur_x = tx;
                    rail.cur_w = tw;
                } else {
                    rail.cur_x += (tx - rail.cur_x) * k;
                    rail.cur_w += (tw - rail.cur_w) * k;
                    if (rail.cur_x - tx).abs() < 0.2 {
                        rail.cur_x = tx;
                    }
                    if (rail.cur_w - tw).abs() < 0.2 {
                        rail.cur_w = tw;
                    }
                }
                rail.cur_a += (1.0 - rail.cur_a) * k;
                if (1.0 - rail.cur_a).abs() < 0.005 {
                    rail.cur_a = 1.0;
                }
            } else {
                rail.target_a = 0.0;
                rail.cur_a += (0.0 - rail.cur_a) * k;
                if rail.cur_a < 0.005 {
                    rail.cur_a = 0.0;
                }
            }
            let (cur_x, cur_w, cur_a) = (rail.cur_x, rail.cur_w, rail.cur_a);
            if cur_a > 0.01 && cur_w > 1.0 {
                let rail_y = rect[1] + rect[3] - 1.0;
                // 淡底轨线
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0], rail_y, rect[2], 1.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, (0.14 * cur_a * alpha).clamp(0.0, 1.0)],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 2px 纯白磁吸滑动标尺
                let bar_a = (cur_a * alpha).clamp(0.0, 1.0);
                cmds.push(UiDrawCommand::Quad {
                    rect: [cur_x, rail_y - 0.5, cur_w, 2.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, bar_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                // 左右 3×3 纯白端方点
                cmds.push(UiDrawCommand::Quad {
                    rect: [cur_x - 1.0, rail_y - 1.0, 3.0, 3.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, bar_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                cmds.push(UiDrawCommand::Quad {
                    rect: [cur_x + cur_w - 2.0, rail_y - 1.0, 3.0, 3.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, bar_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        if is_scroll {
            let content_bottom = node
                .children
                .iter()
                .map(|c| c.rect[1] + c.rect[3])
                .fold(node.rect[1], f32::max)
                + flow_dy;
            let content_h = (content_bottom - node.rect[1]).max(0.0);
            let max_scroll = (content_bottom - (node.rect[1] + node.rect[3]) + 20.0).max(0.0);
            if ctx.interactive && scroll_y > max_scroll {
                self.scroll_offsets.insert(uid.clone(), max_scroll);
            }
            self.scroll_regions.push((uid.clone(), rect, max_scroll));
            draw_scrollbar_thumb(
                rect,
                node.rect[3],
                content_h + 20.0,
                scroll_y,
                max_scroll,
                alpha,
                ctx.dark_sks_t,
                state.is_sks_project,
                node,
                None,
                cmds,
            );
            cmds.push(UiDrawCommand::PopClip);
        } else if is_overflow_clip {
            cmds.push(UiDrawCommand::PopClip);
        }
        for _ in 0..extra_clips {
            cmds.push(UiDrawCommand::PopClip);
        }
        // `logo-reveal` 纯白扫光块横扫（460ms，绘制在展开后的 Logo 之上）
        if let Some((_, Some((trail, lead)))) = logo_reveal_eval {
            let bar_x = rect[0] + rect[2] * trail;
            let bar_w = (rect[2] * (lead - trail)).max(1.0);
            cmds.push(UiDrawCommand::Quad {
                rect: [bar_x, rect[1], bar_w, rect[3]],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }
        NodeLayoutDelta {
            dx: right_shift_unscaled.max(0.0),
            dy: if !is_scroll && track_flow_dy {
                flow_dy
            } else {
                0.0
            },
        }
    }

    fn render_gallery_music_cover_part(
        &mut self,
        node: &CompiledNode,
        rect: [f32; 4],
        alpha: f32,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let cover = if state.is_sks_project {
            state
                .gallery
                .active_music_entry()
                .filter(|m| !m.cover.is_empty())
                .map(|m| m.cover.as_str())
                .unwrap_or(state.gallery.catalog.music_cover.as_str())
        } else {
            state.gallery.catalog.music_cover.as_str()
        };
        if cover.is_empty() {
            self.gal_music_cover_trans.reset();
        } else if let Some(tex_key) = self.resolve_image_key_cached(cover) {
            self.ensure_resolved_texture(&tex_key, renderer);
            let uv = renderer
                .texture_size(&tex_key)
                .map(|(tw, th)| compute_cover_uv(tw as f32, th as f32, rect[2], rect[3]))
                .unwrap_or([0.0, 0.0, 1.0, 1.0]);
            let bd_col = if state.is_sks_project {
                [0.0; 4]
            } else {
                [0.94, 0.86, 0.68, 0.34 * alpha]
            };
            let ui_layers = vec![UiCompositeLayer {
                texture: tex_key.clone(),
                is_multiply: false,
                y_offset: 0.0,
            }];
            let (from_layers, to_layers, blend_t) = self.gal_music_cover_trans.step_and_resolve(
                self.last_frame_dt,
                "music_cover",
                cover,
                ui_layers,
                0.48,
                true,
                self.frame_seq,
            );
            if !from_layers.is_empty() {
                cmds.push(UiDrawCommand::CompositeBlend {
                    rect,
                    uv,
                    from_layers,
                    to_layers,
                    blend_t,
                    alpha,
                });
                if !state.is_sks_project {
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0; 4],
                        border_color: bd_col,
                        border_width: 1.0,
                        radius: node.style.border_radius,
                        texture: None,
                    });
                }
            } else {
                cmds.push(UiDrawCommand::Quad {
                    rect,
                    uv,
                    color: [1.0, 1.0, 1.0, alpha],
                    border_color: bd_col,
                    border_width: if state.is_sks_project { 0.0 } else { 1.0 },
                    radius: node.style.border_radius,
                    texture: Some(tex_key),
                });
            }
        }
    }
}
