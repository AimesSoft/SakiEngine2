use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::bindings::{build_list_items, resolve_pill_label_and_style};
use crate::geom::draw_scrollbar_thumb;
use crate::theme::has_class;
use crate::types::{CustomListItem, CustomUiData, RenderCtx};
use crate::NativeUiRuntime;

pub(super) struct ListLayoutArgs<'a> {
    pub(super) node: &'a CompiledNode,
    pub(super) for_src: &'a str,
    pub(super) uid: &'a str,
    pub(super) rect: [f32; 4],
    pub(super) unscaled_x: f32,
    pub(super) unscaled_y: f32,
    pub(super) eff_origin: [f32; 2],
    pub(super) eff_scale: [f32; 2],
    pub(super) alpha: f32,
    pub(super) local_elapsed: f32,
    pub(super) eff_widget_str: Option<&'a str>,
    pub(super) ctx: RenderCtx,
}

#[inline]
fn compute_list_max_scroll(content_h: f32, viewport_h: f32) -> f32 {
    if content_h <= viewport_h {
        0.0
    } else {
        (content_h - viewport_h + 16.0).max(0.0)
    }
}

impl NativeUiRuntime {
    pub(super) fn render_for_list(
        &mut self,
        args: &ListLayoutArgs<'_>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> f32 {
        let node = args.node;
        let for_src = args.for_src;
        let rect = args.rect;
        let ctx = args.ctx;

        let list_thumb_max_dim = match for_src.strip_prefix("custom.").unwrap_or(for_src) {
            "gallery_stickers" => Some(256),
            "gallery_cgs" | "gallery_backgrounds" => Some(480),
            "gallery_tracks" | "gallery_films" => Some(320),
            _ => ctx.thumb_max_dim,
        };
        let items = build_list_items(for_src, state, custom);
        let is_scroll = node.style.overflow_scroll || args.eff_widget_str == Some("scroll");
        let is_grid = args.eff_widget_str == Some("grid");
        let clip_overflow = is_scroll || (is_grid && node.style.overflow_hidden);
        let mut scroll_y = if is_scroll {
            self.scroll_offsets.get(args.uid).copied().unwrap_or(0.0)
        } else {
            0.0
        };

        if clip_overflow {
            cmds.push(UiDrawCommand::PushClip(rect));
        }
        let child_clip = if clip_overflow {
            Some(match ctx.clip {
                Some(parent) => {
                    let x0 = parent[0].max(rect[0]);
                    let y0 = parent[1].max(rect[1]);
                    let x1 = (parent[0] + parent[2]).min(rect[0] + rect[2]);
                    let y1 = (parent[1] + parent[3]).min(rect[1] + rect[3]);
                    [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
                }
                None => rect,
            })
        } else {
            ctx.clip
        };

        let Some(tpl) = node.children.first() else {
            if clip_overflow {
                cmds.push(UiDrawCommand::PopClip);
            }
            return 0.0;
        };

        // NVL2 / NVL6 无框字幕：按预扫描的整块最终行数与折行高度，从第一句开始即垂直居中定位，
        // 确保整块文本全部显示后居中落在画面中央且出句过程零跳动。
        if for_src == "nvl_entries"
            && matches!(
                state.dialogue.nvl_mode.as_deref(),
                Some("nvl2" | "nvl6" | "nvln")
            )
        {
            self.render_nvl_centered_list(
                args,
                tpl,
                &items,
                child_clip,
                list_thumb_max_dim,
                state,
                custom,
                renderer,
                cmds,
            );
            if clip_overflow {
                cmds.push(UiDrawCommand::PopClip);
            }
            return 0.0;
        }

        let is_pill_wrap = has_class(node, "gal-pills") || has_class(tpl, "gal-pill");
        let tpl_h = tpl.rect[3].max(16.0);
        let start_x = args.unscaled_x + node.style.padding[3];
        let start_y = args.unscaled_y + node.style.padding[0];
        let (vis_top, vis_bottom) = if let Some(clip) = child_clip {
            if is_scroll {
                (
                    clip[1] - tpl_h * args.eff_scale[1] - 24.0,
                    clip[1] + clip[3] + 24.0,
                )
            } else {
                (clip[1], clip[1] + clip[3])
            }
        } else {
            (f32::NEG_INFINITY, f32::INFINITY)
        };

        let (content_h, actual_h) = if is_pill_wrap {
            self.render_pill_wrap_list(
                args,
                tpl,
                &items,
                tpl_h,
                start_x,
                start_y,
                is_scroll,
                &mut scroll_y,
                vis_top,
                vis_bottom,
                child_clip,
                list_thumb_max_dim,
                state,
                custom,
                renderer,
                cmds,
            )
        } else if for_src == "history" {
            self.render_history_list(
                args,
                tpl,
                &items,
                tpl_h,
                start_x,
                start_y,
                is_scroll,
                &mut scroll_y,
                vis_top,
                vis_bottom,
                child_clip,
                list_thumb_max_dim,
                state,
                custom,
                renderer,
                cmds,
            )
        } else {
            self.render_uniform_list_or_grid(
                args,
                tpl,
                &items,
                tpl_h,
                start_x,
                start_y,
                is_scroll,
                &mut scroll_y,
                is_grid,
                vis_top,
                vis_bottom,
                child_clip,
                list_thumb_max_dim,
                state,
                custom,
                renderer,
                cmds,
            )
        };

        if is_scroll {
            let max_scroll = compute_list_max_scroll(content_h, node.rect[3]);
            scroll_y = scroll_y.clamp(0.0, max_scroll);
            if args.ctx.interactive {
                self.scroll_offsets.insert(args.uid.to_string(), scroll_y);
            }
            self.scroll_regions
                .push((args.uid.to_string(), rect, max_scroll));
            draw_scrollbar_thumb(
                rect,
                node.rect[3],
                content_h + 16.0,
                scroll_y,
                max_scroll,
                args.alpha,
                ctx.dark_sks_t,
                state.is_sks_project,
                node,
                Some(tpl),
                cmds,
            );
        }
        if clip_overflow {
            cmds.push(UiDrawCommand::PopClip);
        }

        if clip_overflow {
            0.0
        } else {
            actual_h - node.rect[3]
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_nvl_centered_list(
        &mut self,
        args: &ListLayoutArgs<'_>,
        tpl: &CompiledNode,
        items: &[CustomListItem],
        child_clip: Option<[f32; 4]>,
        list_thumb_max_dim: Option<u32>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let text_node = tpl
            .children
            .iter()
            .find(|c| c.binding.bind.as_deref() == Some("item.text"))
            .unwrap_or(tpl);
        let text_max_w = (text_node.rect[2]
            - text_node.style.padding[1]
            - text_node.style.padding[3])
            .max(320.0);
        let font_family = text_node.style.font_family.as_str();
        let font_size = text_node.style.font_size.max(12.0);
        let font_weight = text_node.style.font_weight;
        let line_height = if text_node.style.line_height > 4.0 {
            text_node.style.line_height
        } else {
            (font_size * text_node.style.line_height.max(1.2)).max(38.0)
        };
        let letter_spacing = text_node.style.letter_spacing;
        let line_gap = 14.0f32;

        let mut expected_heights: Vec<f32> = Vec::new();
        if !state.dialogue.nvl_expected_lines.is_empty() {
            for line in &state.dialogue.nvl_expected_lines {
                let h = self.text.measure_wrapped_height(
                    line,
                    text_max_w,
                    font_family,
                    font_size,
                    font_weight,
                    line_height,
                    letter_spacing,
                    args.ctx.pixel_scale,
                );
                expected_heights.push(h);
            }
            for entry in state
                .dialogue
                .nvl_entries
                .iter()
                .skip(expected_heights.len())
            {
                let h = self.text.measure_wrapped_height(
                    &entry.text,
                    text_max_w,
                    font_family,
                    font_size,
                    font_weight,
                    line_height,
                    letter_spacing,
                    args.ctx.pixel_scale,
                );
                expected_heights.push(h);
            }
        } else {
            for entry in &state.dialogue.nvl_entries {
                let h = self.text.measure_wrapped_height(
                    &entry.text,
                    text_max_w,
                    font_family,
                    font_size,
                    font_weight,
                    line_height,
                    letter_spacing,
                    args.ctx.pixel_scale,
                );
                expected_heights.push(h);
            }
        }

        let total_count = expected_heights.len().max(items.len()).max(1);
        let total_h: f32 = expected_heights.iter().sum::<f32>()
            + line_gap * (total_count.saturating_sub(1) as f32);
        let safe_top = 48.0f32;
        let safe_h = 624.0f32;
        let block_top = (360.0f32 - total_h * 0.5)
            .clamp(safe_top, (safe_top + safe_h - total_h).max(safe_top))
            .round();

        let start_x = args.unscaled_x + args.node.style.padding[3];
        let mut cur_y = block_top;
        for (i, item) in items.iter().enumerate() {
            let item_h = expected_heights.get(i).copied().unwrap_or(line_height);
            let dx = start_x - tpl.rect[0];
            let dy = cur_y - text_node.rect[1];
            let item_uid = format!("{}#{i}", args.uid);
            let item_render_ctx = args.ctx.for_list_item(
                [dx, dy],
                args.eff_origin,
                args.eff_scale,
                child_clip,
                args.alpha,
                args.local_elapsed,
                i.min(7),
                list_thumb_max_dim,
            );
            self.render_node(
                tpl,
                &item_uid,
                item_render_ctx,
                state,
                custom,
                Some(item),
                true,
                renderer,
                cmds,
            );
            cur_y += item_h + line_gap;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_pill_wrap_list(
        &mut self,
        args: &ListLayoutArgs<'_>,
        tpl: &CompiledNode,
        items: &[CustomListItem],
        tpl_h: f32,
        start_x: f32,
        start_y: f32,
        is_scroll: bool,
        scroll_y: &mut f32,
        vis_top: f32,
        vis_bottom: f32,
        child_clip: Option<[f32; 4]>,
        list_thumb_max_dim: Option<u32>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> (f32, f32) {
        let node = args.node;
        let gap = 8.0f32;
        let container_inner_w =
            (node.rect[2] - node.style.padding[1] - node.style.padding[3]).max(48.0);
        let h_pad = (tpl.style.padding[1] + tpl.style.padding[3]).max(24.0);
        let mut cur_x = 0.0f32;
        let mut cur_y = 0.0f32;
        let mut laid_out: Vec<(f32, f32, f32)> = Vec::with_capacity(items.len());
        for item in items {
            let (label, text_style) = resolve_pill_label_and_style(tpl, item);
            let measured_w = self.text.measure_text_width(
                &label,
                &text_style.font_family,
                text_style.font_size,
                args.ctx.pixel_scale,
            );
            let char_cnt = label.chars().count();
            let ls_extra = if char_cnt > 1 {
                text_style.letter_spacing.max(0.0) * (char_cnt - 1) as f32
            } else {
                0.0
            };
            let item_w = (measured_w + ls_extra + h_pad + 2.0)
                .ceil()
                .clamp(48.0, container_inner_w);
            if cur_x > 0.0 && cur_x + item_w > container_inner_w + 0.5 {
                cur_x = 0.0;
                cur_y += tpl_h + gap;
            }
            laid_out.push((start_x + cur_x, start_y + cur_y, item_w));
            cur_x += item_w + gap;
        }
        let actual_h = if items.is_empty() {
            0.0
        } else {
            node.style.padding[0] + cur_y + tpl_h + node.style.padding[2]
        };
        if is_scroll {
            let max_scroll = compute_list_max_scroll(actual_h, node.rect[3]);
            *scroll_y = scroll_y.clamp(0.0, max_scroll);
            if args.ctx.interactive {
                self.scroll_offsets.insert(args.uid.to_string(), *scroll_y);
            }
        }
        let mut visible_seq = 0usize;
        for (i, (item, &(target_x, base_y, item_w))) in
            items.iter().zip(laid_out.iter()).enumerate()
        {
            let target_y = base_y - *scroll_y;
            let screen_y = args.eff_origin[1] + target_y * args.eff_scale[1];
            if screen_y + tpl_h * args.eff_scale[1] < vis_top || screen_y > vis_bottom {
                continue;
            }
            let dx = target_x - tpl.rect[0];
            let dy = target_y - tpl.rect[1];
            let item_uid = format!("{}#{i}", args.uid);
            let stagger_idx = visible_seq.min(7);
            visible_seq += 1;
            let mut item_render_ctx = args.ctx.for_list_item(
                [dx, dy],
                args.eff_origin,
                args.eff_scale,
                child_clip,
                args.alpha,
                args.local_elapsed,
                stagger_idx,
                list_thumb_max_dim,
            );
            item_render_ctx.pill_width_override = Some(item_w);
            self.render_node(
                tpl,
                &item_uid,
                item_render_ctx,
                state,
                custom,
                Some(item),
                true,
                renderer,
                cmds,
            );
        }
        (actual_h, actual_h)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_history_list(
        &mut self,
        args: &ListLayoutArgs<'_>,
        tpl: &CompiledNode,
        items: &[CustomListItem],
        tpl_h: f32,
        start_x: f32,
        start_y: f32,
        is_scroll: bool,
        scroll_y: &mut f32,
        vis_top: f32,
        vis_bottom: f32,
        child_clip: Option<[f32; 4]>,
        list_thumb_max_dim: Option<u32>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> (f32, f32) {
        let node = args.node;
        let text_node = tpl.children.iter().find(|c| {
            has_class(c, "rev-text")
                || has_class(c, "hist-text")
                || matches!(
                    c.binding.bind.as_deref(),
                    Some("item.raw_text" | "item.text")
                )
        });
        let gap = if has_class(node, "hist-list") || has_class(tpl, "hist-row-fx") {
            0.0f32
        } else if state.is_sks_project {
            5.33f32
        } else {
            12.0f32
        };
        let mut laid_out: Vec<(f32, f32)> = Vec::with_capacity(items.len());
        let mut cur_y = 0.0f32;
        if let Some(tn) = text_node {
            let head_h = (tn.rect[1] - tpl.rect[1]).max(0.0);
            let bottom_pad = tpl.style.padding[2].max(head_h.min(16.0));
            let line_h = if tn.style.line_height > 4.0 {
                tn.style.line_height
            } else {
                (tn.style.font_size * tn.style.line_height.max(1.2)).max(20.0)
            };
            let use_raw_text = tn.binding.bind.as_deref() == Some("item.raw_text");
            for item in items {
                let has_speaker = item
                    .fields
                    .get("has_speaker")
                    .is_some_and(|v| v == "true");
                let narr_indent =
                    if state.is_sks_project && !has_speaker && has_class(tn, "rev-text") {
                        10.67
                    } else {
                        0.0
                    };
                let text_max_w = (tn.rect[2]
                    - tn.style.padding[1]
                    - tn.style.padding[3]
                    - narr_indent)
                    .max(80.0);
                let txt = if use_raw_text {
                    item.fields
                        .get("raw_text")
                        .or_else(|| item.fields.get("text"))
                        .map(String::as_str)
                        .unwrap_or("")
                } else {
                    item.fields.get("text").map(String::as_str).unwrap_or("")
                };
                let text_h = self.text.measure_wrapped_height(
                    txt,
                    text_max_w,
                    &tn.style.font_family,
                    tn.style.font_size,
                    tn.style.font_weight,
                    line_h,
                    tn.style.letter_spacing,
                    args.ctx.pixel_scale,
                );
                let item_h = (head_h + text_h + bottom_pad).max(tpl_h);
                laid_out.push((start_y + cur_y, item_h));
                cur_y += item_h + gap;
            }
        } else {
            for _ in items {
                laid_out.push((start_y + cur_y, tpl_h));
                cur_y += tpl_h + gap;
            }
        }
        let actual_h = if items.is_empty() {
            0.0
        } else {
            node.style.padding[0] + (cur_y - gap) + node.style.padding[2]
        };
        let content_h = actual_h;
        if is_scroll {
            let max_scroll = compute_list_max_scroll(content_h, node.rect[3]);
            if self.history_pending_scroll_bottom && args.ctx.interactive {
                *scroll_y = max_scroll;
                self.history_pending_scroll_bottom = false;
            } else {
                *scroll_y = scroll_y.clamp(0.0, max_scroll);
            }
            if args.ctx.interactive {
                self.scroll_offsets.insert(args.uid.to_string(), *scroll_y);
            }
        }
        let mut visible_seq = 0usize;
        for (i, (item, &(base_y, item_h))) in items.iter().zip(laid_out.iter()).enumerate() {
            let target_y = base_y - *scroll_y;
            let screen_y = args.eff_origin[1] + target_y * args.eff_scale[1];
            if screen_y + item_h * args.eff_scale[1] < vis_top || screen_y > vis_bottom {
                continue;
            }
            let dx = start_x - tpl.rect[0];
            let dy = target_y - tpl.rect[1];
            let item_uid = format!("{}#{i}", args.uid);
            let stagger_idx = visible_seq.min(7);
            visible_seq += 1;
            let mut item_render_ctx = args.ctx.for_list_item(
                [dx, dy],
                args.eff_origin,
                args.eff_scale,
                child_clip,
                args.alpha,
                args.local_elapsed,
                stagger_idx,
                list_thumb_max_dim,
            );
            if (item_h - tpl_h).abs() > 0.5 {
                item_render_ctx.item_height_override = Some(item_h);
            }
            self.render_node(
                tpl,
                &item_uid,
                item_render_ctx,
                state,
                custom,
                Some(item),
                true,
                renderer,
                cmds,
            );
        }
        (content_h, actual_h)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_uniform_list_or_grid(
        &mut self,
        args: &ListLayoutArgs<'_>,
        tpl: &CompiledNode,
        items: &[CustomListItem],
        tpl_h: f32,
        start_x: f32,
        start_y: f32,
        is_scroll: bool,
        scroll_y: &mut f32,
        is_grid: bool,
        vis_top: f32,
        vis_bottom: f32,
        child_clip: Option<[f32; 4]>,
        list_thumb_max_dim: Option<u32>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> (f32, f32) {
        let node = args.node;
        let tpl_w = tpl.rect[2].max(80.0);
        let (row_gap, col_gap) = if has_class(node, "save-matrix-grid") {
            (18.0f32, 22.0f32)
        } else if args.for_src == "gallery_tracks" {
            (0.0f32, 0.0f32)
        } else if tpl_h <= 30.0 {
            (3.0f32, 3.0f32)
        } else {
            (12.0f32, 12.0f32)
        };
        let cols = if is_grid {
            ((node.rect[2] - node.style.padding[1] - node.style.padding[3] + col_gap)
                / (tpl_w + col_gap))
                .floor()
                .max(1.0) as usize
        } else {
            1
        };
        let stride_y = tpl_h + row_gap;
        let total_rows = items.len().div_ceil(cols);
        let content_h = (total_rows as f32 * stride_y).max(0.0);
        let actual_h = if total_rows == 0 {
            0.0
        } else {
            node.style.padding[0]
                + total_rows as f32 * tpl_h
                + (total_rows - 1) as f32 * row_gap
                + node.style.padding[2]
        };

        if is_scroll {
            let max_scroll = compute_list_max_scroll(content_h, node.rect[3]);
            *scroll_y = scroll_y.clamp(0.0, max_scroll);
            if args.ctx.interactive {
                self.scroll_offsets.insert(args.uid.to_string(), *scroll_y);
            }
        }

        let mut visible_seq = 0usize;
        for (i, item) in items.iter().enumerate() {
            let col_i = i % cols;
            let row_i = i / cols;
            let target_y = start_y + row_i as f32 * stride_y - *scroll_y;
            let screen_y = args.eff_origin[1] + target_y * args.eff_scale[1];
            if screen_y + tpl_h * args.eff_scale[1] < vis_top || screen_y > vis_bottom {
                continue;
            }
            let target_x = start_x + col_i as f32 * (tpl_w + col_gap);
            let dx = target_x - tpl.rect[0];
            let dy = target_y - tpl.rect[1];
            let item_uid = format!("{}#{i}", args.uid);
            let stagger_idx = visible_seq.min(7);
            visible_seq += 1;
            let item_render_ctx = args.ctx.for_list_item(
                [dx, dy],
                args.eff_origin,
                args.eff_scale,
                child_clip,
                args.alpha,
                args.local_elapsed,
                stagger_idx,
                list_thumb_max_dim,
            );
            self.render_node(
                tpl,
                &item_uid,
                item_render_ctx,
                state,
                custom,
                Some(item),
                true,
                renderer,
                cmds,
            );
        }
        (content_h, actual_h)
    }
}
