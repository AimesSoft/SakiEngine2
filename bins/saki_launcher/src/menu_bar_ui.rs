//! 跨平台无边框自绘标题栏 + 非 macOS 工作台内嵌菜单栏。
//!
//! - **macOS**：配合 `NSWindow` 透明全幅内容区 (`fullsize_content_view`)，左侧预留 `78px` 挂载系统原生红黄绿三大键，
//!   中间区域支持拖拽窗口与双击最大化/还原；菜单栏由系统原生顶部 `NSMenu` 承接。
//! - **Windows / Linux**：配合无边框窗口 (`with_decorations(false)`)，右上角紧贴窗口边缘 (`right: 0; top: 0`) 自绘
//!   Windows 11 原生比例三大键（每键 `46×32`，最小化/最大化悬停亮灰、关闭键悬停经典红 `#E81123`），
//!   工作台模式下左侧同栏集成扁平菜单栏与下拉菜单。

use std::time::Instant;

use saki_app::{AppMenuBar, AppMenuEntry};
use saki_renderer::UiDrawCommand;
use saki_ui_native::text::TextEngine;

pub const TITLE_BAR_HEIGHT: f32 = 32.0;

const WIN_BTN_W: f32 = 46.0;
const MAC_TRAFFIC_LIGHT_INSET: f32 = 78.0;

const COL_BAR: [f32; 4] = [0.957, 0.945, 0.910, 1.0]; // #F4F1E8 暖羊皮纸
const COL_POPUP: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2 暖象牙
const COL_HOVER: [f32; 4] = [0.902, 0.933, 0.929, 1.0]; // #E6EEED
const COL_CLOSE_HOVER: [f32; 4] = [0.722, 0.290, 0.290, 1.0]; // #B84A4A 沉稳玫瑰红
const COL_CLOSE_HOVER_FG: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2 暖象牙白
const COL_BORDER: [f32; 4] = [0.835, 0.816, 0.765, 1.0]; // #D5D0C3 暖石框线
const COL_POPUP_BORDER: [f32; 4] = [0.169, 0.271, 0.247, 1.0]; // #2B453F 深森墨绿
const COL_TEXT: [f32; 4] = [0.286, 0.369, 0.349, 1.0]; // #495E59
const COL_TITLE: [f32; 4] = [0.118, 0.208, 0.188, 1.0]; // #1E3530
const COL_BRIGHT: [f32; 4] = [0.173, 0.447, 0.510, 1.0]; // #2C7282
const COL_MUTED: [f32; 4] = [0.478, 0.529, 0.510, 1.0]; // #7A8782

/// 无边框标题栏与内嵌下拉菜单动态色板（默认 Classic Light 暖纸 + 矿物青）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MenuBarPalette {
    pub bar: [f32; 4],
    pub popup: [f32; 4],
    pub hover: [f32; 4],
    pub close_hover: [f32; 4],
    pub close_hover_fg: [f32; 4],
    pub border: [f32; 4],
    pub popup_border: [f32; 4],
    pub text: [f32; 4],
    pub title: [f32; 4],
    pub bright: [f32; 4],
    pub muted: [f32; 4],
}

impl Default for MenuBarPalette {
    fn default() -> Self {
        Self {
            bar: COL_BAR,
            popup: COL_POPUP,
            hover: COL_HOVER,
            close_hover: COL_CLOSE_HOVER,
            close_hover_fg: COL_CLOSE_HOVER_FG,
            border: COL_BORDER,
            popup_border: COL_POPUP_BORDER,
            text: COL_TEXT,
            title: COL_TITLE,
            bright: COL_BRIGHT,
            muted: COL_MUTED,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleBarEvent {
    None,
    Consumed,
    MenuAction(String),
    DragWindow,
    Minimize,
    ToggleMaximize,
    Close,
}

#[derive(Debug, Clone)]
struct MenuHit {
    rect: [f32; 4],
    kind: MenuHitKind,
}

#[derive(Debug, Clone)]
enum MenuHitKind {
    TopMenu(usize),
    Action(String),
    WinMinimize,
    WinMaximize,
    WinClose,
}

#[derive(Debug, Default)]
pub struct MenuBarRenderOutput {
    pub bar_commands: Vec<UiDrawCommand>,
    pub popup_commands: Vec<UiDrawCommand>,
}

pub struct CustomMenuBarUi {
    pub open_menu_idx: Option<usize>,
    pub is_maximized: bool,
    pointer_bar: Option<[f32; 2]>,
    pointer_content: Option<[f32; 2]>,
    bar_hits: Vec<MenuHit>,
    popup_hits: Vec<MenuHit>,
    popup_rect: Option<[f32; 4]>,
    last_bar_click: Option<Instant>,
    last_width: f32,
    last_show_win_controls: bool,
    palette: MenuBarPalette,
}

impl Default for CustomMenuBarUi {
    fn default() -> Self {
        Self::new()
    }
}

impl CustomMenuBarUi {
    pub fn new() -> Self {
        Self {
            open_menu_idx: None,
            is_maximized: false,
            pointer_bar: None,
            pointer_content: None,
            bar_hits: Vec::new(),
            popup_hits: Vec::new(),
            popup_rect: None,
            last_bar_click: None,
            last_width: 1280.0,
            last_show_win_controls: !saki_app::USES_NATIVE_SYSTEM_MENU_BAR,
            palette: MenuBarPalette::default(),
        }
    }

    pub fn last_width(&self) -> f32 {
        self.last_width
    }

    pub fn set_palette(&mut self, palette: MenuBarPalette) {
        self.palette = palette;
    }

    #[allow(dead_code)]
    pub fn palette(&self) -> MenuBarPalette {
        self.palette
    }

    pub fn is_open(&self) -> bool {
        self.open_menu_idx.is_some()
    }

    pub fn is_hovered_interactive(&self) -> bool {
        let in_bar = self
            .pointer_bar
            .is_some_and(|p| self.bar_hits.iter().any(|h| point_in_rect(p[0], p[1], h.rect)));
        let in_popup = self
            .pointer_content
            .is_some_and(|p| self.popup_hits.iter().any(|h| point_in_rect(p[0], p[1], h.rect)));
        in_bar || in_popup
    }

    pub fn close(&mut self) {
        self.open_menu_idx = None;
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32, in_top_bar: bool) {
        if in_top_bar {
            let by = y + TITLE_BAR_HEIGHT;
            self.pointer_bar = Some([x, by]);
            self.pointer_content = None;
            // 已展开某菜单时，鼠标横移到另一个顶级菜单自动切换下拉
            if self.open_menu_idx.is_some() && (0.0..=TITLE_BAR_HEIGHT).contains(&by) {
                for h in &self.bar_hits {
                    if let MenuHitKind::TopMenu(idx) = h.kind {
                        if point_in_rect(x, by, h.rect) {
                            self.open_menu_idx = Some(idx);
                            break;
                        }
                    }
                }
            }
        } else {
            self.pointer_bar = None;
            self.pointer_content = Some([x, y]);
        }
    }

    /// 命中独立顶栏交互/拖拽（`in_top_bar == true`）或内容区展开的下拉菜单（`in_top_bar == false`）。
    /// 当 `in_top_bar == false` 时仅处理已展开弹窗的菜单项与外部点击收起，绝不抢占内容区按钮或输入。
    pub fn on_interactive_pointer_down(&mut self, x: f32, y: f32, in_top_bar: bool) -> TitleBarEvent {
        if in_top_bar {
            let by = y + TITLE_BAR_HEIGHT;
            self.pointer_bar = Some([x, by]);
            self.pointer_content = None;
            for h in self.bar_hits.iter().rev() {
                if point_in_rect(x, by, h.rect) {
                    match &h.kind {
                        MenuHitKind::WinMinimize => {
                            self.open_menu_idx = None;
                            return TitleBarEvent::Minimize;
                        }
                        MenuHitKind::WinMaximize => {
                            self.open_menu_idx = None;
                            return TitleBarEvent::ToggleMaximize;
                        }
                        MenuHitKind::WinClose => {
                            self.open_menu_idx = None;
                            return TitleBarEvent::Close;
                        }
                        MenuHitKind::TopMenu(idx) => {
                            if self.open_menu_idx == Some(*idx) {
                                self.open_menu_idx = None;
                            } else {
                                self.open_menu_idx = Some(*idx);
                            }
                            return TitleBarEvent::Consumed;
                        }
                        MenuHitKind::Action(id) => {
                            let out = id.clone();
                            self.open_menu_idx = None;
                            return TitleBarEvent::MenuAction(out);
                        }
                    }
                }
            }
            if self.open_menu_idx.is_some() {
                self.open_menu_idx = None;
                return TitleBarEvent::Consumed;
            }
            if self.last_show_win_controls {
                if x >= self.last_width - WIN_BTN_W * 3.0 {
                    return TitleBarEvent::Consumed;
                }
                let now = Instant::now();
                if let Some(prev) = self.last_bar_click {
                    if now.duration_since(prev).as_millis() <= 350 {
                        self.last_bar_click = None;
                        return TitleBarEvent::ToggleMaximize;
                    }
                }
                self.last_bar_click = Some(now);
                return TitleBarEvent::DragWindow;
            }
            return TitleBarEvent::Consumed;
        }

        self.pointer_bar = None;
        self.pointer_content = Some([x, y]);
        for h in self.popup_hits.iter().rev() {
            if point_in_rect(x, y, h.rect) {
                if let MenuHitKind::Action(id) = &h.kind {
                    let out = id.clone();
                    self.open_menu_idx = None;
                    return TitleBarEvent::MenuAction(out);
                }
            }
        }
        if self.open_menu_idx.is_some() {
            let in_popup = self
                .popup_rect
                .map(|r| point_in_rect(x, y, r))
                .unwrap_or(false);
            self.open_menu_idx = None;
            if in_popup {
                return TitleBarEvent::Consumed;
            }
        }
        TitleBarEvent::None
    }

    /// 当页面内按钮/输入框均未消费本次点击时，检查是否落在 macOS 顶部可拖拽/双击最大化区域。
    /// Windows/Linux 使用独立物理顶栏，拖拽完全由 `in_top_bar == true` 路径接管，此处直接返回 `None`。
    pub fn on_drag_area_pointer_down(&mut self, x: f32, y: f32, drag_height: f32) -> TitleBarEvent {
        if self.last_show_win_controls {
            return TitleBarEvent::None;
        }
        self.pointer_content = Some([x, y]);
        if y >= 0.0 && y <= drag_height {
            if x < MAC_TRAFFIC_LIGHT_INSET {
                return TitleBarEvent::None;
            }
            let now = Instant::now();
            if let Some(prev) = self.last_bar_click {
                if now.duration_since(prev).as_millis() <= 350 {
                    self.last_bar_click = None;
                    return TitleBarEvent::ToggleMaximize;
                }
            }
            self.last_bar_click = Some(now);
            return TitleBarEvent::DragWindow;
        }
        TitleBarEvent::None
    }

    #[cfg(test)]
    pub fn on_pointer_down_with_region(
        &mut self,
        x: f32,
        y: f32,
        in_top_bar: bool,
    ) -> TitleBarEvent {
        let interactive = self.on_interactive_pointer_down(x, y, in_top_bar);
        if interactive != TitleBarEvent::None {
            return interactive;
        }
        self.on_drag_area_pointer_down(x, y, TITLE_BAR_HEIGHT)
    }

    #[cfg(test)]
    pub fn on_pointer_down(&mut self, x: f32, y: f32) -> TitleBarEvent {
        let in_top_bar = self.last_show_win_controls && y < 0.0;
        self.on_pointer_down_with_region(x, y, in_top_bar)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &mut self,
        title: &str,
        menu_bar: Option<&AppMenuBar>,
        show_win_controls: bool,
        bar_width: f32,
        bar_pixel_scale: [f32; 2],
        popup_anchor_to_content: impl Fn(f32) -> [f32; 2],
        popup_x_bounds: [f32; 2],
        content_pixel_scale: [f32; 2],
        text: &mut TextEngine,
    ) -> MenuBarRenderOutput {
        self.bar_hits.clear();
        self.popup_hits.clear();
        self.popup_rect = None;
        self.last_width = bar_width;
        self.last_show_win_controls = show_win_controls;
        // macOS 沉浸式全幅无边框：完全不绘制独立 32px 标题栏底板、分割线与文字，由侧边栏和顶栏直通窗口最顶边
        if !show_win_controls {
            self.open_menu_idx = None;
            self.pointer_bar = None;
            return MenuBarRenderOutput::default();
        }
        let pal = self.palette;
        let mut bar_cmds = Vec::new();
        let mut popup_cmds = Vec::new();

        // 1. 统一 32px 顶部无边框标题栏底板 + 底边 1px 分割线
        push_quad(
            &mut bar_cmds,
            [0.0, 0.0, bar_width, TITLE_BAR_HEIGHT],
            pal.bar,
            [0.0; 4],
            0.0,
            0.0,
        );
        push_quad(
            &mut bar_cmds,
            [0.0, TITLE_BAR_HEIGHT - 1.0, bar_width, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );

        // 2. 左侧区域：Windows/Linux 工作台内嵌菜单栏；其余模式显示简洁品牌或居中标题
        let mut menu_end_x = 12.0f32;
        let mut open_anchor_x = menu_end_x;
        if let Some(bar) = menu_bar {
            let mut x = 8.0f32;
            for (i, m) in bar.menus.iter().enumerate() {
                let w = (m.title.chars().count() as f32 * 12.0 + 18.0).clamp(44.0, 88.0);
                let r = [x, 4.0, w, TITLE_BAR_HEIGHT - 8.0];
                let active = self.open_menu_idx == Some(i);
                let hov = self
                    .pointer_bar
                    .is_some_and(|p| point_in_rect(p[0], p[1], r));
                if active || hov {
                    push_quad(&mut bar_cmds, r, pal.hover, [0.0; 4], 0.0, 0.0);
                }
                push_text(
                    &mut bar_cmds,
                    text,
                    &m.title,
                    r,
                    11.5,
                    if active { 600 } else { 400 },
                    "center",
                    if active || hov { pal.bright } else { pal.text },
                    bar_pixel_scale,
                );
                self.bar_hits.push(MenuHit {
                    rect: r,
                    kind: MenuHitKind::TopMenu(i),
                });
                if active {
                    open_anchor_x = x;
                }
                x += w + 2.0;
            }
            menu_end_x = x + 8.0;
        }

        // 3. 居中窗口标题（避免与左侧菜单栏或右侧三大键碰撞）
        let right_reserved = WIN_BTN_W * 3.0 + 12.0;
        let title_left = menu_end_x.max(right_reserved);
        let title_w = (bar_width - title_left * 2.0).max(160.0);
        let title_rect = if bar_width - right_reserved - menu_end_x >= 180.0 {
            if menu_bar.is_some() {
                [
                    menu_end_x + 8.0,
                    0.0,
                    (bar_width - right_reserved - menu_end_x - 16.0).max(80.0),
                    TITLE_BAR_HEIGHT,
                ]
            } else {
                [title_left, 0.0, title_w, TITLE_BAR_HEIGHT]
            }
        } else {
            [
                menu_end_x,
                0.0,
                (bar_width - right_reserved - menu_end_x).max(60.0),
                TITLE_BAR_HEIGHT,
            ]
        };
        push_text(
            &mut bar_cmds,
            text,
            title,
            title_rect,
            11.5,
            500,
            if menu_bar.is_some() { "left" } else { "center" },
            pal.title,
            bar_pixel_scale,
        );

        // 4. Windows / Linux 右上角紧贴自绘原生风格三大键（最小化 / 最大化 / 关闭）
        {
            let min_rect = [bar_width - WIN_BTN_W * 3.0, 0.0, WIN_BTN_W, TITLE_BAR_HEIGHT];
            let max_rect = [bar_width - WIN_BTN_W * 2.0, 0.0, WIN_BTN_W, TITLE_BAR_HEIGHT];
            let close_rect = [bar_width - WIN_BTN_W, 0.0, WIN_BTN_W, TITLE_BAR_HEIGHT];

            // 最小化按钮（悬停高亮 + 10×1 矢量横线）
            let min_hov = self
                .pointer_bar
                .is_some_and(|p| point_in_rect(p[0], p[1], min_rect));
            if min_hov {
                push_quad(&mut bar_cmds, min_rect, pal.hover, [0.0; 4], 0.0, 0.0);
            }
            push_quad(
                &mut bar_cmds,
                [min_rect[0] + 18.0, min_rect[1] + 16.0, 10.0, 1.0],
                if min_hov { pal.bright } else { pal.text },
                [0.0; 4],
                0.0,
                0.0,
            );
            self.bar_hits.push(MenuHit {
                rect: min_rect,
                kind: MenuHitKind::WinMinimize,
            });

            // 最大化 / 还原按钮（悬停高亮 + 矢量方框/双层还原方框）
            let max_hov = self
                .pointer_bar
                .is_some_and(|p| point_in_rect(p[0], p[1], max_rect));
            if max_hov {
                push_quad(&mut bar_cmds, max_rect, pal.hover, [0.0; 4], 0.0, 0.0);
            }
            let max_stroke = if max_hov { pal.bright } else { pal.text };
            if self.is_maximized {
                // 后方偏移小框 + 前方前景框（Windows 11 还原图标）
                push_quad(
                    &mut bar_cmds,
                    [max_rect[0] + 20.0, max_rect[1] + 10.0, 8.0, 8.0],
                    [0.0; 4],
                    max_stroke,
                    1.0,
                    0.0,
                );
                push_quad(
                    &mut bar_cmds,
                    [max_rect[0] + 18.0, max_rect[1] + 12.0, 8.0, 8.0],
                    if max_hov { pal.hover } else { pal.bar },
                    max_stroke,
                    1.0,
                    0.0,
                );
            } else {
                push_quad(
                    &mut bar_cmds,
                    [max_rect[0] + 18.0, max_rect[1] + 11.0, 10.0, 10.0],
                    [0.0; 4],
                    max_stroke,
                    1.0,
                    0.0,
                );
            }
            self.bar_hits.push(MenuHit {
                rect: max_rect,
                kind: MenuHitKind::WinMaximize,
            });

            // 关闭按钮（紧贴右上角，悬停变危险红且文字保持高对比反色）
            let close_hov = self
                .pointer_bar
                .is_some_and(|p| point_in_rect(p[0], p[1], close_rect));
            if close_hov {
                push_quad(
                    &mut bar_cmds,
                    close_rect,
                    pal.close_hover,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }
            push_text(
                &mut bar_cmds,
                text,
                "×",
                [close_rect[0], close_rect[1] - 1.0, close_rect[2], close_rect[3]],
                15.0,
                400,
                "center",
                if close_hov {
                    pal.close_hover_fg
                } else {
                    pal.text
                },
                bar_pixel_scale,
            );
            self.bar_hits.push(MenuHit {
                rect: close_rect,
                kind: MenuHitKind::WinClose,
            });
        }

        // 5. 展开的下拉菜单（仅非 macOS 内嵌菜单；绘制在内容 Pass 顶层以免被顶栏 Pass 裁剪）
        if let (Some(bar), Some(oi)) = (menu_bar, self.open_menu_idx) {
            if let Some(menu) = bar.menus.get(oi) {
                let pop_w = 224.0f32;
                let row_h = 24.0f32;
                let sep_h = 9.0f32;
                let mut total_h = 8.0f32;
                for e in &menu.entries {
                    total_h += match e {
                        AppMenuEntry::Item { .. } => row_h,
                        AppMenuEntry::Separator => sep_h,
                    };
                }
                let [anchor_vx, top_vy] = popup_anchor_to_content(open_anchor_x);
                let min_vx = popup_x_bounds[0];
                let max_vx = popup_x_bounds[1].max(min_vx + pop_w);
                let px = anchor_vx.clamp(min_vx, (max_vx - pop_w).max(min_vx));
                let py = top_vy;
                let pop_r = [px, py, pop_w, total_h];
                self.popup_rect = Some(pop_r);
                push_quad(&mut popup_cmds, pop_r, pal.popup, pal.popup_border, 1.0, 0.0);

                let mut cy = py + 4.0;
                for e in &menu.entries {
                    match e {
                        AppMenuEntry::Separator => {
                            push_quad(
                                &mut popup_cmds,
                                [px + 8.0, cy + 4.0, pop_w - 16.0, 1.0],
                                pal.popup_border,
                                [0.0; 4],
                                0.0,
                                0.0,
                            );
                            cy += sep_h;
                        }
                        AppMenuEntry::Item {
                            id,
                            label,
                            shortcut,
                        } => {
                            let ir = [px + 4.0, cy, pop_w - 8.0, row_h];
                            let hov = self
                                .pointer_content
                                .is_some_and(|p| point_in_rect(p[0], p[1], ir));
                            if hov {
                                push_quad(&mut popup_cmds, ir, pal.hover, [0.0; 4], 0.0, 0.0);
                            }
                            push_text(
                                &mut popup_cmds,
                                text,
                                label,
                                [ir[0] + 10.0, ir[1], ir[2] - 78.0, ir[3]],
                                11.5,
                                400,
                                "left",
                                if hov { pal.bright } else { pal.text },
                                content_pixel_scale,
                            );
                            if let Some(sc) = shortcut {
                                push_text(
                                    &mut popup_cmds,
                                    text,
                                    &sc.display_label(),
                                    [ir[0] + ir[2] - 72.0, ir[1], 64.0, ir[3]],
                                    10.5,
                                    400,
                                    "right",
                                    pal.muted,
                                    content_pixel_scale,
                                );
                            }
                            self.popup_hits.push(MenuHit {
                                rect: ir,
                                kind: MenuHitKind::Action(id.clone()),
                            });
                            cy += row_h;
                        }
                    }
                }
            }
        }

        MenuBarRenderOutput {
            bar_commands: bar_cmds,
            popup_commands: popup_cmds,
        }
    }
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn push_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
    radius: f32,
) {
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius,
        texture: None,
    });
}

#[allow(clippy::too_many_arguments)]
fn push_text(
    cmds: &mut Vec<UiDrawCommand>,
    text_engine: &mut TextEngine,
    text: &str,
    rect: [f32; 4],
    font_size: f32,
    font_weight: u16,
    align: &str,
    color: [f32; 4],
    pixel_scale: [f32; 2],
) {
    let glyphs = text_engine.layout_text(
        text,
        rect,
        [0.0; 4],
        "PingFang SC, Microsoft YaHei, sans-serif",
        font_size,
        font_weight,
        font_size * 1.25,
        0.0,
        align,
        color,
        None,
        None,
        true,
        true,
        pixel_scale,
    );
    if !glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs });
    }
}
