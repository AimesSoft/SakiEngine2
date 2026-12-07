//! 原生 GPU 粒子发射器（微尘 dust / 星光 stars / 雪 snow / 雨 rain / 火星 embers / 萤火虫 fireflies / 纯白微方块 squares）。

use saki_renderer::{ParticleInstance, UiDrawCommand};

const FIREFLY_COUNT: usize = 8;
const FIREFLY_MIN_RADIUS: f32 = 1.0;
const FIREFLY_MAX_RADIUS: f32 = 3.5;
const FIREFLY_MIN_SPEED: f32 = 0.08;
const FIREFLY_MAX_SPEED: f32 = 0.15;

#[derive(Debug, Clone)]
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    size: f32,
    phase: f32,
    alpha: f32,
    speed: f32,
    direction: f32,
}

pub struct ParticleSystem {
    preset: String,
    particles: Vec<Particle>,
    time: f32,
}

impl ParticleSystem {
    pub fn new(preset: &str) -> Self {
        let count = match preset {
            "rain" => 72,
            "snow" => 52,
            "stars" => 44,
            "embers" => 36,
            "fireflies" => FIREFLY_COUNT,
            "squares" => 44,
            _ => 38, // dust（默认柔和微尘）
        };
        let mut particles = Vec::with_capacity(count);
        for i in 0..count {
            let f = i as f32;
            if preset == "fireflies" {
                // 1:1 复刻 Flutter `firefly_animation.dart`：
                // fireflyCount = 8, minRadius = 1.0, maxRadius = 3.5, minSpeed = 0.08, maxSpeed = 0.15
                let fi = (i + 1) as f32;
                let h1 = ((fi * 12.9898 + 1.37).sin() * 43758.5453).fract().abs();
                let h2 = ((fi * 78.233 + 2.71).sin() * 23421.631).fract().abs();
                let h3 = ((fi * 39.425 + 4.19).sin() * 19283.41).fract().abs();
                let h4 = ((fi * 93.989 + 0.63).sin() * 31415.927).fract().abs();
                let h5 = ((fi * 51.173 + 5.83).sin() * 27182.818).fract().abs();

                let span = FIREFLY_MAX_RADIUS - FIREFLY_MIN_RADIUS;
                let radius = if h3 < 0.3 {
                    // 30% 小萤火虫
                    FIREFLY_MIN_RADIUS + span * 0.2
                } else if h3 < 0.7 {
                    // 40% 中等萤火虫
                    FIREFLY_MIN_RADIUS + span * 0.5
                } else {
                    // 30% 大萤火虫
                    FIREFLY_MIN_RADIUS + span * (0.7 + h5 * 0.3)
                };
                let speed = FIREFLY_MIN_SPEED + h5 * (FIREFLY_MAX_SPEED - FIREFLY_MIN_SPEED);
                let direction = h4 * std::f32::consts::TAU;
                let alpha = 0.4 + h3 * 0.6;
                let phase = ((h1 + h2) * 0.5) * std::f32::consts::TAU;
                // 横向分带 + 纵向分散，保证初始 8 颗全屏均匀分布不扎堆
                let x = ((f + 0.15 + h1 * 0.70) / FIREFLY_COUNT as f32) * 1280.0;
                let y = (0.08 + h2 * 0.84) * 720.0;

                particles.push(Particle {
                    x,
                    y,
                    vx: 0.0,
                    vy: 0.0,
                    size: radius,
                    phase,
                    alpha,
                    speed,
                    direction,
                });
                continue;
            }

            let h1 = ((f * 12.9898).sin() * 43758.5453).fract().abs();
            let h2 = ((f * 78.233).sin() * 23421.631).fract().abs();
            let h3 = ((f * 39.425).sin() * 19283.41).fract().abs();
            let (vx, vy, size, alpha) = match preset {
                "rain" => (-35.0, 420.0 + h3 * 160.0, 2.2, 0.35 + h3 * 0.25),
                "snow" => (-12.0 + h1 * 24.0, 26.0 + h3 * 28.0, 3.0 + h3 * 3.5, 0.55 + h3 * 0.35),
                "stars" => (0.0, 0.0, 2.0 + h3 * 3.0, 0.3 + h3 * 0.6),
                "embers" => (-8.0 + h1 * 16.0, -(22.0 + h3 * 35.0), 2.5 + h3 * 3.0, 0.5 + h3 * 0.4),
                "squares" => {
                    let (mut sx, mut sy) = (h1 * 1280.0, 90.0 + h2 * 520.0);
                    // 严格避开右上月亮区（x > 760 && y < 370）：确定性重采样直到安全区
                    let mut attempt = 1.0f32;
                    while sx > 760.0 && sy < 370.0 && attempt < 16.0 {
                        let rh1 = ((f * 12.9898 + attempt * 17.31).sin() * 43758.5453)
                            .fract()
                            .abs();
                        let rh2 = ((f * 78.233 + attempt * 29.17).sin() * 23421.631)
                            .fract()
                            .abs();
                        sx = rh1 * 1280.0;
                        sy = 90.0 + rh2 * 520.0;
                        attempt += 1.0;
                    }
                    if sx > 760.0 && sy < 370.0 {
                        sx = (sx - 760.0) * 1.4;
                    }
                    let sq_size = if i % 9 == 0 {
                        // 水平 dash 短线（width 12..34px, height 1px）
                        (12.0 + h3 * 22.0).round()
                    } else if i % 5 == 0 {
                        // 空心方框（5..6px）
                        if h3 > 0.5 { 6.0 } else { 5.0 }
                    } else if h3 > 0.65 {
                        4.0
                    } else if h3 > 0.25 {
                        3.0
                    } else {
                        2.0
                    };
                    let sq_alpha = 0.14 + h3 * 0.40; // 0.14..0.54
                    particles.push(Particle {
                        x: sx,
                        y: sy,
                        vx: 0.0,
                        vy: -(6.0 + h3 * 12.0),
                        size: sq_size,
                        phase: h3 * std::f32::consts::TAU,
                        alpha: sq_alpha,
                        speed: 0.0,
                        direction: 0.0,
                    });
                    continue;
                }
                _ => (-5.0 + h1 * 10.0, -(6.0 + h3 * 14.0), 2.2 + h3 * 2.8, 0.22 + h3 * 0.35),
            };
            particles.push(Particle {
                x: h1 * 1280.0,
                y: h2 * 720.0,
                vx,
                vy,
                size,
                phase: h3 * std::f32::consts::TAU,
                alpha,
                speed: 0.0,
                direction: 0.0,
            });
        }
        Self {
            preset: preset.to_string(),
            particles,
            time: 0.0,
        }
    }

    pub fn preset(&self) -> &str {
        &self.preset
    }

    pub fn tick(&mut self, dt: f32) {
        self.time += dt;
        if self.preset == "fireflies" {
            // 以 60fps 为基准换算到帧率无关 dt，1:1 复刻原版慢漂移与呼吸频率
            let clamped_dt = dt.clamp(0.0, 0.1);
            let frame_step = clamped_dt * 60.0;
            for (idx, p) in self.particles.iter_mut().enumerate() {
                let seed = (idx + 1) as f32;
                let turn = (self.time * 0.31 + seed * 2.17).sin() * 0.12
                    + (self.time * 0.13 + seed * 4.03).cos() * 0.08;
                p.direction += turn * clamped_dt;

                p.x += p.direction.cos() * p.speed * 0.005 * frame_step * 1280.0;
                p.y += p.direction.sin() * p.speed * 0.005 * frame_step * 720.0;

                if p.x < -36.0 {
                    p.x += 1352.0;
                } else if p.x > 1316.0 {
                    p.x -= 1352.0;
                }
                if p.y < -36.0 {
                    p.y += 792.0;
                } else if p.y > 756.0 {
                    p.y -= 792.0;
                }

                p.phase += 0.03 * frame_step;
            }
            return;
        }

        if self.preset == "squares" {
            for p in &mut self.particles {
                p.x += (self.time * 0.55 + p.phase).sin() * 2.5 * dt;
                p.y += p.vy * dt;
                if p.x < 4.0 {
                    p.x += 1272.0;
                } else if p.x > 1276.0 {
                    p.x -= 1272.0;
                }
                // 限制垂直带 y ∈ [90.0, 610.0]
                if p.y < 90.0 {
                    p.y += 520.0;
                } else if p.y > 610.0 {
                    p.y -= 520.0;
                }
                // 若漂入右上月亮区（x > 760 && y < 370），安全折返到左侧区域
                if p.x > 760.0 && p.y < 370.0 {
                    p.x = (p.x - 760.0).clamp(16.0, 740.0);
                }
            }
            return;
        }

        for p in &mut self.particles {
            p.x += p.vx * dt + (self.time * 0.7 + p.phase).sin() * 4.0 * dt;
            p.y += p.vy * dt;
            if p.x < -10.0 {
                p.x += 1300.0;
            } else if p.x > 1290.0 {
                p.x -= 1300.0;
            }
            if p.y < -10.0 {
                p.y += 740.0;
            } else if p.y > 730.0 {
                p.y -= 740.0;
            }
        }
    }

    pub fn emit(&self) -> Vec<ParticleInstance> {
        if self.preset == "fireflies" {
            return self
                .particles
                .iter()
                .map(|p| {
                    let cur_alpha = p.alpha * (0.2 + 0.8 * p.phase.sin().abs());
                    ParticleInstance {
                        x: p.x,
                        y: p.y,
                        size: p.size * 2.0,
                        color: [1.0, 1.0, 0.98, (cur_alpha * 0.95).clamp(0.0, 1.0)],
                    }
                })
                .collect();
        }

        let base_rgb = match self.preset.as_str() {
            "stars" => [0.88, 0.80, 1.0],
            "snow" => [0.95, 0.97, 1.0],
            "rain" => [0.70, 0.82, 0.95],
            "embers" => [1.0, 0.65, 0.32],
            "squares" => [1.0, 1.0, 1.0],
            _ => [0.86, 0.78, 0.98], // 默认淡紫微光微尘
        };
        self.particles
            .iter()
            .map(|p| {
                let twinkle = 0.55 + 0.45 * (self.time * 1.4 + p.phase).sin();
                ParticleInstance {
                    x: p.x,
                    y: p.y,
                    size: p.size,
                    color: [base_rgb[0], base_rgb[1], base_rgb[2], p.alpha * twinkle],
                }
            })
            .collect()
    }

    /// 输出完整的 UI 绘制指令列表：
    /// - `fireflies`：每颗 1 个柔和暖白 `RadialGlow` 外晕（直径 `r * (3.0 + r * 0.8) * 2.5`）+ 1 个中心高亮小圆点；
    /// - 其余预设：沿用 `UiDrawCommand::Particles`。
    pub fn emit_draw_commands(&self, cmds: &mut Vec<UiDrawCommand>) {
        if self.preset == "fireflies" {
            for p in &self.particles {
                let cur_alpha = p.alpha * (0.2 + 0.8 * p.phase.sin().abs());
                let r = p.size;
                let halo_size = r * (3.0 + r * 0.8) * 2.5;
                cmds.push(UiDrawCommand::RadialGlow {
                    rect: [
                        p.x - halo_size * 0.5,
                        p.y - halo_size * 0.5,
                        halo_size,
                        halo_size,
                    ],
                    color: [1.0, 0.99, 0.94, (cur_alpha * 0.78).clamp(0.0, 1.0)],
                    power: 1.65,
                });
            }
            let cores = self.emit();
            if !cores.is_empty() {
                cmds.push(UiDrawCommand::Particles { instances: cores });
            }
        } else if self.preset == "squares" {
            for (idx, p) in self.particles.iter().enumerate() {
                // 双重保险：严格避开右上月亮区与垂直带外区域（绝不穿透底栏菜单区）
                if (p.x > 760.0 && p.y < 370.0) || p.y < 90.0 || p.y > 610.0 {
                    continue;
                }
                // 顶部 70px（90..160）与底部 60px（550..610）平滑淡出
                let top_fade = ((p.y - 90.0) / 70.0).clamp(0.0, 1.0);
                let bot_fade = ((610.0 - p.y) / 60.0).clamp(0.0, 1.0);
                let edge_fade = top_fade.min(bot_fade);
                let twinkle = 0.66 + 0.34 * (self.time * 1.15 + p.phase).sin();
                let a = (p.alpha * twinkle * edge_fade).clamp(0.0, 0.54);
                if a <= 0.015 {
                    continue;
                }
                let rx = p.x.round();
                let ry = p.y.round();
                if idx % 9 == 0 {
                    // 水平 dash 短线（width 12..34px, height 1px）
                    let w = p.size.clamp(12.0, 34.0);
                    cmds.push(UiDrawCommand::Quad {
                        rect: [rx, ry, w, 1.0],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, a],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                } else if idx % 5 == 0 {
                    // 空心方框（5..6px）
                    cmds.push(UiDrawCommand::Quad {
                        rect: [rx, ry, p.size, p.size],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [0.0, 0.0, 0.0, 0.0],
                        border_color: [1.0, 1.0, 1.0, a],
                        border_width: 1.0,
                        radius: 0.0,
                        texture: None,
                    });
                } else {
                    // 实心微方块（2..4px）
                    cmds.push(UiDrawCommand::Quad {
                        rect: [rx, ry, p.size, p.size],
                        uv: [0.0, 0.0, 1.0, 1.0],
                        color: [1.0, 1.0, 1.0, a],
                        border_color: [0.0; 4],
                        border_width: 0.0,
                        radius: 0.0,
                        texture: None,
                    });
                }
            }
        } else {
            let instances = self.emit();
            if !instances.is_empty() {
                cmds.push(UiDrawCommand::Particles { instances });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fireflies_preset_matches_original_parameters_and_emits_halo_plus_core() {
        let mut ps = ParticleSystem::new("fireflies");
        assert_eq!(ps.preset(), "fireflies");
        assert_eq!(ps.particles.len(), 8);

        for p in &ps.particles {
            assert!((1.0..=3.5).contains(&p.size), "radius out of range: {}", p.size);
            assert!((0.08..=0.15).contains(&p.speed), "speed out of range: {}", p.speed);
            assert!((0.4..=1.0).contains(&p.alpha), "alpha out of range: {}", p.alpha);
        }

        let phase0 = ps.particles[0].phase;
        let pos0 = (ps.particles[0].x, ps.particles[0].y);
        ps.tick(1.0 / 60.0);
        assert!((ps.particles[0].phase - (phase0 + 0.03)).abs() < 1e-4);
        assert_ne!((ps.particles[0].x, ps.particles[0].y), pos0);

        let mut cmds = Vec::new();
        ps.emit_draw_commands(&mut cmds);
        let glow_count = cmds
            .iter()
            .filter(|c| matches!(c, UiDrawCommand::RadialGlow { .. }))
            .count();
        assert_eq!(glow_count, 8);

        let core_count: usize = cmds
            .iter()
            .filter_map(|c| match c {
                UiDrawCommand::Particles { instances } => Some(instances.len()),
                _ => None,
            })
            .sum();
        assert_eq!(core_count, 8);
    }

    #[test]
    fn squares_preset_avoids_moon_zone_stays_in_vertical_band_and_emits_dashes() {
        let mut ps = ParticleSystem::new("squares");
        assert_eq!(ps.preset(), "squares");

        for step in 0..30 {
            if step > 0 {
                ps.tick(0.25);
            }
            let mut cmds = Vec::new();
            ps.emit_draw_commands(&mut cmds);
            assert!(!cmds.is_empty(), "squares 预设应发射可见微粒指令");
            let mut dash_cnt = 0usize;
            let mut hollow_cnt = 0usize;
            for cmd in &cmds {
                if let UiDrawCommand::Quad {
                    rect,
                    color,
                    border_width,
                    ..
                } = cmd
                {
                    assert!(
                        !(rect[0] > 760.0 && rect[1] < 370.0),
                        "squares 粒子严禁落入右上月亮禁区: rect={rect:?}"
                    );
                    assert!(
                        rect[1] >= 90.0 && rect[1] <= 610.0,
                        "squares 粒子严禁越出垂直安全带 [90, 610]: rect={rect:?}"
                    );
                    assert!(
                        color[3] <= 0.55,
                        "squares 粒子透明度上限应为 0.54: a={}",
                        color[3]
                    );
                    if (rect[3] - 1.0).abs() < 0.01 && rect[2] >= 12.0 && rect[2] <= 34.0 {
                        dash_cnt += 1;
                    }
                    if *border_width > 0.5 {
                        hollow_cnt += 1;
                    }
                }
            }
            if step == 0 {
                assert!(dash_cnt >= 1, "squares 应包含水平 dash 短线，实际={dash_cnt}");
                assert!(hollow_cnt >= 1, "squares 应包含空心方框，实际={hollow_cnt}");
            }
        }
    }
}
