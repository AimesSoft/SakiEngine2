mod chrome;
mod list_layout;
mod text_node;

use saki_renderer::{SakiRenderer, UiCompositeLayer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::anim::{
    ease_in_out, ease_out_back, ease_out_cubic, ease_out_expo, ease_out_quart, eval_builtin_anim,
};
use crate::bindings::{eval_visibility, interpolate_item_template};
use crate::geom::{
    compute_cover_uv, draw_scrollbar_thumb, horizontal_flow_stride, is_horizontal_flow_child,
    is_vertical_flow_child,
};
use crate::render::chrome::ChromeRenderArgs;
use crate::render::list_layout::ListLayoutArgs;
use crate::render::text_node::TextNodeRenderArgs;
use crate::theme::{has_class, is_mm_theme_icon_node, is_tooltip_node, lerp_sks_dark_color};
use crate::types::{
    CustomListItem, CustomUiData, DialogueVisualMode, DropdownMeta, HitTarget, RenderCtx,
    THEME_ICON_SECS,
};
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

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

impl NativeUiRuntime {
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
    ) -> f32 {
        if state.is_sks_project && has_class(node, "dlg-next-arrow") {
            return 0.0;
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
            return 0.0;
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
                    return 0.0;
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
                        return 0.0;
                    }
                    theme_alpha_mul = 1.0;
                } else if has_class(node, "mm-bg-dark") {
                    if t <= 0.001 {
                        return 0.0;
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
                            return 0.0;
                        }
                        theme_alpha_mul = 1.0 - icon_p;
                        theme_rot_rad = (1.0 - icon_p) * std::f32::consts::TAU;
                    }
                } else {
                    theme_alpha_mul = if is_dark_node { t } else { 1.0 - t };
                    if theme_alpha_mul < 0.005 {
                        return 0.0;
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
                return 0.0;
            }

            // ADV 面板在刚退出 NVL 的前半程暂缓显现，避免与淡出中的 NVL 叠字，随后重播入场动效
            if is_adv_panel && ctx.interactive {
                if self.adv_delay_after_nvl > 0.0 {
                    return 0.0;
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

        // 若是设置/帮助/鉴赏分页组，子项进场改用 tab_elapsed 以在切分页时重播错峰动效
        let is_tab_group = node.binding.visible.as_deref().is_some_and(|v| {
            v.contains("settings.tab")
                || v.contains("settings.help_tab")
                || v.contains("gallery.tab")
        });
        let local_elapsed = if let Some(ov) = override_anim_elapsed {
            ov
        } else if is_tab_group && ctx.interactive {
            self.tab_elapsed
        } else {
            ctx.anim_elapsed
        };

        let (anim_dx, anim_dy, anim_scale, anim_alpha) = eval_builtin_anim(
            node.binding.anim.as_deref(),
            local_elapsed,
            self.clock,
            ctx.stagger_index,
        );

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
        let is_interactive_node = !node.style.pointer_events_none
            && (resolved_action.is_some()
                || matches!(
                    eff_widget_str,
                    Some("button" | "slider" | "toggle" | "checkbox" | "dropdown" | "input")
                ));
        let is_own_interactive = !node.style.pointer_events_none
            && (node.binding.action.is_some() || eff_widget_str.is_some());

        let own_hover_t = if ctx.interactive {
            self.hover_blend.get(&uid).copied().unwrap_or(0.0)
        } else {
            0.0
        };
        let eff_hover_t = if is_own_interactive {
            own_hover_t
        } else {
            own_hover_t.max(ctx.inherited_hover_t)
        };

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

        // QuickMenu 自动隐藏水平收缩位移（整棵 .qm-bar 子树含命中区同步左移）
        let qm_dx = if has_class(node, "qm-bar") && self.qm_slide_t > 0.001 {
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

        // 悬停位移（例如 `.choice-action:hover` 右滑 +6px，`.choice-arrow` 右滑 +4px）
        let hover_dx = node.style.hover_translate[0] * eff_hover_t;
        let hover_dy = node.style.hover_translate[1] * eff_hover_t;

        let unscaled_x = node.rect[0] + ctx.offset[0] + anim_dx + hover_dx + tip_dx + qm_dx;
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

        // 说话人名牌动态宽度：对带不透明背景的 dialogue.speaker 按当前文本实测宽动态扩张（至少原烘焙宽或文本宽+12px）
        let is_speaker_badge = has_class(node, "dlg-speaker")
            || node.binding.bind.as_deref() == Some("dialogue.speaker");
        let is_dynamic_speaker_badge = node.binding.bind.as_deref() == Some("dialogue.speaker")
            && node.baked_skin.is_none()
            && node.style.background[3] > 0.5;
        if is_dynamic_speaker_badge && !state.dialogue.speaker.is_empty() {
            let measured_w = self.text.measure_text_width(
                &state.dialogue.speaker,
                &node.style.font_family,
                node.style.font_size * eff_scale[1],
                ctx.pixel_scale,
            );
            let char_cnt = state.dialogue.speaker.chars().count();
            let ls_extra = if char_cnt > 1 {
                node.style.letter_spacing.max(0.0) * eff_scale[0] * (char_cnt - 1) as f32
            } else {
                0.0
            };
            let h_pad = ((node.style.padding[1] + node.style.padding[3]) * eff_scale[0]).max(12.0);
            let needed_w = (measured_w + ls_extra + h_pad).ceil();
            rect[2] = rect[2].max(needed_w);
        }

        // Toast 动态宽度自适应：防止较长提示文案（如「已保存到档位 1-1」）贴死或溢出右框线
        if let Some(toast_state) = &state.toast {
            if !toast_state.message.is_empty() {
                let toast_child = node
                    .children
                    .iter()
                    .find(|c| c.binding.bind.as_deref() == Some("toast.message"));
                if let Some(tc) = toast_child {
                    let measured_w = self.text.measure_text_width(
                        &toast_state.message,
                        &tc.style.font_family,
                        tc.style.font_size,
                        ctx.pixel_scale,
                    );
                    let h_pad = (node.style.padding[1] + node.style.padding[3]).max(24.0);
                    let needed_w = (measured_w + h_pad + 4.0).ceil();
                    if needed_w > rect[2] {
                        let delta = needed_w - rect[2];
                        if rect[0] + rect[2] > 900.0 {
                            rect[0] = (rect[0] - delta).max(16.0);
                        }
                        rect[2] = needed_w;
                    }
                } else if node.binding.bind.as_deref() == Some("toast.message") {
                    let measured_w = self.text.measure_text_width(
                        &toast_state.message,
                        &node.style.font_family,
                        node.style.font_size,
                        ctx.pixel_scale,
                    );
                    let needed_w = (measured_w + 4.0).ceil();
                    if needed_w > rect[2] {
                        let delta = needed_w - rect[2];
                        if rect[0] + rect[2] > 900.0 {
                            rect[0] = (rect[0] - delta).max(28.0);
                        }
                        rect[2] = needed_w;
                    }
                }
            }
        }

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
            * ctx.alpha_mul)
            .clamp(0.0, 1.0);
        if alpha <= 0.004 {
            return 0.0;
        }

        // 注册交互命中区域（离场中的屏幕不注册命中区）
        if ctx.interactive && is_interactive_node {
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

        // 原生交互式剧情流程图画布（`.fc-canvas` / `part="flowchart-canvas"`）
        if node.binding.part.as_deref() == Some("flowchart-canvas")
            || has_class(node, "fc-canvas")
        {
            if ctx.interactive {
                self.flowchart_canvas_rect = Some(rect);
            }
            self.render_flowchart_canvas(node, rect, alpha, ctx, state, cmds);
            return 0.0;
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
            return 0.0;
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
                        return 0.0;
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
                    return 0.0;
                }
                _ => {}
            }
        }

        // 说话人名块从左到右擦除裁剪（settings.speaker_animation == true 且擦除动画进行中）
        let speaker_wipe_clip = is_speaker_badge
            && state.settings.speaker_animation
            && self.speaker_wipe_t < 0.999
            && !uid_prefix.starts_with("leave/");
        if speaker_wipe_clip {
            let clip_w = (rect[2] * ease_out_quart(self.speaker_wipe_t)).max(0.0);
            cmds.push(UiDrawCommand::PushClip([rect[0], rect[1], clip_w, rect[3]]));
        }

        // 节点外观与装饰绘制（阴影、外发光、烘焙皮肤/背景/毛玻璃/四边边线/图片/指示条/下划线）
        self.render_node_chrome(
            &ChromeRenderArgs {
                node,
                rect,
                alpha,
                own_hover_t,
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

        // 专用原生控件绘制：Slider / Toggle / Input / Dropdown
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
            if speaker_wipe_clip {
                cmds.push(UiDrawCommand::PopClip);
            }
            return 0.0;
        }

        // `.hover-invert-sweep` 悬停纯白反相横扫裁剪框（同步传递给自身与子标签文字节点）
        let own_invert_clip = if has_class(node, "hover-invert-sweep") && !is_selected && own_hover_t > 0.005 {
            let sweep_w = (rect[2] * ease_out_expo(own_hover_t)).clamp(0.0, rect[2]);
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
                ctx,
            },
            state,
            renderer,
            cmds,
        );

        // 列表容器 `data-saki-for` 动态展开
        if let Some(for_src) = &node.binding.for_source {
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
                    ctx,
                },
                state,
                custom,
                renderer,
                cmds,
            );
            if speaker_wipe_clip {
                cmds.push(UiDrawCommand::PopClip);
            }
            return delta;
        }

        // 普通滚动容器或子节点递归（向下传播交互容器的 hover/selected 发光与文字颜色）
        let is_scroll = node.style.overflow_scroll || eff_widget_str == Some("scroll");
        let scroll_y = if is_scroll {
            self.scroll_offsets.get(&uid).copied().unwrap_or(0.0)
        } else {
            0.0
        };
        // 磁吸底沿滑动标尺（`.magnetic-bar`）：追踪容器内当前悬停/激活按钮的 [x, w]，指数阻尼平滑滑动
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
            let k = 1.0 - (-18.0 * dt).exp();
            let state_entry = self
                .magnetic_bar_rails
                .entry(uid.clone())
                .or_insert([rect[0], 0.0, 0.0]);
            if let Some([tx, tw]) = active_target {
                if state_entry[2] <= 0.01 || state_entry[1] <= 0.5 {
                    state_entry[0] = tx;
                    state_entry[1] = tw;
                } else {
                    state_entry[0] += (tx - state_entry[0]) * k;
                    state_entry[1] += (tw - state_entry[1]) * k;
                }
                state_entry[2] += (1.0 - state_entry[2]) * k;
            } else {
                state_entry[2] += (0.0 - state_entry[2]) * k;
                if state_entry[2] < 0.005 {
                    state_entry[2] = 0.0;
                }
            }
            let [cur_x, cur_w, cur_a] = *state_entry;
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
            cmds.push(UiDrawCommand::PushClip(rect));
        }

        let child_clip = if is_scroll { Some(rect) } else { ctx.clip };
        let child_offset = [
            ctx.offset[0] + anim_dx + hover_dx + tip_dx + qm_dx,
            ctx.offset[1] + anim_dy + hover_dy - scroll_y,
        ];
        let propagate_hover = is_interactive_node || ctx.inherited_hover_t > 0.0;
        let child_hover_t = if propagate_hover { eff_hover_t } else { 0.0 };
        let child_hover_col = if is_interactive_node {
            node.style.hover_color.or(ctx.inherited_hover_color)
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
                    if let Some(&hv) = self.hover_blend.get(&ch_uid) {
                        if hv > max_h {
                            max_h = hv;
                        }
                    }
                }
            }
            max_h
        } else {
            0.0
        };

        let child_in_qm = ctx.in_quick_menu || has_class(node, "qm-btn");
        let child_in_mm_theme_btn = ctx.in_mm_theme_btn || has_class(node, "mm-theme-btn");
        let track_flow_dy = is_scroll
            || has_class(node, "gal-char-controls")
            || node.children.iter().any(|ch| ch.binding.for_source.is_some());
        let track_flow_dx = node.children.len() >= 2
            && node.children.iter().any(|ch| ch.binding.visible.is_some());
        let mut flow_dy = 0.0f32;
        let mut flow_dx = 0.0f32;
        for (ci, ch) in node.children.iter().enumerate() {
            let cur_flow_dy = if track_flow_dy { flow_dy } else { 0.0 };
            let is_h_flow = track_flow_dx && is_horizontal_flow_child(&node.children, ci);
            let cur_flow_dx = if is_h_flow { flow_dx } else { 0.0 };
            let cur_child_offset = [child_offset[0] + cur_flow_dx, child_offset[1] + cur_flow_dy];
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
                    if is_tab_group { ci } else { ctx.stagger_index },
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
                if is_tab_group { ci } else { ctx.stagger_index },
                child_in_mm_theme_btn,
                child_in_qm,
            );
            child_ctx.inherited_hover_t = child_hover_t;
            child_ctx.inherited_hover_color = child_hover_col;
            child_ctx.inherited_hover_text_glow = child_hover_glow;
            child_ctx.inherited_hover_invert_clip = eff_invert_clip;
            child_ctx.inherited_selected = child_sel;
            child_ctx.inherited_active_color = child_active_col;
            child_ctx.inherited_active_text_glow = child_active_glow;
            child_ctx.sibling_hover_t = sibling_hover_t;
            child_ctx.pill_width_override = child_pill_w;
            let cond_hidden = ch.binding.visible.as_deref().is_some_and(|v| {
                let t = v.trim();
                t != "custom.tw_cursor"
                    && t != "main_menu.is_light"
                    && t != "main_menu.is_dark"
                    && !eval_visibility(v, state, item_ctx)
            });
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
                    flow_dy += ch_delta;
                }
            }
            if is_h_flow_hidden {
                flow_dx -= horizontal_flow_stride(&node.children, ci);
            }
        }

        // 磁吸底沿滑动标尺（`.magnetic-bar`）：追踪容器内当前悬停/激活按钮的 [x, w]，指数阻尼平滑滑动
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
            let k = 1.0 - (-18.0 * dt).exp();
            let state_entry = self
                .magnetic_bar_rails
                .entry(uid.clone())
                .or_insert([rect[0], 0.0, 0.0]);
            if let Some([tx, tw]) = active_target {
                if state_entry[2] <= 0.01 || state_entry[1] <= 0.5 {
                    state_entry[0] = tx;
                    state_entry[1] = tw;
                } else {
                    state_entry[0] += (tx - state_entry[0]) * k;
                    state_entry[1] += (tw - state_entry[1]) * k;
                }
                state_entry[2] += (1.0 - state_entry[2]) * k;
            } else {
                state_entry[2] += (0.0 - state_entry[2]) * k;
                if state_entry[2] < 0.005 {
                    state_entry[2] = 0.0;
                }
            }
            let [cur_x, cur_w, cur_a] = *state_entry;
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
        }
        if speaker_wipe_clip {
            cmds.push(UiDrawCommand::PopClip);
        }
        if !is_scroll && track_flow_dy {
            flow_dy
        } else {
            0.0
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
