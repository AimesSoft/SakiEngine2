use saki_renderer::UiDrawCommand;

use crate::theme::lerp_sks_dark_color;
use crate::types::CustomUiData;
use crate::widgets::WidgetRenderArgs;
use crate::NativeUiRuntime;

impl NativeUiRuntime {
    pub(super) fn render_input_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        custom: &CustomUiData,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let eff_scale = args.eff_scale;
        let ctx = args.ctx;

        let model = args.eff_model_str.unwrap_or("");
        let focused = self.focused_input_model.as_deref() == Some(model);
        let val = custom.inputs.get(model).cloned().unwrap_or_default();
        let show_placeholder = val.is_empty() && self.ime_preedit.is_empty();
        let display_text = if show_placeholder {
            node.binding.placeholder.clone().unwrap_or_default()
        } else if focused {
            let caret = if (self.clock * 2.0) as i32 % 2 == 0 {
                "|"
            } else {
                ""
            };
            format!("{val}{}{caret}", self.ime_preedit)
        } else {
            val
        };
        let eff_input_bg = lerp_sks_dark_color(node.style.background, false, ctx.dark_sks_t);
        let input_bg_luma =
            0.2126 * eff_input_bg[0] + 0.7152 * eff_input_bg[1] + 0.0722 * eff_input_bg[2];
        let is_light_input = eff_input_bg[3] > 0.25 && input_bg_luma > 0.50;
        if focused {
            cmds.push(UiDrawCommand::Quad {
                rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.0],
                border_color: if is_light_input {
                    [0.243, 0.573, 0.659, 0.95]
                } else {
                    [0.38, 0.72, 1.0, 0.95]
                },
                border_width: 1.5,
                radius: node.style.border_radius.max(4.0),
                texture: None,
            });
        }
        let col = if show_placeholder {
            if is_light_input {
                [0.478, 0.529, 0.510, 0.88 * alpha]
            } else {
                [0.65, 0.65, 0.70, 0.75 * alpha]
            }
        } else {
            let base = lerp_sks_dark_color(node.style.color, true, ctx.dark_sks_t);
            [base[0], base[1], base[2], base[3] * alpha]
        };
        let glyphs = self.text.layout_text(
            &display_text,
            rect,
            [
                node.style.padding[0] * eff_scale[1],
                node.style.padding[1] * eff_scale[0],
                node.style.padding[2] * eff_scale[1],
                node.style.padding[3] * eff_scale[0],
            ],
            &node.style.font_family,
            node.style.font_size * eff_scale[1],
            node.style.font_weight,
            node.style.line_height * eff_scale[1],
            node.style.letter_spacing * eff_scale[0],
            &node.style.text_align,
            col,
            None,
            None,
            true,
            true,
            ctx.pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }
}
