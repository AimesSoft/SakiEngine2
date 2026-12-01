use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_vm::{GraphicsBackendChoice, UiState};

use crate::anim::ease_out_cubic;
use crate::geom::{draw_chevron, lerp_color};
use crate::theme::{has_class, lerp_sks_dark_color, remap_sks_dark_color};
use crate::types::{DropdownOption, HitTarget};
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

impl NativeUiRuntime {
    pub(super) fn render_dropdown_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let eff_scale = args.eff_scale;
        let own_hover_t = args.own_hover_t;
        let dropdown_is_open = args.dropdown_is_open;
        let eff_model_str = args.eff_model_str;
        let ctx = args.ctx;

        let model = eff_model_str.unwrap_or("");
        let (label, _) = dropdown_options_for_model(model, state);
        if let Some(open) = self.open_dropdown.as_mut() {
            if open.uid == args.uid {
                let in_clip = ctx
                    .clip
                    .map(|c| {
                        rect[1] >= c[1] - 2.0
                            && rect[1] + rect[3] <= c[1] + c[3] + 2.0
                            && rect[0] + rect[2] > c[0]
                            && rect[0] < c[0] + c[2]
                    })
                    .unwrap_or(true);
                if in_clip {
                    open.trigger_rect = rect;
                    open.seen_this_frame = true;
                }
            }
        }
        let eff_dd_bg = lerp_sks_dark_color(node.style.background, false, ctx.dark_sks_t);
        let bg_luma = 0.2126 * eff_dd_bg[0] + 0.7152 * eff_dd_bg[1] + 0.0722 * eff_dd_bg[2];
        let is_light_dropdown = eff_dd_bg[3] > 0.25 && bg_luma > 0.50;
        let has_own_theme = is_light_dropdown || eff_dd_bg[3] > 0.25 || state.is_sks_project;
        let mut col = lerp_sks_dark_color(node.style.color, true, ctx.dark_sks_t);
        if dropdown_is_open {
            if let Some(ac) = node.style.active_color {
                col = lerp_sks_dark_color(ac, true, ctx.dark_sks_t);
            } else if !has_own_theme {
                col = [1.0, 1.0, 1.0, 1.0];
            }
        }
        if own_hover_t > 0.01 {
            let hc = node
                .style
                .hover_color
                .map(|c| lerp_sks_dark_color(c, true, ctx.dark_sks_t))
                .unwrap_or(if has_own_theme {
                    col
                } else {
                    [1.0, 1.0, 1.0, 1.0]
                });
            col = lerp_color(col, hc, own_hover_t);
        }
        col[3] *= alpha;

        let glow = if dropdown_is_open {
            node.style.active_text_glow.or_else(|| {
                if has_own_theme {
                    None
                } else {
                    Some([0.494, 0.604, 1.0, 0.45 * alpha])
                }
            })
        } else if own_hover_t > 0.02 {
            node.style
                .hover_text_glow
                .map(|g| [g[0], g[1], g[2], g[3] * own_hover_t * alpha])
                .or_else(|| {
                    if has_own_theme {
                        None
                    } else {
                        Some([0.494, 0.604, 1.0, 0.36 * own_hover_t * alpha])
                    }
                })
        } else {
            node.style.text_glow
        };

        let font_family = if node.style.font_family.is_empty() {
            "FeiHua Song Ti, PingFang SC"
        } else {
            node.style.font_family.as_str()
        };
        let font_size = (node.style.font_size * eff_scale[1]).max(11.0);
        // 左侧引导小图标（如 菜单页面显示 / 画面比例 / 鼠标回退行为 / 快进模式）
        let mut lead_icon_shift = 0.0f32;
        let lead_icon_child = node
            .children
            .iter()
            .find(|ch| has_class(ch, "g-dd-lead-icon") && ch.baked_skin.is_some());
        if let Some(ch) = lead_icon_child {
            if let Some(skin) = &ch.baked_skin {
                if !skin.normal_png.is_empty() {
                    let tex_key = self.skin_texture_key(&skin.normal_png);
                    self.ensure_resolved_texture(&tex_key, renderer);
                    let icon_sz = 13.0 * eff_scale[1];
                    let icon_x = rect[0] + 9.0 * eff_scale[0];
                    let icon_y = rect[1] + (rect[3] - icon_sz) * 0.5;
                    let light_icon_col = [col[0], col[1], col[2], alpha];
                    let icon_col = if ctx.dark_sks {
                        lerp_color(light_icon_col, [0.561, 0.663, 0.706, alpha], ctx.dark_sks_t)
                    } else {
                        light_icon_col
                    };
                    cmds.push(UiDrawCommand::Quad {
                        rect: [icon_x, icon_y, icon_sz, icon_sz],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: icon_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: Some(tex_key),
                    });
                    lead_icon_shift = 17.0 * eff_scale[0];
                }
            }
        } else if state.is_sks_project
            && matches!(
                eff_model_str,
                Some(
                    "settings.menu_display_mode"
                        | "settings.aspect_ratio"
                        | "settings.mouse_wheel_mode"
                        | "settings.fast_forward_mode"
                )
            )
        {
            let icon_glyph = match eff_model_str {
                Some("settings.menu_display_mode") => "⛶",
                Some("settings.aspect_ratio") => "▭",
                Some("settings.mouse_wheel_mode") => "↺",
                Some("settings.fast_forward_mode") => "⏩",
                _ => "",
            };
            if !icon_glyph.is_empty() {
                let ic_glyphs = self.text.layout_text(
                    icon_glyph,
                    [
                        rect[0] + 7.0 * eff_scale[0],
                        rect[1],
                        16.0 * eff_scale[0],
                        rect[3],
                    ],
                    [0.0; 4],
                    font_family,
                    (font_size * 0.92).max(10.0),
                    500,
                    (font_size * 1.2).max(14.0),
                    0.0,
                    "center",
                    [col[0], col[1], col[2], 0.85 * alpha],
                    None,
                    None,
                    true,
                    true,
                    ctx.pixel_scale,
                );
                if !ic_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: ic_glyphs });
                    lead_icon_shift = 16.0 * eff_scale[0];
                }
            }
        }
        let text_pad = [
            0.0,
            22.0 * eff_scale[0],
            0.0,
            (node.style.padding[3] * eff_scale[0]).max(8.0) + lead_icon_shift,
        ];
        let glyphs = self.text.layout_text(
            &label,
            rect,
            text_pad,
            font_family,
            font_size,
            node.style.font_weight,
            (font_size * 1.4).max(16.0),
            node.style.letter_spacing * eff_scale[0],
            "left",
            col,
            glow,
            None,
            true,
            true,
            ctx.pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }

        // 右侧箭头：精确匹配 `.g-dropdown-arrow` 烘焙箭头子皮肤（跳过前导图标 `.g-dd-lead-icon`），
        // 浅色保持原色、深色映射至主题亮蓝灰，展开态通过 UV 纵向翻转朝上 `^`；无烘焙箭头时绘制几何 `chevron` 兜底。
        let mut drew_baked_arrow = false;
        if let Some(ch) = node.children.iter().find(|ch| {
            has_class(ch, "g-dropdown-arrow")
                && ch
                    .baked_skin
                    .as_ref()
                    .is_some_and(|skin| !skin.normal_png.is_empty())
        }) {
            if let Some(skin) = &ch.baked_skin {
                let tex_key = self.skin_texture_key(&skin.normal_png);
                self.ensure_resolved_texture(&tex_key, renderer);
                let ch_rect = [
                    rect[0] + (ch.rect[0] - node.rect[0]) * eff_scale[0],
                    rect[1] + (ch.rect[1] - node.rect[1]) * eff_scale[1],
                    ch.rect[2] * eff_scale[0],
                    ch.rect[3] * eff_scale[1],
                ];
                let uv = if dropdown_is_open {
                    [0.0, 1.0, 1.0, 0.0]
                } else {
                    [0.0, 0.0, 1.0, 1.0]
                };
                let arrow_col = if ctx.dark_sks {
                    let target = remap_sks_dark_color(ch.style.color, true);
                    let src = ch.style.color;
                    let dark_arrow =
                        if src[0] > 0.15 && src[1] > 0.15 && src[2] > 0.15 && src[3] > 0.1 {
                            [
                                (target[0] / src[0]).clamp(0.0, 4.0),
                                (target[1] / src[1]).clamp(0.0, 4.0),
                                (target[2] / src[2]).clamp(0.0, 4.0),
                                alpha,
                            ]
                        } else {
                            [0.561, 0.663, 0.706, alpha]
                        };
                    lerp_color([1.0, 1.0, 1.0, alpha], dark_arrow, ctx.dark_sks_t)
                } else {
                    [1.0, 1.0, 1.0, alpha]
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: ch_rect,
                    uv,
                    color: arrow_col,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: Some(tex_key),
                });
                drew_baked_arrow = true;
            }
        }
        if !drew_baked_arrow {
            let has_own_fg = node.style.color[3] > 0.1;
            let chevron_col = if has_own_fg {
                let base_c = if node.style.border_color[3] > 0.35 && is_light_dropdown {
                    lerp_sks_dark_color(node.style.color, true, ctx.dark_sks_t)
                } else {
                    col
                };
                let a_mul = if dropdown_is_open || own_hover_t > 0.25 {
                    0.96
                } else {
                    0.80
                };
                [base_c[0], base_c[1], base_c[2], a_mul * alpha]
            } else if dropdown_is_open || own_hover_t > 0.25 {
                [0.92, 0.94, 1.0, 0.94 * alpha]
            } else {
                [0.74, 0.80, 0.94, 0.78 * alpha]
            };
            draw_chevron(
                cmds,
                rect[0] + rect[2] - 14.0 * eff_scale[0],
                rect[1] + rect[3] * 0.5,
                dropdown_is_open,
                chevron_col,
            );
        }
    }

    pub(crate) fn render_open_dropdown(
        &mut self,
        state: &UiState,
        pixel_scale: [f32; 2],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let Some(open_snapshot) = self.open_dropdown.clone() else {
            return;
        };
        if !open_snapshot.seen_this_frame {
            self.open_dropdown = None;
            return;
        }
        let (_, options) = dropdown_options_for_model(&open_snapshot.model, state);
        if options.is_empty() {
            self.open_dropdown = None;
            return;
        }

        let tr = open_snapshot.trigger_rect;
        let item_h = if state.is_sks_project { 28.0f32 } else { 34.0f32 };
        let pad = 5.0f32;
        let menu_w = if state.is_sks_project {
            tr[2]
        } else {
            tr[2].max(196.0)
        };
        let menu_h = options.len() as f32 * item_h + pad * 2.0;
        let open_up = tr[1] + tr[3] + 4.0 + menu_h > 702.0;
        let menu_x = tr[0].clamp(8.0, (1280.0 - menu_w - 8.0).max(8.0));
        let base_y = if open_up {
            (tr[1] - menu_h - 4.0).max(8.0)
        } else {
            tr[1] + tr[3] + 4.0
        };

        let ease = ease_out_cubic((open_snapshot.open_elapsed / 0.14).clamp(0.0, 1.0));
        let slide_dy = if open_up {
            (1.0 - ease) * 6.0
        } else {
            -(1.0 - ease) * 6.0
        };
        let menu_rect = [menu_x, base_y + slide_dy, menu_w, menu_h];
        if let Some(open) = self.open_dropdown.as_mut() {
            open.menu_rect = menu_rect;
        }

        // 先注册面板拦截命中区，阻止鼠标悬停/点击穿透到面板下方控件
        self.hit_targets.push(HitTarget {
            node_uid: format!("{}/__dropdown_panel", open_snapshot.uid),
            rect: menu_rect,
            clip: None,
            action: None,
            widget: Some("dropdown_panel".into()),
            model: None,
            classes: Vec::new(),
            selected: false,
            dropdown_meta: None,
        });

        let alpha = ease;
        let meta_bg = open_snapshot.meta.background;
        let meta_border = open_snapshot.meta.border_color;
        let meta_fg = open_snapshot.meta.color;
        let has_custom_bg = meta_bg[3] > 0.25;
        let bg_luma = 0.2126 * meta_bg[0] + 0.7152 * meta_bg[1] + 0.0722 * meta_bg[2];
        let is_light = has_custom_bg && bg_luma > 0.50;

        let radius = if open_snapshot.meta.border_radius <= 0.5 && has_custom_bg {
            0.0
        } else {
            open_snapshot.meta.border_radius.max(2.0)
        };
        let shadow_col = if is_light {
            [0.0, 0.0, 0.0, 0.18 * alpha]
        } else {
            [0.0, 0.0, 0.0, 0.48 * alpha]
        };
        let panel_bg = if has_custom_bg {
            [
                meta_bg[0],
                meta_bg[1],
                meta_bg[2],
                (if is_light { 0.98 } else { 0.96 }) * alpha,
            ]
        } else {
            [0.066, 0.094, 0.156, 0.96 * alpha]
        };
        let panel_border = if meta_border[3] > 0.1 && has_custom_bg {
            [
                meta_border[0],
                meta_border[1],
                meta_border[2],
                meta_border[3].max(0.50) * alpha,
            ]
        } else if is_light && meta_fg[3] > 0.1 {
            [meta_fg[0], meta_fg[1], meta_fg[2], 0.45 * alpha]
        } else {
            [0.635, 0.710, 0.878, 0.44 * alpha]
        };
        let top_highlight = if is_light {
            [1.0, 1.0, 1.0, 0.45 * alpha]
        } else {
            [0.83, 0.87, 0.98, 0.14 * alpha]
        };
        let accent = if has_custom_bg && meta_fg[3] > 0.1 {
            meta_fg
        } else if has_custom_bg && meta_border[3] > 0.1 {
            meta_border
        } else {
            [0.62, 0.72, 1.0, 1.0]
        };

        // 柔和背影
        cmds.push(UiDrawCommand::Quad {
            rect: [
                menu_rect[0] - 2.0,
                menu_rect[1] + 5.0,
                menu_rect[2] + 4.0,
                menu_rect[3] + 4.0,
            ],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: shadow_col,
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: if radius > 0.5 { radius + 2.0 } else { 0.0 },
            texture: None,
        });
        // 主下拉面板底板（自适应节点自身背景/边框/主题色，无自定义背景时兜底经典深蓝档案面板）
        cmds.push(UiDrawCommand::Quad {
            rect: menu_rect,
            uv: [0.0, 0.0, 1.0, 1.0],
            color: panel_bg,
            border_color: panel_border,
            border_width: 1.0,
            radius,
            texture: None,
        });
        // 顶部 1px 细高光
        cmds.push(UiDrawCommand::Quad {
            rect: [menu_rect[0] + 1.0, menu_rect[1] + 1.0, menu_rect[2] - 2.0, 1.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: top_highlight,
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });

        for (i, opt) in options.iter().enumerate() {
            let opt_uid = format!("{}/__opt#{i}", open_snapshot.uid);
            let opt_rect = [
                menu_rect[0] + pad,
                menu_rect[1] + pad + i as f32 * item_h,
                menu_rect[2] - pad * 2.0,
                item_h,
            ];
            let hover_t = self.hover_blend.get(&opt_uid).copied().unwrap_or(0.0);

            self.hit_targets.push(HitTarget {
                node_uid: opt_uid,
                rect: opt_rect,
                clip: None,
                action: Some(opt.action.clone()),
                widget: Some("dropdown_option".into()),
                model: Some(open_snapshot.model.clone()),
                classes: vec!["settings-dropdown-option".into()],
                selected: opt.selected,
                dropdown_meta: None,
            });

            let bg_a = if hover_t > 0.01 {
                (0.14 + 0.14 * hover_t) * alpha
            } else if opt.selected {
                0.12 * alpha
            } else {
                0.0
            };
            if bg_a > 0.004 {
                let opt_bg = if has_custom_bg {
                    [accent[0], accent[1], accent[2], bg_a]
                } else {
                    [0.56, 0.67, 0.98, bg_a]
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: opt_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: opt_bg,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: if radius > 0.5 { 2.0 } else { 0.0 },
                    texture: None,
                });
            }

            // 选中项样式：SKS 主题右侧 ✓ 对勾；经典主题保留左竖条 + 右标记点
            if opt.selected {
                if state.is_sks_project {
                    let check_glyphs = self.text.layout_text(
                        "✓",
                        [opt_rect[0] + opt_rect[2] - 20.0, opt_rect[1], 16.0, item_h],
                        [0.0; 4],
                        "SourceHanSansCN-Bold, PingFang SC",
                        12.5,
                        700,
                        item_h,
                        0.0,
                        "center",
                        [accent[0], accent[1], accent[2], 0.95 * alpha],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !check_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: check_glyphs });
                    }
                } else {
                    cmds.push(UiDrawCommand::Quad {
                        rect: [opt_rect[0] + 2.0, opt_rect[1] + 7.0, 2.5, item_h - 14.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [accent[0], accent[1], accent[2], 0.92 * alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: if radius > 0.5 { 1.0 } else { 0.0 },
                        texture: None,
                    });
                    let dot_col = if has_custom_bg {
                        [accent[0], accent[1], accent[2], 0.92 * alpha]
                    } else {
                        [0.76, 0.83, 1.0, 0.95 * alpha]
                    };
                    cmds.push(UiDrawCommand::Quad {
                        rect: [
                            opt_rect[0] + opt_rect[2] - 14.0,
                            opt_rect[1] + item_h * 0.5 - 2.5,
                            5.0,
                            5.0,
                        ],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: dot_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: if radius > 0.5 { 2.5 } else { 0.0 },
                        texture: None,
                    });
                }
            }

            let text_col = if is_light {
                let fg = if meta_fg[3] > 0.1 {
                    meta_fg
                } else {
                    [0.28, 0.22, 0.18, 1.0]
                };
                let sel_c = open_snapshot.meta.active_color.unwrap_or(fg);
                let hov_c = open_snapshot.meta.hover_color.unwrap_or(sel_c);
                let base_c = if opt.selected {
                    [sel_c[0], sel_c[1], sel_c[2], 0.96 * alpha]
                } else {
                    [fg[0], fg[1], fg[2], 0.82 * alpha]
                };
                if hover_t > 0.01 {
                    lerp_color(base_c, [hov_c[0], hov_c[1], hov_c[2], alpha], hover_t)
                } else {
                    base_c
                }
            } else if has_custom_bg && meta_fg[3] > 0.1 {
                let norm = [meta_fg[0], meta_fg[1], meta_fg[2], 0.86 * alpha];
                let default_hi = [
                    (meta_fg[0] + 0.12).min(1.0),
                    (meta_fg[1] + 0.12).min(1.0),
                    (meta_fg[2] + 0.12).min(1.0),
                    alpha,
                ];
                let sel_hi = open_snapshot
                    .meta
                    .active_color
                    .map(|c| [c[0], c[1], c[2], alpha])
                    .unwrap_or(default_hi);
                let hov_hi = open_snapshot
                    .meta
                    .hover_color
                    .map(|c| [c[0], c[1], c[2], alpha])
                    .unwrap_or(sel_hi);
                if hover_t > 0.01 {
                    lerp_color(if opt.selected { sel_hi } else { norm }, hov_hi, hover_t)
                } else if opt.selected {
                    sel_hi
                } else {
                    norm
                }
            } else if hover_t > 0.01 {
                lerp_color(
                    if opt.selected {
                        [0.95, 0.97, 1.0, alpha]
                    } else {
                        [0.74, 0.79, 0.90, alpha]
                    },
                    [1.0, 1.0, 1.0, alpha],
                    hover_t,
                )
            } else if opt.selected {
                [0.95, 0.97, 1.0, alpha]
            } else {
                [0.74, 0.79, 0.90, alpha]
            };
            let text_glow = if !is_light
                && !has_custom_bg
                && !state.is_sks_project
                && (hover_t > 0.05 || opt.selected)
            {
                Some([0.494, 0.604, 1.0, (0.28 + 0.25 * hover_t) * alpha])
            } else {
                None
            };
            let glyphs = self.text.layout_text(
                &opt.label,
                opt_rect,
                [0.0, 22.0, 0.0, 11.0],
                &open_snapshot.meta.font_family,
                open_snapshot.meta.font_size,
                open_snapshot.meta.font_weight,
                (open_snapshot.meta.font_size * 1.4).max(18.0),
                0.0,
                "left",
                text_col,
                text_glow,
                None,
                true,
                true,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }
    }
}

pub(crate) fn dropdown_options_for_model(model: &str, state: &UiState) -> (String, Vec<DropdownOption>) {
    match model {
        "settings.graphics_backend" => {
            let mut opts = vec![DropdownOption {
                label: GraphicsBackendChoice::Auto.label().into(),
                action: "set_backend:auto".into(),
                selected: state.settings.graphics_backend == GraphicsBackendChoice::Auto,
            }];
            let order = [
                (GraphicsBackendChoice::Dx12, "set_backend:dx12"),
                (GraphicsBackendChoice::Vulkan, "set_backend:vulkan"),
                (GraphicsBackendChoice::Metal, "set_backend:metal"),
                (GraphicsBackendChoice::Opengl, "set_backend:opengl"),
            ];
            for (choice, act) in order {
                if state.settings.supported_backends.contains(&choice) {
                    opts.push(DropdownOption {
                        label: choice.label().into(),
                        action: act.into(),
                        selected: state.settings.graphics_backend == choice,
                    });
                }
            }
            let current_label = if state.settings.graphics_backend == GraphicsBackendChoice::Auto
                && !state.settings.active_backend_name.is_empty()
            {
                format!("自动 ({})", state.settings.active_backend_name)
            } else {
                state.settings.graphics_backend.label().into()
            };
            (current_label, opts)
        }
        "settings.script_language" => {
            let cur = state.settings.script_language.as_str();
            let items = [
                ("zhs", "简体中文"),
                ("zhc", "繁體中文"),
                ("en", "English"),
                ("jp", "日本語"),
                ("ko", "한국어"),
            ];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_script_language:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "简体中文".into());
            (current_label, opts)
        }
        "settings.dialogue_font" => {
            let cur = state.settings.dialogue_font.as_str();
            let items = [
                ("source_han_sans", "思源黑体"),
                ("chill_jinshu", "寒蝉锦书宋"),
            ];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_dialogue_font:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "思源黑体".into());
            (current_label, opts)
        }
        "settings.menu_display_mode" => {
            let cur = state.settings.menu_display_mode.as_str();
            let items = [("fullscreen", "铺满"), ("windowed", "窗口")];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_menu_display_mode:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "铺满".into());
            (current_label, opts)
        }
        "settings.aspect_ratio" => {
            let cur = state.settings.aspect_ratio.as_str();
            let items = [("16:9", "16:9"), ("16:10", "16:10"), ("5:4", "5:4")];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_aspect_ratio:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "16:9".into());
            (current_label, opts)
        }
        "settings.mouse_wheel_mode" => {
            let cur = state.settings.mouse_wheel_mode.as_str();
            let items = [("rollback", "回退剧情"), ("history", "打开观看记录")];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_mouse_mode:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "打开观看记录".into());
            (current_label, opts)
        }
        "settings.fast_forward_mode" => {
            let cur = state.settings.fast_forward_mode.as_str();
            let items = [("read", "已读"), ("force", "强制")];
            let opts = items
                .iter()
                .map(|&(code, label)| DropdownOption {
                    label: label.into(),
                    action: format!("set_fast_forward_mode:{code}"),
                    selected: cur == code,
                })
                .collect();
            let current_label = items
                .iter()
                .find(|&&(code, _)| code == cur)
                .map(|&(_, label)| label.to_string())
                .unwrap_or_else(|| "已读".into());
            (current_label, opts)
        }
        "flowchart.chapter" => {
            let cur = state.flowchart.chapter.as_str();
            if !state.flowchart.chapters.is_empty() {
                let opts = state
                    .flowchart
                    .chapters
                    .iter()
                    .map(|ch| DropdownOption {
                        label: ch.label.clone(),
                        action: format!("flowchart_chapter:{}", ch.id),
                        selected: ch.id == cur,
                    })
                    .collect();
                (state.flowchart.chapter_label(), opts)
            } else {
                let items = [("prologue", "第0章"), ("chapter1", "第一章")];
                let opts = items
                    .iter()
                    .map(|&(code, label)| DropdownOption {
                        label: label.into(),
                        action: format!("flowchart_chapter:{code}"),
                        selected: cur == code,
                    })
                    .collect();
                let current_label = items
                    .iter()
                    .find(|&&(code, _)| code == cur)
                    .map(|&(_, label)| label.to_string())
                    .unwrap_or_else(|| "第0章".into());
                (current_label, opts)
            }
        }
        _ => (state.resolve_string(model), Vec::new()),
    }
}
