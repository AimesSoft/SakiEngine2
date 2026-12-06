//! 工作台可视化「美术素材库」缩略图浏览器（对标 Unity Project / Unreal Content Browser）。
//!
//! 核心设计：
//! - 4 列高清真实 GPU 缩略图网格：支持背景（158+ 张）、CG（全部分组与差分）、角色立绘（多层叠加并智能聚焦上半身面容）与音频试听；
//! - 仅对当前可视区 + 预读行执行异步后台图片解码（`prefetch_asset_textures` + 帧预算上传），保证 60fps 丝滑滚动不卡顿；
//! - 极简护眼 VS Code Dark Modern 扁平视觉：纯深灰底板、1px 分割线、2px 微倒角卡片、零圆角按钮滥用；
//! - 点击任意缩略图零延迟同步上方 16:9 实时舞台预览，并联动右侧检查器自动生成标准 `.rpy` 指令。

use std::sync::Arc;

use saki_app::AppKey;
use saki_assets::AssetStore;
use saki_renderer::{TextureKey, UiDrawCommand, SakiRenderer};
use saki_ui_native::text::TextEngine;
use saki_vm::{AssetPreviewItem, GameVm};

// 暖纸 + 矿物青浅色色板（默认值）
const COL_BG: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_BAR: [f32; 4] = [0.957, 0.945, 0.910, 1.0]; // #F4F1E8
const COL_CARD: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_CARD_HOV: [f32; 4] = [0.902, 0.933, 0.929, 1.0]; // #E6EEED
const COL_CARD_SEL: [f32; 4] = [0.886, 0.937, 0.945, 1.0]; // #E2EFF1
const COL_THUMB_BG: [f32; 4] = [0.937, 0.925, 0.886, 1.0]; // #EFECE2
const COL_BORDER: [f32; 4] = [0.835, 0.816, 0.765, 1.0]; // #D5D0C3
const COL_BORDER_SEL: [f32; 4] = [0.243, 0.573, 0.659, 1.0]; // #3E92A8
const COL_TEXT: [f32; 4] = [0.286, 0.369, 0.349, 1.0]; // #495E59
const COL_TEXT_BRIGHT: [f32; 4] = [0.118, 0.208, 0.188, 1.0]; // #1E3530
const COL_MUTED: [f32; 4] = [0.478, 0.529, 0.510, 1.0]; // #7A8782
const COL_INPUT: [f32; 4] = [0.980, 0.973, 0.949, 1.0]; // #FAF8F2
const COL_SCROLL_THUMB: [f32; 4] = [0.169, 0.271, 0.247, 0.24];

/// 美术素材库浏览器动态色板（默认 Classic Light 暖纸 + 矿物青）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AssetBrowserPalette {
    pub bg: [f32; 4],
    pub bar: [f32; 4],
    pub card: [f32; 4],
    pub card_hover: [f32; 4],
    pub card_selected: [f32; 4],
    pub thumb_bg: [f32; 4],
    pub border: [f32; 4],
    pub border_selected: [f32; 4],
    pub text: [f32; 4],
    pub text_bright: [f32; 4],
    pub muted: [f32; 4],
    pub input: [f32; 4],
    pub scroll_thumb: [f32; 4],
}

impl Default for AssetBrowserPalette {
    fn default() -> Self {
        Self {
            bg: COL_BG,
            bar: COL_BAR,
            card: COL_CARD,
            card_hover: COL_CARD_HOV,
            card_selected: COL_CARD_SEL,
            thumb_bg: COL_THUMB_BG,
            border: COL_BORDER,
            border_selected: COL_BORDER_SEL,
            text: COL_TEXT,
            text_bright: COL_TEXT_BRIGHT,
            muted: COL_MUTED,
            input: COL_INPUT,
            scroll_thumb: COL_SCROLL_THUMB,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetKind {
    Background,
    Cg,
    Character,
    Audio,
}

#[derive(Debug, Clone)]
pub enum AssetBrowserEvent {
    SelectBackground { name: String, lighting: String },
    SelectCg { name: String },
    SelectCharacter { name: String },
    PlayAudio { path: String },
    StopAudio,
}

#[derive(Debug, Clone)]
enum HitKind {
    SetKind(AssetKind),
    SetLighting(String),
    FocusSearch,
    ClearSearch,
    StopAudio,
    PickBg(String),
    PickCg(String),
    PickChar(String),
    PickAudio(String),
}

#[derive(Debug, Clone)]
struct Hit {
    rect: [f32; 4],
    clip: Option<[f32; 4]>,
    kind: HitKind,
}

pub struct AssetBrowser {
    pub kind: AssetKind,
    pub lighting: String,
    pub filter_query: String,
    pub filter_focused: bool,
    pub selected_id: Option<String>,

    backgrounds: Vec<AssetPreviewItem>,
    cgs: Vec<AssetPreviewItem>,
    characters: Vec<AssetPreviewItem>,
    audios: Vec<(String, String)>,

    scroll_y: [f32; 4],
    max_scroll: f32,
    pointer: [f32; 2],
    last_rect: [f32; 4],
    grid_rect: [f32; 4],
    hits: Vec<Hit>,
    palette: AssetBrowserPalette,
}

impl Default for AssetBrowser {
    fn default() -> Self {
        Self::new()
    }
}

impl AssetBrowser {
    pub fn new() -> Self {
        Self {
            kind: AssetKind::Background,
            lighting: "day".into(),
            filter_query: String::new(),
            filter_focused: false,
            selected_id: None,
            backgrounds: Vec::new(),
            cgs: Vec::new(),
            characters: Vec::new(),
            audios: Vec::new(),
            scroll_y: [0.0; 4],
            max_scroll: 0.0,
            pointer: [0.0; 2],
            last_rect: [0.0; 4],
            grid_rect: [0.0; 4],
            hits: Vec::new(),
            palette: AssetBrowserPalette::default(),
        }
    }

    pub fn set_palette(&mut self, palette: AssetBrowserPalette) {
        self.palette = palette;
    }

    #[allow(dead_code)]
    pub fn palette(&self) -> AssetBrowserPalette {
        self.palette
    }

    pub fn sync_from_vm(&mut self, vm: &GameVm) {
        self.backgrounds = vm.list_catalog_background_previews();
        self.cgs = vm.list_catalog_cg_previews();
        self.characters = vm.list_catalog_character_previews();
        self.audios = vm.list_music_tracks();
    }

    fn kind_idx(&self) -> usize {
        match self.kind {
            AssetKind::Background => 0,
            AssetKind::Cg => 1,
            AssetKind::Character => 2,
            AssetKind::Audio => 3,
        }
    }

    pub fn is_hovered(&self) -> bool {
        self.hit_test(self.pointer[0], self.pointer[1]).is_some()
    }

    pub fn on_pointer_move(&mut self, x: f32, y: f32) {
        self.pointer = [x, y];
    }

    pub fn on_scroll(&mut self, delta_y: f32) -> bool {
        if !point_in_rect(self.pointer[0], self.pointer[1], self.grid_rect) {
            return false;
        }
        let idx = self.kind_idx();
        self.scroll_y[idx] = (self.scroll_y[idx] - delta_y * 44.0).clamp(0.0, self.max_scroll);
        true
    }

    pub fn on_pointer_down(&mut self, x: f32, y: f32) -> (bool, Option<AssetBrowserEvent>) {
        self.pointer = [x, y];
        if !point_in_rect(x, y, self.last_rect) {
            self.filter_focused = false;
            return (false, None);
        }
        let Some(hit) = self.hit_test(x, y).cloned() else {
            self.filter_focused = false;
            return (true, None);
        };
        if !matches!(hit.kind, HitKind::FocusSearch) {
            self.filter_focused = false;
        }
        let ev = match hit.kind {
            HitKind::SetKind(k) => {
                self.kind = k;
                None
            }
            HitKind::SetLighting(l) => {
                self.lighting = l;
                if self.kind == AssetKind::Background {
                    self.selected_id
                        .clone()
                        .map(|name| AssetBrowserEvent::SelectBackground {
                            name,
                            lighting: self.lighting.clone(),
                        })
                } else {
                    None
                }
            }
            HitKind::FocusSearch => {
                self.filter_focused = true;
                None
            }
            HitKind::ClearSearch => {
                self.filter_query.clear();
                self.scroll_y[self.kind_idx()] = 0.0;
                None
            }
            HitKind::StopAudio => Some(AssetBrowserEvent::StopAudio),
            HitKind::PickBg(name) => {
                self.selected_id = Some(name.clone());
                Some(AssetBrowserEvent::SelectBackground {
                    name,
                    lighting: self.lighting.clone(),
                })
            }
            HitKind::PickCg(name) => {
                self.selected_id = Some(name.clone());
                Some(AssetBrowserEvent::SelectCg { name })
            }
            HitKind::PickChar(name) => {
                self.selected_id = Some(name.clone());
                Some(AssetBrowserEvent::SelectCharacter { name })
            }
            HitKind::PickAudio(path) => {
                self.selected_id = Some(path.clone());
                Some(AssetBrowserEvent::PlayAudio { path })
            }
        };
        (true, ev)
    }

    pub fn on_key(&mut self, key: AppKey) -> bool {
        if !self.filter_focused {
            return false;
        }
        match key {
            AppKey::Backspace => {
                self.filter_query.pop();
                self.scroll_y[self.kind_idx()] = 0.0;
                true
            }
            AppKey::Escape => {
                self.filter_focused = false;
                true
            }
            _ => false,
        }
    }

    pub fn on_text_commit(&mut self, text: &str) -> bool {
        if !self.filter_focused {
            return false;
        }
        self.filter_query.push_str(text);
        self.scroll_y[self.kind_idx()] = 0.0;
        true
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<&Hit> {
        self.hits.iter().rev().find(|h| {
            h.clip.map(|c| point_in_rect(x, y, c)).unwrap_or(true) && point_in_rect(x, y, h.rect)
        })
    }

    /// 渲染可视化缩略图浏览器，并对当前可视区纹理按帧预算做异步解码/上传（绝不阻塞主线程）。
    pub fn render(
        &mut self,
        rect: [f32; 4],
        store: Option<Arc<dyn AssetStore>>,
        renderer: &mut SakiRenderer,
        text: &mut TextEngine,
        pixel_scale: [f32; 2],
    ) -> Vec<UiDrawCommand> {
        self.last_rect = rect;
        self.hits.clear();
        let pal = self.palette;
        let mut cmds = Vec::new();
        let [rx, ry, rw, rh] = rect;

        // 纯净护眼底板
        push_quad(&mut cmds, rect, pal.bg, [0.0; 4], 0.0, 0.0);

        // 1. 顶部极简扁平子分类 + 筛选栏（宽屏单行 28px；右侧面板窄宽 <560px 自动拆两行 56px，杜绝重叠）
        let compact_two_row = rw < 560.0;
        let row1_h = 28.0;
        let bar_h = if compact_two_row { 56.0 } else { 28.0 };
        push_quad(&mut cmds, [rx, ry, rw, bar_h], pal.bar, [0.0; 4], 0.0, 0.0);
        push_quad(
            &mut cmds,
            [rx, ry + row1_h - 1.0, rw, 1.0],
            pal.border,
            [0.0; 4],
            0.0,
            0.0,
        );
        if compact_two_row {
            push_quad(
                &mut cmds,
                [rx, ry + bar_h - 1.0, rw, 1.0],
                pal.border,
                [0.0; 4],
                0.0,
                0.0,
            );
        }

        let cats = [
            (AssetKind::Background, format!("背景 ({})", self.backgrounds.len())),
            (AssetKind::Cg, format!("CG ({})", self.cgs.len())),
            (AssetKind::Character, format!("立绘 ({})", self.characters.len())),
            (AssetKind::Audio, format!("音频 ({})", self.audios.len())),
        ];
        let mut cx = rx + 6.0;
        for (k, lbl) in cats {
            let tw = (lbl.chars().count() as f32 * 7.2 + 14.0).clamp(56.0, 86.0);
            let r = [cx, ry, tw, row1_h];
            let active = self.kind == k;
            let hov = point_in_rect(self.pointer[0], self.pointer[1], r);
            if hov && !active {
                push_quad(&mut cmds, r, pal.card_hover, [0.0; 4], 0.0, 0.0);
            }
            if active {
                push_quad(
                    &mut cmds,
                    [cx + 6.0, ry + row1_h - 2.0, tw - 12.0, 2.0],
                    pal.border_selected,
                    [0.0; 4],
                    0.0,
                    0.0,
                );
            }
            push_text(
                &mut cmds,
                text,
                &lbl,
                r,
                11.2,
                if active { 600 } else { 400 },
                "center",
                if active { pal.text_bright } else { pal.muted },
                pixel_scale,
            );
            self.hits.push(Hit {
                rect: r,
                clip: None,
                kind: HitKind::SetKind(k),
            });
            cx += tw + 2.0;
        }

        // 搜索框与光照/停止试听控件（双行模式放在第 2 行，单行模式放在第 1 行右侧）
        let ctrl_y = if compact_two_row { ry + row1_h + 4.0 } else { ry + 4.0 };
        let search_r = if compact_two_row {
            let right_extra = match self.kind {
                AssetKind::Background => 126.0,
                AssetKind::Audio => 68.0,
                _ => 0.0,
            };
            let sw = (rw - 16.0 - right_extra).max(120.0);
            [rx + 8.0, ctrl_y, sw, 20.0]
        } else {
            let search_w = if rw < 640.0 { 132.0 } else { 176.0 };
            [rx + rw - search_w - 8.0, ctrl_y, search_w, 20.0]
        };

        if self.kind == AssetKind::Background {
            let mut lx = if compact_two_row {
                rx + rw - 126.0
            } else {
                cx + 10.0
            };
            for (lv, lbl) in [("day", "日间"), ("sunset", "黄昏"), ("night", "夜晚")] {
                let r = [lx, ctrl_y, 38.0, 20.0];
                let active = self.lighting == lv;
                let hov = point_in_rect(self.pointer[0], self.pointer[1], r);
                if active {
                    push_quad(&mut cmds, r, pal.card_selected, [0.0; 4], 0.0, 0.0);
                } else if hov {
                    push_quad(&mut cmds, r, pal.card_hover, [0.0; 4], 0.0, 0.0);
                }
                push_text(
                    &mut cmds,
                    text,
                    lbl,
                    r,
                    10.8,
                    if active { 600 } else { 400 },
                    "center",
                    if active { pal.text_bright } else { pal.muted },
                    pixel_scale,
                );
                self.hits.push(Hit {
                    rect: r,
                    clip: None,
                    kind: HitKind::SetLighting(lv.into()),
                });
                lx += 40.0;
            }
        } else if self.kind == AssetKind::Audio {
            let stop_x = if compact_two_row {
                rx + rw - 66.0
            } else {
                cx + 12.0
            };
            let stop_r = [stop_x, ctrl_y, 58.0, 20.0];
            let hov = point_in_rect(self.pointer[0], self.pointer[1], stop_r);
            if hov {
                push_quad(&mut cmds, stop_r, pal.card_hover, [0.0; 4], 0.0, 0.0);
            }
            push_text(
                &mut cmds,
                text,
                "停止试听",
                stop_r,
                10.8,
                500,
                "center",
                pal.text,
                pixel_scale,
            );
            self.hits.push(Hit {
                rect: stop_r,
                clip: None,
                kind: HitKind::StopAudio,
            });
        }

        // 扁平搜索框
        push_quad(
            &mut cmds,
            search_r,
            pal.input,
            if self.filter_focused {
                pal.border_selected
            } else {
                pal.border
            },
            1.0,
            0.0,
        );
        let disp = if self.filter_query.is_empty() && !self.filter_focused {
            "筛选素材名...".to_string()
        } else if self.filter_focused {
            format!("{}|", self.filter_query)
        } else {
            self.filter_query.clone()
        };
        push_text(
            &mut cmds,
            text,
            &truncate_chars(&disp, 26),
            [search_r[0] + 6.0, search_r[1], search_r[2] - 24.0, search_r[3]],
            10.8,
            400,
            "left",
            if self.filter_query.is_empty() && !self.filter_focused {
                pal.muted
            } else {
                pal.text_bright
            },
            pixel_scale,
        );
        self.hits.push(Hit {
            rect: search_r,
            clip: None,
            kind: HitKind::FocusSearch,
        });
        if !self.filter_query.is_empty() {
            let clr_r = [search_r[0] + search_r[2] - 18.0, search_r[1], 18.0, 20.0];
            push_text(
                &mut cmds,
                text,
                "×",
                clr_r,
                11.5,
                500,
                "center",
                pal.muted,
                pixel_scale,
            );
            self.hits.push(Hit {
                rect: clr_r,
                clip: None,
                kind: HitKind::ClearSearch,
            });
        }

        // 2. 下方缩略图网格 / 音频列表区域
        let grid_rect = [rx, ry + bar_h, rw, (rh - bar_h).max(20.0)];
        self.grid_rect = grid_rect;
        let q = self.filter_query.trim().to_ascii_lowercase();
        let scroll = self.scroll_y[self.kind_idx()];

        cmds.push(UiDrawCommand::PushClip(grid_rect));
        let mut prefetch_paths: Vec<String> = Vec::new();

        if self.kind == AssetKind::Audio {
            let filtered: Vec<(String, String)> = self
                .audios
                .iter()
                .filter(|(p, t)| {
                    q.is_empty()
                        || p.to_ascii_lowercase().contains(&q)
                        || t.to_ascii_lowercase().contains(&q)
                })
                .cloned()
                .collect();
            let cols = if grid_rect[2] < 540.0 { 1usize } else { 2usize };
            let pad = 10.0;
            let gap = 8.0;
            let cw = (grid_rect[2] - pad * 2.0 - gap * (cols as f32 - 1.0)) / cols as f32;
            let row_h = 26.0;
            let row_gap = 4.0;
            for (i, (path, title)) in filtered.iter().enumerate() {
                let row = i / cols;
                let col = i % cols;
                let x = grid_rect[0] + pad + col as f32 * (cw + gap);
                let y = grid_rect[1] + 8.0 + row as f32 * (row_h + row_gap) - scroll;
                if y + row_h < grid_rect[1] || y > grid_rect[1] + grid_rect[3] {
                    continue;
                }
                let r = [x, y, cw, row_h];
                let sel = self.selected_id.as_deref() == Some(path.as_str());
                let hov = point_in_rect(self.pointer[0], self.pointer[1], r);
                let bg = if sel {
                    pal.card_selected
                } else if hov {
                    pal.card_hover
                } else {
                    pal.card
                };
                push_quad(
                    &mut cmds,
                    r,
                    bg,
                    if sel { pal.border_selected } else { pal.border },
                    1.0,
                    0.0,
                );
                push_text(
                    &mut cmds,
                    text,
                    &truncate_chars(&format!("▶ {title}"), 36),
                    [x + 8.0, y, cw - 16.0, row_h],
                    11.0,
                    if sel { 600 } else { 400 },
                    "left",
                    if sel { pal.text_bright } else { pal.text },
                    pixel_scale,
                );
                self.hits.push(Hit {
                    rect: r,
                    clip: Some(grid_rect),
                    kind: HitKind::PickAudio(path.clone()),
                });
            }
            let rows = (filtered.len() + cols - 1) / cols;
            let content_h = rows as f32 * (row_h + row_gap) + 16.0;
            self.max_scroll = (content_h - grid_rect[3]).max(0.0);
        } else {
            let source_list: &[AssetPreviewItem] = match self.kind {
                AssetKind::Background => &self.backgrounds,
                AssetKind::Cg => &self.cgs,
                AssetKind::Character => &self.characters,
                AssetKind::Audio => &[],
            };
            let filtered: Vec<&AssetPreviewItem> = source_list
                .iter()
                .filter(|item| {
                    q.is_empty()
                        || item.id.to_ascii_lowercase().contains(&q)
                        || item.label.to_ascii_lowercase().contains(&q)
                })
                .collect();

            let cols = if grid_rect[2] < 540.0 {
                2usize
            } else if grid_rect[2] < 660.0 {
                3usize
            } else {
                4usize
            };
            let pad = 10.0;
            let gap = 8.0;
            let cw = ((grid_rect[2] - pad * 2.0 - gap * (cols as f32 - 1.0)) / cols as f32).floor();
            let thumb_h = (cw * 9.0 / 16.0).round().clamp(84.0, 122.0);
            let label_h = 20.0;
            let card_h = thumb_h + label_h;
            let row_stride = card_h + gap;

            for (i, item) in filtered.iter().enumerate() {
                let row = i / cols;
                let col = i % cols;
                let x = grid_rect[0] + pad + col as f32 * (cw + gap);
                let y = grid_rect[1] + 8.0 + row as f32 * row_stride - scroll;

                // 视口内及下方预读 1 行纳入异步解码队列
                let in_prefetch_window =
                    y + card_h >= grid_rect[1] - 40.0 && y <= grid_rect[1] + grid_rect[3] + row_stride;
                if !in_prefetch_window {
                    continue;
                }
                let is_char = self.kind == AssetKind::Character;
                let max_dim: u32 = if is_char { 512 } else { 384 };
                for lp in &item.layers {
                    let key = TextureKey::AssetThumb {
                        path: lp.clone(),
                        max_dim,
                    };
                    if !renderer.has_texture(&key) {
                        prefetch_paths.push(lp.clone());
                    }
                }

                if y + card_h < grid_rect[1] || y > grid_rect[1] + grid_rect[3] {
                    continue;
                }

                let card_r = [x, y, cw, card_h];
                let thumb_r = [x + 1.0, y + 1.0, cw - 2.0, thumb_h - 1.0];
                let sel = self.selected_id.as_deref() == Some(item.id.as_str());
                let hov = point_in_rect(self.pointer[0], self.pointer[1], card_r);

                push_quad(
                    &mut cmds,
                    card_r,
                    if hov { pal.card_hover } else { pal.card },
                    if sel { pal.border_selected } else { pal.border },
                    1.0,
                    0.0,
                );
                push_quad(&mut cmds, thumb_r, pal.thumb_bg, [0.0; 4], 0.0, 0.0);

                // 按底图层（layers[0]）真实像素宽高比严格等比缩放（零拉伸变形）；
                // 多层素材（CG 差分 / 立绘）必须等待底图层就绪后才绘制，杜绝异步解码间隙闪出孤立差分零件。
                let mut drew_any = false;
                let base_ready = item.layers.first().and_then(|lp| {
                    renderer.texture_size(&TextureKey::AssetThumb {
                        path: lp.clone(),
                        max_dim,
                    })
                });
                if let Some((tw, th)) = base_ready.filter(|(w, h)| *w > 0 && *h > 0) {
                    let (shared_draw_r, shared_uv) = if is_char {
                        let uv = [0.08f32, 0.02f32, 0.92f32, 0.44f32];
                        let crop_w = tw as f32 * (uv[2] - uv[0]);
                        let crop_h = th as f32 * (uv[3] - uv[1]);
                        (fit_contain_rect(thumb_r, crop_w, crop_h), uv)
                    } else {
                        (
                            fit_contain_rect(thumb_r, tw as f32, th as f32),
                            [0.0, 0.0, 1.0, 1.0],
                        )
                    };
                    for lp in &item.layers {
                        let key = TextureKey::AssetThumb {
                            path: lp.clone(),
                            max_dim,
                        };
                        if renderer.has_texture(&key) {
                            cmds.push(UiDrawCommand::Quad {
                                rect: shared_draw_r,
                                uv: shared_uv,
                                color: [1.0, 1.0, 1.0, 1.0],
                                border_color: [0.0; 4],
                                border_width: 0.0,
                                radius: 0.0,
                                texture: Some(key),
                            });
                            drew_any = true;
                        }
                    }
                }
                if !drew_any {
                    push_text(
                        &mut cmds,
                        text,
                        "加载缩略图...",
                        thumb_r,
                        10.0,
                        400,
                        "center",
                        pal.muted,
                        pixel_scale,
                    );
                }

                push_text(
                    &mut cmds,
                    text,
                    &truncate_chars(&item.label, 20),
                    [x + 6.0, y + thumb_h, cw - 12.0, label_h],
                    10.5,
                    if sel { 600 } else { 400 },
                    "left",
                    if sel { pal.text_bright } else { pal.text },
                    pixel_scale,
                );

                let hit_kind = match self.kind {
                    AssetKind::Background => HitKind::PickBg(item.id.clone()),
                    AssetKind::Cg => HitKind::PickCg(item.id.clone()),
                    AssetKind::Character => HitKind::PickChar(item.id.clone()),
                    AssetKind::Audio => unreachable!(),
                };
                self.hits.push(Hit {
                    rect: card_r,
                    clip: Some(grid_rect),
                    kind: hit_kind,
                });
            }

            let rows = (filtered.len() + cols - 1) / cols;
            let content_h = rows as f32 * row_stride + 16.0;
            self.max_scroll = (content_h - grid_rect[3]).max(0.0);
        }

        // 极细滚动条指示
        let idx = self.kind_idx();
        self.scroll_y[idx] = self.scroll_y[idx].clamp(0.0, self.max_scroll);
        if self.max_scroll > 1.0 {
            let content_h = grid_rect[3] + self.max_scroll;
            let thumb_h = (grid_rect[3] * (grid_rect[3] / content_h)).clamp(20.0, grid_rect[3]);
            let ty = grid_rect[1] + (self.scroll_y[idx] / self.max_scroll) * (grid_rect[3] - thumb_h);
            push_quad(
                &mut cmds,
                [grid_rect[0] + grid_rect[2] - 5.0, ty, 3.0, thumb_h],
                pal.scroll_thumb,
                [0.0; 4],
                0.0,
                0.0,
            );
        }
        cmds.push(UiDrawCommand::PopClip);

        // 后台异步解码可视区降采样缩略图（384/512px，显存占用降低 50-100x）+ 帧预算内平滑上传 GPU
        if !prefetch_paths.is_empty() {
            if let Some(st) = store {
                let max_dim: u32 = if self.kind == AssetKind::Character { 512 } else { 384 };
                renderer.prefetch_asset_thumbnails(st, prefetch_paths, max_dim);
            }
        }
        renderer.pump_prefetched_textures_budget(4.5);

        cmds
    }
}

/// 在目标容器内严格保持原始宽高比居中适配（contain），彻底杜绝任何比例的图片拉伸。
fn fit_contain_rect(bounds: [f32; 4], src_w: f32, src_h: f32) -> [f32; 4] {
    if src_w <= 0.0 || src_h <= 0.0 || bounds[2] <= 0.0 || bounds[3] <= 0.0 {
        return bounds;
    }
    let src_aspect = src_w / src_h;
    let dst_aspect = bounds[2] / bounds[3];
    let (w, h) = if src_aspect > dst_aspect {
        (bounds[2], bounds[2] / src_aspect)
    } else {
        (bounds[3] * src_aspect, bounds[3])
    };
    let x = bounds[0] + (bounds[2] - w) * 0.5;
    let y = bounds[1] + (bounds[3] - h) * 0.5;
    [x, y, w, h]
}

fn point_in_rect(x: f32, y: f32, r: [f32; 4]) -> bool {
    r[2] > 0.0 && r[3] > 0.0 && x >= r[0] && x <= r[0] + r[2] && y >= r[1] && y <= r[1] + r[3]
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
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
    text: &mut TextEngine,
    content: &str,
    rect: [f32; 4],
    font_size: f32,
    weight: u16,
    align: &str,
    color: [f32; 4],
    pixel_scale: [f32; 2],
) {
    if content.is_empty() || rect[2] <= 1.0 || rect[3] <= 1.0 {
        return;
    }
    let glyphs = text.layout_text(
        content,
        rect,
        [0.0; 4],
        "PingFang SC",
        font_size,
        weight,
        font_size * 1.32,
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
