use saki_renderer::{TextureKey, UiDrawCommand};
use saki_vm::UiState;

use crate::NativeUiRuntime;
use crate::text::TextEngine;

/// 判断当前是否处于独占全屏的脚本演出画布（如开场共鸣等待画布、零点时钟切换演出、内核启动终端演出），
/// 独占模式下不叠画常规 ADV 对话框与 QuickMenu。
pub(crate) fn is_exclusive_script_canvas(state: &UiState) -> bool {
    state.script_canvas.as_ref().is_some_and(|cv| {
        matches!(
            cv.id.as_str(),
            "builtin.magnetic_wait"
                | "builtin.magnetic_end"
                | "builtin.ending_credits"
                | "builtin.clock_shift"
                | "builtin.linux_boot"
        )
    })
}

#[inline]
fn smooth_step(edge0: f32, edge1: f32, value: f32) -> f32 {
    if (edge1 - edge0).abs() <= f32::EPSILON {
        return if value < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn ease_out_expo(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c >= 1.0 {
        1.0
    } else {
        1.0 - 2.0_f32.powf(-10.0 * c)
    }
}

#[inline]
fn ease_out_quint(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u * u * u
}

#[inline]
fn ease_in_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c < 0.5 {
        4.0 * c * c * c
    } else {
        1.0 - (-2.0 * c + 2.0).powi(3) * 0.5
    }
}

/// 确定性二维哈希（返回 `[0.0, 1.0)`），确保同一进度 `p` 永远输出像素一致的帧。
#[inline]
fn hash_2d(a: i32, b: i32) -> f32 {
    let mut x = (a as u32)
        .wrapping_mul(374_761_393)
        .wrapping_add((b as u32).wrapping_mul(668_265_263));
    x = (x ^ (x >> 13)).wrapping_mul(1_274_126_177);
    x ^= x >> 16;
    (x & 0x00FF_FFFF) as f32 / 16_777_216.0
}

/// 轻量确定性 PRNG（Mulberry32），与前端原型同源算法。
struct DeterministicRng(u32);

impl DeterministicRng {
    fn new(seed: u32) -> Self {
        Self(seed)
    }

    fn next_f32(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x6D2B_79F5);
        let mut t = self.0;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        ((t ^ (t >> 14)) as f32) / 4_294_967_296.0
    }
}

fn lookup_canvas_param<'a>(
    state: &'a UiState,
    canvas_id: &str,
    key: &str,
    default: &'a str,
) -> &'a str {
    let full_key = format!("canvas.{canvas_id}.{key}");
    state
        .custom
        .get(&full_key)
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
}

/// 将内核启动终端顶栏文案自动拆分为三段分层着色片段：
/// `(属性前缀如 #[panic_handler], 主语句如 use ...;, 尾注 // ...)`。
pub(crate) fn split_linux_header_segments(header: &str) -> (&str, &str, &str) {
    let trimmed = header.trim();
    let (attr, rest) = if trimmed.starts_with("#[") || trimmed.starts_with('[') {
        if let Some(end) = trimmed.find(']') {
            (&trimmed[..=end], trimmed[end + 1..].trim_start())
        } else {
            ("", trimmed)
        }
    } else {
        ("", trimmed)
    };
    let (main, comment) = if let Some(pos) = rest.find("//") {
        (rest[..pos].trim_end(), rest[pos..].trim_start())
    } else {
        (rest.trim(), "")
    };
    (attr, main, comment)
}

#[inline]
fn push_quad(cmds: &mut Vec<UiDrawCommand>, rect: [f32; 4], color: [f32; 4]) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || color[3] <= 0.0005 {
        return;
    }
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color: [0.0; 4],
        border_width: 0.0,
        radius: 0.0,
        texture: None,
    });
}

#[inline]
fn push_bordered_quad(
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    color: [f32; 4],
    border_color: [f32; 4],
    border_width: f32,
) {
    if rect[2] <= 0.0 || rect[3] <= 0.0 || (color[3] <= 0.0005 && border_color[3] <= 0.0005) {
        return;
    }
    cmds.push(UiDrawCommand::Quad {
        rect,
        uv: [0.0, 0.0, 1.0, 1.0],
        color,
        border_color,
        border_width,
        radius: 0.0,
        texture: None,
    });
}

struct ClockSlotLayout {
    slot_cx: Vec<f32>,
    slot_w: Vec<f32>,
    layout_scale: f32,
    left_x: f32,
    digit_size: f32,
    slot_h: f32,
    slot_y: f32,
    ink_top: f32,
    baseline_y: f32,
    colon_sq: f32,
    colon_gap_half: f32,
    anchor_slot_idx: usize,
}

impl ClockSlotLayout {
    fn build(from_chars: &[char], pre_chars: &[char], to_chars: &[char]) -> Self {
        let slot_count = from_chars
            .len()
            .max(pre_chars.len())
            .max(to_chars.len())
            .max(1);
        let is_sep_char = |ch: char| matches!(ch, ':' | '.' | '-' | '/' | ' ');
        let mut raw_w = Vec::with_capacity(slot_count);
        let mut raw_total = 0.0f32;
        for i in 0..slot_count {
            let tc = to_chars.get(i).copied().unwrap_or('0');
            let fc = from_chars.get(i).copied().unwrap_or(tc);
            let w = if is_sep_char(tc) && is_sep_char(fc) {
                46.0
            } else {
                86.0
            };
            raw_w.push(w);
            raw_total += w;
        }
        let max_total_w = 960.0f32;
        let layout_scale = if raw_total > max_total_w {
            max_total_w / raw_total
        } else {
            1.0
        };
        let total_w = raw_total * layout_scale;
        let left_x = 640.0 - total_w * 0.5;
        let mut slot_cx = Vec::with_capacity(slot_count);
        let mut slot_w = Vec::with_capacity(slot_count);
        let mut cur_x = left_x;
        let mut anchor_slot_idx = slot_count - 1;
        for (i, rw) in raw_w.iter().enumerate() {
            let sw = rw * layout_scale;
            slot_w.push(sw);
            slot_cx.push(cur_x + sw * 0.5);
            cur_x += sw;
            let tc = to_chars.get(i).copied().unwrap_or('0');
            if !is_sep_char(tc) {
                anchor_slot_idx = i;
            }
        }
        let digit_size = (122.0 * layout_scale).clamp(48.0, 122.0);
        let slot_h = (140.0 * layout_scale).clamp(64.0, 148.0);
        let slot_y = 360.0 - slot_h * 0.5;
        let half_ink = (44.0 * layout_scale).clamp(22.0, 48.0);
        let ink_top = 360.0 - half_ink;
        let baseline_y = (360.0 + half_ink + 10.0 * layout_scale).round();
        let colon_sq = (13.0 * layout_scale).clamp(6.0, 14.0).round();
        let colon_gap_half = (22.0 * layout_scale).clamp(10.0, 24.0);
        Self {
            slot_cx,
            slot_w,
            layout_scale,
            left_x,
            digit_size,
            slot_h,
            slot_y,
            ink_top,
            baseline_y,
            colon_sq,
            colon_gap_half,
            anchor_slot_idx,
        }
    }

    fn anchor_rect(&self) -> [f32; 4] {
        let idx = self.anchor_slot_idx;
        let w = (self.slot_w[idx] + 2.0).max(44.0).round();
        let x = (self.slot_cx[idx] - w * 0.5).round();
        let y = (self.ink_top - 10.0 * self.layout_scale).round();
        let h = (self.baseline_y - y).max(40.0).round();
        [x, y, w, h]
    }
}

#[derive(Clone, Copy)]
struct SlabPunch {
    dx: f32,
    dy: f32,
    s: f32,
}

struct Beat1Slab {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    vx: f32,
    vy: f32,
    punch_outs: &'static [SlabPunch],
    satellites: &'static [SlabPunch],
}

const CS_BEAT1_SLABS: &[Beat1Slab] = &[
    Beat1Slab {
        x: 320.0,
        y: 296.0,
        w: 70.0,
        h: 66.0,
        vx: -10.0,
        vy: -4.0,
        punch_outs: &[SlabPunch {
            dx: 8.0,
            dy: 10.0,
            s: 10.0,
        }],
        satellites: &[
            SlabPunch {
                dx: -14.0,
                dy: -12.0,
                s: 10.0,
            },
            SlabPunch {
                dx: 74.0,
                dy: -8.0,
                s: 5.0,
            },
        ],
    },
    Beat1Slab {
        x: 472.0,
        y: 368.0,
        w: 72.0,
        h: 52.0,
        vx: -4.0,
        vy: 6.0,
        punch_outs: &[SlabPunch {
            dx: 54.0,
            dy: 34.0,
            s: 8.0,
        }],
        satellites: &[SlabPunch {
            dx: -10.0,
            dy: 44.0,
            s: 6.0,
        }],
    },
    Beat1Slab {
        x: 612.0,
        y: 298.0,
        w: 66.0,
        h: 48.0,
        vx: 0.0,
        vy: -7.0,
        punch_outs: &[SlabPunch {
            dx: 8.0,
            dy: 8.0,
            s: 6.0,
        }],
        satellites: &[
            SlabPunch {
                dx: 68.0,
                dy: -14.0,
                s: 12.0,
            },
            SlabPunch {
                dx: -10.0,
                dy: 4.0,
                s: 4.0,
            },
        ],
    },
    Beat1Slab {
        x: 734.0,
        y: 330.0,
        w: 60.0,
        h: 44.0,
        vx: 5.0,
        vy: 0.0,
        punch_outs: &[SlabPunch {
            dx: 44.0,
            dy: 8.0,
            s: 6.0,
        }],
        satellites: &[SlabPunch {
            dx: -8.0,
            dy: -10.0,
            s: 5.0,
        }],
    },
    Beat1Slab {
        x: 874.0,
        y: 344.0,
        w: 92.0,
        h: 86.0,
        vx: 12.0,
        vy: 5.0,
        punch_outs: &[
            SlabPunch {
                dx: 12.0,
                dy: 64.0,
                s: 9.0,
            },
            SlabPunch {
                dx: 68.0,
                dy: 70.0,
                s: 7.0,
            },
        ],
        satellites: &[
            SlabPunch {
                dx: 92.0,
                dy: -16.0,
                s: 16.0,
            },
            SlabPunch {
                dx: -12.0,
                dy: 74.0,
                s: 5.0,
            },
        ],
    },
    Beat1Slab {
        x: 546.0,
        y: 390.0,
        w: 58.0,
        h: 28.0,
        vx: -2.0,
        vy: 8.0,
        punch_outs: &[SlabPunch {
            dx: 8.0,
            dy: 16.0,
            s: 5.0,
        }],
        satellites: &[SlabPunch {
            dx: 62.0,
            dy: 20.0,
            s: 5.0,
        }],
    },
];

struct BurstShard {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    vx: f32,
    vy: f32,
    hollow: bool,
}

const CS_BEAT1_BURST_SHARDS: &[BurstShard] = &[
    BurstShard { x: 248.0, y: 325.0, w: 18.0, h: 18.0, vx: -26.0, vy: -4.0, hollow: false },
    BurstShard { x: 278.0, y: 378.0, w: 10.0, h: 10.0, vx: -18.0, vy: 8.0, hollow: true },
    BurstShard { x: 202.0, y: 331.0, w: 38.0, h: 3.0, vx: -34.0, vy: 0.0, hollow: false },
    BurstShard { x: 296.0, y: 274.0, w: 8.0, h: 8.0, vx: -16.0, vy: -14.0, hollow: false },
    BurstShard { x: 398.0, y: 424.0, w: 12.0, h: 12.0, vx: -8.0, vy: 16.0, hollow: true },
    BurstShard { x: 452.0, y: 276.0, w: 34.0, h: 2.0, vx: -4.0, vy: -16.0, hollow: false },
    BurstShard { x: 526.0, y: 282.0, w: 9.0, h: 9.0, vx: -2.0, vy: -14.0, hollow: false },
    BurstShard { x: 694.0, y: 422.0, w: 14.0, h: 14.0, vx: 6.0, vy: 14.0, hollow: false },
    BurstShard { x: 794.0, y: 280.0, w: 11.0, h: 11.0, vx: 10.0, vy: -14.0, hollow: true },
    BurstShard { x: 836.0, y: 432.0, w: 46.0, h: 2.0, vx: 14.0, vy: 12.0, hollow: false },
    BurstShard { x: 988.0, y: 318.0, w: 14.0, h: 14.0, vx: 22.0, vy: -8.0, hollow: true },
    BurstShard { x: 1018.0, y: 376.0, w: 22.0, h: 22.0, vx: 30.0, vy: 6.0, hollow: false },
    BurstShard { x: 1054.0, y: 332.0, w: 48.0, h: 3.0, vx: 36.0, vy: 0.0, hollow: false },
    BurstShard { x: 966.0, y: 274.0, w: 7.0, h: 7.0, vx: 18.0, vy: -16.0, hollow: false },
    BurstShard { x: 158.0, y: 382.0, w: 8.0, h: 8.0, vx: -32.0, vy: 6.0, hollow: false },
    BurstShard { x: 1112.0, y: 381.0, w: 9.0, h: 9.0, vx: 32.0, vy: 4.0, hollow: false },
];

fn draw_horizon_wing_ruler(
    cmds: &mut Vec<UiDrawCommand>,
    y: f32,
    span_ratio: f32,
    rgb: [f32; 3],
    wing_alpha: f32,
    center_alpha: f32,
    tick_alpha: f32,
    anchor_size: f32,
) {
    let left_edge = 56.0f32;
    let cx = 640.0f32;
    let half_span = (cx - left_edge) * span_ratio.clamp(0.0, 1.0);
    let x_start = cx - half_span;
    let x_end = cx + half_span;
    let ry = y.round();

    if center_alpha > 0.005 {
        push_quad(
            cmds,
            [x_start.round(), ry, (x_end - x_start).round(), 1.0],
            [rgb[0], rgb[1], rgb[2], center_alpha.clamp(0.0, 1.0)],
        );
    }

    let left_wing_end = x_end.min(306.0);
    if left_wing_end > x_start {
        push_quad(
            cmds,
            [x_start.round(), ry, (left_wing_end - x_start).round(), 1.0],
            [rgb[0], rgb[1], rgb[2], wing_alpha.clamp(0.0, 1.0)],
        );
    }
    let right_wing_start = x_start.max(974.0);
    if x_end > right_wing_start {
        push_quad(
            cmds,
            [right_wing_start.round(), ry, (x_end - right_wing_start).round(), 1.0],
            [rgb[0], rgb[1], rgb[2], wing_alpha.clamp(0.0, 1.0)],
        );
    }

    if tick_alpha > 0.005 && span_ratio > 0.65 {
        let ta = tick_alpha.clamp(0.0, 1.0);
        let mut tx = 88.0f32;
        while tx <= 296.0 {
            if tx >= x_start {
                push_quad(cmds, [tx, ry - 3.0, 1.0, 7.0], [rgb[0], rgb[1], rgb[2], ta]);
            }
            tx += 34.0;
        }
        let mut tx = 984.0f32;
        while tx <= 1192.0 {
            if tx <= x_end {
                push_quad(cmds, [tx, ry - 3.0, 1.0, 7.0], [rgb[0], rgb[1], rgb[2], ta]);
            }
            tx += 34.0;
        }
        let bracket_a = (tick_alpha * 1.65).clamp(0.0, 1.0);
        push_quad(cmds, [306.0, ry - 5.0, 1.0, 11.0], [rgb[0], rgb[1], rgb[2], bracket_a]);
        push_quad(cmds, [974.0, ry - 5.0, 1.0, 11.0], [rgb[0], rgb[1], rgb[2], bracket_a]);
    }

    if anchor_size > 0.0 && span_ratio > 0.08 {
        let half = (anchor_size * 0.5).floor();
        let aa = (wing_alpha + 0.36).clamp(0.0, 1.0);
        push_quad(
            cmds,
            [x_start.round() - half, ry - half, anchor_size, anchor_size],
            [rgb[0], rgb[1], rgb[2], aa],
        );
        push_quad(
            cmds,
            [x_end.round() - half, ry - half, anchor_size, anchor_size],
            [rgb[0], rgb[1], rgb[2], aa],
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_clock_time_glyphs(
    text: &mut TextEngine,
    cmds: &mut Vec<UiDrawCommand>,
    layout: &ClockSlotLayout,
    chars: &[char],
    color: [f32; 4],
    font_family: &str,
    pixel_scale: [f32; 2],
    dx: f32,
    dy: f32,
    skip_slot: Option<usize>,
) {
    if color[3] <= 0.002 {
        return;
    }
    let mut char_buf = [0u8; 4];
    let line_h = layout.digit_size * 1.08;
    for i in 0..layout.slot_cx.len() {
        if skip_slot == Some(i) {
            continue;
        }
        let ch = chars.get(i).copied().unwrap_or('0');
        let sx = layout.slot_cx[i] + dx;
        let sw = layout.slot_w[i];
        if ch == ':' {
            let sq = layout.colon_sq;
            let half = sq * 0.5;
            let gh = layout.colon_gap_half;
            push_quad(
                cmds,
                [(sx - half).round(), (360.0 + dy - gh - half).round(), sq, sq],
                color,
            );
            push_quad(
                cmds,
                [(sx - half).round(), (360.0 + dy + gh - half).round(), sq, sq],
                color,
            );
        } else {
            let ch_str = ch.encode_utf8(&mut char_buf);
            let glyphs = text.layout_text(
                ch_str,
                [sx - sw * 0.5, layout.slot_y + dy, sw, layout.slot_h],
                [0.0; 4],
                font_family,
                layout.digit_size,
                500,
                line_h,
                0.0,
                "center",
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
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_inverted_logo_slab<F>(
    text: &mut TextEngine,
    cmds: &mut Vec<UiDrawCommand>,
    rect: [f32; 4],
    slab_fill: [f32; 4],
    inverted_fg: [f32; 4],
    punch_outs: &[SlabPunch],
    satellites: &[SlabPunch],
    draw_fg: F,
) where
    F: FnOnce(&mut TextEngine, &mut Vec<UiDrawCommand>, [f32; 4]),
{
    cmds.push(UiDrawCommand::PushClip(rect));
    push_quad(cmds, rect, slab_fill);
    draw_fg(text, cmds, inverted_fg);
    for po in punch_outs {
        push_quad(
            cmds,
            [(rect[0] + po.dx).round(), (rect[1] + po.dy).round(), po.s, po.s],
            inverted_fg,
        );
    }
    cmds.push(UiDrawCommand::PopClip);
    for sat in satellites {
        push_quad(
            cmds,
            [(rect[0] + sat.dx).round(), (rect[1] + sat.dy).round(), sat.s, sat.s],
            slab_fill,
        );
    }
}

fn format_clock_ms(p: f32, from_str: &str, pre_str: &str, to_str: &str) -> String {
    if p < 0.28 {
        let ms = ((p / 0.28) * 1000.0).floor().clamp(0.0, 999.0) as u32;
        format!("{from_str}.{ms:03}")
    } else if p < 0.52 {
        let ms = (((p - 0.28) / 0.24) * 1000.0).floor().clamp(0.0, 999.0) as u32;
        format!("{pre_str}.{ms:03}")
    } else {
        format!("{to_str}.000")
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_clock_corner_hud(
    text: &mut TextEngine,
    cmds: &mut Vec<UiDrawCommand>,
    p: f32,
    header: &str,
    from_str: &str,
    pre_str: &str,
    to_str: &str,
    font_family: &str,
    pixel_scale: [f32; 2],
    fg_rgb: [f32; 3],
    inverted: bool,
    hud_alpha: f32,
    phase_idx: &str,
    phase_tag: &str,
    badge_invert: bool,
) {
    if hud_alpha <= 0.005 {
        return;
    }
    let ink_strong = [fg_rgb[0], fg_rgb[1], fg_rgb[2], (0.90 * hud_alpha).clamp(0.0, 1.0)];
    let ink_mid = [fg_rgb[0], fg_rgb[1], fg_rgb[2], (0.62 * hud_alpha).clamp(0.0, 1.0)];
    let ink_dim = [fg_rgb[0], fg_rgb[1], fg_rgb[2], (0.42 * hud_alpha).clamp(0.0, 1.0)];
    let ink_rail = [fg_rgb[0], fg_rgb[1], fg_rgb[2], (0.26 * hud_alpha).clamp(0.0, 1.0)];

    // 可选顶角标（默认空，调用方可通过 header 参数自定义；若含 `//` 注释则主标高对比、注释次级降噪）
    if !header.is_empty() {
        push_quad(cmds, [56.0, 39.0, 6.0, 6.0], ink_strong);
        if let Some((head_main, head_comment)) = header.split_once("//") {
            let main_trimmed = head_main.trim_end();
            let comment_str = format!("//{}", head_comment);
            let (main_glyphs, caret) = text.layout_text_with_caret(
                main_trimmed,
                [70.0, 30.0, 360.0, 24.0],
                [0.0; 4],
                font_family,
                11.5,
                600,
                16.0,
                0.6,
                "left",
                ink_strong,
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !main_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: main_glyphs });
            }
            let comment_x = caret.map(|c| c[0] + 8.0).unwrap_or(180.0);
            let comment_glyphs = text.layout_text(
                &comment_str,
                [comment_x, 30.0, (590.0 - comment_x).max(80.0), 24.0],
                [0.0; 4],
                font_family,
                10.5,
                400,
                16.0,
                0.5,
                "left",
                ink_dim,
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !comment_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun {
                    glyphs: comment_glyphs,
                });
            }
        } else {
            let glyphs = text.layout_text(
                header,
                [70.0, 30.0, 520.0, 24.0],
                [0.0; 4],
                font_family,
                11.5,
                600,
                16.0,
                0.6,
                "left",
                ink_strong,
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
    }

    // 右上：实时确定性毫秒步进微表
    let ms_str = format_clock_ms(p, from_str, pre_str, to_str);
    if badge_invert {
        let bw = 128.0f32;
        let bh = 22.0f32;
        push_quad(
            cmds,
            [1224.0 - bw, 31.0, bw, bh],
            [fg_rgb[0], fg_rgb[1], fg_rgb[2], hud_alpha],
        );
        let badge_fg = if inverted {
            [1.0, 1.0, 1.0, hud_alpha]
        } else {
            [0.0, 0.0, 0.0, hud_alpha]
        };
        let glyphs = text.layout_text(
            &ms_str,
            [1224.0 - bw, 31.0, bw - 10.0, bh],
            [0.0; 4],
            font_family,
            11.5,
            600,
            16.0,
            0.4,
            "right",
            badge_fg,
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
    } else {
        let glyphs = text.layout_text(
            &ms_str,
            [1020.0, 30.0, 192.0, 24.0],
            [0.0; 4],
            font_family,
            11.5,
            500,
            16.0,
            0.4,
            "right",
            ink_strong,
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs });
        }
        push_quad(cmds, [1219.0, 40.0, 5.0, 5.0], ink_strong);
    }

    // 左下：阶段索引与当前时刻标签
    let foot_y = 660.0f32;
    let phase_str = format!("{phase_idx} / 05");
    let phase_glyphs = text.layout_text(
        &phase_str,
        [56.0, foot_y - 11.0, 64.0, 22.0],
        [0.0; 4],
        font_family,
        10.5,
        400,
        14.0,
        0.5,
        "left",
        ink_mid,
        None,
        None,
        true,
        true,
        pixel_scale,
    );
    if !phase_glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs: phase_glyphs });
    }
    let tag_str = format!(":: {phase_tag}");
    let tag_glyphs = text.layout_text(
        &tag_str,
        [114.0, foot_y - 11.0, 200.0, 22.0],
        [0.0; 4],
        font_family,
        10.5,
        400,
        14.0,
        0.5,
        "left",
        ink_dim,
        None,
        None,
        true,
        true,
        pixel_scale,
    );
    if !tag_glyphs.is_empty() {
        cmds.push(UiDrawCommand::GlyphRun { glyphs: tag_glyphs });
    }

    // 右下：180px 进度微条与 4 个阶段刻度
    let rail_x = 1044.0f32;
    let rail_w = 180.0f32;
    push_quad(cmds, [rail_x, foot_y, rail_w, 1.0], ink_rail);
    push_quad(cmds, [rail_x, foot_y, (rail_w * p).round(), 1.0], ink_strong);
    for m in [0.28f32, 0.52, 0.64, 0.86] {
        push_quad(
            cmds,
            [(rail_x + rail_w * m).round(), foot_y - 3.0, 1.0, 7.0],
            ink_dim,
        );
    }
    let head_x = (rail_x + rail_w * p).round();
    push_quad(cmds, [head_x - 2.0, foot_y - 2.0, 4.0, 5.0], ink_strong);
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
            "builtin.magnetic_end" => {
                self.render_magnetic_end_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            "builtin.ending_credits" => {
                self.render_ending_credits_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            "builtin.clock_shift" => {
                self.render_clock_shift_canvas(cv, state, pixel_scale, full_rect, cmds);
                true
            }
            "builtin.linux_boot" => {
                self.render_linux_boot_canvas(cv, state, pixel_scale, full_rect, cmds);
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

    /// `builtin.magnetic_end` 通用结局/信号断连独占画布演出（参数化协议，适配 Bad / Normal / True 结局）：
    /// - 参数：`tone`（`bad` / `normal` / `true`，默认 `bad`）、`title`、`subtitle`、`status`、`note`、
    ///         `font`、`mono_font`（均支持 `.zhs`/`.zhc`/`.en`/`.jp`/`.ko` 多语言后缀覆盖）
    fn render_magnetic_end_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let lang = state.settings.script_language.as_str();
        let lookup_localized = |key: &str, fallback: &str| -> String {
            if !lang.is_empty() {
                let loc_key = format!("canvas.{}.{key}.{lang}", cv.id);
                if let Some(v) = state.custom.get(&loc_key).map(String::as_str) {
                    let t = v.trim();
                    if !t.is_empty() {
                        return t.to_string();
                    }
                }
            }
            lookup_canvas_param(state, &cv.id, key, fallback).to_string()
        };

        let tone_str = lookup_canvas_param(state, &cv.id, "tone", "bad").to_ascii_lowercase();
        let tone: u8 = match tone_str.as_str() {
            "true" | "happy" | "warm" => 2,
            "normal" | "neutral" | "end" => 1,
            _ => 0,
        };

        saki_renderer::push_magnetic_end_backdrop_in_rect(
            cmds,
            full_rect,
            cv.progress,
            cv.elapsed,
            tone,
        );

        let w = 1280.0f32;
        let h = 720.0f32;
        let p = cv.progress.clamp(0.0, 1.0);
        let default_title = match tone {
            0 => "BAD END",
            2 => "TRUE END",
            _ => "END",
        };
        let default_status = if tone == 0 { "CONNECTION LOST" } else { "" };

        let title = lookup_localized("title", default_title);
        let subtitle = lookup_localized("subtitle", "");
        let status = lookup_localized("status", default_status);
        let note = lookup_localized("note", "");

        let font_family = lookup_canvas_param(
            state,
            &cv.id,
            "font",
            state
                .custom
                .get("magnetic_wait.font")
                .map(String::as_str)
                .unwrap_or(""),
        )
        .to_string();
        let mono_font = lookup_canvas_param(
            state,
            &cv.id,
            "mono_font",
            "IBM Plex Mono, SF Mono, Menlo, JetBrains Mono, Consolas, Sarasa UI SC, PingFang SC, Microsoft YaHei",
        )
        .to_string();

        let status_rgb = match tone {
            0 => [206.0 / 255.0, 88.0 / 255.0, 86.0 / 255.0],
            2 => [228.0 / 255.0, 212.0 / 255.0, 174.0 / 255.0],
            _ => [186.0 / 255.0, 194.0 / 255.0, 206.0 / 255.0],
        };
        let title_rgb = [232.0 / 255.0, 228.0 / 255.0, 218.0 / 255.0];
        let sub_rgb = [194.0 / 255.0, 189.0 / 255.0, 178.0 / 255.0];

        // 1. 信号断连等宽冷提示（0.35..0.58，随磁针失磁闪现、带轻微水平撕裂）
        let status_in = smooth_step(0.35, 0.40, p);
        let status_out = 1.0 - smooth_step(0.50, 0.58, p);
        let status_op = status_in * status_out * 0.84;
        if !status.is_empty() && status_op > 0.004 {
            let damp = 1.0 - smooth_step(0.36, 0.48, p);
            let tear = (cv.elapsed * 26.0).sin() * 3.0 * damp;
            let fs = 15.0;
            let lh = 22.0;
            let rect_s = [w * 0.12 + tear * 0.4, h * 0.65, w * 0.76, lh + 10.0];
            if tear.abs() > 0.25 {
                let ghost = self.text.layout_text(
                    &status,
                    [rect_s[0] + tear * 1.4, rect_s[1], rect_s[2], rect_s[3]],
                    [0.0; 4],
                    &mono_font,
                    fs,
                    500,
                    lh,
                    2.6,
                    "center",
                    [status_rgb[0], status_rgb[1], status_rgb[2], status_op * 0.24],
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
            let glyphs = self.text.layout_text(
                &status,
                rect_s,
                [0.0; 4],
                &mono_font,
                fs,
                500,
                lh,
                2.6,
                "center",
                [status_rgb[0], status_rgb[1], status_rgb[2], status_op],
                Some([0.0, 0.0, 0.0, 0.55 * status_op]),
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }

        // 2. 居中结局主标题（0.52..0.90，位于居中分割发丝线上方）
        let card_out = 1.0 - smooth_step(0.84, 0.94, p);
        let title_in = smooth_step(0.52, 0.64, p);
        let title_op = title_in * card_out * 0.94;
        if !title.is_empty() && title_op > 0.004 {
            let fs = 46.0;
            let lh = fs * 1.28;
            let dy = (1.0 - title_in) * 8.0;
            let y = h * 0.5 - lh - 12.0 + dy;
            let glyphs = self.text.layout_text(
                &title,
                [w * 0.10, y, w * 0.80, lh + 16.0],
                [0.0; 4],
                &font_family,
                fs,
                500,
                lh,
                fs * 0.18,
                "center",
                [title_rgb[0], title_rgb[1], title_rgb[2], title_op],
                Some([0.0, 0.0, 0.0, 0.62 * title_op]),
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }

        // 3. 副标题（0.58..0.90，位于分割发丝线下方）
        let sub_in = smooth_step(0.58, 0.69, p);
        let sub_op = sub_in * card_out * 0.82;
        if !subtitle.is_empty() && sub_op > 0.004 {
            let fs = 24.0;
            let lh = fs * 1.42;
            let dy = (1.0 - sub_in) * 6.0;
            let y = h * 0.5 + 24.0 + dy;
            let glyphs = self.text.layout_text(
                &subtitle,
                [w * 0.14, y, w * 0.72, lh + 12.0],
                [0.0; 4],
                &font_family,
                fs,
                400,
                lh,
                fs * 0.24,
                "center",
                [sub_rgb[0], sub_rgb[1], sub_rgb[2], sub_op],
                Some([0.0, 0.0, 0.0, 0.52 * sub_op]),
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }

        // 4. 可选底部轻注（0.64..0.88）
        let note_in = smooth_step(0.64, 0.74, p);
        let note_op = note_in * card_out * 0.52;
        if !note.is_empty() && note_op > 0.004 {
            let fs = 14.0;
            let lh = 22.0;
            let y = h * 0.5 + 82.0;
            let glyphs = self.text.layout_text(
                &note,
                [w * 0.16, y, w * 0.68, lh + 8.0],
                [0.0; 4],
                &mono_font,
                fs,
                400,
                lh,
                1.8,
                "center",
                [sub_rgb[0], sub_rgb[1], sub_rgb[2], note_op],
                None,
                None,
                false,
                false,
                pixel_scale,
            );
            if !glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs });
            }
        }
    }

    /// `builtin.clock_shift` 5 阶段电影级纯黑白灰零点切换演出（纯 Rust + wgpu 实时排版动效，零外部素材）：
    /// 1. `0.00..0.28` 纯黑底 + 激光白切线向两侧拉开 + 居中 `122px` 等宽字与手绘硬切 `13×13` 方冒号对称裁剪淡入；
    /// 2. `0.28..0.52` 变动位机械纵滑步进并瞬弹 3 枚白方格 + 切线双边分裂与 28 枚确定性微方块向中心压缩蓄势；
    /// 3. `0.52..0.64` 第一拍全屏 `#f5f5f5` 反相 + 6 枚 XOR 错位反相切块 + 16 枚爆裂碎片 -> 回黑扫描切片与 40 枚扩散粒子 -> 第二拍 `#e8e8e8` 65% 短拍收束；
    /// 4. `0.64..0.86` 绝对真空寂静纯黑底 + `00:00:00` + 底沿 `1px` 白切线 + 末位纯白反相切块（黑字 + 镂空内角点 + 悬挑白方点）；
    /// 5. `0.86..1.00` 底沿切线向中心收拢成 `5×5` 白方点消隐，数字与锚块以确定性像素方格遮罩逐块向上溶解入纯黑。
    fn render_clock_shift_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [fx, fy, fw, fh] = full_rect;
        if !fx.is_finite() || !fy.is_finite() || !fw.is_finite() || !fh.is_finite() {
            return;
        }

        let p = if cv.progress.is_finite() {
            cv.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };

        let from_str = lookup_canvas_param(state, &cv.id, "from", "23:59:58");
        let pre_str = lookup_canvas_param(state, &cv.id, "pre", "23:59:59");
        let to_str = lookup_canvas_param(state, &cv.id, "to", "00:00:00");
        let header_str = lookup_canvas_param(state, &cv.id, "header", "");
        let font_family = lookup_canvas_param(
            state,
            &cv.id,
            "font",
            "IBM Plex Mono, SF Mono, Menlo, JetBrains Mono, Consolas, Courier New",
        );

        let from_chars: Vec<char> = from_str.chars().collect();
        let pre_chars: Vec<char> = pre_str.chars().collect();
        let to_chars: Vec<char> = to_str.chars().collect();
        let layout = ClockSlotLayout::build(&from_chars, &pre_chars, &to_chars);
        let anchor_rect = layout.anchor_rect();
        let baseline_y = layout.baseline_y;

        // 全屏纯黑底板（铺满 full_rect，兼容 16:10 / 超宽视口无黑边）
        push_quad(cmds, full_rect, [0.0, 0.0, 0.0, 1.0]);

        // =========================================================================
        // STAGE 1: p in [0.00, 0.28) — Calm Entry + Laser Horizon Cutline
        // =========================================================================
        if p < 0.28 {
            let line_t = ease_out_expo((p / 0.11).clamp(0.0, 1.0));
            let reveal_t = ease_out_quint(((p - 0.03) / 0.13).clamp(0.0, 1.0));
            let hud_alpha = ease_out_quint((p / 0.12).clamp(0.0, 1.0));

            draw_horizon_wing_ruler(
                cmds,
                360.0,
                line_t,
                [1.0, 1.0, 1.0],
                0.56,
                0.14,
                0.24 * reveal_t,
                7.0,
            );

            if reveal_t > 0.1 {
                push_quad(cmds, [326.0, baseline_y, 628.0, 1.0], [1.0, 1.0, 1.0, 0.11 * reveal_t]);
                push_quad(cmds, [324.0, baseline_y - 2.0, 4.0, 4.0], [1.0, 1.0, 1.0, 0.36 * reveal_t]);
                push_quad(cmds, [952.0, baseline_y - 2.0, 4.0, 4.0], [1.0, 1.0, 1.0, 0.36 * reveal_t]);
            }

            // 对称垂直裁剪遮罩从 y=360 向两侧展开
            let clip_half_h = (74.0 * reveal_t).max(0.5);
            cmds.push(UiDrawCommand::PushClip([
                layout.left_x - 30.0,
                360.0 - clip_half_h,
                (640.0 - layout.left_x + 30.0) * 2.0,
                clip_half_h * 2.0,
            ]));

            // 末位深灰锚块 + 镂空内角黑点 + 灰悬挑点
            let [ax, ay, aw, ah] = anchor_rect;
            push_bordered_quad(
                cmds,
                anchor_rect,
                [24.0 / 255.0, 24.0 / 255.0, 24.0 / 255.0, reveal_t],
                [64.0 / 255.0, 64.0 / 255.0, 64.0 / 255.0, 0.85 * reveal_t],
                1.0,
            );
            push_quad(cmds, [ax + 6.0, ay + ah - 11.0, 5.0, 5.0], [0.0, 0.0, 0.0, 1.0]);
            push_quad(
                cmds,
                [ax + aw, ay - 6.0, 6.0, 6.0],
                [92.0 / 255.0, 92.0 / 255.0, 92.0 / 255.0, 0.85 * reveal_t],
            );

            let digit_alpha = (reveal_t * 1.15).clamp(0.0, 1.0);
            draw_clock_time_glyphs(
                &mut self.text,
                cmds,
                &layout,
                &from_chars,
                [245.0 / 255.0, 245.0 / 255.0, 245.0 / 255.0, digit_alpha],
                font_family,
                pixel_scale,
                0.0,
                0.0,
                None,
            );
            cmds.push(UiDrawCommand::PopClip);

            if reveal_t > 0.35 {
                let sq_a = ((reveal_t - 0.35) / 0.65).clamp(0.0, 1.0);
                push_quad(cmds, [190.0, 346.0, 4.0, 4.0], [1.0, 1.0, 1.0, 0.28 * sq_a]);
                push_quad(cmds, [1086.0, 370.0, 4.0, 4.0], [1.0, 1.0, 1.0, 0.28 * sq_a]);
                push_quad(cmds, [262.0, 378.0, 3.0, 3.0], [1.0, 1.0, 1.0, 0.18 * sq_a]);
                push_quad(cmds, [1014.0, 340.0, 3.0, 3.0], [1.0, 1.0, 1.0, 0.18 * sq_a]);
            }

            draw_clock_corner_hud(
                &mut self.text,
                cmds,
                p,
                header_str,
                from_str,
                pre_str,
                to_str,
                font_family,
                pixel_scale,
                [1.0, 1.0, 1.0],
                false,
                hud_alpha,
                "01",
                from_str,
                false,
            );
            return;
        }

        // =========================================================================
        // STAGE 2: p in [0.28, 0.52) — Mechanical Step & 28 Converging Micro-Squares
        // =========================================================================
        if p < 0.52 {
            let step_raw = ((p - 0.28) / 0.09).clamp(0.0, 1.0);
            let step_t = ease_out_quint(step_raw);
            let charge_raw = ((p - 0.37) / 0.15).clamp(0.0, 1.0);
            let charge_eased = ease_in_out_cubic(charge_raw);

            let wing_alpha = 0.58 + 0.40 * charge_eased;
            let center_alpha = 0.16 + 0.28 * charge_eased;
            draw_horizon_wing_ruler(
                cmds,
                360.0,
                1.0,
                [1.0, 1.0, 1.0],
                wing_alpha,
                center_alpha,
                0.26 + 0.22 * charge_eased,
                7.0 + (charge_eased * 2.0).round(),
            );

            // 蓄势阶段：切线裂出微双边回声线 + 左右压缩光束
            if charge_raw > 0.05 {
                let split_offset = (charge_raw * charge_raw * 4.5).round().max(1.0);
                let split_alpha = 0.08 + 0.26 * charge_raw;
                push_quad(cmds, [56.0, 360.0 - split_offset, 1168.0, 1.0], [1.0, 1.0, 1.0, split_alpha]);
                push_quad(cmds, [56.0, 360.0 + split_offset, 1168.0, 1.0], [1.0, 1.0, 1.0, split_alpha]);

                let beam_len = (248.0 * charge_eased).round();
                let beam_a = 0.55 + 0.45 * charge_raw;
                push_quad(cmds, [56.0, 359.0, beam_len, 2.0], [1.0, 1.0, 1.0, beam_a]);
                push_quad(cmds, [1224.0 - beam_len, 359.0, beam_len, 2.0], [1.0, 1.0, 1.0, beam_a]);
            }

            push_quad(
                cmds,
                [326.0, baseline_y, 628.0, 1.0],
                [1.0, 1.0, 1.0, 0.12 + 0.18 * charge_eased],
            );

            // 末位锚块随蓄势缓慢提亮
            let [ax, ay, aw, ah] = anchor_rect;
            let slab_lum = (24.0 + 22.0 * charge_eased) / 255.0;
            push_bordered_quad(
                cmds,
                anchor_rect,
                [slab_lum, slab_lum, slab_lum, 1.0],
                [1.0, 1.0, 1.0, 0.24 + 0.34 * charge_eased],
                1.0,
            );
            push_quad(cmds, [ax + 6.0, ay + ah - 11.0, 5.0, 5.0], [0.0, 0.0, 0.0, 1.0]);
            push_quad(cmds, [ax + aw, ay - 6.0, 6.0, 6.0], [1.0, 1.0, 1.0, 0.36 + 0.52 * charge_eased]);

            // 变动瞬弹出 3 枚硬切白方格
            if step_raw > 0.0 && step_raw < 1.0 {
                let pop = (step_raw * std::f32::consts::PI).sin();
                let shift = (pop * 10.0).round();
                let pop_col = [1.0, 1.0, 1.0, (0.92 * pop).clamp(0.0, 1.0)];
                push_quad(cmds, [ax + aw + 4.0 + shift, ay - 8.0 - (shift * 0.5).round(), 8.0, 8.0], pop_col);
                push_quad(cmds, [ax + aw + 15.0 + (shift * 1.2).round(), ay + 4.0, 4.0, 4.0], pop_col);
                push_quad(cmds, [ax - 10.0 - shift, ay + ah - 4.0 + (shift * 0.4).round(), 7.0, 7.0], pop_col);
            }

            // 未变动槽位绝对静止；仅变动槽位在独立裁剪框内做利落垂直机械步进
            let mut char_buf = [0u8; 4];
            let line_h = layout.digit_size * 1.08;
            for i in 0..layout.slot_cx.len() {
                let fc = from_chars.get(i).copied().unwrap_or('0');
                let pc = pre_chars.get(i).copied().unwrap_or(fc);
                let sx = layout.slot_cx[i];
                let sw = layout.slot_w[i];

                if fc == ':' && pc == ':' {
                    let sq = layout.colon_sq;
                    let half = sq * 0.5;
                    let gh = layout.colon_gap_half;
                    let c = [245.0 / 255.0, 245.0 / 255.0, 245.0 / 255.0, 1.0];
                    push_quad(cmds, [(sx - half).round(), (360.0 - gh - half).round(), sq, sq], c);
                    push_quad(cmds, [(sx - half).round(), (360.0 + gh - half).round(), sq, sq], c);
                } else if fc != pc && step_raw < 0.999 {
                    let clip_rect = [sx - sw * 0.52 - 2.0, ay + 2.0, sw * 1.04 + 4.0, ah - 4.0];
                    cmds.push(UiDrawCommand::PushClip(clip_rect));
                    let slide = 118.0 * layout.layout_scale;
                    let old_a = (1.0 - step_t * 0.85).clamp(0.0, 1.0);
                    let old_str = fc.encode_utf8(&mut char_buf);
                    let old_g = self.text.layout_text(
                        old_str,
                        [sx - sw * 0.5, layout.slot_y - step_t * slide, sw, layout.slot_h],
                        [0.0; 4],
                        font_family,
                        layout.digit_size,
                        500,
                        line_h,
                        0.0,
                        "center",
                        [245.0 / 255.0, 245.0 / 255.0, 245.0 / 255.0, old_a],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !old_g.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: old_g });
                    }
                    let new_a = (0.25 + 0.75 * step_t).clamp(0.0, 1.0);
                    let new_str = pc.encode_utf8(&mut char_buf);
                    let new_g = self.text.layout_text(
                        new_str,
                        [sx - sw * 0.5, layout.slot_y + (1.0 - step_t) * slide, sw, layout.slot_h],
                        [0.0; 4],
                        font_family,
                        layout.digit_size,
                        500,
                        line_h,
                        0.0,
                        "center",
                        [1.0, 1.0, 1.0, new_a],
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !new_g.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: new_g });
                    }
                    cmds.push(UiDrawCommand::PopClip);
                } else {
                    let col = if fc != pc {
                        [1.0, 1.0, 1.0, 1.0]
                    } else {
                        [245.0 / 255.0, 245.0 / 255.0, 245.0 / 255.0, 1.0]
                    };
                    let ch_str = pc.encode_utf8(&mut char_buf);
                    let g = self.text.layout_text(
                        ch_str,
                        [sx - sw * 0.5, layout.slot_y, sw, layout.slot_h],
                        [0.0; 4],
                        font_family,
                        layout.digit_size,
                        500,
                        line_h,
                        0.0,
                        "center",
                        col,
                        None,
                        None,
                        true,
                        true,
                        pixel_scale,
                    );
                    if !g.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs: g });
                    }
                }
            }

            // 28 枚确定性单色微方块粒子向数字中心压缩蓄势
            if charge_raw > 0.01 {
                let mut rng = DeterministicRng::new(23_595_901);
                for i in 0..28 {
                    let side = if i % 2 == 0 { -1.0f32 } else { 1.0f32 };
                    let r1 = rng.next_f32();
                    let r2 = rng.next_f32();
                    let r3 = rng.next_f32();
                    let r4 = rng.next_f32();
                    let size_roll = rng.next_f32();
                    let hollow_roll = rng.next_f32();
                    let tone_roll = rng.next_f32();
                    let delay = rng.next_f32() * 0.24;
                    let trail_len = 14.0 + rng.next_f32() * 34.0;

                    let start_x = if side < 0.0 { 68.0 + r1 * 214.0 } else { 1212.0 - r1 * 214.0 };
                    let target_x = if side < 0.0 { 268.0 + r2 * 48.0 } else { 1012.0 - r2 * 48.0 };
                    let y0 = (360.0 + (r3 - 0.5) * 188.0 * (0.45 + 0.55 * r4)).round();
                    let size = if size_roll < 0.35 {
                        3.0
                    } else if size_roll < 0.72 {
                        5.0
                    } else if size_roll < 0.90 {
                        7.0
                    } else {
                        9.0
                    };
                    let hollow = hollow_roll < 0.24 && size >= 5.0;
                    let tone = if tone_roll < 0.45 {
                        1.0
                    } else if tone_roll < 0.80 {
                        184.0 / 255.0
                    } else {
                        112.0 / 255.0
                    };

                    let local = ((charge_raw - delay * 0.55) / (1.0 - delay * 0.55)).clamp(0.0, 1.0);
                    if local <= 0.01 {
                        continue;
                    }
                    let eased = ease_in_out_cubic(local);
                    let x = start_x + (target_x - start_x) * eased;
                    let y = y0 + (360.0 - y0) * (eased * 0.28);
                    let alpha = (local * 2.4).min(1.0) * (0.38 + 0.62 * charge_raw);

                    let tail_w = (trail_len * (0.4 + 0.8 * eased)).round();
                    let tail_x = if side < 0.0 {
                        (x - tail_w).round()
                    } else {
                        (x + size).round()
                    };
                    push_quad(
                        cmds,
                        [tail_x, (y + size * 0.5).round(), tail_w, 1.0],
                        [tone, tone, tone, (alpha * 0.22).clamp(0.0, 1.0)],
                    );
                    if hollow {
                        push_bordered_quad(
                            cmds,
                            [x.round(), y.round(), size, size],
                            [0.0; 4],
                            [tone, tone, tone, (alpha * 0.88).clamp(0.0, 1.0)],
                            1.0,
                        );
                    } else {
                        push_quad(
                            cmds,
                            [x.round(), y.round(), size, size],
                            [tone, tone, tone, (alpha * 0.92).clamp(0.0, 1.0)],
                        );
                    }
                }
            }

            draw_clock_corner_hud(
                &mut self.text,
                cmds,
                p,
                header_str,
                from_str,
                pre_str,
                to_str,
                font_family,
                pixel_scale,
                [1.0, 1.0, 1.0],
                false,
                1.0,
                "02",
                pre_str,
                false,
            );
            return;
        }

        // =========================================================================
        // STAGE 3: p in [0.52, 0.64) — Dual-Beat Polarity Inversion Blast 00:00:00
        // =========================================================================
        if p < 0.64 {
            // --- Beat 1: [0.520, 0.558) Full Polarity Inversion (#f5f5f5 bg / #000000 ink) ---
            if p < 0.558 {
                let b1 = ((p - 0.520) / 0.038).clamp(0.0, 1.0);
                let impact = ease_out_expo(b1);
                let inv_white = [245.0 / 255.0, 245.0 / 255.0, 245.0 / 255.0, 1.0];
                let ink_black = [0.0, 0.0, 0.0, 1.0];

                push_quad(cmds, full_rect, inv_white);

                // 极淡建筑角框线
                push_quad(cmds, [56.0, 286.0, 560.0, 1.0], [0.0, 0.0, 0.0, 0.14]);
                push_quad(cmds, [664.0, 434.0, 560.0, 1.0], [0.0, 0.0, 0.0, 0.14]);
                push_quad(cmds, [306.0, 268.0, 1.0, 184.0], [0.0, 0.0, 0.0, 0.24]);
                push_quad(cmds, [974.0, 268.0, 1.0, 184.0], [0.0, 0.0, 0.0, 0.24]);

                // 上下双轨纯黑切线
                let twin_spread = (22.0 + 5.0 * impact).round();
                let y_up = 360.0 - twin_spread;
                let y_dn = 360.0 + twin_spread;
                let draw_beat1_cutlines = |cmds: &mut Vec<UiDrawCommand>, col: [f32; 4]| {
                    push_quad(cmds, [42.0, y_up, 1196.0, 1.5], col);
                    push_quad(cmds, [42.0, y_dn, 1196.0, 1.5], col);
                };
                draw_beat1_cutlines(cmds, ink_black);

                // 4 枚端黑锚点
                push_quad(cmds, [38.0, y_up - 4.0, 9.0, 9.0], ink_black);
                push_quad(cmds, [1233.0, y_up - 4.0, 9.0, 9.0], ink_black);
                push_quad(cmds, [38.0, y_dn - 4.0, 9.0, 9.0], ink_black);
                push_quad(cmds, [1233.0, y_dn - 4.0, 9.0, 9.0], ink_black);

                // ±4px 水平错位切带轻残影
                let shear = (4.0 * (1.0 - b1 * 0.25)).round();
                for &(by, bh, dx) in &[(y_up, 14.0, shear), (y_dn - 14.0, 14.0, -shear)] {
                    cmds.push(UiDrawCommand::PushClip([310.0, by, 660.0, bh]));
                    draw_clock_time_glyphs(
                        &mut self.text,
                        cmds,
                        &layout,
                        &to_chars,
                        [0.0, 0.0, 0.0, 0.28],
                        font_family,
                        pixel_scale,
                        dx,
                        0.0,
                        None,
                    );
                    cmds.push(UiDrawCommand::PopClip);
                }

                // 核心 500 字重纯黑巨字
                draw_clock_time_glyphs(
                    &mut self.text,
                    cmds,
                    &layout,
                    &to_chars,
                    ink_black,
                    font_family,
                    pixel_scale,
                    0.0,
                    0.0,
                    None,
                );

                // 6 枚错落纯黑反相切块（PushClip 内部干净以 #f5f5f5 反相重绘，无水平错位）
                for slab in CS_BEAT1_SLABS {
                    let srect = [
                        (slab.x + slab.vx * impact * 0.42).round(),
                        (slab.y + slab.vy * impact * 0.42).round(),
                        slab.w,
                        slab.h,
                    ];
                    draw_inverted_logo_slab(
                        &mut self.text,
                        cmds,
                        srect,
                        ink_black,
                        inv_white,
                        slab.punch_outs,
                        slab.satellites,
                        |text, cmds, fg| {
                            draw_clock_time_glyphs(
                                text,
                                cmds,
                                &layout,
                                &to_chars,
                                fg,
                                font_family,
                                pixel_scale,
                                0.0,
                                0.0,
                                None,
                            );
                            draw_beat1_cutlines(cmds, fg);
                        },
                    );
                }

                // 16 枚爆裂方块碎片
                for sh in CS_BEAT1_BURST_SHARDS {
                    let sx = (sh.x + sh.vx * impact).round();
                    let sy = (sh.y + sh.vy * impact).round();
                    if sh.hollow {
                        push_bordered_quad(
                            cmds,
                            [sx, sy, sh.w, sh.h],
                            [0.0; 4],
                            ink_black,
                            1.5,
                        );
                    } else {
                        push_quad(cmds, [sx, sy, sh.w, sh.h], ink_black);
                    }
                }

                draw_clock_corner_hud(
                    &mut self.text,
                    cmds,
                    p,
                    header_str,
                    from_str,
                    pre_str,
                    to_str,
                    font_family,
                    pixel_scale,
                    [0.0, 0.0, 0.0],
                    true,
                    1.0,
                    "03",
                    to_str,
                    true,
                );
                return;
            }

            // --- Aftershock Gap: [0.558, 0.592) Snap back to #000 + Scan-Slice + 40 Particles ---
            if p < 0.592 {
                let gap_t = ((p - 0.558) / 0.034).clamp(0.0, 1.0);
                let eased_gap = ease_out_quint(gap_t);

                draw_horizon_wing_ruler(cmds, 360.0, 1.0, [1.0, 1.0, 1.0], 0.44, 0.16, 0.20, 7.0);
                draw_clock_time_glyphs(
                    &mut self.text,
                    cmds,
                    &layout,
                    &to_chars,
                    [1.0, 1.0, 1.0, 1.0],
                    font_family,
                    pixel_scale,
                    0.0,
                    0.0,
                    None,
                );

                // 水平反相扫描切片
                let slice_y = (334.0 + eased_gap * 44.0).round();
                let slice_h = (24.0 * (1.0 - gap_t * 0.35)).round().max(6.0);
                let slice_rect = [260.0, slice_y, 760.0, slice_h];
                let slice_punch = [
                    SlabPunch {
                        dx: 18.0,
                        dy: 6.0,
                        s: 6.0,
                    },
                    SlabPunch {
                        dx: 734.0,
                        dy: (slice_h - 10.0).max(2.0),
                        s: 6.0,
                    },
                ];
                let slice_sats = [
                    SlabPunch {
                        dx: -14.0,
                        dy: 2.0,
                        s: 6.0,
                    },
                    SlabPunch {
                        dx: 768.0,
                        dy: 4.0,
                        s: 8.0,
                    },
                ];
                let slice_dx = ((1.0 - gap_t) * 3.0).round();
                draw_inverted_logo_slab(
                    &mut self.text,
                    cmds,
                    slice_rect,
                    [1.0, 1.0, 1.0, 1.0],
                    [0.0, 0.0, 0.0, 1.0],
                    &slice_punch,
                    &slice_sats,
                    |text, cmds, fg| {
                        draw_clock_time_glyphs(
                            text,
                            cmds,
                            &layout,
                            &to_chars,
                            fg,
                            font_family,
                            pixel_scale,
                            slice_dx,
                            0.0,
                            None,
                        );
                    },
                );

                // 40 枚确定性微方块离散向外扩散
                let mut rng = DeterministicRng::new(23_595_902);
                let slot_len = layout.slot_cx.len().max(1);
                for i in 0..40 {
                    let sidx = i % slot_len;
                    let ox = layout.slot_cx[sidx] + (rng.next_f32() - 0.5) * 64.0;
                    let oy = 360.0 + (rng.next_f32() - 0.5) * 92.0;
                    let dir_x = if ox < 640.0 {
                        -(1.0 + rng.next_f32() * 2.2)
                    } else {
                        1.0 + rng.next_f32() * 2.2
                    };
                    let dist_x = dir_x * (42.0 + rng.next_f32() * 145.0);
                    let dist_y = (rng.next_f32() - 0.5) * 116.0;
                    let sz_r = rng.next_f32();
                    let size = if sz_r < 0.48 { 4.0 } else if sz_r < 0.82 { 6.0 } else { 8.0 };
                    let hollow = rng.next_f32() < 0.28 && size >= 6.0;
                    let tone = if rng.next_f32() < 0.60 { 1.0 } else { 168.0 / 255.0 };

                    let px = (ox + dist_x * eased_gap).round();
                    let py = (oy + dist_y * eased_gap).round();
                    let a = ((1.0 - gap_t * 0.55) * 0.88).clamp(0.0, 1.0);
                    if hollow {
                        push_bordered_quad(cmds, [px, py, size, size], [0.0; 4], [tone, tone, tone, a], 1.0);
                    } else {
                        push_quad(cmds, [px, py, size, size], [tone, tone, tone, a]);
                    }
                }

                draw_clock_corner_hud(
                    &mut self.text,
                    cmds,
                    p,
                    header_str,
                    from_str,
                    pre_str,
                    to_str,
                    font_family,
                    pixel_scale,
                    [1.0, 1.0, 1.0],
                    false,
                    1.0,
                    "03",
                    to_str,
                    false,
                );
                return;
            }

            // --- Beat 2: [0.592, 0.618) Silver-White Short Beat (#e8e8e8, 65% force, badgeInvert=false) ---
            if p < 0.618 {
                let b2 = ((p - 0.592) / 0.026).clamp(0.0, 1.0);
                let snap = ease_out_quint(b2);
                let silver_bg = [232.0 / 255.0, 232.0 / 255.0, 232.0 / 255.0, 1.0];

                push_quad(cmds, full_rect, silver_bg);

                // 双切线向底沿咬合归一
                let spread = ((1.0 - snap) * 18.0).round();
                push_quad(cmds, [56.0, baseline_y - spread, 1168.0, 1.0], [0.0, 0.0, 0.0, 1.0]);
                push_quad(
                    cmds,
                    [56.0, baseline_y + (spread * 0.4).round(), 1168.0, 1.0],
                    [0.0, 0.0, 0.0, 1.0],
                );
                push_quad(cmds, [53.0, baseline_y - 3.0, 7.0, 7.0], [0.0, 0.0, 0.0, 1.0]);
                push_quad(cmds, [1221.0, baseline_y - 3.0, 7.0, 7.0], [0.0, 0.0, 0.0, 1.0]);

                draw_clock_time_glyphs(
                    &mut self.text,
                    cmds,
                    &layout,
                    &to_chars,
                    [0.0, 0.0, 0.0, 1.0],
                    font_family,
                    pixel_scale,
                    0.0,
                    0.0,
                    None,
                );

                // 3 枚收束反相切块（65% 力度，无水平错位）
                let beat2_slabs: &[([f32; 4], &[SlabPunch], &[SlabPunch])] = &[
                    (
                        [326.0, 306.0, 54.0, 48.0],
                        &[SlabPunch { dx: 4.0, dy: 16.0, s: 7.0 }],
                        &[SlabPunch { dx: -10.0, dy: -8.0, s: 7.0 }],
                    ),
                    (
                        [618.0, 312.0, 48.0, 34.0],
                        &[SlabPunch { dx: 34.0, dy: 6.0, s: 5.0 }],
                        &[],
                    ),
                    (
                        anchor_rect,
                        &[SlabPunch {
                            dx: 7.0,
                            dy: (anchor_rect[3] - 12.0).max(4.0),
                            s: 6.0,
                        }],
                        &[SlabPunch {
                            dx: anchor_rect[2],
                            dy: -8.0,
                            s: 10.0,
                        }],
                    ),
                ];
                for &(srect, punches, sats) in beat2_slabs {
                    draw_inverted_logo_slab(
                        &mut self.text,
                        cmds,
                        srect,
                        [0.0, 0.0, 0.0, 1.0],
                        silver_bg,
                        punches,
                        sats,
                        |text, cmds, fg| {
                            draw_clock_time_glyphs(
                                text,
                                cmds,
                                &layout,
                                &to_chars,
                                fg,
                                font_family,
                                pixel_scale,
                                0.0,
                                0.0,
                                None,
                            );
                        },
                    );
                }

                draw_clock_corner_hud(
                    &mut self.text,
                    cmds,
                    p,
                    header_str,
                    from_str,
                    pre_str,
                    to_str,
                    font_family,
                    pixel_scale,
                    [0.0, 0.0, 0.0],
                    true,
                    1.0,
                    "03",
                    to_str,
                    false,
                );
                return;
            }

            // --- Lock-in: [0.618, 0.640) Snap to Vacuum Silence ---
            let lock_t = ease_out_quint(((p - 0.618) / 0.022).clamp(0.0, 1.0));
            draw_horizon_wing_ruler(cmds, baseline_y, 1.0, [1.0, 1.0, 1.0], 0.62, 0.34, 0.22, 7.0);
            draw_clock_time_glyphs(
                &mut self.text,
                cmds,
                &layout,
                &to_chars,
                [1.0, 1.0, 1.0, 1.0],
                font_family,
                pixel_scale,
                0.0,
                0.0,
                None,
            );

            let anchor_punch = [SlabPunch {
                dx: 7.0,
                dy: (anchor_rect[3] - 12.0).max(4.0),
                s: 5.0,
            }];
            let anchor_sat = [SlabPunch {
                dx: anchor_rect[2],
                dy: -8.0,
                s: 8.0,
            }];
            draw_inverted_logo_slab(
                &mut self.text,
                cmds,
                anchor_rect,
                [1.0, 1.0, 1.0, 1.0],
                [0.0, 0.0, 0.0, 1.0],
                &anchor_punch,
                &anchor_sat,
                |text, cmds, fg| {
                    draw_clock_time_glyphs(
                        text,
                        cmds,
                        &layout,
                        &to_chars,
                        fg,
                        font_family,
                        pixel_scale,
                        0.0,
                        0.0,
                        None,
                    );
                },
            );

            let mut rng = DeterministicRng::new(23_595_902);
            let slot_len = layout.slot_cx.len().max(1);
            let dust_a = ((1.0 - lock_t) * 0.28).clamp(0.0, 1.0);
            if dust_a > 0.01 {
                for i in 0..40 {
                    let sidx = i % slot_len;
                    let ox = layout.slot_cx[sidx] + (rng.next_f32() - 0.5) * 64.0;
                    let oy = 360.0 + (rng.next_f32() - 0.5) * 92.0;
                    let dir_x = if ox < 640.0 {
                        -(1.0 + rng.next_f32() * 2.2)
                    } else {
                        1.0 + rng.next_f32() * 2.2
                    };
                    let dist_x = dir_x * (42.0 + rng.next_f32() * 145.0);
                    let dist_y = (rng.next_f32() - 0.5) * 116.0;
                    let sz_r = rng.next_f32();
                    let size = if sz_r < 0.48 { 4.0 } else if sz_r < 0.82 { 6.0 } else { 8.0 };
                    let _ = rng.next_f32();
                    let _ = rng.next_f32();
                    let px = (ox + dist_x * (1.05 + lock_t * 0.25)).round();
                    let py = (oy + dist_y * (1.05 + lock_t * 0.25)).round();
                    push_quad(cmds, [px, py, size, size], [1.0, 1.0, 1.0, dust_a]);
                }
            }

            draw_clock_corner_hud(
                &mut self.text,
                cmds,
                p,
                header_str,
                from_str,
                pre_str,
                to_str,
                font_family,
                pixel_scale,
                [1.0, 1.0, 1.0],
                false,
                1.0,
                "03",
                to_str,
                false,
            );
            return;
        }

        // =========================================================================
        // STAGE 4: p in [0.64, 0.86) — Vacuum-Still Hold + Trailing White Anchor Slab
        // =========================================================================
        if p < 0.86 {
            let hold_t = ((p - 0.64) / 0.22).clamp(0.0, 1.0);
            draw_horizon_wing_ruler(cmds, baseline_y, 1.0, [1.0, 1.0, 1.0], 0.62, 0.36, 0.22, 7.0);
            draw_clock_time_glyphs(
                &mut self.text,
                cmds,
                &layout,
                &to_chars,
                [1.0, 1.0, 1.0, 1.0],
                font_family,
                pixel_scale,
                0.0,
                0.0,
                None,
            );

            // 末位纯白实心反相切块（PushClip 绘纯黑末位 + 左下 5×5 黑镂空内角点 + 右上 8×8 悬挑白方点）
            let anchor_punch = [SlabPunch {
                dx: 7.0,
                dy: (anchor_rect[3] - 12.0).max(4.0),
                s: 5.0,
            }];
            let anchor_sat = [SlabPunch {
                dx: anchor_rect[2],
                dy: -8.0,
                s: 8.0,
            }];
            draw_inverted_logo_slab(
                &mut self.text,
                cmds,
                anchor_rect,
                [1.0, 1.0, 1.0, 1.0],
                [0.0, 0.0, 0.0, 1.0],
                &anchor_punch,
                &anchor_sat,
                |text, cmds, fg| {
                    draw_clock_time_glyphs(
                        text,
                        cmds,
                        &layout,
                        &to_chars,
                        fg,
                        font_family,
                        pixel_scale,
                        0.0,
                        0.0,
                        None,
                    );
                },
            );

            // 左侧平衡微方点
            push_quad(cmds, [layout.left_x - 10.0, anchor_rect[1], 4.0, 4.0], [1.0, 1.0, 1.0, 0.82]);
            push_quad(cmds, [layout.left_x - 10.0, baseline_y - 2.0, 4.0, 4.0], [1.0, 1.0, 1.0, 0.45]);

            // 10 枚缓慢飘散归零的静谧余尘
            let dust_fade = (1.0 - hold_t * 0.95).max(0.0);
            if dust_fade > 0.01 {
                let mut rng = DeterministicRng::new(23_595_903);
                for i in 0..10 {
                    let side = if i % 2 == 0 { -1.0f32 } else { 1.0f32 };
                    let r1 = rng.next_f32();
                    let r2 = rng.next_f32();
                    let r3 = rng.next_f32();
                    let r4 = rng.next_f32();
                    let sz_r = rng.next_f32();
                    let hol_r = rng.next_f32();
                    let a_r = rng.next_f32();
                    let base_x = if side < 0.0 { 116.0 + r1 * 176.0 } else { 988.0 + r1 * 176.0 };
                    let base_y = 360.0 + (r2 - 0.5) * 144.0;
                    let drift_x = side * (10.0 + r3 * 18.0);
                    let drift_y = -(4.0 + r4 * 12.0);
                    let size = if sz_r < 0.55 { 3.0 } else { 5.0 };
                    let hollow = size >= 5.0 && hol_r < 0.45;
                    let alpha = (0.24 + a_r * 0.28) * dust_fade;
                    let dx = (base_x + drift_x * hold_t).round();
                    let dy = (base_y + drift_y * hold_t).round();
                    if hollow {
                        push_bordered_quad(cmds, [dx, dy, size, size], [0.0; 4], [1.0, 1.0, 1.0, alpha], 1.0);
                    } else {
                        push_quad(cmds, [dx, dy, size, size], [1.0, 1.0, 1.0, alpha]);
                    }
                }
            }

            draw_clock_corner_hud(
                &mut self.text,
                cmds,
                p,
                header_str,
                from_str,
                pre_str,
                to_str,
                font_family,
                pixel_scale,
                [1.0, 1.0, 1.0],
                false,
                1.0,
                "04",
                to_str,
                false,
            );
            return;
        }

        // =========================================================================
        // STAGE 5: p in [0.86, 1.00] — Block-Pixel Upward Dissolve to Pure Black
        // =========================================================================
        let out_t = ((p - 0.86) / 0.14).clamp(0.0, 1.0);

        if out_t < 0.90 {
            let retract_span = (1.0 - ease_in_out_cubic((out_t / 0.76).clamp(0.0, 1.0))).max(0.0);
            if retract_span > 0.01 {
                let line_alpha = 0.62 * (1.0 - out_t * 0.45);
                draw_horizon_wing_ruler(
                    cmds,
                    baseline_y,
                    retract_span,
                    [1.0, 1.0, 1.0],
                    line_alpha,
                    line_alpha * 0.75,
                    0.16 * retract_span,
                    5.0,
                );
            } else {
                let dot_alpha = ((0.90 - out_t) / 0.14).clamp(0.0, 1.0);
                push_quad(cmds, [638.0, baseline_y - 2.0, 5.0, 5.0], [1.0, 1.0, 1.0, dot_alpha]);
            }
        }

        if out_t < 0.88 {
            draw_clock_time_glyphs(
                &mut self.text,
                cmds,
                &layout,
                &to_chars,
                [1.0, 1.0, 1.0, 1.0],
                font_family,
                pixel_scale,
                0.0,
                0.0,
                None,
            );

            let anchor_punch = [SlabPunch {
                dx: 7.0,
                dy: (anchor_rect[3] - 12.0).max(4.0),
                s: 5.0,
            }];
            let anchor_sat = [SlabPunch {
                dx: anchor_rect[2],
                dy: -8.0,
                s: 8.0,
            }];
            draw_inverted_logo_slab(
                &mut self.text,
                cmds,
                anchor_rect,
                [1.0, 1.0, 1.0, 1.0],
                [0.0, 0.0, 0.0, 1.0],
                &anchor_punch,
                &anchor_sat,
                |text, cmds, fg| {
                    draw_clock_time_glyphs(
                        text,
                        cmds,
                        &layout,
                        &to_chars,
                        fg,
                        font_family,
                        pixel_scale,
                        0.0,
                        0.0,
                        None,
                    );
                },
            );

            // 确定性 10×10 像素方格遮罩逐块溶解 + 向上飘散衰减微方点
            let cell_sz = 10.0f32;
            let x0 = (layout.left_x - 16.0).floor();
            let x1 = (anchor_rect[0] + anchor_rect[2] + 16.0).ceil();
            let y0 = (anchor_rect[1] - 14.0).floor();
            let y1 = (baseline_y + 14.0).ceil();
            let cols = (((x1 - x0) / cell_sz).ceil() as i32).max(1);
            let rows = (((y1 - y0) / cell_sz).ceil() as i32).max(1);
            for r in 0..rows {
                for c in 0..cols {
                    let h1 = hash_2d(c * 7 + 13, r * 11 + 29);
                    let h2 = hash_2d(c * 17 + 3, r * 5 + 41);
                    let nx = c as f32 / (cols - 1).max(1) as f32;
                    let ny = r as f32 / (rows - 1).max(1) as f32;
                    let dist_center = (nx - 0.5).abs() * 2.0;
                    let thresh = 0.06 + h1 * 0.54 + (1.0 - dist_center) * 0.14 + ny * 0.10;
                    if out_t >= thresh {
                        let cx_cell = x0 + c as f32 * cell_sz;
                        let cy_cell = y0 + r as f32 * cell_sz;
                        push_quad(cmds, [cx_cell, cy_cell, cell_sz, cell_sz], [0.0, 0.0, 0.0, 1.0]);

                        let age = (out_t - thresh) / 0.24;
                        if h2 > 0.42 && age > 0.0 && age < 1.0 {
                            let lift = ease_out_quint(age);
                            let drift_x = (h1 - 0.5) * 14.0;
                            let drift_y = 16.0 + h2 * 28.0;
                            let mote_base = if h2 < 0.45 { 4.0 } else if h2 < 0.82 { 6.0 } else { 8.0 };
                            let mx = (cx_cell + drift_x * lift).round();
                            let my = (cy_cell - drift_y * lift).round();
                            let ma = ((1.0 - age) * 0.85).clamp(0.0, 1.0);
                            let ms = (mote_base * (1.0 - age * 0.45)).round().max(2.0);
                            push_quad(cmds, [mx, my, ms, ms], [1.0, 1.0, 1.0, ma]);
                        }
                    }
                }
            }
        }

        let hud_fade = (1.0 - out_t / 0.62).clamp(0.0, 1.0);
        draw_clock_corner_hud(
            &mut self.text,
            cmds,
            p,
            header_str,
            from_str,
            pre_str,
            to_str,
            font_family,
            pixel_scale,
            [1.0, 1.0, 1.0],
            false,
            hud_fade,
            "05",
            to_str,
            false,
        );
    }

    /// `builtin.linux_boot` 全屏独占内核故障自检与启动终端演出画布（通用化参数协议）：
    /// - 参数：`header`、`footer`、`line1`..`line8`、`font`、`impact_at`（默认 `0.18`）、`duration`（默认 `6.8`）
    /// - 0.00..0.16：强信号雪花干扰（24fps 确定性离散雪花像素块 + 水平扫描撕裂条）
    /// - 0.16..0.24：剧烈撞击白闪 + 高频垂直/水平衰减强震屏回黑
    /// - 0.24..0.88：顶栏 1px 白线 + 5–8 行等宽终端内核日志逐行打字展开 + 高频闪烁 `8×18` 白方块光标 + 底栏状态与进度微条
    /// - 0.88..1.00：S3 休眠方块溶解隐没至绝对纯黑
    fn render_linux_boot_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let [fx, fy, fw, fh] = full_rect;
        if !fx.is_finite() || !fy.is_finite() || !fw.is_finite() || !fh.is_finite() {
            return;
        }

        let p = if cv.progress.is_finite() {
            cv.progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let duration = if cv.duration.is_finite() && cv.duration > 0.05 {
            cv.duration
        } else {
            6.8
        };
        let elapsed = if cv.elapsed.is_finite() && cv.elapsed >= 0.0 {
            cv.elapsed
        } else {
            p * duration
        };

        let header = lookup_canvas_param(
            state,
            &cv.id,
            "header",
            "#[panic_handler] kernel_boot // initramfs",
        );
        let footer = lookup_canvas_param(
            state,
            &cv.id,
            "footer",
            "Err(nvme0) => fallback(nvme1)    STATE :: S3_STANDBY",
        );
        let footer_right = lookup_canvas_param(state, &cv.id, "footer_right", "");
        let font_family = lookup_canvas_param(
            state,
            &cv.id,
            "font",
            "IBM Plex Mono, SF Mono, Menlo, JetBrains Mono, Consolas, Sarasa UI SC, PingFang SC, Microsoft YaHei, SourceHanSansCN-Bold",
        );
        let impact_at = lookup_canvas_param(state, &cv.id, "impact_at", "0.18")
            .parse::<f32>()
            .ok()
            .filter(|v| v.is_finite())
            .unwrap_or(0.18)
            .clamp(0.08, 0.35);
        let impact_start = (impact_at - 0.02).clamp(0.06, 0.32);
        let impact_end = (impact_start + 0.08).min(0.42);

        let mut lines: Vec<&str> = Vec::with_capacity(8);
        for i in 1..=8 {
            let key = format!("line{i}");
            let full_key = format!("canvas.{}.{key}", cv.id);
            if let Some(v) = state
                .custom
                .get(&full_key)
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                lines.push(v);
            }
        }
        if lines.is_empty() {
            lines.extend_from_slice(&[
                "[    0.418205] nvme0: controller is down (CSTS=0xffffffff) -- primary storage link lost",
                "[    1.920441] EXT4-fs error (nvme0n1): mount /mnt/primary failed, device offline",
                "[    3.112400] initramfs: primary root unavailable, switching to fallback /dev/nvme1n1...",
                "[    4.890112] fallback: rebuilding temporary index from local cache... done.",
                "[    5.402718] powerd: entering low-power standby (S3)...",
            ]);
        }

        // 纯黑底板铺满 full_rect
        push_quad(cmds, full_rect, [4.0 / 255.0, 4.0 / 255.0, 4.0 / 255.0, 1.0]);

        let frame_idx = (elapsed * 24.0).floor() as i32;

        // =========================================================================
        // PHASE 1: [0.00, impact_start) — 24fps 强信号雪花干扰 + 水平扫描撕裂条
        // =========================================================================
        if p < impact_start {
            let ramp = smooth_step(0.0, impact_start * 0.85, p);
            let intensity = 0.45 + 0.55 * ramp;

            // 离散雪花像素块
            for i in 0..140 {
                let r1 = hash_2d(i * 13 + frame_idx * 7, frame_idx * 31 + 19);
                let r2 = hash_2d(i * 29 + 3, frame_idx * 17 + i);
                let r3 = hash_2d(i * 41 + frame_idx, 97 + i * 5);
                let r4 = hash_2d(frame_idx * 23 + i, 53);
                let x = (fx + r1 * fw).floor();
                let y = (fy + r2 * fh).floor();
                let w = if r3 < 0.55 {
                    4.0
                } else if r3 < 0.85 {
                    8.0
                } else {
                    14.0 + (r4 * 26.0).floor()
                };
                let h = if r3 < 0.72 { 3.0 } else { 6.0 };
                let lum = if r4 < 0.35 {
                    1.0
                } else if r4 < 0.75 {
                    0.55
                } else {
                    0.22
                };
                let a = ((0.18 + 0.62 * r4) * intensity).clamp(0.0, 0.92);
                push_quad(cmds, [x, y, w, h], [lum, lum, lum, a]);
            }

            // 水平扫描撕裂条（6~10 条）
            for s in 0..9 {
                let r1 = hash_2d(s * 59 + frame_idx * 11, 211);
                let r2 = hash_2d(s * 17, frame_idx * 37 + 13);
                let r3 = hash_2d(frame_idx * 19 + s, 71);
                let sy = (fy + r1 * fh).floor();
                let sh = if r2 > 0.75 { 4.0 } else if r2 > 0.4 { 2.0 } else { 1.0 };
                let sx = (fx + (r3 - 0.15) * fw * 0.4).floor();
                let sw = (fw * (0.28 + 0.72 * r2)).ceil();
                let a = ((0.16 + 0.48 * r3) * intensity).clamp(0.0, 0.78);
                push_quad(cmds, [sx, sy, sw, sh], [1.0, 1.0, 1.0, a]);
            }

            // 信号失锁微弱中央十字标
            if p > impact_start * 0.35 {
                let pulse = if (frame_idx % 3) != 0 { 0.75 } else { 0.25 };
                push_quad(cmds, [590.0, 360.0, 100.0, 1.0], [1.0, 1.0, 1.0, 0.28 * pulse]);
                push_quad(cmds, [638.0, 358.0, 5.0, 5.0], [1.0, 1.0, 1.0, 0.55 * pulse]);
            }
            return;
        }

        // =========================================================================
        // PHASE 2: [impact_start, impact_end) — 剧烈撞击白闪 + 高频衰减强震屏回黑
        // =========================================================================
        if p < impact_end {
            let t = ((p - impact_start) / (impact_end - impact_start).max(0.001)).clamp(0.0, 1.0);
            let flash_a = if t < 0.26 {
                1.0
            } else {
                (1.0 - ease_out_quint((t - 0.26) / 0.74)).clamp(0.0, 1.0)
            };
            push_quad(cmds, full_rect, [1.0, 1.0, 1.0, flash_a]);

            // 高频衰减强震荡撕裂横条与残块
            let decay = 1.0 - t;
            let shake_x = (t * 95.0).sin() * 26.0 * decay;
            let shake_y = (t * 130.0).cos() * 18.0 * decay;
            for i in 0..18 {
                let r1 = hash_2d(i * 19 + frame_idx * 5, 401);
                let r2 = hash_2d(i * 31, frame_idx * 13 + 7);
                let by = (r1 * 720.0 + shake_y).round();
                let bh = if r2 > 0.78 { 14.0 } else if r2 > 0.45 { 5.0 } else { 2.0 };
                let bx = (r2 * 420.0 - 80.0 + shake_x).round();
                let bw = (380.0 + r1 * 880.0).round();
                let col = if flash_a > 0.52 {
                    [0.0, 0.0, 0.0, (0.75 * decay).clamp(0.0, 0.95)]
                } else {
                    [1.0, 1.0, 1.0, (0.85 * decay).clamp(0.0, 0.95)]
                };
                push_quad(cmds, [bx, by, bw, bh], col);
            }
            return;
        }

        // =========================================================================
        // PHASE 3 & 4: [impact_end, 1.00] — 终端内核日志逐行打印 -> S3 休眠方块溶解
        // =========================================================================
        let term_fade_in = smooth_step(impact_end, (impact_end + 0.04).min(0.46), p);

        // 第一行掉线处触发一次短暂二次微震屏（[impact_end, impact_end + 0.08)）
        let (shake_x, shake_y) = if p < impact_end + 0.08 {
            let st = ((p - impact_end) / 0.08).clamp(0.0, 1.0);
            let damp = 1.0 - st;
            (
                (st * 58.0).sin() * 6.5 * damp,
                (st * 82.0).cos() * 4.0 * damp,
            )
        } else {
            (0.0, 0.0)
        };

        // 残余雪花噪点随行推进自然衰减至极微弱扫描底纹
        let residual_noise = (1.0 - smooth_step(impact_end, 0.68, p)).clamp(0.0, 1.0);
        if residual_noise > 0.01 {
            let speck_count = (14.0 + 42.0 * residual_noise) as i32;
            for i in 0..speck_count {
                let r1 = hash_2d(i * 23 + frame_idx * 3, 613);
                let r2 = hash_2d(i * 11, frame_idx * 19 + 47);
                let r3 = hash_2d(i * 37 + frame_idx, 89);
                let sx = (fx + r1 * fw).floor();
                let sy = (fy + r2 * fh).floor();
                let sw = if r3 > 0.85 { 18.0 } else { 4.0 };
                let sh = if r3 > 0.85 { 1.0 } else { 3.0 };
                let a = (0.04 + 0.20 * residual_noise * r3) * term_fade_in;
                push_quad(cmds, [sx, sy, sw, sh], [1.0, 1.0, 1.0, a]);
            }
        }
        // 极克制静态扫描线底纹
        let mut scan_y = 24.0f32;
        while scan_y < 712.0 {
            push_quad(cmds, [0.0, scan_y, 1280.0, 1.0], [1.0, 1.0, 1.0, 0.018 * term_fade_in]);
            scan_y += 6.0;
        }

        let pad_x = 92.0f32 + shake_x;
        let content_w = 1096.0f32;
        let top_y = 54.0f32 + shake_y;

        // 顶栏：左上 6×6 实心白方点 + 三段分层着色 header（属性 0.62 / 主语句 0.88 / 注释 0.40）+ 右上等宽计时 + 1px 底沿贯穿细白线
        push_quad(cmds, [pad_x, top_y + 7.0, 6.0, 6.0], [1.0, 1.0, 1.0, 0.92 * term_fade_in]);
        let (hdr_attr, hdr_main, hdr_comment) = split_linux_header_segments(header);
        let mut hdr_x = pad_x + 16.0;
        let hdr_right_limit = pad_x + content_w - 220.0;
        for &(seg_txt, seg_alpha, seg_weight) in &[
            (hdr_attr, 0.62f32, 400u16),
            (hdr_main, 0.88f32, 500u16),
            (hdr_comment, 0.40f32, 400u16),
        ] {
            if seg_txt.is_empty() || hdr_x >= hdr_right_limit {
                continue;
            }
            let (seg_glyphs, seg_caret) = self.text.layout_text_with_caret(
                seg_txt,
                [hdr_x, top_y, (hdr_right_limit - hdr_x).max(20.0), 22.0],
                [0.0; 4],
                font_family,
                12.0,
                seg_weight,
                18.0,
                0.8,
                "left",
                [1.0, 1.0, 1.0, seg_alpha * term_fade_in],
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !seg_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: seg_glyphs });
            }
            if let Some([cx, _, _]) = seg_caret {
                hdr_x = cx + 8.0;
            }
        }

        let tty_clock = format!("tty0 · {:05.2}s", elapsed);
        let tty_glyphs = self.text.layout_text(
            &tty_clock,
            [pad_x + content_w - 210.0, top_y, 210.0, 22.0],
            [0.0; 4],
            font_family,
            12.0,
            400,
            18.0,
            0.8,
            "right",
            [1.0, 1.0, 1.0, 0.50 * term_fade_in],
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !tty_glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs: tty_glyphs });
        }
        push_quad(
            cmds,
            [pad_x, top_y + 34.0, content_w, 1.0],
            [1.0, 1.0, 1.0, 0.28 * term_fade_in],
        );

        // 终端日志流（逐行按时间窗顺滑打字展开）
        let stream_start_p = (impact_end + 0.02).min(0.32);
        let stream_end_p = 0.84f32;
        let stream_span = (stream_end_p - stream_start_p).max(0.10);
        let line_count = lines.len().max(1);
        let slot_span = stream_span / (line_count as f32);
        let line_step_y = if line_count <= 5 { 44.0 } else { 38.0 };
        let stream_top_y = top_y + 78.0;

        let mut cursor_pos: Option<[f32; 2]> = None;

        for (idx, full_line) in lines.iter().enumerate() {
            let line_p0 = stream_start_p + (idx as f32) * slot_span;
            if p < line_p0 {
                break;
            }
            let type_dur = (slot_span * 0.72).max(0.035);
            let local_t = ((p - line_p0) / type_dur).clamp(0.0, 1.0);
            let total_chars = full_line.chars().count();
            let shown_chars = if local_t >= 0.999 {
                total_chars
            } else {
                ((total_chars as f32) * ease_out_quint(local_t)).ceil() as usize
            }
            .clamp(1, total_chars.max(1));

            let visible_text: String = full_line.chars().take(shown_chars).collect();
            let ly = stream_top_y + (idx as f32) * line_step_y;
            let line_alpha = ((0.65 + 0.35 * local_t) * term_fade_in).clamp(0.0, 1.0);

            // 若行首包含 `[  0.418205]` 时间戳，将时间戳与正文分层着色（时间戳淡灰、正文冷白）
            let (ts_part, body_part) = if visible_text.starts_with('[') {
                if let Some(close_idx) = visible_text.find(']') {
                    let split_at = close_idx + 1;
                    (&visible_text[..split_at], visible_text[split_at..].trim_start())
                } else {
                    (visible_text.as_str(), "")
                }
            } else {
                ("", visible_text.as_str())
            };

            let mut text_end_x = pad_x;
            if !ts_part.is_empty() {
                let (ts_glyphs, ts_caret) = self.text.layout_text_with_caret(
                    ts_part,
                    [pad_x, ly, 220.0, 30.0],
                    [0.0; 4],
                    font_family,
                    15.0,
                    400,
                    24.0,
                    0.3,
                    "left",
                    [1.0, 1.0, 1.0, 0.48 * line_alpha],
                    None,
                    None,
                    true,
                    true,
                    pixel_scale,
                );
                if !ts_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: ts_glyphs });
                }
                if let Some([cx, _, _]) = ts_caret {
                    text_end_x = cx + 12.0;
                } else {
                    text_end_x = pad_x + 148.0;
                }
            }

            if !body_part.is_empty() {
                let body_x = if ts_part.is_empty() { pad_x } else { text_end_x };
                let (b_glyphs, b_caret) = self.text.layout_text_with_caret(
                    body_part,
                    [body_x, ly, (pad_x + content_w - body_x).max(120.0), 30.0],
                    [0.0; 4],
                    font_family,
                    15.5,
                    400,
                    24.0,
                    0.3,
                    "left",
                    [242.0 / 255.0, 242.0 / 255.0, 242.0 / 255.0, line_alpha],
                    None,
                    None,
                    true,
                    false,
                    pixel_scale,
                );
                if !b_glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs: b_glyphs });
                }
                if let Some([cx, cy, _]) = b_caret {
                    cursor_pos = Some([cx + 4.0, cy + 3.0]);
                } else {
                    cursor_pos = Some([body_x + 8.0, ly + 6.0]);
                }
            } else {
                cursor_pos = Some([text_end_x, ly + 6.0]);
            }
        }

        // 当前行末 9×16 纯白方块光标（1.1s 周期：0..55% 亮 1.0，55..100% 暗 0.14）
        let blink_phase = (elapsed.rem_euclid(1.1)) / 1.1;
        let blink_on = blink_phase < 0.55;
        let cursor_alpha = if blink_on { 1.0 } else { 0.14 } * term_fade_in;
        let [cur_x, cur_y] = cursor_pos.unwrap_or([pad_x, stream_top_y + 6.0]);
        push_quad(
            cmds,
            [cur_x.min(pad_x + content_w - 10.0), cur_y, 9.0, 16.0],
            [1.0, 1.0, 1.0, cursor_alpha],
        );

        // 底栏：1px 细线 + 左下 footer (0.84) + 右侧 footer_right (0.48) 或兼容进度微条
        let foot_y = 636.0f32 + shake_y;
        push_quad(
            cmds,
            [pad_x, foot_y, content_w, 1.0],
            [1.0, 1.0, 1.0, 0.16 * term_fade_in],
        );
        let foot_left_w = if !footer_right.is_empty() {
            content_w * 0.62
        } else {
            content_w - 200.0
        };
        let foot_glyphs = self.text.layout_text(
            footer,
            [pad_x, foot_y + 12.0, foot_left_w, 22.0],
            [0.0; 4],
            font_family,
            11.0,
            400,
            16.0,
            0.8,
            "left",
            [1.0, 1.0, 1.0, 0.84 * term_fade_in],
            None,
            None,
            true,
            true,
            pixel_scale,
        );
        if !foot_glyphs.is_empty() {
            cmds.push(UiDrawCommand::GlyphRun { glyphs: foot_glyphs });
        }

        if !footer_right.is_empty() {
            let fr_w = content_w * 0.45;
            let fr_glyphs = self.text.layout_text(
                footer_right,
                [pad_x + content_w - fr_w, foot_y + 12.0, fr_w, 22.0],
                [0.0; 4],
                font_family,
                11.0,
                400,
                16.0,
                0.8,
                "right",
                [1.0, 1.0, 1.0, 0.48 * term_fade_in],
                None,
                None,
                true,
                true,
                pixel_scale,
            );
            if !fr_glyphs.is_empty() {
                cmds.push(UiDrawCommand::GlyphRun { glyphs: fr_glyphs });
            }
        } else {
            let bar_w = 160.0f32;
            let bar_x = pad_x + content_w - bar_w;
            let bar_y = foot_y + 22.0;
            let boot_p = ((p - impact_end) / (0.88 - impact_end).max(0.01)).clamp(0.0, 1.0);
            push_quad(cmds, [bar_x, bar_y, bar_w, 2.0], [1.0, 1.0, 1.0, 0.18 * term_fade_in]);
            push_quad(cmds, [bar_x, bar_y, (bar_w * boot_p).round(), 2.0], [1.0, 1.0, 1.0, 0.88 * term_fade_in]);
        }

        // =========================================================================
        // PHASE 4: [0.88, 1.00] — S3 休眠离散方块溶解隐没至绝对纯黑
        // =========================================================================
        if p >= 0.88 {
            let out_t = ((p - 0.88) / 0.12).clamp(0.0, 1.0);
            if out_t >= 0.96 {
                push_quad(cmds, full_rect, [0.0, 0.0, 0.0, 1.0]);
            } else {
                let cols = 32;
                let rows = 18;
                let cw = (fw / cols as f32).ceil();
                let ch = (fh / rows as f32).ceil();
                for r in 0..rows {
                    for c in 0..cols {
                        let h1 = hash_2d(c * 13 + 7, r * 19 + 31);
                        let h2 = hash_2d(c * 5 + 41, r * 23 + 3);
                        let ny = r as f32 / (rows - 1).max(1) as f32;
                        let thresh = 0.04 + h1 * 0.62 + (1.0 - ny) * 0.22;
                        if out_t >= thresh {
                            let cx_cell = fx + c as f32 * cw;
                            let cy_cell = fy + r as f32 * ch;
                            push_quad(cmds, [cx_cell, cy_cell, cw + 0.5, ch + 0.5], [0.0, 0.0, 0.0, 1.0]);

                            let age = (out_t - thresh) / 0.18;
                            if h2 > 0.78 && age > 0.0 && age < 1.0 {
                                let ma = ((1.0 - age) * 0.55).clamp(0.0, 1.0);
                                let ms = if h2 > 0.90 { 6.0 } else { 4.0 };
                                push_quad(
                                    cmds,
                                    [cx_cell + cw * 0.4, cy_cell - age * 12.0, ms, ms],
                                    [1.0, 1.0, 1.0, ma],
                                );
                            }
                        }
                    }
                }
                if out_t > 0.72 {
                    let veil_a = smooth_step(0.72, 0.96, out_t);
                    push_quad(cmds, full_rect, [0.0, 0.0, 0.0, veil_a]);
                }
            }
        }
    }

    /// `builtin.ending_credits` 通用剧场级片尾滚幕独占画布演出（极简零装饰线）：
    /// - 阶段 1 `[0.000, 0.145]`：纯黑 `#000000` 幕布，直接绘制真实游戏标题图片（支持多语言切换与 GPU 精确 `invert(1)` 反白），
    ///   缓入停留后柔和淡出，绝不额外叠加装饰线、眉标或冗余小字；
    /// - 阶段 2 `[0.140, 0.925]`：底层舞台按配乐均分溶解轮换暗调低饱和 CG，叠中心 `0.42` → 边缘 `0.72` 径向暗角，
    ///   中央双栏（左列右对齐职位/角色 `17px`，右列左对齐姓名 `24px`，中缝 `44px` 零分割线）自下而上匀速缓慢滚动；
    /// - 阶段 3 `[0.925, 1.000]`：暗幕合拢至纯黑，若配置了 `outro` 则居中静默淡入淡出，否则纯黑留白直至曲终。
    /// - 支持参数：`title_image`（支持 `.zhs`/`.zhc`/`.en`/`.jp`/`.ko`）、`title_invert`（默认 `true`）、
    ///   `title_w`/`title_h`/`title_y`/`title_opacity`、`title`（仅无图兜底）、`font`、
    ///   `credits`（`|` 分隔；`角色::姓名`、`;` 换行、`---` 呼吸留白、`section::分组名`；兼容 `credit1`..`credit16`）、
    ///   `outro`（可选，默认空）、`cg_brightness`（默认 `0.36`）、`cg_saturation`（默认 `0.72`）。
    fn render_ending_credits_canvas(
        &mut self,
        cv: &saki_vm::ScriptCanvasView,
        state: &UiState,
        pixel_scale: [f32; 2],
        full_rect: [f32; 4],
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let lang = state.settings.script_language.as_str();
        let lookup_localized = |key: &str, fallback: &str| -> String {
            if !lang.is_empty() {
                let loc_key = format!("canvas.{}.{key}.{lang}", cv.id);
                if let Some(v) = state.custom.get(&loc_key).map(String::as_str) {
                    let t = v.trim();
                    if !t.is_empty() {
                        return t.to_string();
                    }
                }
            }
            lookup_canvas_param(state, &cv.id, key, fallback).to_string()
        };
        let lookup_f32 = |key: &str, default: f32, min_v: f32, max_v: f32| -> f32 {
            lookup_canvas_param(state, &cv.id, key, "")
                .trim()
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .map(|v| v.clamp(min_v, max_v))
                .unwrap_or(default)
        };

        let title_image_raw = lookup_localized("title_image", "");
        let title_image_key = {
            let trimmed = title_image_raw.trim().replace('\\', "/");
            let stripped = trimmed
                .strip_prefix("/assets/")
                .or_else(|| trimmed.strip_prefix("assets/"))
                .or_else(|| trimmed.strip_prefix("/Assets/"))
                .or_else(|| trimmed.strip_prefix("Assets/"))
                .unwrap_or(&trimmed)
                .trim_start_matches("./")
                .trim_start_matches('/');
            if stripped.is_empty() {
                None
            } else {
                Some(TextureKey::asset(stripped))
            }
        };
        let title_invert = !matches!(
            lookup_canvas_param(state, &cv.id, "title_invert", "true")
                .trim()
                .to_ascii_lowercase()
                .as_str(),
            "false" | "0" | "no" | "off"
        );
        let title_w = lookup_f32("title_w", 500.0, 80.0, 1200.0);
        let title_h = lookup_f32("title_h", 250.0, 40.0, 680.0);
        let title_y = lookup_f32("title_y", 150.0, 0.0, 560.0);
        let title_opacity = lookup_f32("title_opacity", 0.92, 0.05, 1.0);
        let fallback_title = lookup_localized("title", "");
        let outro = lookup_localized("outro", "");

        let font_family = lookup_canvas_param(
            state,
            &cv.id,
            "font",
            state
                .custom
                .get("magnetic_wait.font")
                .map(String::as_str)
                .unwrap_or(""),
        )
        .to_string();

        let style_mode = lookup_canvas_param(state, &cv.id, "style", "").to_ascii_lowercase();

        // 检测是否启用动画 ED 切画模式（style=cuts 或配置了 cut1..cut16）
        #[derive(Clone, Copy)]
        enum ScatterKind {
            Head,
            Role,
            Name,
        }
        struct ScatterItem {
            kind: ScatterKind,
            x: f32,
            y: f32,
            base_gap: f32,
            text: String,
        }
        let mut cuts_data: Vec<Vec<ScatterItem>> = Vec::new();
        let mut max_cut_idx = 0usize;
        for idx in 1..=16 {
            let loc_key = format!("canvas.{}.cut{idx}.{lang}", cv.id);
            let base_key = format!("canvas.{}.cut{idx}", cv.id);
            if (!lang.is_empty() && state.custom.contains_key(&loc_key))
                || state.custom.contains_key(&base_key)
            {
                max_cut_idx = idx;
            }
        }
        let use_cuts_mode = style_mode == "cuts" || max_cut_idx > 0;
        if use_cuts_mode {
            let cg_count = lookup_canvas_param(state, &cv.id, "cgs", "")
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .count();
            let total_cuts = max_cut_idx.max(cg_count);
            for idx in 1..=total_cuts {
                let raw = lookup_localized(&format!("cut{idx}"), "");
                let trimmed = raw.trim();
                let mut items = Vec::new();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("blank") {
                    for part in trimmed.split('|') {
                        let p_str = part.trim();
                        if p_str.is_empty() {
                            continue;
                        }
                        if let Some((meta, text)) = p_str.split_once("::") {
                            let text_str = text.trim();
                            if text_str.is_empty() {
                                continue;
                            }
                            let (kind_str, coords_str) = meta
                                .trim()
                                .split_once('@')
                                .unwrap_or((meta.trim(), "180,220"));
                            let kind = match kind_str.trim().to_ascii_lowercase().as_str() {
                                "head" | "section" => ScatterKind::Head,
                                "name" | "cv" => ScatterKind::Name,
                                _ => ScatterKind::Role,
                            };
                            let default_gap = match kind {
                                ScatterKind::Head => 0.40,
                                ScatterKind::Role => 0.30,
                                ScatterKind::Name => 0.30,
                            };
                            let nums: Vec<f32> = coords_str
                                .split(',')
                                .filter_map(|n| n.trim().parse::<f32>().ok())
                                .filter(|v| v.is_finite())
                                .collect();
                            let x = nums.first().copied().unwrap_or(180.0);
                            let y = nums.get(1).copied().unwrap_or(220.0);
                            let base_gap = nums
                                .get(2)
                                .copied()
                                .map(|g| g.clamp(0.0, 1.2))
                                .unwrap_or(default_gap);
                            items.push(ScatterItem {
                                kind,
                                x,
                                y,
                                base_gap,
                                text: text_str.to_string(),
                            });
                        }
                    }
                }
                cuts_data.push(items);
            }
        }

        let w = 1280.0f32;
        let h = 720.0f32;
        let p = cv.progress.clamp(0.0, 1.0);

        if use_cuts_mode {
            // =========================================================================
            // 动画 ED 切画式 M3（错落铅字 · 逐字明灭）
            //   - Phase 1 [0.000, 0.135]：纯黑屏居中偏上官方标题图渐进报幕
            //   - Phase 2 [0.135, 0.960]：随 CG 切画同步更新本幕错落文字（宽字距收拢 + 乱序单字明灭 + 高斯聚焦）
            //   - Phase 3 [0.960, 1.000]：纯黑静默落幕
            // =========================================================================
            let cuts_start = 0.135f32;
            let cuts_end = 0.960f32;

            // 底层遮罩精确复现 M3 CSS：
            //   .vignette: radial-gradient(ellipse at center, rgba(0,0,0,0.20) 0%, rgba(0,0,0,0.68) 100%)
            //   中心 0.20 + Vignette 0.60 => 边缘 1 - 0.80 * 0.40 = 0.68
            let open_t = smooth_step(cuts_start, cuts_start + 0.025, p);
            let close_t = smooth_step(cuts_end - 0.025, cuts_end + 0.025, p);
            let stage_reveal = (open_t * (1.0 - close_t)).clamp(0.0, 1.0);

            // 切画瞬间极克制单拍暗闪呼吸（不刺眼）
            let mut cut_dip = 0.0f32;
            if !cuts_data.is_empty() && p >= cuts_start && p < cuts_end {
                let n = cuts_data.len();
                let step = (cuts_end - cuts_start) / (n as f32);
                let rel = ((p - cuts_start) / step).clamp(0.0, n as f32 - 0.0001);
                let local_t = (rel - rel.floor()).clamp(0.0, 1.0);
                if local_t < 0.018 {
                    cut_dip = (1.0 - local_t / 0.018) * 0.22;
                } else if local_t > 0.985 {
                    cut_dip = ((local_t - 0.985) / 0.015) * 0.22;
                }
            }

            let center_black = (1.0 - (1.0 - 0.20) * stage_reveal + cut_dip * stage_reveal).clamp(0.0, 1.0);
            push_quad(cmds, full_rect, [0.0, 0.0, 0.0, center_black]);
            if stage_reveal > 0.004 {
                cmds.push(UiDrawCommand::Vignette {
                    rect: full_rect,
                    color: [0.0, 0.0, 0.0, 0.60 * stage_reveal],
                });
            }

            // Phase 1: 纯黑标题图渐进报幕
            let p1_in = smooth_step(0.012, 0.052, p);
            let p1_out = 1.0 - smooth_step(0.105, cuts_start, p);
            let title_alpha = title_opacity * p1_in * p1_out;
            if title_alpha > 0.003 {
                let dy = (1.0 - p1_in) * 6.0;
                if let Some(tex_key) = title_image_key {
                    let rect = [(w - title_w) * 0.5, title_y + dy, title_w, title_h];
                    if title_invert {
                        cmds.push(UiDrawCommand::FilteredQuad {
                            rect,
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, title_alpha],
                            brightness: 0.0,
                            contrast: -1.0,
                            saturation: 1.0,
                            texture: Some(tex_key),
                        });
                    } else {
                        cmds.push(UiDrawCommand::Quad {
                            rect,
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, title_alpha],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: Some(tex_key),
                        });
                    }
                } else if !fallback_title.is_empty() {
                    let fs = 48.0f32;
                    let lh = fs * 1.3;
                    let glyphs = self.text.layout_text(
                        &fallback_title,
                        [w * 0.10, title_y + 72.0 + dy, w * 0.80, lh + 12.0],
                        [0.0; 4],
                        &font_family,
                        fs,
                        400,
                        lh,
                        fs * 0.18,
                        "center",
                        [1.0, 1.0, 1.0, title_alpha],
                        None,
                        None,
                        false,
                        true,
                        pixel_scale,
                    );
                    if !glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs });
                    }
                }
            }

            // Phase 2: 当前切幕的错落铅字 + 宽字距收拢 + 乱序逐字阶梯明灭 + 高斯聚焦
            if !cuts_data.is_empty() && p >= cuts_start && p < cuts_end {
                let n = cuts_data.len();
                let step = (cuts_end - cuts_start) / (n as f32);
                let rel = ((p - cuts_start) / step).clamp(0.0, n as f32 - 0.0001);
                let cut_idx = (rel.floor() as usize).min(n - 1);
                let local_t = (rel - cut_idx as f32).clamp(0.0, 1.0);

                // 生成双射不相邻乱序表（偶位旋转 + 奇位，确保每次错拍点亮灵动且确定）
                let build_rank_order = |len: usize, seed: usize| -> Vec<usize> {
                    if len <= 1 {
                        return vec![0; len];
                    }
                    if len == 2 {
                        return if seed % 2 == 0 { vec![0, 1] } else { vec![1, 0] };
                    }
                    let mut evens: Vec<usize> = (0..len).step_by(2).collect();
                    let odds: Vec<usize> = (1..len).step_by(2).collect();
                    if !evens.is_empty() {
                        let rot = (seed + 1) % evens.len();
                        evens.rotate_left(rot);
                    }
                    let mut seq = Vec::with_capacity(len);
                    seq.extend(evens);
                    seq.extend(odds);
                    let mut ranks = vec![0usize; len];
                    for (rank, &char_idx) in seq.iter().enumerate() {
                        ranks[char_idx] = rank;
                    }
                    ranks
                };

                for (item_idx, item) in cuts_data[cut_idx].iter().enumerate() {
                    let (fs, rgb, base_alpha) = match item.kind {
                        ScatterKind::Head => (15.0f32, [1.0, 1.0, 1.0], 0.42f32),
                        ScatterKind::Role => (16.0f32, [1.0, 1.0, 1.0], 0.56f32),
                        ScatterKind::Name => (
                            38.0f32,
                            [250.0 / 255.0, 248.0 / 255.0, 242.0 / 255.0],
                            0.96f32,
                        ),
                    };

                    let item_delay = 0.04 + (item_idx as f32) * 0.05;
                    let track_in = ((local_t - item_delay) / 0.18).clamp(0.0, 1.0);
                    let e_track = 1.0 - (1.0 - track_in).powi(3);
                    let track_out = ((local_t - 0.80) / 0.16).clamp(0.0, 1.0);
                    let ls_px = fs * (item.base_gap + (1.0 - e_track) * 0.26 + track_out * 0.22);

                    let chars: Vec<char> = item.text.chars().collect();
                    let char_count = chars.len();
                    if char_count == 0 {
                        continue;
                    }
                    let ranks = build_rank_order(char_count, cut_idx * 7 + item_idx * 3 + 1);
                    let mut cursor_x = item.x;
                    let mut item_glyphs = Vec::new();

                    for (ci, &ch) in chars.iter().enumerate() {
                        let ch_str = ch.to_string();
                        let measured_w = if ch == ' ' {
                            fs * 0.34
                        } else if ch == '\u{3000}' {
                            fs
                        } else {
                            let mw = self.text.measure_styled_text_width(
                                &ch_str,
                                &font_family,
                                fs,
                                400,
                                0.0,
                                pixel_scale,
                                crate::text::TextRenderOptions::default(),
                            );
                            if mw > 0.5 { mw } else { fs * 0.85 }
                        };

                        if ch != ' ' && ch != '\u{3000}' {
                            let rank = ranks[ci];
                            let span_slots = char_count.saturating_sub(1).max(1) as f32;
                            let in_step = 0.028f32.min(0.28 / span_slots);
                            let out_step = 0.025f32.min(0.13 / span_slots);
                            let delay_in = item_delay + (rank as f32) * in_step;
                            let delay_out = 0.78 + ((char_count - 1 - rank) as f32) * out_step;
                            let p_in = ((local_t - delay_in) / 0.08).clamp(0.0, 1.0);
                            let p_out = ((local_t - delay_out) / 0.08).clamp(0.0, 1.0);

                            // 物语式干脆阶梯明灭（单拍点亮、逆序熄灭，不软绵）
                            let op_in = if p_in < 0.25 {
                                0.0
                            } else if p_in < 0.55 {
                                0.45
                            } else {
                                1.0
                            };
                            let op_out = if p_out > 0.75 {
                                0.0
                            } else if p_out > 0.40 {
                                0.35
                            } else {
                                1.0
                            };
                            let op = op_in * op_out * base_alpha * stage_reveal;

                            if op > 0.004 {
                                let blur = if p_in < 0.60 {
                                    (1.0 - p_in) * 3.8
                                } else if p_out > 0.30 {
                                    p_out * 4.2
                                } else {
                                    0.0
                                };
                                let mut ch_glyphs = self.text.layout_text(
                                    &ch_str,
                                    [cursor_x, item.y, measured_w.max(fs) + 16.0, fs * 1.45],
                                    [0.0; 4],
                                    &font_family,
                                    fs,
                                    400,
                                    fs * 1.35,
                                    0.0,
                                    "left",
                                    [rgb[0], rgb[1], rgb[2], op],
                                    None,
                                    None,
                                    false,
                                    true,
                                    pixel_scale,
                                );
                                if blur > 0.05 {
                                    for g in &mut ch_glyphs {
                                        g.blur = blur;
                                    }
                                }
                                item_glyphs.extend(ch_glyphs);
                            }
                        }

                        cursor_x += measured_w + ls_px;
                    }

                    if !item_glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun {
                            glyphs: item_glyphs,
                        });
                    }
                }
            }

            // Phase 3: 可选静默收尾铭文（默认空则纯黑静默落幕）
            if p >= cuts_end && !outro.is_empty() {
                let o_in = smooth_step(cuts_end, cuts_end + 0.018, p);
                let o_out = 1.0 - smooth_step(0.985, 0.998, p);
                let o_op = o_in * o_out * 0.88;
                if o_op > 0.004 {
                    let fs = 22.0f32;
                    let lh = fs * 1.4;
                    let glyphs = self.text.layout_text(
                        &outro,
                        [w * 0.10, (h - lh) * 0.5, w * 0.80, lh + 10.0],
                        [0.0; 4],
                        &font_family,
                        fs,
                        400,
                        lh,
                        fs * 0.14,
                        "center",
                        [1.0, 1.0, 1.0, o_op],
                        None,
                        None,
                        false,
                        true,
                        pixel_scale,
                    );
                    if !glyphs.is_empty() {
                        cmds.push(UiDrawCommand::GlyphRun { glyphs });
                    }
                }
            }
            return;
        }

        enum CreditRow {
            Pair { role: String, names: Vec<String> },
            Section(String),
            Spacer,
        }

        let parse_credit_item = |raw: &str| -> Option<CreditRow> {
            let s = raw.trim();
            if s.is_empty() || s == "---" || s == "-" {
                return Some(CreditRow::Spacer);
            }
            if let Some((lhs, rhs)) = s.split_once("::") {
                let lhs_t = lhs.trim();
                let rhs_t = rhs.trim();
                if lhs_t.eq_ignore_ascii_case("section") {
                    if rhs_t.is_empty() {
                        return Some(CreditRow::Spacer);
                    }
                    return Some(CreditRow::Section(rhs_t.to_string()));
                }
                let names: Vec<String> = rhs_t
                    .split(';')
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .map(str::to_string)
                    .collect();
                return Some(CreditRow::Pair {
                    role: lhs_t.to_string(),
                    names,
                });
            }
            Some(CreditRow::Section(s.to_string()))
        };

        let raw_credits = lookup_localized("credits", "");
        let mut rows: Vec<CreditRow> = raw_credits
            .split('|')
            .filter_map(parse_credit_item)
            .collect();
        if rows.is_empty() {
            for idx in 1..=16 {
                let item = lookup_localized(&format!("credit{idx}"), "");
                if !item.is_empty() {
                    if let Some(r) = parse_credit_item(&item) {
                        rows.push(r);
                    }
                }
            }
        }

        // =========================================================================
        // 0. 底层幕布与径向暗角（滚幕模式 roll）
        //    Phase 1 & Phase 3：纯黑 #000000；
        //    Phase 2：全屏暗幕 0.42 + Vignette 0.517（等效中心 0.42 → 四角 0.72），精确匹配方案 C。
        // =========================================================================
        let open_t = smooth_step(0.140, 0.180, p);
        let close_t = smooth_step(0.875, 0.925, p);
        let stage_reveal = (open_t * (1.0 - close_t)).clamp(0.0, 1.0);

        let center_black = 1.0 - (1.0 - 0.42) * stage_reveal;
        push_quad(cmds, full_rect, [0.0, 0.0, 0.0, center_black]);
        if stage_reveal > 0.004 {
            cmds.push(UiDrawCommand::Vignette {
                rect: full_rect,
                color: [0.0, 0.0, 0.0, 0.517 * stage_reveal],
            });
        }

        // =========================================================================
        // PHASE 1: [0.000, 0.145] — 纯黑屏居中偏上标题图渐进报幕
        // =========================================================================
        let p1_in = smooth_step(0.012, 0.055, p);
        let p1_out = 1.0 - smooth_step(0.112, 0.145, p);
        let title_alpha = title_opacity * p1_in * p1_out;
        if title_alpha > 0.003 {
            let dy = (1.0 - p1_in) * 6.0;
            if let Some(tex_key) = title_image_key {
                let rect = [(w - title_w) * 0.5, title_y + dy, title_w, title_h];
                if title_invert {
                    cmds.push(UiDrawCommand::FilteredQuad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, title_alpha],
                        brightness: 0.0,
                        contrast: -1.0,
                        saturation: 1.0,
                        texture: Some(tex_key),
                    });
                } else {
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, title_alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: Some(tex_key),
                    });
                }
            } else if !fallback_title.is_empty() {
                let fs = 48.0f32;
                let lh = fs * 1.3;
                let glyphs = self.text.layout_text(
                    &fallback_title,
                    [w * 0.10, title_y + 72.0 + dy, w * 0.80, lh + 12.0],
                    [0.0; 4],
                    &font_family,
                    fs,
                    400,
                    lh,
                    fs * 0.18,
                    "center",
                    [1.0, 1.0, 1.0, title_alpha],
                    None,
                    None,
                    false,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        }

        // =========================================================================
        // PHASE 2: [0.155, 0.900] — 剧场中轴双栏连续缓慢向上滚动字幕（零装饰线）
        //   网格精确对应方案 C：左列 240px（右对齐 17px，0.12em，alpha 0.58），
        //   中缝 44px，右列起始 x=642（左对齐 24px，0.10em，alpha 0.94），行距步进 66px。
        // =========================================================================
        let roll_start = 0.155f32;
        let roll_end = 0.900f32;
        if !rows.is_empty() && p >= roll_start && p <= roll_end {
            let role_x = 358.0f32;
            let role_w = 240.0f32;
            let col_gap = 44.0f32;
            let name_x = role_x + role_w + col_gap; // 642.0
            let name_w = 460.0f32;
            let axis_x = role_x + role_w + col_gap * 0.5; // 620.0（中缝视觉中心）

            let role_fs = 17.0f32;
            let name_fs = 24.0f32;
            let name_sub_step = 36.0f32;
            let row_gap = 34.0f32;
            let pair_base_h = 32.0f32; // 24px 单行视觉高，+ 34px row_gap = 66px
            let spacer_h = 44.0f32;
            let section_h = 52.0f32;

            // 预计算每行相对偏移与总内容高度
            let mut offsets: Vec<f32> = Vec::with_capacity(rows.len());
            let mut cursor_y = 0.0f32;
            for row in &rows {
                offsets.push(cursor_y);
                match row {
                    CreditRow::Spacer => cursor_y += spacer_h,
                    CreditRow::Section(_) => cursor_y += section_h,
                    CreditRow::Pair { names, .. } => {
                        let extra_lines = names.len().saturating_sub(1) as f32;
                        cursor_y += pair_base_h + extra_lines * name_sub_step + row_gap;
                    }
                }
            }
            let content_h = (cursor_y - row_gap).max(0.0);

            let scroll_t = ((p - roll_start) / (roll_end - roll_start)).clamp(0.0, 1.0);
            let start_y = h + 20.0; // 740.0，平滑从底边升入
            let end_y = -content_h - 40.0;
            let base_y = start_y + (end_y - start_y) * scroll_t;

            let roll_fade = smooth_step(roll_start, roll_start + 0.025, p)
                * (1.0 - smooth_step(roll_end - 0.025, roll_end, p));

            for (row, &rel_y) in rows.iter().zip(offsets.iter()) {
                let y = base_y + rel_y;
                if y > h + 60.0 || y < -140.0 {
                    continue;
                }
                let row_cy = y + 16.0;
                let top_fade = smooth_step(36.0, 148.0, row_cy);
                let bot_fade = 1.0 - smooth_step(h - 148.0, h - 36.0, row_cy);
                let row_alpha = (top_fade * bot_fade * roll_fade).clamp(0.0, 1.0);
                if row_alpha <= 0.004 {
                    continue;
                }

                match row {
                    CreditRow::Spacer => {}
                    CreditRow::Section(label) => {
                        let sec_w = 320.0f32;
                        let glyphs = self.text.layout_text(
                            label,
                            [axis_x - sec_w * 0.5, y + 6.0, sec_w, 28.0],
                            [0.0; 4],
                            &font_family,
                            16.0,
                            400,
                            24.0,
                            4.0,
                            "center",
                            [1.0, 1.0, 1.0, 0.48 * row_alpha],
                            None,
                            None,
                            false,
                            true,
                            pixel_scale,
                        );
                        if !glyphs.is_empty() {
                            cmds.push(UiDrawCommand::GlyphRun { glyphs });
                        }
                    }
                    CreditRow::Pair { role, names } => {
                        if !role.is_empty() {
                            // 基线对齐：17px 相对 24px 下移 5px 与右侧汉字底线齐平
                            let role_glyphs = self.text.layout_text(
                                role,
                                [role_x, y + 5.0, role_w, 28.0],
                                [0.0; 4],
                                &font_family,
                                role_fs,
                                400,
                                24.0,
                                role_fs * 0.12,
                                "right",
                                [1.0, 1.0, 1.0, 0.58 * row_alpha],
                                None,
                                None,
                                false,
                                true,
                                pixel_scale,
                            );
                            if !role_glyphs.is_empty() {
                                cmds.push(UiDrawCommand::GlyphRun {
                                    glyphs: role_glyphs,
                                });
                            }
                        }
                        for (line_idx, name) in names.iter().enumerate() {
                            let ny = y + (line_idx as f32) * name_sub_step;
                            let name_glyphs = self.text.layout_text(
                                name,
                                [name_x, ny, name_w, 34.0],
                                [0.0; 4],
                                &font_family,
                                name_fs,
                                400,
                                32.0,
                                name_fs * 0.10,
                                "left",
                                [1.0, 1.0, 1.0, 0.94 * row_alpha],
                                None,
                                None,
                                false,
                                true,
                                pixel_scale,
                            );
                            if !name_glyphs.is_empty() {
                                cmds.push(UiDrawCommand::GlyphRun {
                                    glyphs: name_glyphs,
                                });
                            }
                        }
                    }
                }
            }
        }

        // =========================================================================
        // PHASE 3: [0.925, 1.000] — 纯黑收尾（可选静默铭文，无任何装饰线/副标）
        // =========================================================================
        if p >= 0.920 && !outro.is_empty() {
            let o_in = smooth_step(0.925, 0.955, p);
            let o_out = 1.0 - smooth_step(0.975, 0.996, p);
            let o_op = o_in * o_out * 0.88;
            if o_op > 0.004 {
                let fs = 22.0f32;
                let lh = fs * 1.4;
                let glyphs = self.text.layout_text(
                    &outro,
                    [w * 0.10, (h - lh) * 0.5, w * 0.80, lh + 10.0],
                    [0.0; 4],
                    &font_family,
                    fs,
                    400,
                    lh,
                    fs * 0.14,
                    "center",
                    [1.0, 1.0, 1.0, o_op],
                    None,
                    None,
                    false,
                    true,
                    pixel_scale,
                );
                if !glyphs.is_empty() {
                    cmds.push(UiDrawCommand::GlyphRun { glyphs });
                }
            }
        }
    }
}
