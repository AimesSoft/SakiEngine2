pub(crate) mod dropdown;
mod input;
mod slider;
mod toggle;

#[allow(unused_imports)]
pub(crate) use dropdown::dropdown_options_for_model;

use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::anim::ease_s1_expo;
use crate::types::{CustomUiData, RenderCtx};
use crate::NativeUiRuntime;

pub(crate) struct WidgetRenderArgs<'a> {
    pub(crate) node: &'a CompiledNode,
    pub(crate) uid: &'a str,
    pub(crate) rect: [f32; 4],
    pub(crate) eff_scale: [f32; 2],
    pub(crate) alpha: f32,
    pub(crate) own_hover_t: f32,
    pub(crate) dropdown_is_open: bool,
    pub(crate) eff_model_str: Option<&'a str>,
    pub(crate) ctx: RenderCtx,
}

impl NativeUiRuntime {
    /// 渲染原生交互控件（Slider / Toggle / Checkbox / Input / Dropdown / AudioMeter / AspectWireframe）。
    /// 返回 `true` 表示已由专用控件分支完成绘制，调用方可直接跳过常规文本与子节点递归。
    pub(crate) fn render_widget_control(
        &mut self,
        eff_widget_str: Option<&str>,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        custom: &CustomUiData,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) -> bool {
        match eff_widget_str {
            Some("slider") => {
                self.render_slider_widget(args, state, cmds);
                true
            }
            Some("toggle") | Some("checkbox") => {
                self.render_toggle_widget(args, state, cmds);
                true
            }
            Some("input") => {
                self.render_input_widget(args, custom, cmds);
                true
            }
            Some("dropdown") => {
                self.render_dropdown_widget(args, state, renderer, cmds);
                true
            }
            Some("audio_meter") => {
                self.render_audio_meter_widget(args, state, cmds);
                true
            }
            Some("aspect_wireframe") => {
                self.render_aspect_wireframe_widget(args, state, cmds);
                true
            }
            _ => false,
        }
    }

    /// 真实 4×11 动态电平矩阵（MST / BGM / SFX / VOX）：
    /// 每列 11 格水平细条（5px 高 + 3px 间距 = 85px），底栏 11px mono #b3b3b3 标签；
    /// 非静音且电平 > 0 时带克制多频有机律动，静音时冻结并降灰至 0.20。
    fn render_audio_meter_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        const ROWS: usize = 11;
        let rect = args.rect;
        let alpha = args.alpha;
        let muted = state.settings.all_muted;
        let master = state.settings.master_volume.clamp(0.0, 1.0);
        let channels: [(&str, f32, f32); 4] = [
            ("MST", master, 0.4),
            ("BGM", state.settings.music_volume.clamp(0.0, 1.0) * master, 1.9),
            ("SFX", state.settings.sound_volume.clamp(0.0, 1.0) * master, 3.3),
            ("VOX", state.settings.voice_volume.clamp(0.0, 1.0) * master, 4.8),
        ];

        let col_count = channels.len();
        let pad_x = 4.0f32;
        let col_gap = 12.0f32.min((rect[2] * 0.06).max(4.0));
        let usable_w = (rect[2] - pad_x * 2.0 - col_gap * (col_count as f32 - 1.0)).max(24.0);
        let col_w = (usable_w / col_count as f32).floor().max(8.0);
        let total_cols_w = col_w * col_count as f32 + col_gap * (col_count as f32 - 1.0);
        let start_x = (rect[0] + (rect[2] - total_cols_w) * 0.5).round();

        let bar_h = 5.0f32;
        let bar_gap = 3.0f32;
        let meter_h = (ROWS as f32) * bar_h + ((ROWS - 1) as f32) * bar_gap; // 85px
        let label_h = 16.0f32;
        let label_gap = 6.0f32;
        let stack_h = meter_h + label_gap + label_h;
        let top_y = (rect[1] + ((rect[3] - stack_h) * 0.5).max(0.0)).round();
        let bottom_bar_y = top_y + meter_h - bar_h;
        let label_y = top_y + meter_h + label_gap;

        let mut any_live = false;
        for (ci, &(label, level, phase)) in channels.iter().enumerate() {
            let cx = (start_x + (ci as f32) * (col_w + col_gap)).round();
            let base_lit = (level * ROWS as f32).round() as i32;
            let lit = if muted || level <= 0.005 {
                base_lit.clamp(0, ROWS as i32) as usize
            } else {
                any_live = true;
                let w1 = (self.clock * (3.2 + ci as f32 * 0.65) + phase).sin();
                let w2 = (self.clock * (5.4 + ci as f32 * 0.95) + phase * 1.7).cos();
                let jitter = w1 * 0.62 + w2 * 0.38;
                let delta = if jitter > 0.36 {
                    1
                } else if jitter < -0.52 {
                    -1
                } else {
                    0
                };
                (base_lit + delta).clamp(1, ROWS as i32) as usize
            };

            for r in 0..ROWS {
                let by = (bottom_bar_y - (r as f32) * (bar_h + bar_gap)).round();
                let is_lit = r < lit;
                let bar_col = if muted {
                    if is_lit {
                        [1.0, 1.0, 1.0, 0.20 * alpha]
                    } else {
                        [1.0, 1.0, 1.0, 0.08 * alpha]
                    }
                } else if is_lit {
                    [1.0, 1.0, 1.0, alpha]
                } else {
                    [1.0, 1.0, 1.0, 0.12 * alpha]
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: [cx, by, col_w, bar_h],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: bar_col,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }

            let label_col = if muted {
                [0.702, 0.702, 0.702, 0.42 * alpha]
            } else {
                [0.702, 0.702, 0.702, alpha]
            };
            let glyphs = self.text.layout_text(
                label,
                [cx - 4.0, label_y, col_w + 8.0, label_h],
                [0.0; 4],
                "JetBrains Mono, Consolas, Menlo, monospace",
                11.0,
                500,
                14.0,
                0.6,
                "center",
                label_col,
                None,
                None,
                true,
                true,
                args.ctx.pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }
        if any_live {
            self.audio_meter_active = true;
        }
    }

    /// 画幅线框动态指示器（`aspect_wireframe`）：
    /// 84×54px 暗底描边盒内，按 `settings.aspect_ratio`（16:9 / 16:10 / 5:4）260ms 缓动缩放 1.5px 白框 + 左上/右下 4×4 白点。
    fn render_aspect_wireframe_widget(
        &mut self,
        args: &WidgetRenderArgs<'_>,
        state: &UiState,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let rect = args.rect;
        let alpha = args.alpha;
        let target = match state.settings.aspect_ratio.as_str() {
            "16:10" => [74.0f32, 46.0f32],
            "5:4" => [62.0f32, 50.0f32],
            _ => [76.0f32, 43.0f32],
        };

        if !self.aspect_wireframe_init {
            self.aspect_wireframe_init = true;
            self.aspect_wireframe_cur = target;
            self.aspect_wireframe_start = target;
            self.aspect_wireframe_target = target;
            self.aspect_wireframe_elapsed = 0.26;
            self.aspect_wireframe_last_seq = self.frame_seq;
        } else {
            if (self.aspect_wireframe_target[0] - target[0]).abs() > 0.5
                || (self.aspect_wireframe_target[1] - target[1]).abs() > 0.5
            {
                self.aspect_wireframe_start = self.aspect_wireframe_cur;
                self.aspect_wireframe_target = target;
                self.aspect_wireframe_elapsed = 0.0;
            }
            if self.aspect_wireframe_last_seq != self.frame_seq {
                self.aspect_wireframe_last_seq = self.frame_seq;
                if self.aspect_wireframe_elapsed < 0.26 {
                    self.aspect_wireframe_elapsed =
                        (self.aspect_wireframe_elapsed + self.last_frame_dt.max(0.0)).min(0.26);
                }
            }
            let e = ease_s1_expo((self.aspect_wireframe_elapsed / 0.26).clamp(0.0, 1.0));
            self.aspect_wireframe_cur = [
                self.aspect_wireframe_start[0]
                    + (self.aspect_wireframe_target[0] - self.aspect_wireframe_start[0]) * e,
                self.aspect_wireframe_start[1]
                    + (self.aspect_wireframe_target[1] - self.aspect_wireframe_start[1]) * e,
            ];
        }

        let outer_w = if rect[2] > 1.0 { rect[2] } else { 84.0 };
        let outer_h = if rect[3] > 1.0 { rect[3] } else { 54.0 };
        let outer = [rect[0].round(), rect[1].round(), outer_w.round(), outer_h.round()];
        cmds.push(UiDrawCommand::Quad {
            rect: outer,
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [0.0, 0.0, 0.0, 0.45 * alpha],
            border_color: [1.0, 1.0, 1.0, 0.24 * alpha],
            border_width: 1.0,
            radius: 0.0,
            texture: None,
        });

        let scale_x = outer[2] / 84.0;
        let scale_y = outer[3] / 54.0;
        let iw = (self.aspect_wireframe_cur[0] * scale_x).clamp(16.0, outer[2] - 4.0);
        let ih = (self.aspect_wireframe_cur[1] * scale_y).clamp(12.0, outer[3] - 4.0);
        let ix = (outer[0] + (outer[2] - iw) * 0.5).round();
        let iy = (outer[1] + (outer[3] - ih) * 0.5).round();
        let iw_r = iw.round();
        let ih_r = ih.round();
        cmds.push(UiDrawCommand::Quad {
            rect: [ix, iy, iw_r, ih_r],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, 0.06 * alpha],
            border_color: [1.0, 1.0, 1.0, alpha],
            border_width: 1.5,
            radius: 0.0,
            texture: None,
        });
        // 左上 / 右下 4×4 纯白方点
        cmds.push(UiDrawCommand::Quad {
            rect: [ix - 2.0, iy - 2.0, 4.0, 4.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        cmds.push(UiDrawCommand::Quad {
            rect: [ix + iw_r - 2.0, iy + ih_r - 2.0, 4.0, 4.0],
            uv: [0.0, 0.0, 1.0, 1.0],
            color: [1.0, 1.0, 1.0, alpha],
            border_color: [0.0; 4],
            border_width: 0.0,
            radius: 0.0,
            texture: None,
        });
        // 内线框正中央比例字样（16:9 / 16:10 / 5:4，11px mono #ffffff，水平垂直精确居中）
        let ratio_label = match state.settings.aspect_ratio.as_str() {
            "16:10" => "16:10",
            "5:4" => "5:4",
            _ => "16:9",
        };
        let glyphs = self.text.layout_text(
            ratio_label,
            [ix, iy, iw_r, ih_r],
            [0.0; 4],
            "JetBrains Mono, Consolas, Menlo, monospace",
            11.0,
            500,
            14.0,
            0.4,
            "center",
            [1.0, 1.0, 1.0, alpha],
            None,
            None,
            true,
            true,
            args.ctx.pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    }
}
