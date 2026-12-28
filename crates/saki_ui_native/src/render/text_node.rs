use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::geom::{
    ellipsize_multiline_to_height, ellipsize_styled_text_to_width, lerp_color, rect_intersect,
};
use crate::text;
use crate::theme::{has_any_class, has_class, lerp_sks_dark_color};
use crate::types::{CustomListItem, RenderCtx};
use crate::NativeUiRuntime;

pub(super) struct TextNodeRenderArgs<'a> {
    pub(super) node: &'a CompiledNode,
    pub(super) rect: [f32; 4],
    pub(super) eff_scale: [f32; 2],
    pub(super) alpha: f32,
    pub(super) eff_hover_t: f32,
    pub(super) is_selected: bool,
    pub(super) is_speaker_badge: bool,
    pub(super) is_dynamic_speaker_badge: bool,
    pub(super) eff_widget_str: Option<&'a str>,
    pub(super) item_ctx: Option<&'a CustomListItem>,
    pub(super) hover_invert_clip: Option<[f32; 4]>,
    pub(super) ctx: RenderCtx,
}

impl NativeUiRuntime {
    /// 无副作用解析节点在当前状态下的文本内容，供父容器预测动态文本宽度与正文渲染共同复用。
    pub(super) fn resolve_node_text(
        &self,
        node: &CompiledNode,
        state: &UiState,
        item_ctx: Option<&CustomListItem>,
    ) -> Option<String> {
        if node.tag == "img" {
            return None;
        }
        if node.binding.bind.as_deref() == Some("custom.typewriter_preview") {
            let s = self.current_tw_preview_text(state);
            return if s.is_empty() { None } else { Some(s) };
        }
        if matches!(
            node.binding.bind.as_deref(),
            Some("controls_key_echo" | "custom.controls_key_echo" | "settings.controls_key_echo")
        ) {
            return Some(self.controls_key_echo.clone());
        }
        if let Some(bind_path) = &node.binding.bind {
            if let Some(item_key) = bind_path.strip_prefix("item.") {
                item_ctx.and_then(|it| it.fields.get(item_key).cloned())
            } else if matches!(
                bind_path.as_str(),
                "dialogue.text" | "dialogue.rich_text" | "dialogue.speaker"
            ) && !state.dialogue.visible
            {
                None
            } else if bind_path == "dialogue.text"
                && text::has_rich_size_tag(&state.dialogue.rich_text)
            {
                let s = text::slice_rich_text_by_chars(
                    &state.dialogue.rich_text,
                    state.dialogue.visible_chars,
                );
                if s.is_empty() { None } else { Some(s) }
            } else if bind_path == "custom.main_menu_copyright" {
                Some(
                    state
                        .custom
                        .get("main_menu_copyright")
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| "Ⓒ Copyright 2023-2026 Aimes Soft".into()),
                )
            } else if bind_path == "custom.menu_display_desc" {
                let mode_lbl = if state.settings.menu_display_mode == "windowed" {
                    "窗口"
                } else {
                    "铺满"
                };
                Some(format!("控制菜单页面的显示范围模式 (当前: {mode_lbl})"))
            } else if bind_path == "custom.dev_log_file_path" {
                state
                    .custom
                    .get("dev_log_file_path")
                    .filter(|s| !s.is_empty())
                    .map(|p| {
                        if p.starts_with("当前日志文件") {
                            p.clone()
                        } else {
                            format!("当前日志文件: {p}")
                        }
                    })
            } else if bind_path == "save.footer_hint" && state.is_sks_project {
                let base = state.resolve_string(bind_path);
                if base.contains("已显示") {
                    Some(base)
                } else {
                    let total = state.save_slots.len().max(24);
                    let used = state.save_slots.iter().filter(|s| s.exists).count();
                    Some(format!(
                        "{base}  ·  已显示 {total} 个存档位  ·  已使用 {used} 个"
                    ))
                }
            } else if bind_path == "gallery.char_expression" && state.is_sks_project {
                let expr_name = state.resolve_string(bind_path);
                if expr_name.is_empty() || expr_name.starts_with("姿势 ") {
                    if expr_name.is_empty() {
                        None
                    } else {
                        Some(expr_name)
                    }
                } else {
                    Some(format!(
                        "姿势 {}  ·  {expr_name}",
                        state.gallery.char_outfit + 1
                    ))
                }
            } else {
                let s = state.resolve_string(bind_path);
                if s.is_empty() {
                    node.static_text
                        .clone()
                        .filter(|_| bind_path.starts_with("custom."))
                } else {
                    Some(s)
                }
            }
        } else {
            node.static_text.clone()
        }
    }

    /// 解析节点最终生效的字体家族（供排版渲染与父盒预测宽共用）。
    pub(super) fn resolve_node_font_family<'a>(node: &'a CompiledNode, state: &UiState) -> &'a str {
        if state.settings.dialogue_font == "chill_jinshu"
            && matches!(
                node.binding.bind.as_deref(),
                Some("dialogue.text" | "custom.typewriter_preview")
            )
        {
            "ChillJinshuSongPro_Soft"
        } else {
            node.style.font_family.as_str()
        }
    }

    pub(super) fn render_node_text(
        &mut self,
        args: &TextNodeRenderArgs<'_>,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let eff_scale = args.eff_scale;
        let alpha = args.alpha;
        let eff_hover_t = args.eff_hover_t;
        let is_selected = args.is_selected;
        let ctx = args.ctx;

        // 动态/静态文本绘制（<img> 不把 item.thumb 路径当文本画出来）
        let is_tw_preview_bind = node.binding.bind.as_deref() == Some("custom.typewriter_preview");
        let is_dialogue_text_bind = matches!(
            node.binding.bind.as_deref(),
            Some("dialogue.text" | "dialogue.rich_text")
        );
        if is_tw_preview_bind {
            self.tw_preview_active = true;
        }
        let resolved_text = self.resolve_node_text(node, state, args.item_ctx);

        let Some(txt) = resolved_text else {
            // 实时打字演示第 0 字空帧时仍绘制行首 9×19px 纯白方块光标（820ms steps(2) 持续闪烁）
            if is_tw_preview_bind && has_class(node, "block-cursor") {
                self.inline_block_cursor_active = true;
                let blink_on = ((self.clock / 0.41).floor() as i32 % 2) == 0;
                if blink_on {
                    let cur_x = (rect[0] + node.style.padding[3] * eff_scale[0]).round();
                    let cur_y = (rect[1] + node.style.padding[0] * eff_scale[1] + 2.0).round();
                    cmds.push(UiDrawCommand::Quad {
                        rect: [cur_x, cur_y, 9.0, 19.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
            return;
        };
        if txt.is_empty() {
            return;
        }

        let mut col = node.style.color;
        let is_kbd_badge =
            node.tag == "kbd" || has_any_class(node, &["keycap-kbd", "s1-kbd", "s1-keycap-key"]);
        if ctx.keycap_inverted {
            col = if is_kbd_badge {
                [1.0, 1.0, 1.0, 1.0]
            } else {
                [0.0, 0.0, 0.0, 1.0]
            };
        } else {
            if is_selected {
                if let Some(ac) = node.style.active_color.or(ctx.inherited_active_color) {
                    col = ac;
                } else if has_any_class(node, &["gal-track-num", "gal-track-title"]) {
                    col = if state.is_sks_project {
                        [0.541, 0.392, 0.325, 1.0]
                    } else {
                        [0.494, 0.604, 1.0, 1.0]
                    };
                } else if has_class(node, "gal-track-play") {
                    col = [1.0, 1.0, 1.0, 1.0];
                }
            }
            if eff_hover_t > 0.01
                && !(is_selected
                    && (node.style.active_color.is_some() || ctx.inherited_active_color.is_some()))
            {
                if let Some(hc) = node.style.hover_color.or(ctx.inherited_hover_color) {
                    col = lerp_color(col, hc, eff_hover_t);
                } else if has_class(node, "hover-brighten") {
                    col = lerp_color(col, [1.0, 1.0, 1.0, 1.0], eff_hover_t);
                }
            }
            if ctx.dark_sks {
                if args.is_speaker_badge && col[0] > 0.92 && col[1] > 0.92 && col[2] > 0.92 {
                    col = lerp_color(col, [0.0, 0.0, 0.0, col[3]], ctx.dark_sks_t);
                } else {
                    col = lerp_sks_dark_color(col, true, ctx.dark_sks_t);
                }
            }
            // 在 .tab-glider-rail 内，白块反色层由 PushClip 实时刀切重绘纯黑；
            // 若选中的 Tab 原本配置了纯黑 active_color，基底文字保持亮白避免滑块尚未覆盖时黑字隐身。
            if ctx.tab_glider_invert_clip.is_some()
                && col[0] < 0.25
                && col[1] < 0.25
                && col[2] < 0.25
            {
                col = [1.0, 1.0, 1.0, 0.72];
            }
        }
        col[3] *= alpha;

        let base_glow = if is_selected {
            node.style
                .active_text_glow
                .or(ctx.inherited_active_text_glow)
                .or(node.style.text_glow)
        } else {
            node.style.text_glow
        };
        let hover_glow_src = node.style.hover_text_glow.or(ctx.inherited_hover_text_glow);
        let glow = if eff_hover_t > 0.02 {
            if let Some(hg) = hover_glow_src {
                let base = base_glow.unwrap_or([hg[0], hg[1], hg[2], 0.0]);
                Some(lerp_color(base, hg, eff_hover_t))
            } else {
                base_glow
            }
        } else {
            base_glow
        };

        let is_tw = node
            .binding
            .anim
            .as_deref()
            .is_some_and(|a| a.contains("char-blur"))
            || args.eff_widget_str == Some("typewriter");
        let char_blur = if is_tw_preview_bind {
            if state.settings.typewriter_blur {
                self.tw_preview_fade.fade_state(self.clock, 0)
            } else {
                None
            }
        } else if is_tw && state.settings.typewriter_blur && !state.dialogue.skip_mode {
            self.dialogue_tw_fade.fade_state(self.clock, 0)
        } else {
            None
        };

        let scaled_font_size = node.style.font_size * eff_scale[1];
        let scaled_line_height = if node.style.line_height > 4.0 {
            node.style.line_height * eff_scale[1]
        } else {
            node.style.line_height
        };
        let scaled_padding = [
            node.style.padding[0] * eff_scale[1],
            node.style.padding[1] * eff_scale[0],
            node.style.padding[2] * eff_scale[1],
            node.style.padding[3] * eff_scale[0],
        ];
        let eff_line_h = if scaled_line_height > 4.0 {
            scaled_line_height
        } else {
            scaled_font_size * scaled_line_height.max(1.2)
        };
        let inner_h = (rect[3] - scaled_padding[0] - scaled_padding[2]).max(0.0);
        let is_rev_text = has_any_class(node, &["rev-text", "hist-text"]);
        let is_rev_head_part = has_any_class(node, &["rev-idx", "rev-speaker"]);
        let is_multiline_text_slot = is_tw_preview_bind
            || is_rev_text
            || is_dialogue_text_bind
            || args.eff_widget_str == Some("typewriter");
        // 兼容历史 v1/v2 未重烘清单：旧烘焙器曾对“定宽、未定高、可换行、单行占位文本”的动态段落
        // 误标 `v_center = true`，运行时据此误判为单行缩字并禁用自动换行。
        let is_legacy_wrappable_block_bind = self.manifest.version < 3
            && node.binding.bind.is_some()
            && node.tag != "button"
            && !args.is_dynamic_speaker_badge
            && ctx.pill_width_override.is_none()
            && node.style.width_fixed
            && !node.style.height_fixed
            && !node.style.no_wrap
            && !node.style.text_ellipsis;
        let vcenter = if is_multiline_text_slot || is_legacy_wrappable_block_bind {
            false
        } else if self.manifest.baked_with_chrome {
            args.is_dynamic_speaker_badge || node.style.v_center
        } else {
            args.is_dynamic_speaker_badge
                || node.style.v_center
                || (args.eff_widget_str != Some("typewriter")
                    && inner_h <= eff_line_h * 1.6
                    && (node.tag == "button"
                        || (!node.style.width_fixed
                            && matches!(
                                node.tag.as_str(),
                                "span"
                                    | "a"
                                    | "h1"
                                    | "h2"
                                    | "h3"
                                    | "label"
                                    | "strong"
                                    | "small"
                                    | "output"
                            )))
                    && node.children.is_empty())
        };
        let mut text_pad = if args.is_dynamic_speaker_badge {
            [
                0.0,
                scaled_padding[1].max(6.0),
                0.0,
                scaled_padding[3].max(6.0),
            ]
        } else {
            scaled_padding
        };
        if is_rev_text
            && state.is_sks_project
            && args.item_ctx.is_some_and(|it| {
                it.fields.get("has_speaker").map(String::as_str) != Some("true")
            })
        {
            text_pad[3] += 10.67 * eff_scale[0];
        }
        let text_align = if args.is_dynamic_speaker_badge || ctx.pill_width_override.is_some() {
            "center"
        } else {
            node.style.text_align.as_str()
        };
        let no_wrap = if is_multiline_text_slot {
            false
        } else if is_rev_head_part {
            true
        } else {
            args.is_dynamic_speaker_badge
                || ctx.pill_width_override.is_some()
                || node.style.no_wrap
        };
        let eff_font_weight = if is_selected && has_class(node, "gal-track-title") {
            node.style.font_weight.max(700)
        } else {
            node.style.font_weight
        };
        let font_family = Self::resolve_node_font_family(node, state);
        let text_rect = if node.binding.bind.is_some() && rect[2] > 2.0 && rect[3] <= 2.0 {
            [
                rect[0],
                rect[1],
                rect[2],
                (eff_line_h + scaled_padding[0] + scaled_padding[2]).max(16.0),
            ]
        } else {
            rect
        };

        // 第二层：硬边界防溢出兜底（单行缩字/省略号 + 裁剪；定高/overflow_hidden 多行末行省略号 + 裁剪）
        let eff_no_wrap = no_wrap || node.style.text_ellipsis;
        let text_inner_w = (text_rect[2] - text_pad[1] - text_pad[3]).max(0.0);
        let text_inner_h = (text_rect[3] - text_pad[0] - text_pad[2]).max(0.0);
        let is_single_line = eff_no_wrap || (vcenter && text_inner_h < eff_line_h * 1.65);

        let mut eff_txt = txt;
        let mut eff_font_size = scaled_font_size;
        let mut eff_ls = node.style.letter_spacing * eff_scale[0];
        let mut text_overflow_clip: Option<[f32; 4]> = None;

        if is_single_line && text_inner_w > 2.0 && text_rect[3] > 2.0 {
            let is_dynamic_text = node.binding.bind.is_some();
            let overflow_tol = if is_dynamic_text { 0.5 } else { 2.0 };
            let has_rich = text::has_rich_size_tag(&eff_txt);
            let measure_opts = if has_rich {
                text::TextRenderOptions::rich()
            } else {
                text::TextRenderOptions::plain()
            };
            let measured_w = self.text.measure_styled_text_width(
                &eff_txt,
                font_family,
                eff_font_size,
                eff_font_weight,
                eff_ls,
                ctx.pixel_scale,
                measure_opts,
            );
            if measured_w > text_inner_w + overflow_tol {
                let text_box_rect = [
                    text_rect[0] + text_pad[3],
                    text_rect[1],
                    text_inner_w.max(1.0),
                    text_rect[3],
                ];
                text_overflow_clip = Some(text_box_rect);
                if node.style.text_ellipsis {
                    if !has_rich {
                        eff_txt = ellipsize_styled_text_to_width(
                            &mut self.text,
                            &eff_txt,
                            font_family,
                            eff_font_size,
                            eff_font_weight,
                            eff_ls,
                            text_inner_w,
                            ctx.pixel_scale,
                        );
                    }
                } else {
                    const MIN_SHRINK_RATIO: f32 = 0.78;
                    let ratio1 = (text_inner_w / measured_w).clamp(MIN_SHRINK_RATIO, 1.0);
                    let mut cand_fs = (scaled_font_size * ratio1).max(6.0);
                    let mut cand_ls = eff_ls * ratio1;
                    let mut cand_w = self.text.measure_styled_text_width(
                        &eff_txt,
                        font_family,
                        cand_fs,
                        eff_font_weight,
                        cand_ls,
                        ctx.pixel_scale,
                        measure_opts,
                    );
                    if cand_w > text_inner_w + 0.25 && ratio1 > MIN_SHRINK_RATIO {
                        let ratio2 = (ratio1 * (text_inner_w / cand_w) * 0.995)
                            .clamp(MIN_SHRINK_RATIO, ratio1);
                        cand_fs = (scaled_font_size * ratio2).max(6.0);
                        cand_ls = eff_ls * ratio2;
                        cand_w = self.text.measure_styled_text_width(
                            &eff_txt,
                            font_family,
                            cand_fs,
                            eff_font_weight,
                            cand_ls,
                            ctx.pixel_scale,
                            measure_opts,
                        );
                    }
                    eff_font_size = cand_fs;
                    eff_ls = cand_ls;
                    if cand_w > text_inner_w + 0.25 && !has_rich {
                        eff_txt = ellipsize_styled_text_to_width(
                            &mut self.text,
                            &eff_txt,
                            font_family,
                            eff_font_size,
                            eff_font_weight,
                            eff_ls,
                            text_inner_w,
                            ctx.pixel_scale,
                        );
                    }
                }
            }
        } else if !is_single_line
            && (node.style.overflow_hidden || node.style.height_fixed)
            && !is_tw_preview_bind
            && text_inner_w > 4.0
            && text_inner_h > 2.0
        {
            let wrapped_h = self.text.measure_wrapped_height(
                &eff_txt,
                text_inner_w,
                font_family,
                eff_font_size,
                eff_font_weight,
                scaled_line_height,
                eff_ls,
                ctx.pixel_scale,
            );
            if wrapped_h > text_inner_h + 2.0 {
                text_overflow_clip = Some(text_rect);
                if !text::has_rich_size_tag(&eff_txt) {
                    eff_txt = ellipsize_multiline_to_height(
                        &mut self.text,
                        &eff_txt,
                        text_inner_w,
                        text_inner_h,
                        font_family,
                        eff_font_size,
                        eff_font_weight,
                        scaled_line_height,
                        eff_ls,
                        ctx.pixel_scale,
                    );
                }
            }
        }

        let (glyphs, caret_pos) = self.text.layout_text_with_caret(
            &eff_txt,
            text_rect,
            text_pad,
            font_family,
            eff_font_size,
            eff_font_weight,
            scaled_line_height,
            eff_ls,
            text_align,
            col,
            glow,
            char_blur,
            vcenter,
            eff_no_wrap,
            ctx.pixel_scale,
        );
        if !glyphs.is_empty() {
            if let Some(ov_clip) = text_overflow_clip {
                cmds.push(UiDrawCommand::PushClip(ov_clip));
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
                cmds.push(UiDrawCommand::PopClip);
            } else {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }
        // 悬停扫白反相 & 顶部 S1 滑动白块实时像素级文字反色：在白块裁剪框内用纯黑重绘文字
        let active_invert_clip = args.hover_invert_clip.or_else(|| {
            ctx.tab_glider_invert_clip
                .filter(|slab| rect_intersect(*slab, text_rect).is_some())
        });
        if let Some(sweep_clip) = active_invert_clip {
            let eff_sweep_clip = match text_overflow_clip {
                Some(ov_clip) => rect_intersect(sweep_clip, ov_clip),
                None => Some(sweep_clip),
            };
            if let Some(clip_r) = eff_sweep_clip {
                let inv_glyphs = self.text.layout_text(
                    &eff_txt,
                    text_rect,
                    text_pad,
                    font_family,
                    eff_font_size,
                    eff_font_weight.max(600),
                    scaled_line_height,
                    eff_ls,
                    text_align,
                    [0.0, 0.0, 0.0, alpha],
                    None,
                    char_blur,
                    vcenter,
                    eff_no_wrap,
                    ctx.pixel_scale,
                );
                if !inv_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::PushClip(clip_r));
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: inv_glyphs });
                    cmds.push(UiDrawCommand::PopClip);
                }
            }
        }
        // 静音态数字删除线（.audio-mute-strike）：在数字节点中心横穿 2px 纯白删除线
        if has_class(node, "audio-mute-strike") && state.settings.all_muted {
            let measured_w = self.text.measure_styled_text_width(
                &eff_txt,
                font_family,
                eff_font_size,
                eff_font_weight,
                eff_ls,
                ctx.pixel_scale,
                text::TextRenderOptions::plain(),
            );
            let strike_w = measured_w.clamp(16.0, rect[2]).ceil() + 4.0;
            let strike_x = match text_align {
                "right" => (rect[0] + rect[2] - text_pad[1] - strike_w).max(rect[0]),
                "center" => rect[0] + (rect[2] - strike_w) * 0.5,
                _ => rect[0] + text_pad[3],
            };
            let strike_y = (rect[1] + rect[3] * 0.5 - 1.0).round();
            cmds.push(UiDrawCommand::Quad {
                rect: [strike_x.round(), strike_y, strike_w, 2.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, (0.86 * ctx.alpha_mul).clamp(0.0, 1.0)],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }
        if let Some([cx, cy, ch]) = caret_pos {
            if is_tw_preview_bind {
                if has_class(node, "block-cursor") {
                    // 实时打字演示行尾 9×19px 纯白方块光标（820ms steps(2) 闪烁，打字与停留期均持续闪烁）
                    self.inline_block_cursor_active = true;
                    let blink_on = ((self.clock / 0.41).floor() as i32 % 2) == 0;
                    if blink_on {
                        let cur_x = (cx + 4.0).min(rect[0] + rect[2] - 10.0).round();
                        let cur_y = (cy + (ch - 19.0) * 0.5).round();
                        cmds.push(UiDrawCommand::Quad {
                            rect: [cur_x, cur_y, 9.0, 19.0],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, alpha],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: None,
                        });
                    }
                } else {
                    let typing = self.is_tw_preview_typing(state);
                    let blink_on = ((self.clock * 2.2) as i32 % 2) == 0;
                    if typing && blink_on {
                        let cur_h = (scaled_font_size * 1.15).min(ch).max(10.0);
                        let cur_y = cy + (ch - cur_h) * 0.5;
                        let mut cur_col = lerp_color(
                            [0.541, 0.392, 0.325, 0.92 * alpha],
                            [0.561, 0.663, 0.706, 0.92 * alpha],
                            ctx.dark_sks_t,
                        );
                        cur_col[3] *= alpha;
                        cmds.push(UiDrawCommand::Quad {
                            rect: [(cx + 1.5).min(rect[0] + rect[2] - 4.0), cur_y, 1.5, cur_h],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: cur_col,
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: None,
                        });
                    }
                }
            } else if is_dialogue_text_bind
                && state.dialogue.typewriter_done
                && !state.dialogue.hidden
            {
                let use_inline_block_cursor = has_class(node, "inline-block-cursor");
                let suppress_default_arrow =
                    use_inline_block_cursor || has_class(node, "no-default-next-arrow");
                if use_inline_block_cursor {
                    // 严格对齐设计稿：6×6px 纯白正方点（gap_x=9px，末行基线偏上 2px，2.2s 平滑呼吸 0.26..0.94）
                    self.inline_block_cursor_active = true;
                    let cur_w = 6.0f32;
                    let cur_h = 6.0f32;
                    let gap_x = 9.0f32;
                    let cur_x = (cx + gap_x).min(rect[0] + rect[2] - cur_w - 2.0).round();
                    let cur_y = (cy + ch - cur_h - 4.0).max(cy).round();
                    let wave = 0.5 + 0.5 * (self.clock * std::f32::consts::TAU / 2.2).cos();
                    let blink_a = ((0.26 + 0.68 * wave) * alpha).clamp(0.0, 1.0);
                    cmds.push(UiDrawCommand::Quad {
                        rect: [cur_x, cur_y, cur_w, cur_h],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, blink_a],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                } else if !suppress_default_arrow && state.is_sks_project {
                    let arrow_col = lerp_color(
                        [0.541, 0.392, 0.325, 0.70 * alpha],
                        [1.0, 1.0, 1.0, 0.80 * alpha],
                        ctx.dark_sks_t,
                    );
                    let anchor_x = (cx + 2.0 * eff_scale[0]).min(rect[0] + rect[2] - 40.0);
                    let center_y = cy + ch * 0.5;
                    self.emit_sks_dialogue_next_arrow(
                        anchor_x,
                        center_y,
                        scaled_font_size,
                        arrow_col,
                        state.dialogue.use_default_arrow,
                        false,
                        ctx.pixel_scale,
                        renderer,
                        cmds,
                    );
                }
            }
        }
    }
}
