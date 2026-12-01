pub(crate) mod dropdown;
mod input;
mod slider;
mod toggle;

#[allow(unused_imports)]
pub(crate) use dropdown::dropdown_options_for_model;

use saki_renderer::{SakiRenderer, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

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
    /// 渲染原生交互控件（Slider / Toggle / Checkbox / Input / Dropdown）。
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
            _ => false,
        }
    }
}
