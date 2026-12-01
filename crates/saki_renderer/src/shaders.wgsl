// 统一纯安全 WGSL 着色器集（严格遵守 OpenGL / WebGL2 兼容子集：16 字节对齐 Uniform，无 push_constants）。

struct ScreenUniform {
    transform: vec4<f32>, // (scale_x/target_w, scale_y/target_h, off_x/target_w, off_y/target_h)
};

@group(0) @binding(0)
var<uniform> u_screen: ScreenUniform;

// ==================== 1. 通用纹理 / 圆角矩形 / 色彩矩阵 / 字形着色器 ====================

struct QuadUniform {
    rect: vec4<f32>,         // x, y, w, h (虚拟像素)
    uv_rect: vec4<f32>,      // u0, v0, u1, v1
    color: vec4<f32>,        // tint rgba
    border_color: vec4<f32>, // 边框颜色
    // params.x = corner_radius, params.y = border_width, params.z = mode (0=solid/tex, 1=glyph_alpha, 2=blur_backdrop, 3=state_blend)
    // params.w = extra (char_blur 或 state_blend_t)
    params: vec4<f32>,
    // color_adj: x=brightness, y=contrast, z=saturation, w=has_texture (0/1)
    color_adj: vec4<f32>,
};

@group(1) @binding(0)
var<uniform> u_quad: QuadUniform;
@group(1) @binding(1)
var t_primary: texture_2d<f32>;
@group(1) @binding(2)
var t_secondary: texture_2d<f32>;
@group(1) @binding(3)
var s_linear: sampler;

struct QuadOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_px: vec2<f32>,
    @location(2) screen_uv: vec2<f32>,
};

fn quad_vertex_px(rect: vec4<f32>, params: vec4<f32>, local: vec2<f32>) -> vec2<f32> {
    if (i32(params.z + 0.5) == 0 && abs(params.w) > 0.0001) {
        let half = rect.zw * 0.5;
        let angle = params.w;
        let rel = local - half;
        let cs = cos(angle);
        let sn = sin(angle);
        let rotated = half + vec2<f32>(rel.x * cs - rel.y * sn, rel.x * sn + rel.y * cs);
        return rect.xy + rotated;
    }
    return rect.xy + local;
}

@vertex
fn vs_quad(@builtin(vertex_index) vid: u32) -> QuadOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0)
    );
    let c = corners[vid];
    let local = c * u_quad.rect.zw;
    let px = quad_vertex_px(u_quad.rect, u_quad.params, local);
    let uv_x = px.x * u_screen.transform.x + u_screen.transform.z;
    let uv_y = px.y * u_screen.transform.y + u_screen.transform.w;
    let ndc_x = uv_x * 2.0 - 1.0;
    let ndc_y = 1.0 - uv_y * 2.0;

    var out: QuadOut;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = mix(u_quad.uv_rect.xy, u_quad.uv_rect.zw, c);
    out.local_px = local;
    out.screen_uv = vec2<f32>(uv_x, uv_y);
    return out;
}

fn sd_rounded_box(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    let q = abs(p) - half_size + vec2<f32>(r, r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0, 0.0))) - r;
}

fn apply_color_matrix(rgb_in: vec3<f32>, adj: vec4<f32>) -> vec3<f32> {
    var rgb = rgb_in + vec3<f32>(adj.x);
    rgb = (rgb - vec3<f32>(0.5)) * adj.y + vec3<f32>(0.5);
    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = mix(vec3<f32>(luma), rgb, adj.z);
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_quad(in: QuadOut) -> @location(0) vec4<f32> {
    // 严格遵守 WebGPU WGSL 一致性分析：在所有分支前计算显式导数，使用 textureSampleGrad 兼顾完整 Mipmap 与跨后端 100% 合规
    let uv_dx = dpdx(in.uv);
    let uv_dy = dpdy(in.uv);
    let suv_dx = dpdx(in.screen_uv);
    let suv_dy = dpdy(in.screen_uv);

    let mode = i32(u_quad.params.z + 0.5);
    let radius = u_quad.params.x;
    let border_w = u_quad.params.y;
    let extra = u_quad.params.w;

    let col = u_quad.color;
    var out_col = vec4<f32>(0.0);

    if (mode == 0) {
        // 普通纹理或纯色圆角矩形（全部纹理与渲染目标统一采用预乘 Alpha，彻底消除双线性缩放/移动时的透明边缘分割线）
        if (u_quad.color_adj.w > 0.5) {
            let tex = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy);
            let has_cm = abs(u_quad.color_adj.x) > 0.0001
                || abs(u_quad.color_adj.y - 1.0) > 0.0001
                || abs(u_quad.color_adj.z - 1.0) > 0.0001;
            var tex_pm_rgb = tex.rgb;
            if (has_cm && tex.a > 0.0001) {
                let straight = clamp(tex.rgb / tex.a, vec3<f32>(0.0), vec3<f32>(1.0));
                tex_pm_rgb = apply_color_matrix(straight, u_quad.color_adj) * tex.a;
            }
            out_col = vec4<f32>(tex_pm_rgb * col.rgb * col.a, tex.a * col.a);
        } else {
            out_col = vec4<f32>(col.rgb * col.a, col.a);
        }
    } else if (mode == 1) {
        // 字形图集（1:1 物理像素对齐采样 + char-blur 模糊显现 + sRGB 笔画对比度补偿）
        var cov = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy).a;
        if (extra > 0.01) {
            let off = vec2<f32>(extra * 0.0014, extra * 0.0014);
            cov = (
                cov * 0.4 +
                textureSampleGrad(t_primary, s_linear, in.uv + vec2<f32>(off.x, 0.0), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_primary, s_linear, in.uv - vec2<f32>(off.x, 0.0), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_primary, s_linear, in.uv + vec2<f32>(0.0, off.y), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_primary, s_linear, in.uv - vec2<f32>(0.0, off.y), uv_dx, uv_dy).a * 0.15
            );
        } else {
            // 非 sRGB Surface 上白字黑底做 CoreText 级伽马提亮，避免细笔画发虚发灰
            let luma = dot(col.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            if (luma > 0.45 && cov > 0.001) {
                cov = pow(cov, 0.78);
            }
        }
        let a = col.a * cov;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 2) {
        // MaskedBackdrop：采样 Kawase 模糊背景 RT + 可选遮罩纹理 + 半透明色调叠加
        let bg = textureSampleGrad(t_primary, s_linear, in.screen_uv, suv_dx, suv_dy);
        var mask_a = 1.0;
        if (u_quad.color_adj.w > 0.5) {
            mask_a = textureSampleGrad(t_secondary, s_linear, in.uv, uv_dx, uv_dy).a;
        }
        let mixed_rgb = mix(bg.rgb, col.rgb, col.a);
        out_col = vec4<f32>(mixed_rgb * mask_a, mask_a);
    } else if (mode == 3) {
        // StateBlend：预乘纹理间线性混合天然保持预乘 Alpha，交叉淡入淡出无暗边
        let a = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy);
        let b = textureSampleGrad(t_secondary, s_linear, in.uv, uv_dx, uv_dy);
        let m = mix(a, b, clamp(extra, 0.0, 1.0));
        out_col = vec4<f32>(m.rgb * col.rgb * col.a, m.a * col.a);
    } else if (mode == 4) {
        // RadialGlow：平滑径向光斑（用于鼠标追随柔光 .settings-hover-light、按钮外发光、星形滑块光晕）
        let d = length((in.uv - vec2<f32>(0.5, 0.5)) * 2.0);
        let p = max(extra, 1.0);
        let falloff = pow(clamp(1.0 - d, 0.0, 1.0), p);
        let a = col.a * falloff;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 5) {
        // VerticalGradient：从 color (v=0) 线性渐变到 border_color (v=1)，用于羽化眯眼、服饰条暗角等
        let t = clamp(in.uv.y, 0.0, 1.0);
        let g = mix(col, u_quad.border_color, t);
        out_col = vec4<f32>(g.rgb * g.a, g.a);
    } else if (mode == 6) {
        // VignetteFlash：中心透明、边缘呈 color 的椭圆暗角闪光（用于 body_jolt 深红暗角闪光）
        let p = (in.uv - vec2<f32>(0.5, 0.5)) * 2.0;
        let d = length(p);
        let edge = smoothstep(0.45, 1.35, d);
        let a = col.a * edge;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 7) {
        // TextureBlur：多采样径向高斯模糊（params.w = 模糊半径占 UV 比例；用于鉴赏立绘背景模糊 0-100% 与服饰特写条模糊背景）
        let r = clamp(extra, 0.0, 0.09);
        var acc = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy) * 0.16;
        if (r > 0.0005) {
            let r1 = r * 0.55;
            let r2 = r;
            let d1 = r1 * 0.7071;
            let d2 = r2 * 0.7071;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(r1, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv - vec2<f32>(r1, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(0.0, r1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv - vec2<f32>(0.0, r1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(d1, d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(-d1, d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(d1, -d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(-d1, -d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(r2, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv - vec2<f32>(r2, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(0.0, r2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv - vec2<f32>(0.0, r2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(d2, d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(-d2, d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(d2, -d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_primary, s_linear, clamp(in.uv + vec2<f32>(-d2, -d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
        } else {
            acc = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy);
        }
        let has_cm = abs(u_quad.color_adj.x) > 0.0001
            || abs(u_quad.color_adj.y - 1.0) > 0.0001
            || abs(u_quad.color_adj.z - 1.0) > 0.0001;
        var tex_pm_rgb = acc.rgb;
        if (has_cm && acc.a > 0.0001) {
            let straight = clamp(acc.rgb / acc.a, vec3<f32>(0.0), vec3<f32>(1.0));
            tex_pm_rgb = apply_color_matrix(straight, u_quad.color_adj) * acc.a;
        }
        out_col = vec4<f32>(tex_pm_rgb * col.rgb * col.a, acc.a * col.a);
    } else if (mode == 8) {
        // Wipe：SKS 旋转扇形擦除遮罩（extra = progress 0..1；0..0.5 顺时针盖满黑幕，0.5..1.0 顺时针揭开）
        let p = clamp(extra, 0.0, 1.0);
        let d = in.uv - vec2<f32>(0.5, 0.5);
        var ang = atan2(d.y, d.x) + 1.5707963;
        if (ang < 0.0) {
            ang = ang + 6.2831853;
        }
        let norm_ang = ang / 6.2831853;
        var mask = 0.0;
        if (p < 0.5) {
            let sweep = p * 2.0;
            mask = 1.0 - smoothstep(sweep - 0.015, sweep + 0.015, norm_ang);
        } else {
            let sweep = (p - 0.5) * 2.0;
            mask = smoothstep(sweep - 0.015, sweep + 0.015, norm_ang);
        }
        let a = col.a * clamp(mask, 0.0, 1.0);
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 9) {
        // Pixel：SKS 像素化马赛克过渡（t_primary = 旧场景, t_secondary = 新场景, extra = progress 0..1）
        let p = clamp(extra, 0.0, 1.0);
        let tri = 1.0 - abs(p * 2.0 - 1.0);
        let blocks = mix(160.0, 18.0, tri * tri);
        let grid = vec2<f32>(blocks, max(blocks * 0.5625, 10.0));
        let q_uv = (floor(in.uv * grid) + vec2<f32>(0.5, 0.5)) / grid;
        let tex_a = textureSampleGrad(t_primary, s_linear, clamp(q_uv, vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy);
        let tex_b = textureSampleGrad(t_secondary, s_linear, clamp(q_uv, vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy);
        let mix_t = smoothstep(0.42, 0.58, p);
        let m = mix(tex_a, tex_b, mix_t);
        out_col = vec4<f32>(m.rgb * col.rgb * col.a, m.a * col.a);
    } else if (mode == 10) {
        // SnowMosaic：SKS CRT 无信号雪花马赛克 + 扫描线滤镜（extra = intensity, border_color.x = time_phase）
        let intensity = clamp(extra, 0.0, 1.0);
        let phase = floor(u_quad.border_color.x * 24.0);
        let cell = floor(in.uv * vec2<f32>(160.0, 90.0));
        let h = fract(sin(dot(cell + vec2<f32>(phase * 13.1, phase * 7.7), vec2<f32>(127.1, 311.7))) * 43758.5453);
        let fine_cell = floor(in.uv * vec2<f32>(320.0, 180.0));
        let hf = fract(sin(dot(fine_cell + vec2<f32>(phase * 5.3, phase * 19.3), vec2<f32>(269.5, 183.3))) * 43758.5453);
        let scan = 0.5 + 0.5 * sin(in.uv.y * 280.0 + u_quad.border_color.x * 16.0);
        let snow = step(1.0 - (0.16 + intensity * 0.58), h) * 0.42 + step(1.0 - (0.10 + intensity * 0.32), hf) * 0.35;
        let rgb = mix(col.rgb, vec3<f32>(0.94, 0.97, 1.0), clamp(snow + scan * 0.12 * intensity, 0.0, 1.0));
        let a = clamp(col.a * (0.28 + intensity * 0.55), 0.0, 0.92);
        out_col = vec4<f32>(rgb * a, a);
    }

    // 圆角与边框 SDF（预乘 Porter-Duff OVER 合成）
    if (mode != 1 && mode != 4 && mode != 5 && mode != 6 && mode != 8 && mode != 9 && mode != 10 && (radius > 0.01 || border_w > 0.01)) {
        let half_size = u_quad.rect.zw * 0.5;
        let d = sd_rounded_box(in.local_px - half_size, half_size, radius);
        let aa = 1.0;
        let shape_alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, d);
        if (border_w > 0.01) {
            let border_t = smoothstep(-border_w - aa * 0.5, -border_w + aa * 0.5, d);
            let b_a = u_quad.border_color.a * border_t;
            let b_pm = u_quad.border_color.rgb * b_a;
            out_col = vec4<f32>(
                b_pm + out_col.rgb * (1.0 - b_a),
                b_a + out_col.a * (1.0 - b_a)
            );
        }
        out_col = out_col * shape_alpha;
    }

    if (out_col.a <= 0.001) {
        discard;
    }
    return out_col;
}

// ==================== 2. Kawase 背景模糊着色器 ====================

struct BlurUniform {
    texel_offset: vec4<f32>, // (dx, dy, radius, 0)
};

@group(0) @binding(0)
var<uniform> u_blur: BlurUniform;
@group(0) @binding(1)
var t_blur_src: texture_2d<f32>;
@group(0) @binding(2)
var s_blur: sampler;

struct FullscreenOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_fullscreen(@builtin(vertex_index) vid: u32) -> FullscreenOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(3.0, 1.0),
        vec2<f32>(-1.0, 1.0)
    );
    var uv = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(2.0, 0.0),
        vec2<f32>(0.0, 0.0)
    );
    var out: FullscreenOut;
    out.pos = vec4<f32>(pos[vid], 0.0, 1.0);
    out.uv = uv[vid];
    return out;
}

@fragment
fn fs_kawase(in: FullscreenOut) -> @location(0) vec4<f32> {
    let o = u_blur.texel_offset.xy * u_blur.texel_offset.z;
    var acc = textureSample(t_blur_src, s_blur, in.uv) * 0.2;
    acc += textureSample(t_blur_src, s_blur, in.uv + vec2<f32>(o.x, o.y)) * 0.2;
    acc += textureSample(t_blur_src, s_blur, in.uv + vec2<f32>(-o.x, o.y)) * 0.2;
    acc += textureSample(t_blur_src, s_blur, in.uv + vec2<f32>(o.x, -o.y)) * 0.2;
    acc += textureSample(t_blur_src, s_blur, in.uv + vec2<f32>(-o.x, -o.y)) * 0.2;
    return acc;
}

@fragment
fn fs_gaussian_1d(in: FullscreenOut) -> @location(0) vec4<f32> {
    let step = u_blur.texel_offset.xy * u_blur.texel_offset.z;
    let c_min = vec2<f32>(0.0);
    let c_max = vec2<f32>(1.0);
    var acc = textureSample(t_blur_src, s_blur, clamp(in.uv, c_min, c_max)) * 0.22702703;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv + step, c_min, c_max)) * 0.19459459;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv - step, c_min, c_max)) * 0.19459459;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv + step * 2.0, c_min, c_max)) * 0.12162162;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv - step * 2.0, c_min, c_max)) * 0.12162162;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv + step * 3.0, c_min, c_max)) * 0.05405405;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv - step * 3.0, c_min, c_max)) * 0.05405405;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv + step * 4.0, c_min, c_max)) * 0.01621622;
    acc += textureSample(t_blur_src, s_blur, clamp(in.uv - step * 4.0, c_min, c_max)) * 0.01621622;
    return acc;
}

// ==================== 3. liberika NV12 -> BT.709 RGB 视频着色器 ====================

@group(0) @binding(0)
var t_y: texture_2d<f32>;
@group(0) @binding(1)
var t_uv: texture_2d<f32>;
@group(0) @binding(2)
var s_vid: sampler;

@fragment
fn fs_nv12(in: FullscreenOut) -> @location(0) vec4<f32> {
    let y_raw = textureSample(t_y, s_vid, in.uv).r;
    let uv_raw = textureSample(t_uv, s_vid, in.uv).rg;
    let y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (uv_raw.x - 0.5) * (255.0 / 224.0);
    let cr = (uv_raw.y - 0.5) * (255.0 / 224.0);
    let r = clamp(y + 1.5748 * cr, 0.0, 1.0);
    let g = clamp(y - 0.187324 * cb - 0.468124 * cr, 0.0, 1.0);
    let b = clamp(y + 1.8556 * cb, 0.0, 1.0);
    return vec4<f32>(r, g, b, 1.0);
}

// ==================== 4. 后期 GPU 叠层视频滤镜着色器 ====================

struct CinematicUniform {
    // params0: x=key_mode(0=opaque,1=light,2=dark), y=threshold, z=softness, w=opacity
    params0: vec4<f32>,
    // params1: x=tint_mode(0=orig,1=black,2=warm,3=cold,4=mono), y=contrast, z=brightness, w=saturation
    params1: vec4<f32>,
    // params2: x=grayscale, y=scanline_opacity, z=vignette_opacity, w=time_sec
    params2: vec4<f32>,
    // params3: x=uv_scale_x, y=uv_scale_y, z=uv_off_x, w=uv_off_y
    params3: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_cin: CinematicUniform;
@group(0) @binding(1)
var t_cin_y: texture_2d<f32>;
@group(0) @binding(2)
var t_cin_uv: texture_2d<f32>;
@group(0) @binding(3)
var s_cin: sampler;

@fragment
fn fs_cinematic_nv12(in: FullscreenOut) -> @location(0) vec4<f32> {
    let uv = clamp(in.uv * u_cin.params3.xy + u_cin.params3.zw, vec2<f32>(0.0), vec2<f32>(1.0));
    let y_raw = textureSample(t_cin_y, s_cin, uv).r;
    let uv_raw = textureSample(t_cin_uv, s_cin, uv).rg;
    let yv = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (uv_raw.x - 0.5) * (255.0 / 224.0);
    let cr = (uv_raw.y - 0.5) * (255.0 / 224.0);
    var rgb = vec3<f32>(
        clamp(yv + 1.5748 * cr, 0.0, 1.0),
        clamp(yv - 0.187324 * cb - 0.468124 * cr, 0.0, 1.0),
        clamp(yv + 1.8556 * cb, 0.0, 1.0),
    );

    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let key_mode = i32(u_cin.params0.x + 0.5);
    let threshold = u_cin.params0.y;
    let softness = max(u_cin.params0.z, 0.001);
    let opacity = clamp(u_cin.params0.w, 0.0, 1.0);

    var alpha = opacity;
    if (key_mode == 1) {
        let t = clamp((luma - threshold) / softness, 0.0, 1.0);
        alpha = (t * t * (3.0 - 2.0 * t)) * opacity;
    } else if (key_mode == 2) {
        let dark_val = 1.0 - luma;
        let t = clamp((dark_val - threshold) / softness, 0.0, 1.0);
        alpha = (t * t * (3.0 - 2.0 * t)) * opacity;
    }

    let tint_mode = i32(u_cin.params1.x + 0.5);
    if (tint_mode == 1) {
        rgb = vec3<f32>(3.0 / 255.0, 5.0 / 255.0, 8.0 / 255.0);
    } else if (tint_mode == 2) {
        rgb = vec3<f32>(255.0 / 255.0, 226.0 / 255.0, 184.0 / 255.0);
    } else if (tint_mode == 3) {
        rgb = vec3<f32>(luma * 0.72, luma * 0.90, luma);
    } else if (tint_mode == 4) {
        rgb = vec3<f32>(luma, luma, luma);
    }

    // CSS filter 等效后处理：grayscale -> contrast -> brightness -> saturate
    let gs = clamp(u_cin.params2.x, 0.0, 1.0);
    if (gs > 0.001) {
        let gl = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        rgb = mix(rgb, vec3<f32>(gl), gs);
    }
    rgb = (rgb - vec3<f32>(0.5)) * u_cin.params1.y + vec3<f32>(0.5);
    rgb = rgb * u_cin.params1.z;
    let sat = u_cin.params1.w;
    if (abs(sat - 1.0) > 0.001) {
        let sl = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        rgb = mix(vec3<f32>(sl), rgb, sat);
    }
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));

    // style.09-cinematic.css 扫描线 (::before) 与暗角 (::after) 轻度叠加
    let scan_op = u_cin.params2.y;
    let vig_op = u_cin.params2.z;
    let y_px = in.uv.y * 720.0;
    let scan_line = step(2.0, y_px - floor(y_px / 3.0) * 3.0);
    let scan_a = scan_line * 0.09 * scan_op * clamp(opacity * 2.5, 0.0, 1.0);
    let dist = length((in.uv - vec2<f32>(0.5, 0.5)) * 2.0);
    let vig_a = smoothstep(0.68, 1.42, dist) * 0.30 * vig_op * clamp(opacity * 2.0, 0.0, 1.0);

    // 预乘合成：视频叠层 over 扫描线/暗角
    var pm_rgb = rgb * alpha;
    var pm_a = alpha;
    let extra_a = clamp(scan_a + vig_a, 0.0, 0.55);
    pm_a = pm_a + extra_a * (1.0 - pm_a);

    if (pm_a <= 0.001) {
        discard;
    }
    return vec4<f32>(pm_rgb, pm_a);
}

// ==================== 5. 任意矩形内 NV12 视频渲染（用于鉴赏影片室 / 居中 contain 全屏 OP/ED） ====================

struct VideoRectUniform {
    rect: vec4<f32>,    // x, y, w, h (虚拟像素)
    alpha: vec4<f32>,   // (alpha, 0, 0, 0)
};

@group(1) @binding(0)
var<uniform> u_vrect: VideoRectUniform;
@group(1) @binding(1)
var t_vr_y: texture_2d<f32>;
@group(1) @binding(2)
var t_vr_uv: texture_2d<f32>;
@group(1) @binding(3)
var s_vr: sampler;

@vertex
fn vs_nv12_rect(@builtin(vertex_index) vid: u32) -> FullscreenOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0)
    );
    let c = corners[vid];
    let px = u_vrect.rect.xy + c * u_vrect.rect.zw;
    let uv_x = px.x * u_screen.transform.x + u_screen.transform.z;
    let uv_y = px.y * u_screen.transform.y + u_screen.transform.w;
    let ndc_x = uv_x * 2.0 - 1.0;
    let ndc_y = 1.0 - uv_y * 2.0;
    var out: FullscreenOut;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = c;
    return out;
}

@fragment
fn fs_nv12_rect(in: FullscreenOut) -> @location(0) vec4<f32> {
    let y_raw = textureSample(t_vr_y, s_vr, in.uv).r;
    let uv_raw = textureSample(t_vr_uv, s_vr, in.uv).rg;
    let y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
    let cb = (uv_raw.x - 0.5) * (255.0 / 224.0);
    let cr = (uv_raw.y - 0.5) * (255.0 / 224.0);
    let r = clamp(y + 1.5748 * cr, 0.0, 1.0);
    let g = clamp(y - 0.187324 * cb - 0.468124 * cr, 0.0, 1.0);
    let b = clamp(y + 1.8556 * cb, 0.0, 1.0);
    let a = clamp(u_vrect.alpha.x, 0.0, 1.0);
    return vec4<f32>(r * a, g * a, b * a, a);
}

// ==================== 6. GPU Mipmap 2x 降采样着色器 ====================

@group(0) @binding(0)
var t_mip_src: texture_2d<f32>;
@group(0) @binding(1)
var s_mip_lin: sampler;

@fragment
fn fs_mip_blit(in: FullscreenOut) -> @location(0) vec4<f32> {
    return textureSample(t_mip_src, s_mip_lin, in.uv);
}

// ==================== 7. GPU 实例化批量 UI / 字形着色器（零逐字 BindGroup 分配） ====================

@group(1) @binding(0)
var t_inst_primary: texture_2d<f32>;
@group(1) @binding(1)
var t_inst_secondary: texture_2d<f32>;
@group(1) @binding(2)
var s_inst: sampler;

struct QuadInstanceIn {
    @location(0) rect: vec4<f32>,
    @location(1) uv_rect: vec4<f32>,
    @location(2) color: vec4<f32>,
    @location(3) border_color: vec4<f32>,
    @location(4) params: vec4<f32>,
    @location(5) color_adj: vec4<f32>,
};

struct QuadInstOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_px: vec2<f32>,
    @location(2) screen_uv: vec2<f32>,
    @location(3) @interpolate(flat) rect_size: vec2<f32>,
    @location(4) @interpolate(flat) color: vec4<f32>,
    @location(5) @interpolate(flat) border_color: vec4<f32>,
    @location(6) @interpolate(flat) params: vec4<f32>,
    @location(7) @interpolate(flat) color_adj: vec4<f32>,
};

@vertex
fn vs_quad_inst(@builtin(vertex_index) vid: u32, inst: QuadInstanceIn) -> QuadInstOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0)
    );
    let c = corners[vid];
    let local = c * inst.rect.zw;
    let px = quad_vertex_px(inst.rect, inst.params, local);
    let uv_x = px.x * u_screen.transform.x + u_screen.transform.z;
    let uv_y = px.y * u_screen.transform.y + u_screen.transform.w;
    let ndc_x = uv_x * 2.0 - 1.0;
    let ndc_y = 1.0 - uv_y * 2.0;

    var out: QuadInstOut;
    out.pos = vec4<f32>(ndc_x, ndc_y, 0.0, 1.0);
    out.uv = mix(inst.uv_rect.xy, inst.uv_rect.zw, c);
    out.local_px = local;
    out.screen_uv = vec2<f32>(uv_x, uv_y);
    out.rect_size = inst.rect.zw;
    out.color = inst.color;
    out.border_color = inst.border_color;
    out.params = inst.params;
    out.color_adj = inst.color_adj;
    return out;
}

@fragment
fn fs_quad_inst(in: QuadInstOut) -> @location(0) vec4<f32> {
    // 必须在一致控制流顶部先求导数：WebGPU WGSL 规定片段属性（含 @interpolate(flat)）为非一致值，
    // 在其分支内只能使用 textureSampleGrad，禁止调用隐式求导的 textureSample。
    let uv_dx = dpdx(in.uv);
    let uv_dy = dpdy(in.uv);
    let suv_dx = dpdx(in.screen_uv);
    let suv_dy = dpdy(in.screen_uv);

    let mode = i32(in.params.z + 0.5);
    if (mode == 8) {
        // Web 外部 liberika 视频底层镂空：配合 BlendState::REPLACE 直接写回透明像素，绕过末尾 discard
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }

    let radius = in.params.x;
    let border_w = in.params.y;
    let extra = in.params.w;

    let col = in.color;
    var out_col = vec4<f32>(0.0);

    if (mode == 0) {
        if (in.color_adj.w > 0.5) {
            let tex = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy);
            let has_cm = abs(in.color_adj.x) > 0.0001
                || abs(in.color_adj.y - 1.0) > 0.0001
                || abs(in.color_adj.z - 1.0) > 0.0001;
            var tex_pm_rgb = tex.rgb;
            if (has_cm && tex.a > 0.0001) {
                let straight = clamp(tex.rgb / tex.a, vec3<f32>(0.0), vec3<f32>(1.0));
                tex_pm_rgb = apply_color_matrix(straight, in.color_adj) * tex.a;
            }
            out_col = vec4<f32>(tex_pm_rgb * col.rgb * col.a, tex.a * col.a);
        } else {
            out_col = vec4<f32>(col.rgb * col.a, col.a);
        }
    } else if (mode == 1) {
        var cov = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy).a;
        if (extra > 0.01) {
            let off = vec2<f32>(extra * 0.0014, extra * 0.0014);
            cov = (
                cov * 0.4 +
                textureSampleGrad(t_inst_primary, s_inst, in.uv + vec2<f32>(off.x, 0.0), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_inst_primary, s_inst, in.uv - vec2<f32>(off.x, 0.0), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_inst_primary, s_inst, in.uv + vec2<f32>(0.0, off.y), uv_dx, uv_dy).a * 0.15 +
                textureSampleGrad(t_inst_primary, s_inst, in.uv - vec2<f32>(0.0, off.y), uv_dx, uv_dy).a * 0.15
            );
        } else {
            let luma = dot(col.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            if (luma > 0.45 && cov > 0.001) {
                cov = pow(cov, 0.78);
            }
        }
        let a = col.a * cov;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 2) {
        let bg = textureSampleGrad(t_inst_primary, s_inst, in.screen_uv, suv_dx, suv_dy);
        var mask_a = 1.0;
        if (in.color_adj.w > 0.5) {
            mask_a = textureSampleGrad(t_inst_secondary, s_inst, in.uv, uv_dx, uv_dy).a;
        }
        let mixed_rgb = mix(bg.rgb, col.rgb, col.a);
        out_col = vec4<f32>(mixed_rgb * mask_a, mask_a);
    } else if (mode == 3) {
        let a = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy);
        let b = textureSampleGrad(t_inst_secondary, s_inst, in.uv, uv_dx, uv_dy);
        let m = mix(a, b, clamp(extra, 0.0, 1.0));
        out_col = vec4<f32>(m.rgb * col.rgb * col.a, m.a * col.a);
    } else if (mode == 4) {
        let d = length((in.uv - vec2<f32>(0.5, 0.5)) * 2.0);
        let p = max(extra, 1.0);
        let falloff = pow(clamp(1.0 - d, 0.0, 1.0), p);
        let a = col.a * falloff;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 5) {
        let t = clamp(in.uv.y, 0.0, 1.0);
        let g = mix(col, in.border_color, t);
        out_col = vec4<f32>(g.rgb * g.a, g.a);
    } else if (mode == 6) {
        let p = (in.uv - vec2<f32>(0.5, 0.5)) * 2.0;
        let d = length(p);
        let edge = smoothstep(0.45, 1.35, d);
        let a = col.a * edge;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 7) {
        let r = clamp(extra, 0.0, 0.09);
        var acc = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy) * 0.16;
        if (r > 0.0005) {
            let r1 = r * 0.55;
            let r2 = r;
            let d1 = r1 * 0.7071;
            let d2 = r2 * 0.7071;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(r1, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv - vec2<f32>(r1, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(0.0, r1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv - vec2<f32>(0.0, r1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.08;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(d1, d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(-d1, d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(d1, -d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(-d1, -d1), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.06;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(r2, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv - vec2<f32>(r2, 0.0), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(0.0, r2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv - vec2<f32>(0.0, r2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(d2, d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(-d2, d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(d2, -d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
            acc += textureSampleGrad(t_inst_primary, s_inst, clamp(in.uv + vec2<f32>(-d2, -d2), vec2<f32>(0.0), vec2<f32>(1.0)), uv_dx, uv_dy) * 0.035;
        } else {
            acc = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy);
        }
        let has_cm = abs(in.color_adj.x) > 0.0001
            || abs(in.color_adj.y - 1.0) > 0.0001
            || abs(in.color_adj.z - 1.0) > 0.0001;
        var tex_pm_rgb = acc.rgb;
        if (has_cm && acc.a > 0.0001) {
            let straight = clamp(acc.rgb / acc.a, vec3<f32>(0.0), vec3<f32>(1.0));
            tex_pm_rgb = apply_color_matrix(straight, in.color_adj) * acc.a;
        }
        out_col = vec4<f32>(tex_pm_rgb * col.rgb * col.a, acc.a * col.a);
    }

    if (mode != 1 && mode != 4 && mode != 5 && mode != 6 && (radius > 0.01 || border_w > 0.01)) {
        let half_size = in.rect_size * 0.5;
        let d = sd_rounded_box(in.local_px - half_size, half_size, radius);
        let aa = 1.0;
        let shape_alpha = 1.0 - smoothstep(-aa * 0.5, aa * 0.5, d);
        if (border_w > 0.01) {
            let border_t = smoothstep(-border_w - aa * 0.5, -border_w + aa * 0.5, d);
            let b_a = in.border_color.a * border_t;
            let b_pm = in.border_color.rgb * b_a;
            out_col = vec4<f32>(
                b_pm + out_col.rgb * (1.0 - b_a),
                b_a + out_col.a * (1.0 - b_a)
            );
        }
        out_col = out_col * shape_alpha;
    }

    if (out_col.a <= 0.001) {
        discard;
    }
    return out_col;
}
