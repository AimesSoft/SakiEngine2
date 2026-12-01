use std::path::Path;

use saki_renderer::{SakiRenderer, TextureKey, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::geom::{compute_cover_uv, is_full_canvas_rect, lerp_color};
use crate::theme::{
    has_class, is_backdrop_node, is_ov_cfm_back_svg, is_sks_dark_icon_node, lerp_sks_dark_color,
};
use crate::types::{CustomListItem, RenderCtx};
use crate::NativeUiRuntime;

pub(super) struct ChromeRenderArgs<'a> {
    pub(super) node: &'a CompiledNode,
    pub(super) rect: [f32; 4],
    pub(super) alpha: f32,
    pub(super) own_hover_t: f32,
    pub(super) eff_hover_t: f32,
    pub(super) own_selected: bool,
    pub(super) is_selected: bool,
    pub(super) theme_rot_rad: f32,
    pub(super) entering_windowed_panel: bool,
    pub(super) in_windowed_panel: bool,
    pub(super) is_speaker_badge: bool,
    pub(super) is_interactive_node: bool,
    pub(super) is_list_item_root: bool,
    pub(super) eff_widget_str: Option<&'a str>,
    pub(super) effective_part: Option<&'a str>,
    pub(super) item_ctx: Option<&'a CustomListItem>,
    pub(super) ctx: RenderCtx,
}

impl NativeUiRuntime {
    pub(super) fn render_node_chrome(
        &mut self,
        args: &ChromeRenderArgs<'_>,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let own_hover_t = args.own_hover_t;
        let eff_hover_t = args.eff_hover_t;
        let own_selected = args.own_selected;
        let is_selected = args.is_selected;
        let ctx = args.ctx;

        // 窗口模式 `.ov-panel` 柔和投影
        if args.entering_windowed_panel {
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] - 8.0, rect[1] + 10.0, rect[2] + 16.0, rect[3] + 12.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.16 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] - 3.0, rect[1] + 4.0, rect[2] + 6.0, rect[3] + 6.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.22 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 外发光光晕（box-shadow 悬停 / 选中辉光，绘在控件底层）
        if let Some(ag) = node.style.active_glow {
            if is_selected && ag[3] > 0.02 {
                let pad = 16.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        rect[0] - pad,
                        rect[1] - pad,
                        rect[2] + pad * 2.0,
                        rect[3] + pad * 2.0,
                    ],
                    color: [ag[0], ag[1], ag[2], ag[3] * 0.65 * alpha],
                    power: 2.2,
                });
            }
        }
        if let Some(hg) = node.style.hover_glow {
            if own_hover_t > 0.02 && hg[3] > 0.02 {
                let pad = 16.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        rect[0] - pad,
                        rect[1] - pad,
                        rect[2] + pad * 2.0,
                        rect[3] + pad * 2.0,
                    ],
                    color: [hg[0], hg[1], hg[2], hg[3] * 0.70 * own_hover_t * alpha],
                    power: 2.2,
                });
            }
        }

        let is_dlg_box = has_class(node, "dlg-box");
        let is_dlg_back_svg = has_class(node, "dlg-back-svg");
        let is_ov_cfm_svg = is_ov_cfm_back_svg(node);
        let is_mm_icon_front_light = has_class(node, "mm-icon-front-light");
        let is_mm_icon_front_dark = has_class(node, "mm-icon-front-dark");
        let is_white_icon_fg =
            node.style.color[0] > 0.95 && node.style.color[1] > 0.95 && node.style.color[2] > 0.95;
        let is_sks_dark_icon_skin =
            ctx.dark_sks && !is_white_icon_fg && is_sks_dark_icon_node(node);

        // 背景 / 烘焙皮肤 / 实时毛玻璃绘制
        if let Some(skin) = &node.baked_skin {
            if !skin.normal_png.is_empty() {
                let norm_key = if is_selected {
                    if let Some(act_rel) = &skin.active_png {
                        self.skin_texture_key(act_rel)
                    } else {
                        self.skin_texture_key(&skin.normal_png)
                    }
                } else {
                    self.skin_texture_key(&skin.normal_png)
                };
                let skin_tint = {
                    let base_a = if is_dlg_back_svg {
                        (0.5 * state.settings.dialog_opacity.clamp(0.3, 1.0) * alpha)
                            .clamp(0.0, 1.0)
                    } else if is_ov_cfm_svg {
                        (0.72 * alpha).clamp(0.0, 1.0)
                    } else {
                        alpha
                    };
                    if ctx.dark_sks && is_ov_cfm_svg {
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.64, 0.56, 0.82, (0.58 * base_a).clamp(0.0, 1.0)],
                            ctx.dark_sks_t,
                        )
                    } else if is_mm_icon_front_light {
                        lerp_color([1.0, 1.0, 1.0, base_a], [0.0, 0.0, 0.0, base_a], eff_hover_t)
                    } else if is_mm_icon_front_dark {
                        [1.0, 1.0, 1.0, base_a]
                    } else if ctx.dark_sks && ctx.in_quick_menu {
                        // 深色模式快捷菜单图标：浅米白 #EBE2DE
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.922, 0.886, 0.871, base_a],
                            ctx.dark_sks_t,
                        )
                    } else if is_sks_dark_icon_skin {
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.561, 0.663, 0.706, base_a],
                            ctx.dark_sks_t,
                        )
                    } else {
                        [1.0, 1.0, 1.0, base_a]
                    }
                };
                if args.theme_rot_rad.abs() > 0.001 {
                    cmds.push(UiDrawCommand::RotatedQuad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: skin_tint,
                        rotation_rad: args.theme_rot_rad,
                        texture: Some(norm_key),
                    });
                } else if let Some(hover_rel) = &skin.hover_png {
                    let hov_key = self.skin_texture_key(hover_rel);
                    cmds.push(UiDrawCommand::StateBlend {
                        rect,
                        tex_a: norm_key,
                        tex_b: hov_key,
                        blend_t: eff_hover_t,
                        alpha: skin_tint[3],
                    });
                } else if let Some(insets) = skin.slice9 {
                    cmds.push(UiDrawCommand::Slice9 {
                        rect,
                        insets,
                        color: skin_tint,
                        texture: norm_key,
                    });
                } else {
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: skin_tint,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: Some(norm_key),
                    });
                }
            }
            return;
        }

        let is_live_stage = matches!(
            args.effective_part,
            Some("gallery-character-stage" | "gallery-viewer-canvas")
        );
        let is_sticker_bg = state.is_sks_project && has_class(node, "gal-sticker-bg");
        let mut bg = if is_live_stage {
            [0.0; 4]
        } else {
            node.style.background
        };
        if is_selected {
            if let Some(abg) = node.style.active_background {
                bg = abg;
            } else if has_class(node, "gal-track-play") {
                bg = if state.is_sks_project {
                    [0.541, 0.392, 0.325, 1.0]
                } else {
                    [0.494, 0.604, 1.0, 1.0]
                };
            } else if own_selected
                && bg[3] < 0.05
                && (node.binding.action.is_some() || node.binding.selected.is_some())
            {
                bg = [1.0, 1.0, 1.0, 0.09];
            }
        }
        if own_hover_t > 0.01 && !(is_selected && node.style.active_background.is_some()) {
            if let Some(hbg) = node.style.hover_background {
                bg = lerp_color(bg, hbg, own_hover_t);
            } else if node.binding.action.is_some() && bg[3] > 0.02 {
                bg = lerp_color(
                    bg,
                    [
                        (bg[0] + 0.06).min(1.0),
                        (bg[1] + 0.06).min(1.0),
                        (bg[2] + 0.06).min(1.0),
                        (bg[3] + 0.08).min(0.95),
                    ],
                    own_hover_t,
                );
            }
        }
        if ctx.dark_sks {
            if args.is_speaker_badge
                && bg[3] > 0.5
                && bg[0] < 0.08
                && bg[1] < 0.08
                && bg[2] < 0.08
            {
                bg = lerp_color(bg, [1.0, 1.0, 1.0, bg[3]], ctx.dark_sks_t);
            } else if has_class(node, "qm-bar") {
                bg = lerp_color(bg, [0.145, 0.157, 0.169, 0.88], ctx.dark_sks_t);
            } else if has_class(node, "choice-btn-skin") {
                let dark_choice = lerp_color(
                    [0.118, 0.102, 0.094, 0.88],
                    [0.04, 0.04, 0.04, 0.92],
                    own_hover_t,
                );
                bg = lerp_color(bg, dark_choice, ctx.dark_sks_t);
            } else {
                bg = lerp_sks_dark_color(bg, false, ctx.dark_sks_t);
            }
        }
        if ctx.windowed_overlay && !args.in_windowed_panel && has_class(node, "ov-backdrop") {
            bg = lerp_color(
                [74.0 / 255.0, 54.0 / 255.0, 45.0 / 255.0, 0.45],
                [20.0 / 255.0, 24.0 / 255.0, 28.0 / 255.0, 0.48],
                ctx.dark_sks_t,
            );
        }
        if is_dlg_box {
            bg[3] = (state.settings.dialog_opacity.clamp(0.3, 1.0) * alpha).clamp(0.0, 1.0);
        } else {
            bg[3] *= alpha;
        }

        let mut border = node.style.border_color;
        if is_selected {
            if let Some(ab) = node.style.active_border_color {
                border = ab;
            }
        }
        if own_hover_t > 0.01 && !(is_selected && node.style.active_border_color.is_some()) {
            if let Some(hb) = node.style.hover_border_color {
                border = lerp_color(border, hb, own_hover_t);
            }
        }
        if ctx.dark_sks {
            if has_class(node, "qm-bar") {
                border = lerp_color(border, [0.922, 0.886, 0.871, 0.25], ctx.dark_sks_t);
            } else if has_class(node, "choice-btn-skin") {
                border = lerp_color(border, [0.561, 0.663, 0.706, 0.65], ctx.dark_sks_t);
            } else {
                border = lerp_sks_dark_color(border, false, ctx.dark_sks_t);
            }
        }
        if is_dlg_box {
            let op_ratio = (state.settings.dialog_opacity / 0.9).clamp(0.33, 1.12);
            border[3] = (border[3] * op_ratio * alpha).clamp(0.0, 1.0);
        } else {
            border[3] *= alpha;
        }
        let is_gal_tab_node = has_class(node, "gal-tab");
        let mut eff_border_width = if is_gal_tab_node
            && node.style.border_width <= 0.0
            && node.style.border_bottom_width > 0.0
        {
            0.0
        } else if is_selected {
            node.style
                .active_border_width
                .unwrap_or(node.style.border_width)
        } else {
            node.style.border_width
        };
        if args.entering_windowed_panel && eff_border_width <= 0.1 {
            eff_border_width = 1.0;
            let win_bd = lerp_color(
                [0.541, 0.392, 0.325, 0.40],
                [0.349, 0.467, 0.518, 0.55],
                ctx.dark_sks_t,
            );
            border = [win_bd[0], win_bd[1], win_bd[2], win_bd[3] * alpha];
        }

        // 动态图片绑定（如存档缩略图 `<img data-saki-bind="item.thumb">`、
        // 启动器项目图标 `<img data-saki-bind="custom.project_icon">`）或静态 `<img>` / `background-image`
        let dyn_img: Option<String> = if node.tag == "img" {
            node.binding.bind.as_deref().and_then(|bp| {
                if let Some(k) = bp.strip_prefix("item.") {
                    args.item_ctx
                        .and_then(|it| it.fields.get(k))
                        .filter(|s| !s.is_empty())
                        .cloned()
                } else if let Some(k) = bp.strip_prefix("custom.") {
                    state
                        .custom
                        .get(k)
                        .filter(|s| !s.is_empty())
                        .cloned()
                } else {
                    None
                }
            })
        } else {
            None
        };
        let resolved_img = dyn_img
            .as_deref()
            .or(node.image_src.as_deref())
            .or(node.style.background_image.as_deref())
            .and_then(|rel| self.resolve_image_key_cached(rel));

        let skip_rect_toggle_chrome =
            matches!(args.eff_widget_str, Some("toggle") | Some("checkbox"))
                && node.style.border_radius <= 0.5;
        let is_full_canvas =
            !args.in_windowed_panel && ctx.clip.is_none() && is_full_canvas_rect(node.rect);
        let has_backdrop_class = is_backdrop_node(node);
        let expand_full_img = is_full_canvas
            && node.tag == "img"
            && resolved_img.is_some()
            && node.style.border_radius <= 0.5
            && eff_border_width <= 0.1;
        let expand_full_plate = is_full_canvas
            && resolved_img.is_none()
            && !is_live_stage
            && node.style.border_radius <= 0.5
            && eff_border_width <= 0.1
            && (has_backdrop_class
                || (!args.is_interactive_node && args.eff_widget_str.is_none())
                || node.binding.backdrop_blur);
        let bg_draw_rect = if expand_full_plate || expand_full_img {
            ctx.full_rect
        } else {
            rect
        };
        let emit_masked_backdrop = node.binding.backdrop_blur
            || (ctx.windowed_overlay && !args.in_windowed_panel && has_class(node, "ov-backdrop"))
            || has_class(node, "cfm-backdrop");
        if emit_masked_backdrop {
            let backdrop_tint = if has_class(node, "cfm-backdrop") {
                [0.0, 0.0, 0.0, (0.46 * alpha).clamp(0.0, 1.0)]
            } else {
                bg
            };
            cmds.push(UiDrawCommand::MaskedBackdrop {
                rect: bg_draw_rect,
                mask_tex: None,
                tint: backdrop_tint,
                border_color: border,
                border_width: eff_border_width,
                radius: node.style.border_radius,
            });
        } else if is_sticker_bg {
            cmds.push(UiDrawCommand::Quad {
                rect: bg_draw_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [16.0 / 255.0, 22.0 / 255.0, 32.0 / 255.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: node.style.border_radius,
                texture: None,
            });
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    bg_draw_rect[0] - bg_draw_rect[2] * 0.15,
                    bg_draw_rect[1] - bg_draw_rect[3] * 0.15,
                    bg_draw_rect[2] * 1.3,
                    bg_draw_rect[3] * 1.3,
                ],
                color: [78.0 / 255.0, 192.0 / 255.0, 202.0 / 255.0, 0.22 * alpha],
                power: 1.8,
            });
        } else if resolved_img.is_some() && node.tag == "img" {
            if bg[3] > 0.005 {
                cmds.push(UiDrawCommand::Quad {
                    rect: bg_draw_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: bg,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: node.style.border_radius,
                    texture: None,
                });
            }
        } else if !skip_rect_toggle_chrome
            && (bg[3] > 0.005 || (eff_border_width > 0.1 && border[3] > 0.005))
        {
            cmds.push(UiDrawCommand::Quad {
                rect: bg_draw_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: bg,
                border_color: border,
                border_width: eff_border_width,
                radius: node.style.border_radius,
                texture: None,
            });
        }

        // 单边边框渲染（上 / 右 / 下 / 左独立边线，兼容历史记录分隔线、侧边栏竖线与激活态下划线）
        let is_selected_gal_tab = is_selected && is_gal_tab_node;
        let eff_bb_width = if is_selected {
            let w = node
                .style
                .active_border_bottom_width
                .unwrap_or(node.style.border_bottom_width);
            if is_selected_gal_tab { w.max(2.0) } else { w }
        } else {
            node.style.border_bottom_width
        };
        let eff_bb_color = if is_selected {
            if let Some(c) = node.style.active_border_bottom_color {
                c
            } else if is_selected_gal_tab && node.style.border_bottom_color[3] <= 0.005 {
                node.style.active_border_color.unwrap_or(if state.is_sks_project {
                    [0.541, 0.392, 0.325, 1.0]
                } else {
                    [0.494, 0.604, 1.0, 1.0]
                })
            } else {
                node.style.border_bottom_color
            }
        } else {
            node.style.border_bottom_color
        };
        if !skip_rect_toggle_chrome && eff_border_width <= 0.0 {
            let mut emit_edge = |edge_rect: [f32; 4], edge_col: [f32; 4]| {
                let mut ec = lerp_sks_dark_color(edge_col, false, ctx.dark_sks_t);
                ec[3] *= alpha;
                cmds.push(UiDrawCommand::Quad {
                    rect: edge_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: ec,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            };
            if node.style.border_top_width > 0.0 && node.style.border_top_color[3] > 0.005 {
                let th = node.style.border_top_width.max(1.0);
                emit_edge([rect[0], rect[1], rect[2], th], node.style.border_top_color);
            }
            if node.style.border_right_width > 0.0 && node.style.border_right_color[3] > 0.005 {
                let rw = node.style.border_right_width.max(1.0);
                emit_edge(
                    [rect[0] + rect[2] - rw, rect[1], rw, rect[3]],
                    node.style.border_right_color,
                );
            }
            if eff_bb_width > 0.0 && eff_bb_color[3] > 0.005 {
                let bh = eff_bb_width.max(1.0);
                emit_edge([rect[0], rect[1] + rect[3] - bh, rect[2], bh], eff_bb_color);
            }
            if node.style.border_left_width > 0.0 && node.style.border_left_color[3] > 0.005 {
                let lw = node.style.border_left_width.max(1.0);
                emit_edge([rect[0], rect[1], lw, rect[3]], node.style.border_left_color);
            }
        }

        if let Some(tex_key) = resolved_img {
            let draw_key_opt: Option<TextureKey> = if matches!(&tex_key, TextureKey::Named(_)) {
                if renderer.has_texture(&tex_key) {
                    Some(tex_key)
                } else {
                    None
                }
            } else if let (Some(max_dim), true) = (ctx.thumb_max_dim, node.baked_skin.is_none()) {
                match tex_key {
                    TextureKey::FilePath(path) => {
                        renderer.request_file_thumbnail_async(&path, max_dim)
                    }
                    TextureKey::Asset(rel_path) => {
                        if let Some(store) = self.asset_store.clone() {
                            renderer.request_asset_thumbnail_async(store, &rel_path, max_dim)
                        } else {
                            None
                        }
                    }
                    TextureKey::AssetThumb { path, .. } => {
                        if Path::new(&path).is_absolute() {
                            renderer.request_file_thumbnail_async(&path, max_dim)
                        } else if let Some(store) = self.asset_store.clone() {
                            renderer.request_asset_thumbnail_async(store, &path, max_dim)
                        } else {
                            None
                        }
                    }
                    TextureKey::Named(_) | TextureKey::GlyphAtlas => None,
                }
            } else {
                self.ensure_resolved_texture(&tex_key, renderer);
                Some(tex_key)
            };
            if let Some(draw_key) = draw_key_opt {
                let img_rect = if expand_full_img { ctx.full_rect } else { rect };
                let uv = if node.tag == "img" {
                    renderer
                        .texture_size(&draw_key)
                        .map(|(tw, th)| {
                            compute_cover_uv(tw as f32, th as f32, img_rect[2], img_rect[3])
                        })
                        .unwrap_or([0.0, 0.0, 1.0, 1.0])
                } else {
                    [0.0, 0.0, 1.0, 1.0]
                };
                let (img_border_color, img_border_width) = if node.tag == "img" {
                    (border, eff_border_width)
                } else {
                    ([0.0; 4], 0.0)
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: img_rect,
                    uv,
                    color: [1.0, 1.0, 1.0, alpha],
                    border_color: img_border_color,
                    border_width: img_border_width,
                    radius: node.style.border_radius,
                    texture: Some(draw_key),
                });
            }
        }

        // 选中态左侧指示条（Fluent UI / 经典档案风左侧指示条）
        if own_selected {
            let bar_col = node.style.accent_bar_left.or_else(|| {
                if args.is_list_item_root {
                    args.item_ctx.and_then(|i| i.accent_color)
                } else {
                    None
                }
            });
            if let Some(bar_col) = bar_col {
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] + 2.0, rect[1] + 6.0, 3.0, (rect[3] - 12.0).max(8.0)],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [bar_col[0], bar_col[1], bar_col[2], bar_col[3] * alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 2.0,
                    texture: None,
                });
            }
        }

        // 悬停/选中底部展开细线（对齐 `.quick-action:hover::after`：`scaleX(0.42 -> 1.0)`）
        if let Some(ul_col) = node.style.hover_underline {
            let ul_t = if own_selected { 1.0 } else { own_hover_t };
            if ul_t > 0.02 {
                let frac = 0.42 + 0.58 * ul_t;
                let uw = rect[2] * frac;
                let ux = rect[0] + (rect[2] - uw) * 0.5;
                let uy = rect[1] + rect[3] - 2.0;
                cmds.push(UiDrawCommand::Quad {
                    rect: [ux, uy, uw, 1.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [ul_col[0], ul_col[1], ul_col[2], ul_col[3] * 0.90 * ul_t * alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }
    }
}
