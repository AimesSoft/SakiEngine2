use saki_renderer::UiDrawCommand;
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::text::TextEngine;

/// 判断当前是否处于独占全屏的脚本演出画布（如开场共鸣等待画布），
/// 独占模式下不叠画常规 ADV 对话框与 QuickMenu。
pub(crate) fn is_exclusive_script_canvas(state: &UiState) -> bool {
    state
        .script_canvas
        .as_ref()
        .is_some_and(|cv| cv.id == "builtin.magnetic_wait")
}

impl NativeUiRuntime {
    /// 渲染当前活跃的脚本自定义画布；若存在已注册的脚本画布实现并完成渲染则返回 `true`。
    pub(crate) fn render_script_canvas(
        &mut self,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) -> bool {
        let Some(cv) = state.script_canvas.as_ref() else {
            return false;
        };
        match cv.id.as_str() {
            "builtin.magnetic_wait" => {
                self.render_magnetic_wait_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            _ => false,
        }
    }

    /// `builtin.magnetic_wait` 通用共鸣等待画布演出：底层深炭暗纸+纤维+磁环+阻尼磁针 + 可选双行自定义文案。
    fn render_magnetic_wait_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
            if (edge1 - edge0).abs() <= f32::EPSILON {
                return if value < edge0 { 0.0 } else { 1.0 };
            }
            let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        }

        saki_renderer::push_magnetic_wait_backdrop_in_rect(cmds, full_rect, cv.progress, cv.elapsed);

        let w = 1280.0f32;
        let h = 720.0f32;
        let unit = w.min(h);
        let p = cv.progress.clamp(0.0, 1.0);
        let lang = state.settings.script_language.as_str();
        let is_en = lang.eq_ignore_ascii_case("en");
        fn lookup_line<'a>(state: &'a UiState, lang: &str, base: &str) -> &'a str {
            if !lang.is_empty() {
                let localized_key = format!("{base}.{lang}");
                if let Some(val) = state.custom.get(&localized_key).map(String::as_str) {
                    if !val.is_empty() {
                        return val;
                    }
                }
            }
            state
                .custom
                .get(base)
                .map(String::as_str)
                .unwrap_or("")
        }
        let line1 = lookup_line(state, lang, "magnetic_wait.line1");
        let line2 = lookup_line(state, lang, "magnetic_wait.line2");

        let departure = 1.0 - smooth_step(0.82, 0.93, p);
        let op1 = smooth_step(0.28, 0.41, p) * departure * 0.88;
        let op2 = smooth_step(0.43, 0.57, p) * departure * 0.92;
        let damp = 1.0 - smooth_step(0.28, 0.62, p);
        let tear1 = (cv.elapsed * 11.0 + 0.4).sin() * 2.2 * damp;
        let tear2 = (cv.elapsed * 9.5 + 1.9).sin() * 2.0 * damp;

        let font_family = state
            .custom
            .get("magnetic_wait.font")
            .map(String::as_str)
            .unwrap_or("");
        let base_rgb = [226.0 / 255.0, 222.0 / 255.0, 210.0 / 255.0];

        let draw_poetic_line = |text_engine: &mut TextEngine,
                                cmds: &mut Vec<UiDrawCommand>,
                                txt: &str,
                                x: f32,
                                y: f32,
                                max_w: f32,
                                font_size: f32,
                                op: f32,
                                tear: f32| {
            if txt.is_empty() || op <= 0.004 {
                return;
            }
            let dy = (1.0 - op) * 6.0;
            let line_h = font_size * 1.38;
            let letter_spacing = font_size * 0.135;
            if tear.abs() > 0.15 {
                let ghost = text_engine.layout_text(
                    txt,
                    [x + tear * 1.4, y + dy, max_w, line_h + 16.0],
                    [0.0; 4],
                    font_family,
                    font_size,
                    400,
                    line_h,
                    letter_spacing,
                    "left",
                    [base_rgb[0], base_rgb[1], base_rgb[2], op * 0.20],
                    None,
                    None,
                    false,
                    false,
                    pixel_scale,
                );
                if !ghost.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: ghost });
                }
            }
            let glyphs = text_engine.layout_text(
                txt,
                [x + tear * 0.35, y + dy, max_w, line_h + 16.0],
                [0.0; 4],
                font_family,
                font_size,
                400,
                line_h,
                letter_spacing,
                "left",
                [base_rgb[0], base_rgb[1], base_rgb[2], op],
                Some([0.0, 0.0, 0.0, 0.52 * op]),
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        };

        let size1 = if is_en { unit * 0.046 } else { unit * 0.057 };
        let size2 = if is_en { unit * 0.049 } else { unit * 0.062 };
        draw_poetic_line(
            &mut self.text,
            cmds,
            line1,
            w * 0.205,
            h * 0.365,
            w * 0.74,
            size1,
            op1,
            tear1,
        );
        draw_poetic_line(
            &mut self.text,
            cmds,
            line2,
            w * 0.465,
            h * 0.595,
            w * 0.48,
            size2,
            op2,
            tear2,
        );
    }
}
