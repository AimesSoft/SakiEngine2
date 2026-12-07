use std::path::Path;

use saki_renderer::{SakiRenderer, TextureKey, UiDrawCommand};
use saki_ui_compiler::CompiledNode;
use saki_vm::UiState;

use crate::anim::ease_in_out_cubic;
use crate::geom::{compute_cover_uv, is_full_canvas_rect, lerp_color, push_line_segment};
use crate::theme::{
    has_any_class, has_class, is_backdrop_node, is_ov_cfm_back_svg, is_sks_dark_icon_node,
    lerp_sks_dark_color,
};
use crate::types::{CustomListItem, RenderCtx};
use crate::NativeUiRuntime;

pub(super) struct ChromeRenderArgs<'a> {
    pub(super) node: &'a CompiledNode,
    pub(super) rect: [f32; 4],
    pub(super) alpha: f32,
    pub(super) own_hover_t: f32,
    pub(super) own_hover_sweep_t: f32,
    pub(super) eff_hover_t: f32,
    pub(super) own_selected: bool,
    pub(super) is_selected: bool,
    pub(super) theme_rot_rad: f32,
    pub(super) entering_windowed_panel: bool,
    pub(super) in_windowed_panel: bool,
    pub(super) is_speaker_badge: bool,
    pub(super) is_interactive_node: bool,
    pub(super) is_list_item_root: bool,
    pub(super) eff_widget_str: Option<&'a str>,
    pub(super) effective_part: Option<&'a str>,
    pub(super) item_ctx: Option<&'a CustomListItem>,
    pub(super) ctx: RenderCtx,
}

impl NativeUiRuntime {
    pub(super) fn render_node_chrome(
        &mut self,
        args: &ChromeRenderArgs<'_>,
        state: &UiState,
        renderer: &mut SakiRenderer,
        cmds: &mut Vec<UiDrawCommand>,
    ) {
        let node = args.node;
        let rect = args.rect;
        let alpha = args.alpha;
        let own_hover_t = args.own_hover_t;
        let own_hover_sweep_t = args.own_hover_sweep_t;
        let eff_hover_t = args.eff_hover_t;
        let own_selected = args.own_selected;
        let is_selected = args.is_selected;
        let ctx = args.ctx;

        // V2-C 羽化毛玻璃 × 多段渐变 × 60fps 确定性微粒溶解边界（`.dlg-dissolve-veil`）
        // 仅依赖 `self.clock` 与节点 `alpha`，切句时绝对稳定零闪烁。
        if has_class(node, "dlg-dissolve-veil") {
            let veil_strength = (state.settings.dialog_opacity.clamp(0.0, 1.0) * alpha).clamp(0.0, 1.0);
            if veil_strength > 0.004 {
                let vx = ctx.full_rect[0];
                let vw = ctx.full_rect[2].max(rect[2]);
                let vy = rect[1];
                let vh = (ctx.full_rect[1] + ctx.full_rect[3] - vy).max(rect[3]);

                // 1. 单通道 GPU 顶部平滑羽化 MaskedBackdrop 实时毛玻璃
                //    从容器最顶部 y = 0% (alpha = 0.0) 经 C2 S-curve 渐进爬升至 65% 处满强度，
                //    顶部 0%–20% 极轻（<4%），彻底消除水平模糊跳变硬切边，并节省 3 次冗余 Kawase Blur Pass。
                cmds.push(UiDrawCommand::MaskedBackdrop {
                    rect: [vx, vy, vw, vh],
                    mask_tex: None,
                    tint: [0.0, 0.0, 0.0, (0.14 * veil_strength).clamp(0.0, 0.85)],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    feather_top: 0.65,
                    opacity: veil_strength,
                });

                // 2. 柔和多段纯黑 VerticalGradient（0%–18% 极轻渐入，与顶部毛玻璃羽化曲线协同融进背景）
                let stops: &[(f32, f32)] = &[
                    (0.00, 0.00),
                    (0.08, 0.015),
                    (0.18, 0.075),
                    (0.32, 0.24),
                    (0.50, 0.50),
                    (0.74, 0.72),
                    (1.00, 0.82),
                ];
                for pair in stops.windows(2) {
                    let (f0, a0) = pair[0];
                    let (f1, a1) = pair[1];
                    let y0 = vy + vh * f0;
                    let bh = (vh * (f1 - f0)).max(1.0);
                    cmds.push(UiDrawCommand::VerticalGradient {
                        rect: [vx, y0, vw, bh],
                        top_color: [0.0, 0.0, 0.0, (a0 * veil_strength).clamp(0.0, 0.92)],
                        bottom_color: [0.0, 0.0, 0.0, (a1 * veil_strength).clamp(0.0, 0.92)],
                    });
                }

                // 3. 顶部虚实交界带（高约 110px）60fps 确定性低噪柔和方块微粒溶解带 + 3 段水平扫描断痕
                let t = self.clock;
                let seam_center_y = vy + (vh * 0.22).clamp(24.0, 62.0);
                let seam_y_at = |x: f32| -> f32 {
                    let nx = (x / 1280.0).clamp(0.0, 1.0);
                    let wave = (nx * std::f32::consts::PI * 2.1 + 0.55).sin() * 10.0
                        + (nx * std::f32::consts::PI * 4.4 - 0.8).cos() * 5.0
                        + (nx * std::f32::consts::PI * 7.2 + 1.4).sin() * 2.2;
                    let char_dip = (-((x - 525.0) / 145.0).powi(2)).exp() * 14.0;
                    let spk_dip = (-((x - 195.0) / 85.0).powi(2)).exp() * 8.0;
                    seam_center_y - wave + char_dip + spk_dip
                };
                let mut rng_state: u32 = 20_500_950;
                let mut next_r = || -> f32 {
                    rng_state = rng_state.wrapping_add(0x6D2B_79F5);
                    let mut z = rng_state;
                    z = (z ^ (z >> 15)).wrapping_mul(z | 1);
                    z ^= z.wrapping_add((z ^ (z >> 7)).wrapping_mul(z | 61));
                    ((z ^ (z >> 14)) as f32) / 4_294_967_296.0
                };

                // 满密度 285 枚暗灰柔和微方格（4px / 6px / 8px），隐藏 UI 时施加横向雾散漂移
                let hide_ease = ease_in_out_cubic(self.dialogue_hide_t.clamp(0.0, 1.0));
                for _ in 0..285 {
                    let x = (next_r() * 1268.0 + 6.0).floor();
                    let sy = seam_y_at(x);
                    let off = (next_r() - 0.5) * 86.0 + (next_r() - 0.5) * 24.0;
                    let py_base = sy + off;
                    let dist = (off / 46.0).abs();
                    let env = (-dist * dist * 1.45).exp();
                    let sz_r = next_r();
                    let size = if sz_r < 0.44 {
                        4.0
                    } else if sz_r < 0.82 {
                        6.0
                    } else {
                        8.0
                    };
                    let is_dark = next_r() < 0.76;
                    let tone = if is_dark {
                        (next_r() * 12.0) / 255.0
                    } else {
                        (28.0 + next_r() * 34.0) / 255.0
                    };
                    let base_a = (if is_dark {
                        0.18 + next_r() * 0.30
                    } else {
                        0.11 + next_r() * 0.16
                    }) * (0.45 + 0.55 * env);
                    let drift_x = (next_r() - 0.5) * 4.2;
                    let phase = next_r() * std::f32::consts::TAU;
                    let speed = 0.28 + next_r() * 0.48;
                    let breath_speed = 0.35 + next_r() * 0.55;

                    if x > 122.0 && x < 268.0 && (py_base - vy) < 58.0 {
                        continue;
                    }
                    let hide_dx = if hide_ease > 0.001 {
                        let dir = if x < 640.0 { -1.0 } else { 1.0 };
                        dir * (42.0 + (phase * 19.0) % 68.0) * hide_ease
                    } else {
                        0.0
                    };
                    let hide_dy = -16.0 * hide_ease;
                    let px = (x + (t * speed + phase).sin() * drift_x + hide_dx).round();
                    let py = (py_base
                        + (t * speed * 0.72 + phase).cos() * 1.3
                        + (t * 0.35 + phase).sin() * 0.7
                        + hide_dy)
                        .round();
                    let breath = 0.84 + 0.16 * (t * breath_speed + phase).sin();
                    let pa = (base_a * breath * veil_strength).clamp(0.0, 0.85);
                    if pa > 0.008 {
                        cmds.push(UiDrawCommand::Quad {
                            rect: [px, py, size, size],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [tone, tone, tone, pa],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: None,
                        });
                    }
                }

                // 满密度 56 枚纯白实心/空心微粒，隐藏 UI 时横向雾散漂移
                for _ in 0..56 {
                    let x = (next_r() * 1256.0 + 12.0).floor();
                    let sy = seam_y_at(x);
                    let off = (next_r() - 0.62) * 58.0;
                    let py_base = sy + off;
                    let dist = (off / 38.0).abs();
                    let env = (-dist * dist * 1.45).exp();
                    let hollow = next_r() < 0.28;
                    let size = if hollow { 6.0 } else { 4.0 };
                    let tone = if hollow { 1.0 } else { (220.0 + next_r() * 35.0) / 255.0 };
                    let base_a = (if hollow {
                        0.16 + next_r() * 0.22
                    } else {
                        0.16 + next_r() * 0.28
                    }) * (0.50 + 0.50 * env);
                    let drift_x = (next_r() - 0.5) * 6.0;
                    let phase = next_r() * std::f32::consts::TAU;
                    let speed = 0.32 + next_r() * 0.52;
                    let breath_speed = 0.42 + next_r() * 0.65;

                    if x > 118.0 && x < 292.0 && (py_base - vy) < 68.0 {
                        continue;
                    }
                    let hide_dx = if hide_ease > 0.001 {
                        let dir = if x < 640.0 { -1.0 } else { 1.0 };
                        dir * (52.0 + (phase * 23.0) % 74.0) * hide_ease
                    } else {
                        0.0
                    };
                    let hide_dy = -20.0 * hide_ease;
                    let px = (x + (t * speed + phase).sin() * drift_x + hide_dx).round();
                    let py = (py_base + (t * speed * 0.72 + phase).cos() * 1.4 + hide_dy).round();
                    let breath = 0.82 + 0.18 * (t * breath_speed + phase).sin();
                    let pa = (base_a * breath * veil_strength).clamp(0.0, 0.85);
                    if pa > 0.008 {
                        if hollow {
                            cmds.push(UiDrawCommand::Quad {
                                rect: [px, py, size, size],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                color: [0.0; 4],
                                border_color: [1.0, 1.0, 1.0, pa],
                                border_width: 1.0,
                                radius: 0.0,
                                texture: None,
                            });
                        } else {
                            cmds.push(UiDrawCommand::Quad {
                                rect: [px, py, size, size],
                                uv: [0.0, 0.0, 1.0, 1.0],
                                color: [tone, tone, tone, pa],
                                border_color: [0.0; 4],
                                border_width: 0.0,
                                radius: 0.0,
                                texture: None,
                            });
                        }
                    }
                }

                // 3 段水平像素扫描断痕（两端渐隐为 0、中间亮的分段渐变）+ 端点 4×4 亮白微方点
                let scanlines: &[(f32, f32, f32, f32, bool, f32)] = &[
                    (34.0, vy + 46.0, 86.0, 0.30, true, 0.4),
                    (758.0, vy + 50.0, 126.0, 0.28, false, 2.1),
                    (1094.0, vy + 34.0, 98.0, 0.32, false, 4.3),
                ];
                const SEG_WEIGHTS: [f32; 7] = [0.12, 0.42, 0.78, 1.0, 0.78, 0.42, 0.12];
                for &(sl_x, sl_y, sl_len, sl_a, tick_left, phase) in scanlines {
                    let breath = 0.78 + 0.22 * (t * 0.55 + phase).sin();
                    let a = (sl_a * breath * veil_strength).clamp(0.0, 0.85);
                    if a <= 0.01 {
                        continue;
                    }
                    let sx = (sl_x + (t * 0.25 + phase).sin() * 3.0).round();
                    let sy = sl_y.round();
                    let seg_w = sl_len / (SEG_WEIGHTS.len() as f32);
                    for (si, &w) in SEG_WEIGHTS.iter().enumerate() {
                        let x0 = (sx + si as f32 * seg_w).round();
                        let x1 = (sx + (si + 1) as f32 * seg_w).round();
                        let sw = (x1 - x0).max(1.0);
                        cmds.push(UiDrawCommand::Quad {
                            rect: [x0, sy, sw, 1.0],
                            uv: [0.0, 0.0, 1.0, 1.0],
                            color: [1.0, 1.0, 1.0, a * 0.85 * w],
                            border_color: [0.0; 4],
                            border_width: 0.0,
                            radius: 0.0,
                            texture: None,
                        });
                    }
                    let tick_x = if tick_left { sx + 12.0 } else { sx + sl_len - 16.0 };
                    cmds.push(UiDrawCommand::Quad {
                        rect: [tick_x, sy - 1.0, 4.0, 4.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, (a * 1.15).clamp(0.0, 1.0)],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
            return;
        }

        // 窗口模式 `.ov-panel` 柔和投影
        if args.entering_windowed_panel {
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] - 8.0, rect[1] + 10.0, rect[2] + 16.0, rect[3] + 12.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.16 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] - 3.0, rect[1] + 4.0, rect[2] + 6.0, rect[3] + 6.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, 0.22 * alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 外发光光晕（box-shadow 悬停 / 选中辉光，绘在控件底层）
        if let Some(ag) = node.style.active_glow {
            if is_selected && ag[3] > 0.02 {
                let pad = 16.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        rect[0] - pad,
                        rect[1] - pad,
                        rect[2] + pad * 2.0,
                        rect[3] + pad * 2.0,
                    ],
                    color: [ag[0], ag[1], ag[2], ag[3] * 0.65 * alpha],
                    power: 2.2,
                });
            }
        }
        if let Some(hg) = node.style.hover_glow {
            if own_hover_t > 0.02 && hg[3] > 0.02 {
                let pad = 16.0;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        rect[0] - pad,
                        rect[1] - pad,
                        rect[2] + pad * 2.0,
                        rect[3] + pad * 2.0,
                    ],
                    color: [hg[0], hg[1], hg[2], hg[3] * 0.70 * own_hover_t * alpha],
                    power: 2.2,
                });
            }
        }

        let is_dlg_box = has_class(node, "dlg-box");
        let is_dlg_back_svg = has_class(node, "dlg-back-svg");
        let is_ov_cfm_svg = is_ov_cfm_back_svg(node);
        let is_mm_icon_front_light = has_class(node, "mm-icon-front-light");
        let is_mm_icon_front_dark = has_class(node, "mm-icon-front-dark");
        let is_white_icon_fg =
            node.style.color[0] > 0.95 && node.style.color[1] > 0.95 && node.style.color[2] > 0.95;
        let is_sks_dark_icon_skin =
            ctx.dark_sks && !is_white_icon_fg && is_sks_dark_icon_node(node);

        // 背景 / 烘焙皮肤 / 实时毛玻璃绘制
        if let Some(skin) = &node.baked_skin {
            if !skin.normal_png.is_empty() {
                let norm_key = if is_selected {
                    if let Some(act_rel) = &skin.active_png {
                        self.skin_texture_key(act_rel)
                    } else {
                        self.skin_texture_key(&skin.normal_png)
                    }
                } else {
                    self.skin_texture_key(&skin.normal_png)
                };
                let skin_tint = {
                    let base_a = if is_dlg_back_svg {
                        (0.5 * state.settings.dialog_opacity.clamp(0.3, 1.0) * alpha)
                            .clamp(0.0, 1.0)
                    } else if is_ov_cfm_svg {
                        (0.72 * alpha).clamp(0.0, 1.0)
                    } else {
                        alpha
                    };
                    if ctx.dark_sks && is_ov_cfm_svg {
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.64, 0.56, 0.82, (0.58 * base_a).clamp(0.0, 1.0)],
                            ctx.dark_sks_t,
                        )
                    } else if is_mm_icon_front_light {
                        lerp_color([1.0, 1.0, 1.0, base_a], [0.0, 0.0, 0.0, base_a], eff_hover_t)
                    } else if is_mm_icon_front_dark {
                        [1.0, 1.0, 1.0, base_a]
                    } else if ctx.dark_sks && ctx.in_quick_menu {
                        // 深色模式快捷菜单图标：浅米白 #EBE2DE
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.922, 0.886, 0.871, base_a],
                            ctx.dark_sks_t,
                        )
                    } else if is_sks_dark_icon_skin {
                        lerp_color(
                            [1.0, 1.0, 1.0, base_a],
                            [0.561, 0.663, 0.706, base_a],
                            ctx.dark_sks_t,
                        )
                    } else {
                        [1.0, 1.0, 1.0, base_a]
                    }
                };
                if args.theme_rot_rad.abs() > 0.001 {
                    cmds.push(UiDrawCommand::RotatedQuad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: skin_tint,
                        rotation_rad: args.theme_rot_rad,
                        texture: Some(norm_key),
                    });
                } else if let Some(hover_rel) = &skin.hover_png {
                    let hov_key = self.skin_texture_key(hover_rel);
                    cmds.push(UiDrawCommand::StateBlend {
                        rect,
                        tex_a: norm_key,
                        tex_b: hov_key,
                        blend_t: eff_hover_t,
                        alpha: skin_tint[3],
                    });
                } else if let Some(insets) = skin.slice9 {
                    cmds.push(UiDrawCommand::Slice9 {
                        rect,
                        insets,
                        color: skin_tint,
                        texture: norm_key,
                    });
                } else {
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: skin_tint,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: Some(norm_key),
                    });
                }
            }
            return;
        }

        let is_live_stage = matches!(
            args.effective_part,
            Some("gallery-character-stage" | "gallery-viewer-canvas")
        );
        let is_sticker_bg = state.is_sks_project && has_class(node, "gal-sticker-bg");
        let mut bg = if is_live_stage {
            [0.0; 4]
        } else {
            node.style.background
        };
        let is_hover_brighten = has_class(node, "hover-brighten");
        let is_hover_invert_fast = has_class(node, "hover-invert-fast");
        let is_hover_confirm_cta = has_class(node, "hover-confirm-cta");
        let is_hist_row_fx = has_class(node, "hist-row-fx");
        let is_disabled_node = has_any_class(node, &["is-disabled", "disabled", "is-empty-load"]);
        let is_dashed_border = has_class(node, "dashed-border");

        if is_selected {
            if let Some(abg) = node.style.active_background {
                bg = abg;
            } else if has_class(node, "gal-track-play") {
                bg = if state.is_sks_project {
                    [0.541, 0.392, 0.325, 1.0]
                } else {
                    [0.494, 0.604, 1.0, 1.0]
                };
            } else if own_selected
                && bg[3] < 0.05
                && (node.binding.action.is_some() || node.binding.selected.is_some())
            {
                bg = [1.0, 1.0, 1.0, 0.09];
            }
        }
        if is_hover_confirm_cta {
            bg = [1.0, 1.0, 1.0, 1.0];
        } else if ctx.keycap_inverted {
            let is_kbd_badge =
                node.tag == "kbd" || has_any_class(node, &["keycap-kbd", "s1-kbd", "s1-keycap-key"]);
            if is_kbd_badge {
                bg = [0.0, 0.0, 0.0, 1.0];
            } else if has_any_class(node, &["keycap-test", "s1-keycap-block"]) {
                bg = [1.0, 1.0, 1.0, 1.0];
            }
        } else if own_hover_t > 0.005 && !is_disabled_node {
            if is_hover_brighten {
                // 仅微变亮（绝不白底填充！）
                let target_bg = node
                    .style
                    .hover_background
                    .filter(|c| !(c[0] > 0.9 && c[1] > 0.9 && c[2] > 0.9 && c[3] > 0.5))
                    .unwrap_or([1.0, 1.0, 1.0, 0.08]);
                bg = lerp_color(bg, target_bg, own_hover_t);
            } else if is_hist_row_fx {
                bg = lerp_color(bg, [1.0, 1.0, 1.0, 0.06], own_hover_t);
            } else if is_hover_invert_fast && !is_selected {
                bg = lerp_color(bg, [1.0, 1.0, 1.0, 1.0], own_hover_t);
            } else if !(is_selected && node.style.active_background.is_some()) {
                if let Some(hbg) = node.style.hover_background {
                    bg = lerp_color(bg, hbg, own_hover_t);
                } else if node.binding.action.is_some() && bg[3] > 0.02 {
                    bg = lerp_color(
                        bg,
                        [
                            (bg[0] + 0.06).min(1.0),
                            (bg[1] + 0.06).min(1.0),
                            (bg[2] + 0.06).min(1.0),
                            (bg[3] + 0.08).min(0.95),
                        ],
                        own_hover_t,
                    );
                }
            }
        }
        if ctx.dark_sks {
            if args.is_speaker_badge
                && bg[3] > 0.5
                && bg[0] < 0.08
                && bg[1] < 0.08
                && bg[2] < 0.08
            {
                bg = lerp_color(bg, [1.0, 1.0, 1.0, bg[3]], ctx.dark_sks_t);
            } else if has_class(node, "qm-bar") {
                bg = lerp_color(bg, [0.145, 0.157, 0.169, 0.88], ctx.dark_sks_t);
            } else if has_class(node, "choice-btn-skin") {
                let dark_choice = lerp_color(
                    [0.118, 0.102, 0.094, 0.88],
                    [0.04, 0.04, 0.04, 0.92],
                    own_hover_t,
                );
                bg = lerp_color(bg, dark_choice, ctx.dark_sks_t);
            } else {
                bg = lerp_sks_dark_color(bg, false, ctx.dark_sks_t);
            }
        }
        if ctx.windowed_overlay && !args.in_windowed_panel && has_class(node, "ov-backdrop") {
            bg = lerp_color(
                [74.0 / 255.0, 54.0 / 255.0, 45.0 / 255.0, 0.45],
                [20.0 / 255.0, 24.0 / 255.0, 28.0 / 255.0, 0.48],
                ctx.dark_sks_t,
            );
        }
        // 遮罩浓度实时联动（.live-veil-preview / .live-glass-veil / .s1-bg-glass）
        if has_class(node, "live-veil-preview") {
            let ratio = state.settings.dialog_opacity.clamp(0.0, 1.0);
            bg = [0.0, 0.0, 0.0, ((0.22 + ratio * 0.68) * alpha).clamp(0.0, 1.0)];
        } else if has_any_class(node, &["live-glass-veil", "s1-bg-glass"]) {
            let ratio = state.settings.dialog_opacity.clamp(0.0, 1.0);
            bg = [0.0, 0.0, 0.0, ((0.54 + ratio * 0.22) * alpha).clamp(0.0, 1.0)];
        } else if is_dlg_box {
            bg[3] = (state.settings.dialog_opacity.clamp(0.3, 1.0) * alpha).clamp(0.0, 1.0);
        } else {
            bg[3] *= alpha;
        }

        let mut border = node.style.border_color;
        if is_selected {
            if let Some(ab) = node.style.active_border_color {
                border = ab;
            }
        }
        if ctx.keycap_inverted && has_any_class(node, &["keycap-test", "s1-keycap-block"]) {
            border = [1.0, 1.0, 1.0, 1.0];
        } else if own_hover_t > 0.005
            && !is_disabled_node
            && !(is_selected && node.style.active_border_color.is_some())
        {
            if is_hover_brighten {
                let target_bd = node
                    .style
                    .hover_border_color
                    .unwrap_or([1.0, 1.0, 1.0, 0.72]);
                border = lerp_color(border, target_bd, own_hover_t);
            } else if is_hover_invert_fast {
                border = lerp_color(border, [1.0, 1.0, 1.0, 1.0], own_hover_t);
            } else if let Some(hb) = node.style.hover_border_color {
                border = lerp_color(border, hb, own_hover_t);
            }
        }
        if ctx.dark_sks {
            if has_class(node, "qm-bar") {
                border = lerp_color(border, [0.922, 0.886, 0.871, 0.25], ctx.dark_sks_t);
            } else if has_class(node, "choice-btn-skin") {
                border = lerp_color(border, [0.561, 0.663, 0.706, 0.65], ctx.dark_sks_t);
            } else {
                border = lerp_sks_dark_color(border, false, ctx.dark_sks_t);
            }
        }
        if is_dlg_box {
            let op_ratio = (state.settings.dialog_opacity / 0.9).clamp(0.33, 1.12);
            border[3] = (border[3] * op_ratio * alpha).clamp(0.0, 1.0);
        } else {
            border[3] *= alpha;
        }
        let is_gal_tab_node = has_class(node, "gal-tab");
        let mut eff_border_width = if is_gal_tab_node
            && node.style.border_width <= 0.0
            && node.style.border_bottom_width > 0.0
        {
            0.0
        } else if is_selected {
            node.style
                .active_border_width
                .unwrap_or(node.style.border_width)
        } else {
            node.style.border_width
        };
        if args.entering_windowed_panel && eff_border_width <= 0.1 {
            eff_border_width = 1.0;
            let win_bd = lerp_color(
                [0.541, 0.392, 0.325, 0.40],
                [0.349, 0.467, 0.518, 0.55],
                ctx.dark_sks_t,
            );
            border = [win_bd[0], win_bd[1], win_bd[2], win_bd[3] * alpha];
        }

        // 动态图片绑定（如存档缩略图 `<img data-saki-bind="item.thumb">`、
        // 启动器项目图标 `<img data-saki-bind="custom.project_icon">`）或静态 `<img>` / `background-image`
        let dyn_img: Option<String> = if node.tag == "img" {
            node.binding.bind.as_deref().and_then(|bp| {
                if let Some(k) = bp.strip_prefix("item.") {
                    args.item_ctx
                        .and_then(|it| it.fields.get(k))
                        .filter(|s| !s.is_empty())
                        .cloned()
                } else if let Some(k) = bp.strip_prefix("custom.") {
                    state
                        .custom
                        .get(k)
                        .filter(|s| !s.is_empty())
                        .cloned()
                } else {
                    None
                }
            })
        } else {
            None
        };
        let resolved_img = dyn_img
            .as_deref()
            .or(node.image_src.as_deref())
            .or(node.style.background_image.as_deref())
            .and_then(|rel| self.resolve_image_key_cached(rel));

        let skip_rect_toggle_chrome =
            matches!(args.eff_widget_str, Some("toggle") | Some("checkbox"))
                && node.style.border_radius <= 0.5;
        let is_full_canvas =
            !args.in_windowed_panel && ctx.clip.is_none() && is_full_canvas_rect(node.rect);
        let has_backdrop_class = is_backdrop_node(node);
        let expand_full_img = is_full_canvas
            && node.tag == "img"
            && resolved_img.is_some()
            && node.style.border_radius <= 0.5
            && eff_border_width <= 0.1;
        let expand_full_plate = is_full_canvas
            && resolved_img.is_none()
            && !is_live_stage
            && node.style.border_radius <= 0.5
            && eff_border_width <= 0.1
            && (has_backdrop_class
                || (!args.is_interactive_node && args.eff_widget_str.is_none())
                || node.binding.backdrop_blur);
        let bg_draw_rect = if expand_full_plate || expand_full_img {
            ctx.full_rect
        } else {
            rect
        };
        let emit_masked_backdrop = node.binding.backdrop_blur
            || (ctx.windowed_overlay && !args.in_windowed_panel && has_class(node, "ov-backdrop"))
            || has_class(node, "cfm-backdrop");
        let quad_border_width = if is_dashed_border { 0.0 } else { eff_border_width };
        if emit_masked_backdrop {
            let backdrop_tint = if has_class(node, "cfm-backdrop") {
                [0.0, 0.0, 0.0, (0.46 * alpha).clamp(0.0, 1.0)]
            } else {
                bg
            };
            cmds.push(UiDrawCommand::MaskedBackdrop {
                rect: bg_draw_rect,
                mask_tex: None,
                tint: backdrop_tint,
                border_color: border,
                border_width: quad_border_width,
                radius: node.style.border_radius,
                feather_top: 0.0,
                opacity: alpha.clamp(0.0, 1.0),
            });
        } else if is_sticker_bg {
            cmds.push(UiDrawCommand::Quad {
                rect: bg_draw_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [16.0 / 255.0, 22.0 / 255.0, 32.0 / 255.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: node.style.border_radius,
                texture: None,
            });
            cmds.push(UiDrawCommand::RadialGlow {
                rect: [
                    bg_draw_rect[0] - bg_draw_rect[2] * 0.15,
                    bg_draw_rect[1] - bg_draw_rect[3] * 0.15,
                    bg_draw_rect[2] * 1.3,
                    bg_draw_rect[3] * 1.3,
                ],
                color: [78.0 / 255.0, 192.0 / 255.0, 202.0 / 255.0, 0.22 * alpha],
                power: 1.8,
            });
        } else if resolved_img.is_some() && node.tag == "img" {
            if bg[3] > 0.005 {
                cmds.push(UiDrawCommand::Quad {
                    rect: bg_draw_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: bg,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: node.style.border_radius,
                    texture: None,
                });
            }
        } else if !skip_rect_toggle_chrome
            && (bg[3] > 0.005 || (quad_border_width > 0.1 && border[3] > 0.005))
        {
            cmds.push(UiDrawCommand::Quad {
                rect: bg_draw_rect,
                uv: [0.0, 0.0, 1.0, 1.0],
                color: bg,
                border_color: border,
                border_width: quad_border_width,
                radius: node.style.border_radius,
                texture: None,
            });
        }

        // `.hatch-diag`：-45deg 周期 11px、线宽 1px 裁剪斜纹暗纹（常态 0.028，hover 0.05）
        if has_class(node, "hatch-diag") && rect[2] > 2.0 && rect[3] > 2.0 {
            let hatch_hover = if is_disabled_node { 0.0 } else { eff_hover_t };
            let hatch_a = ((0.028 + 0.022 * hatch_hover) * alpha).clamp(0.0, 1.0);
            if hatch_a > 0.003 {
                cmds.push(UiDrawCommand::PushClip(rect));
                let step = 11.0 * std::f32::consts::SQRT_2;
                let max_span = rect[2] + rect[3];
                let mut d = 0.0f32;
                while d <= max_span {
                    let p0 = [rect[0] + d, rect[1]];
                    let p1 = [rect[0], rect[1] + d];
                    push_line_segment(cmds, p0, p1, 1.0, [1.0, 1.0, 1.0, hatch_a]);
                    d += step;
                }
                cmds.push(UiDrawCommand::PopClip);
            }
        }

        // `.dashed-border`：1px 虚线矩形边框（非禁用态 hover 时转实白线）
        if is_dashed_border && rect[2] > 4.0 && rect[3] > 4.0 {
            let hover_solid = if is_disabled_node { 0.0 } else { own_hover_t };
            if hover_solid > 0.85 {
                cmds.push(UiDrawCommand::Quad {
                    rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0; 4],
                    border_color: [1.0, 1.0, 1.0, (0.82 * hover_solid * alpha).clamp(0.0, 1.0)],
                    border_width: 1.0,
                    radius: 0.0,
                    texture: None,
                });
            } else {
                let dash_col = if border[3] > 0.01 {
                    border
                } else {
                    [1.0, 1.0, 1.0, 0.28 * alpha]
                };
                let dash = 6.0f32;
                let stride = 11.0f32;
                let mut x = rect[0];
                let x_end = rect[0] + rect[2];
                while x < x_end {
                    let seg_w = dash.min(x_end - x);
                    cmds.push(UiDrawCommand::Quad {
                        rect: [x.round(), rect[1].round(), seg_w, 1.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: dash_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    cmds.push(UiDrawCommand::Quad {
                        rect: [x.round(), (rect[1] + rect[3] - 1.0).round(), seg_w, 1.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: dash_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    x += stride;
                }
                let mut y = rect[1];
                let y_end = rect[1] + rect[3];
                while y < y_end {
                    let seg_h = dash.min(y_end - y);
                    cmds.push(UiDrawCommand::Quad {
                        rect: [rect[0].round(), y.round(), 1.0, seg_h],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: dash_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    cmds.push(UiDrawCommand::Quad {
                        rect: [(rect[0] + rect[2] - 1.0).round(), y.round(), 1.0, seg_h],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: dash_col,
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    y += stride;
                }
                if hover_solid > 0.02 {
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0; 4],
                        border_color: [1.0, 1.0, 1.0, (0.82 * hover_solid * alpha).clamp(0.0, 1.0)],
                        border_width: 1.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
        }

        // 单边边框渲染（上 / 右 / 下 / 左独立边线，兼容历史记录分隔线、侧边栏竖线与激活态下划线）
        let is_selected_gal_tab = is_selected && is_gal_tab_node;
        let eff_bb_width = if is_selected {
            let w = node
                .style
                .active_border_bottom_width
                .unwrap_or(node.style.border_bottom_width);
            if is_selected_gal_tab { w.max(2.0) } else { w }
        } else {
            node.style.border_bottom_width
        };
        let eff_bb_color = if is_selected {
            if let Some(c) = node.style.active_border_bottom_color {
                c
            } else if is_selected_gal_tab && node.style.border_bottom_color[3] <= 0.005 {
                node.style.active_border_color.unwrap_or(if state.is_sks_project {
                    [0.541, 0.392, 0.325, 1.0]
                } else {
                    [0.494, 0.604, 1.0, 1.0]
                })
            } else {
                node.style.border_bottom_color
            }
        } else {
            node.style.border_bottom_color
        };
        if !skip_rect_toggle_chrome && eff_border_width <= 0.0 {
            let mut emit_edge = |edge_rect: [f32; 4], edge_col: [f32; 4]| {
                let mut ec = lerp_sks_dark_color(edge_col, false, ctx.dark_sks_t);
                ec[3] *= alpha;
                cmds.push(UiDrawCommand::Quad {
                    rect: edge_rect,
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: ec,
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            };
            if node.style.border_top_width > 0.0 && node.style.border_top_color[3] > 0.005 {
                let th = node.style.border_top_width.max(1.0);
                emit_edge([rect[0], rect[1], rect[2], th], node.style.border_top_color);
            }
            if node.style.border_right_width > 0.0 && node.style.border_right_color[3] > 0.005 {
                let rw = node.style.border_right_width.max(1.0);
                emit_edge(
                    [rect[0] + rect[2] - rw, rect[1], rw, rect[3]],
                    node.style.border_right_color,
                );
            }
            if eff_bb_width > 0.0 && eff_bb_color[3] > 0.005 {
                let bh = eff_bb_width.max(1.0);
                emit_edge([rect[0], rect[1] + rect[3] - bh, rect[2], bh], eff_bb_color);
            }
            if node.style.border_left_width > 0.0 && node.style.border_left_color[3] > 0.005 {
                let lw = node.style.border_left_width.max(1.0);
                emit_edge([rect[0], rect[1], lw, rect[3]], node.style.border_left_color);
            }
        }

        if let Some(tex_key) = resolved_img {
            let draw_key_opt: Option<TextureKey> = if matches!(&tex_key, TextureKey::Named(_)) {
                if renderer.has_texture(&tex_key) {
                    Some(tex_key)
                } else {
                    None
                }
            } else if let (Some(max_dim), true) = (ctx.thumb_max_dim, node.baked_skin.is_none()) {
                match tex_key {
                    TextureKey::FilePath(path) => {
                        renderer.request_file_thumbnail_async(&path, max_dim)
                    }
                    TextureKey::Asset(rel_path) => {
                        if let Some(store) = self.asset_store.clone() {
                            renderer.request_asset_thumbnail_async(store, &rel_path, max_dim)
                        } else {
                            None
                        }
                    }
                    TextureKey::AssetThumb { path, .. } => {
                        if Path::new(&path).is_absolute() {
                            renderer.request_file_thumbnail_async(&path, max_dim)
                        } else if let Some(store) = self.asset_store.clone() {
                            renderer.request_asset_thumbnail_async(store, &path, max_dim)
                        } else {
                            None
                        }
                    }
                    TextureKey::Named(_) | TextureKey::GlyphAtlas => None,
                }
            } else {
                self.ensure_resolved_texture(&tex_key, renderer);
                Some(tex_key)
            };
            if let Some(draw_key) = draw_key_opt {
                let img_rect = if expand_full_img { ctx.full_rect } else { rect };
                let uv = if node.tag == "img" {
                    renderer
                        .texture_size(&draw_key)
                        .map(|(tw, th)| {
                            compute_cover_uv(tw as f32, th as f32, img_rect[2], img_rect[3])
                        })
                        .unwrap_or([0.0, 0.0, 1.0, 1.0])
                } else {
                    [0.0, 0.0, 1.0, 1.0]
                };
                let (img_border_color, img_border_width) = if node.tag == "img" {
                    (border, eff_border_width)
                } else {
                    ([0.0; 4], 0.0)
                };
                cmds.push(UiDrawCommand::Quad {
                    rect: img_rect,
                    uv,
                    color: [1.0, 1.0, 1.0, alpha],
                    border_color: img_border_color,
                    border_width: img_border_width,
                    radius: node.style.border_radius,
                    texture: Some(draw_key),
                });
            }
        }

        // 选中态左侧指示条（Fluent UI / 经典档案风左侧指示条）
        if own_selected {
            let bar_col = node.style.accent_bar_left.or_else(|| {
                if args.is_list_item_root {
                    args.item_ctx.and_then(|i| i.accent_color)
                } else {
                    None
                }
            });
            if let Some(bar_col) = bar_col {
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] + 2.0, rect[1] + 6.0, 3.0, (rect[3] - 12.0).max(8.0)],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [bar_col[0], bar_col[1], bar_col[2], bar_col[3] * alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 2.0,
                    texture: None,
                });
            }
        }

        // 1. `.hover-invert-fast`：100ms 线性整块反相 + 右上内角 4×4 黑点（top: 3px; right: 3px）
        if is_hover_invert_fast && !is_selected && !is_disabled_node && own_hover_t > 0.005 {
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] + rect[2] - 7.0, rect[1] + 3.0, 4.0, 4.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, (own_hover_t * alpha).clamp(0.0, 1.0)],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 2. `.hover-invert-sweep-menu`（主菜单 6 项）：150ms 方向感知扫白 + 仅内部右上 4×4 黑点（绝不画外点）
        if has_class(node, "hover-invert-sweep-menu") && !is_disabled_node && own_hover_sweep_t > 0.005 {
            if !is_selected {
                let sweep_w = (rect[2] * own_hover_sweep_t).clamp(0.0, rect[2]);
                if sweep_w > 0.5 {
                    cmds.push(UiDrawCommand::PushClip([rect[0], rect[1], sweep_w, rect[3]]));
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    cmds.push(UiDrawCommand::PopClip);
                }
            }
            if own_hover_sweep_t > 0.35 {
                let dot_a =
                    (((own_hover_sweep_t - 0.35) / 0.65).clamp(0.0, 1.0) * alpha).clamp(0.0, 1.0);
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] + rect[2] - 8.0, rect[1] + 4.0, 4.0, 4.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0, 0.0, 0.0, dot_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        // 3. `.hover-invert-sweep`（对话框底部快捷栏等）：140ms 方向感知扫白（退场线性零拖尾）+ 外部左上/右下 3×3 白点
        if has_class(node, "hover-invert-sweep") && !is_disabled_node && own_hover_sweep_t > 0.005 {
            if !is_selected {
                let sweep_w = (rect[2] * own_hover_sweep_t).clamp(0.0, rect[2]);
                if sweep_w > 0.5 {
                    cmds.push(UiDrawCommand::PushClip([rect[0], rect[1], sweep_w, rect[3]]));
                    cmds.push(UiDrawCommand::Quad {
                        rect,
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, alpha],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                    cmds.push(UiDrawCommand::PopClip);
                }
            }
            if own_hover_sweep_t > 0.35 {
                let dot_a =
                    (((own_hover_sweep_t - 0.35) / 0.65).clamp(0.0, 1.0) * alpha).clamp(0.0, 1.0);
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] - 3.0, rect[1] - 3.0, 3.0, 3.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, dot_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] + rect[2], rect[1] + rect[3], 3.0, 3.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [1.0, 1.0, 1.0, dot_a],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }

        // 4. `.hover-confirm-cta`：常驻白底黑字 + 右上 4×4 内黑点；hover 绘 1px 纯白外环 + 180ms 滑出右侧 Ok(())
        if is_hover_confirm_cta {
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] + rect[2] - 8.0, rect[1] + 4.0, 4.0, 4.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [0.0, 0.0, 0.0, alpha],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
            if own_hover_sweep_t > 0.005 {
                let ring_a = (own_hover_sweep_t * 0.88 * alpha).clamp(0.0, 1.0);
                cmds.push(UiDrawCommand::Quad {
                    rect: [rect[0] - 3.0, rect[1] - 3.0, rect[2] + 6.0, rect[3] + 6.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [0.0; 4],
                    border_color: [1.0, 1.0, 1.0, ring_a],
                    border_width: 1.0,
                    radius: 0.0,
                    texture: None,
                });
                let has_explicit_ok = node
                    .children
                    .iter()
                    .any(|c| has_class(c, "confirm-ok-tag"));
                if !has_explicit_ok {
                    let ok_a = (own_hover_sweep_t * alpha).clamp(0.0, 1.0);
                    let slide_dx = (1.0 - own_hover_sweep_t) * -10.0;
                    let ok_rect = [
                        rect[0] + rect[2] + 8.0 + slide_dx,
                        rect[1],
                        56.0,
                        rect[3],
                    ];
                    let glyphs = self.text.layout_text(
                        "Ok(())",
                        ok_rect,
                        [0.0; 4],
                        "JetBrains Mono, Consolas, Menlo, monospace",
                        11.5,
                        600,
                        16.0,
                        0.4,
                        "left",
                        [1.0, 1.0, 1.0, ok_a],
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
        }

        // 5. `.hover-br-dot`：hover 右下外延 6×6 纯白方点
        if has_class(node, "hover-br-dot") && !is_disabled_node && own_hover_t > 0.01 {
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0] + rect[2], rect[1] + rect[3], 6.0, 6.0],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, (own_hover_t * alpha).clamp(0.0, 1.0)],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 6. `.hist-row-fx`：左沿 2px 竖条从 top+14..bottom-14 在 160ms 内展开至满高纯白
        if is_hist_row_fx && rect[3] > 6.0 {
            let inset = (14.0 * (1.0 - own_hover_t)).min((rect[3] - 4.0) * 0.5).max(0.0);
            let bar_y = (rect[1] + inset).round();
            let bar_h = (rect[3] - inset * 2.0).max(4.0).round();
            let bar_a = ((0.22 + 0.78 * own_hover_t) * alpha).clamp(0.0, 1.0);
            cmds.push(UiDrawCommand::Quad {
                rect: [rect[0].round(), bar_y, 2.0, bar_h],
                uv: [0.0, 0.0, 1.0, 1.0],
                color: [1.0, 1.0, 1.0, bar_a],
                border_color: [0.0; 4],
                border_width: 0.0,
                radius: 0.0,
                texture: None,
            });
        }

        // 悬停/选中底部展开细线（对齐 `.quick-action:hover::after`：`scaleX(0.42 -> 1.0)`）
        if let Some(ul_col) = node.style.hover_underline {
            let ul_t = if own_selected { 1.0 } else { own_hover_t };
            if ul_t > 0.02 {
                let frac = 0.42 + 0.58 * ul_t;
                let uw = rect[2] * frac;
                let ux = rect[0] + (rect[2] - uw) * 0.5;
                let uy = rect[1] + rect[3] - 2.0;
                cmds.push(UiDrawCommand::Quad {
                    rect: [ux, uy, uw, 1.0],
                    uv: [0.0, 0.0, 1.0, 1.0],
                    color: [ul_col[0], ul_col[1], ul_col[2], ul_col[3] * 0.90 * ul_t * alpha],
                    border_color: [0.0; 4],
                    border_width: 0.0,
                    radius: 0.0,
                    texture: None,
                });
            }
        }
    }
}
