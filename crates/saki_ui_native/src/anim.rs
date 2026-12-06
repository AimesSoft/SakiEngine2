pub(crate) fn ease_out_cubic(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u
}

pub(crate) fn ease_out_quart(t: f32) -> f32 {
    let u = 1.0 - t.clamp(0.0, 1.0);
    1.0 - u * u * u * u
}

pub(crate) fn ease_in_out(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c < 0.5 {
        2.0 * c * c
    } else {
        1.0 - (-2.0 * c + 2.0).powi(2) * 0.5
    }
}

pub(crate) fn ease_in_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c < 0.5 {
        4.0 * c * c * c
    } else {
        1.0 - (-2.0 * c + 2.0).powi(3) * 0.5
    }
}

pub(crate) fn ease_out_back(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    let c1 = 1.70158_f32;
    let c3 = c1 + 1.0;
    1.0 + c3 * (c - 1.0).powi(3) + c1 * (c - 1.0).powi(2)
}

pub(crate) fn ease_out_expo(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c >= 1.0 {
        1.0
    } else {
        1.0 - 2.0_f32.powf(-10.0 * c)
    }
}

pub(crate) fn ease_out_expo_soft(t: f32) -> f32 {
    // 逼近原版 cubic-bezier(0.16, 0.82, 0.28, 1) 的顺滑减速曲线
    let c = t.clamp(0.0, 1.0);
    1.0 - (1.0 - c).powf(3.6)
}

/// 内置编排进场与呼吸动效预设。
/// 返回 `(dx, dy, scale, alpha)`。
pub(crate) fn eval_builtin_anim(
    anim: Option<&str>,
    elapsed: f32,
    clock: f32,
    stagger_index: usize,
) -> (f32, f32, f32, f32) {
    let Some(anim) = anim else {
        return (0.0, 0.0, 1.0, 1.0);
    };
    let mut dx = 0.0f32;
    let mut dy = 0.0f32;
    let mut scale = 1.0f32;
    let mut alpha = 1.0f32;

    for tok in anim.split_whitespace() {
        match tok {
            "fade-in" => {
                let e = ease_out_cubic((elapsed / 0.34).clamp(0.0, 1.0));
                alpha *= e;
            }
            "slide-up" => {
                let e = ease_out_expo_soft((elapsed / 0.42).clamp(0.0, 1.0));
                dy += (1.0 - e) * 20.0;
                alpha *= e;
            }
            "slide-down" => {
                let e = ease_out_cubic((elapsed / 0.42).clamp(0.0, 1.0));
                dy -= (1.0 - e) * 16.0;
                alpha *= e;
            }
            "slide-left" => {
                let e = ease_out_cubic((elapsed / 0.40).clamp(0.0, 1.0));
                dx += (1.0 - e) * 20.0;
                alpha *= e;
            }
            "scale-pop" => {
                let e = ease_out_cubic((elapsed / 0.36).clamp(0.0, 1.0));
                scale *= 0.96 + 0.04 * e;
                alpha *= e;
            }
            // 原版 settings-panel-enter：720ms，scale 1.025 -> 1.0，0..42% 快速显影
            "panel-enter" => {
                let t = (elapsed / 0.72).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                scale *= 1.0 + (1.0 - e) * 0.025;
                alpha *= ease_out_cubic((elapsed / 0.30).clamp(0.0, 1.0));
            }
            // 原版 settings-header-enter：560ms，delay 80ms，translateY(-14px -> 0)
            "header-enter" => {
                let t = ((elapsed - 0.08) / 0.56).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy -= (1.0 - e) * 14.0;
                alpha *= e;
            }
            // 原版 settings-index-enter：700ms，delay 120ms，translate(-28px, 16px) -> 0
            "index-enter" => {
                let t = ((elapsed - 0.12) / 0.70).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dx -= (1.0 - e) * 28.0;
                dy += (1.0 - e) * 16.0;
                scale *= 0.985 + 0.015 * e;
                alpha *= e;
            }
            // 原版 settings-stage-enter / save-load-stage-enter：760ms，delay 170ms，translateY(24px -> 0)
            "stage-enter" => {
                let t = ((elapsed - 0.17) / 0.76).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 24.0;
                scale *= 0.985 + 0.015 * e;
                alpha *= e;
            }
            // 原版 settings-dossier-enter：720ms，delay 220ms，translate(26px, 28px) -> 0
            "dossier-enter" => {
                let t = ((elapsed - 0.22) / 0.72).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dx += (1.0 - e) * 26.0;
                dy += (1.0 - e) * 28.0;
                scale *= 0.985 + 0.015 * e;
                alpha *= e;
            }
            // 原版 settings-film-strip-enter / save-load-page-strip-enter：620ms，delay 160ms，translateY(18px -> 0)
            "film-strip-enter" => {
                let t = ((elapsed - 0.16) / 0.62).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 18.0;
                alpha *= e;
            }
            // 原版 dialogue-panel：620ms cubic-bezier(0.16, 0.82, 0.28, 1)，translateY(32px -> 0)
            "dialogue-enter" => {
                let t = (elapsed / 0.62).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 32.0;
                scale *= 0.992 + 0.008 * e;
                alpha *= ease_out_cubic((elapsed / 0.34).clamp(0.0, 1.0));
            }
            // choice-card-enter：560ms，translateY(24px -> 0)
            "choice-card-enter" => {
                let t = (elapsed / 0.56).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 24.0;
                scale *= 0.985 + 0.015 * e;
                alpha *= e;
            }
            // choice-item-enter：430ms，delay = 160ms + idx*65ms，translateX(22px -> 0)
            "choice-item-enter" => {
                let delay = 0.16 + (stagger_index.min(8) as f32) * 0.065;
                let t = ((elapsed - delay) / 0.43).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dx += (1.0 - e) * 22.0;
                alpha *= e;
            }
            // 原版 popup-card-enter：520ms，translateY(22px -> 0)
            "modal-enter" => {
                let t = (elapsed / 0.52).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 22.0;
                scale *= 0.982 + 0.018 * e;
                alpha *= e;
            }
            // 原版 settings-item-enter / save-slot-enter / history-entry-enter：错峰 45ms/项，520ms
            "item-stagger" | "stagger" => {
                let delay = 0.14 + (stagger_index.min(7) as f32) * 0.045;
                let t = ((elapsed - delay) / 0.52).clamp(0.0, 1.0);
                let e = ease_out_expo_soft(t);
                dy += (1.0 - e) * 14.0;
                scale *= 0.985 + 0.015 * e;
                alpha *= e;
            }
            // 原版 dialogue-cue：柔和呼吸上下浮动
            "cue-bob" => {
                let s = (clock * 3.2).sin() * 0.5 + 0.5;
                dy += -2.0 + 5.0 * s;
                alpha *= 0.25 + 0.75 * s;
            }
            "float" => dy += (clock * 1.4).sin() * 4.0,
            "pulse" => alpha *= 0.82 + 0.18 * (clock * 2.2).sin(),
            _ => {}
        }
    }
    (dx, dy, scale, alpha)
}

pub(crate) fn sample_dialogue_shake(progress: f32) -> [f32; 2] {
    const FRAMES: &[(f32, f32, f32)] = &[
        (0.00, 0.0, 0.0),
        (0.12, -11.0, 0.0),
        (0.26, 10.0, -2.0),
        (0.40, -8.0, 2.0),
        (0.55, 7.0, -1.0),
        (0.70, -5.0, 1.0),
        (0.84, 4.0, 0.0),
        (0.94, -2.0, 0.0),
        (1.00, 0.0, 0.0),
    ];
    let p = progress.clamp(0.0, 1.0);
    for i in 1..FRAMES.len() {
        if p <= FRAMES[i].0 {
            let a = FRAMES[i - 1];
            let b = FRAMES[i];
            let t = ((p - a.0) / (b.0 - a.0).max(0.001)).clamp(0.0, 1.0);
            return [a.1 + (b.1 - a.1) * t, a.2 + (b.2 - a.2) * t];
        }
    }
    [0.0, 0.0]
}
