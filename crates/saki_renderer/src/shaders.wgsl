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
    border_color: vec4<f32>, // 边框颜色（mode=11 剪影色 / mode=9 像素化尺寸与maxBlockSize）
    // params.x = corner_radius, params.y = border_width, params.z = mode
    // (0=solid/tex, 1=glyph_alpha, 2=blur_backdrop, 3=state_blend/dissolve, 4=radial_glow,
    //  5=vertical_gradient, 6=vignette, 7=texture_blur, 8=wipe/web_clear, 9=pixelate, 10=snow_mosaic_quad, 11=silhouette)
    // params.w = extra (char_blur / state_blend_t / legacy rotation / progress)
    params: vec4<f32>,
    // color_adj: x=brightness, y=contrast, z=saturation, w=tex_mode (0=无纹理, 1=普通采样, 2=Sharp-Bilinear抗闪烁采样)
    color_adj: vec4<f32>,
    // aux: x=anchor_u, y=anchor_v, z=rotation_rad, w=mask_reveal
    // (mode=1 字形图集时: x=uv_scale_x, y=uv_scale_y, w=is_r8_glyph 0/1; mode=9 时存舞台 UV 范围 [u0,v0,u1,v1])
    aux: vec4<f32>,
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

fn quad_vertex_px(rect: vec4<f32>, params: vec4<f32>, aux: vec4<f32>, local: vec2<f32>) -> vec2<f32> {
    let mode = i32(params.z + 0.5);
    // 优先使用 aux.z 通用锚点旋转（兼容普通/溶解/剪影全模式，绕 rect.xy + rect.zw * aux.xy 顺时针旋转）
    if (mode != 9 && abs(aux.z) > 0.0001) {
        let pivot = rect.zw * aux.xy;
        let angle = aux.z;
        let rel = local - pivot;
        let cs = cos(angle);
        let sn = sin(angle);
        let rotated = pivot + vec2<f32>(rel.x * cs - rel.y * sn, rel.x * sn + rel.y * cs);
        return rect.xy + rotated;
    }
    // 兼容旧 RotatedQuad（mode == 0 且角度写入 params.w，绕中心旋转）
    if (mode == 0 && abs(params.w) > 0.0001) {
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
    let px = quad_vertex_px(u_quad.rect, u_quad.params, u_quad.aux, local);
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

fn clamp_half_texel(uv: vec2<f32>, dims: vec2<u32>) -> vec2<f32> {
    let fdims = max(vec2<f32>(dims), vec2<f32>(1.0));
    let half_texel = vec2<f32>(0.5) / fdims;
    return clamp(uv, half_texel, vec2<f32>(1.0) - half_texel);
}

fn sharp_bilinear_uv(
    uv: vec2<f32>,
    uv_dx: vec2<f32>,
    uv_dy: vec2<f32>,
    dims: vec2<u32>,
    uv_min: vec2<f32>,
    uv_max: vec2<f32>,
) -> vec2<f32> {
    let tex_dims = max(vec2<f32>(dims), vec2<f32>(1.0));
    let texel = uv * tex_dims;
    // 将纹素中心 (i + 0.5) 对齐到整数位，使纹素间边界 (i + 1.0) 落在小数位 0.5：
    // 纹素内部 100% 锁定在精确中心 (i + 0.5) 保持原始像素锐度，仅跨越像素边界的 1px 接缝做面积加权抗闪烁过渡；
    // 缩小显示 (fw >= 1.0) 时自然退化为标准双线性采样。
    let shifted = texel - vec2<f32>(0.5);
    let base = floor(shifted);
    let frac_c = shifted - base;
    // 数学等价于 fwidth(texel)，且复用一致控制流顶部的显式导数，100% 满足 WebGPU/Naga 一致性分析
    let fw = clamp(
        abs(uv_dx * tex_dims) + abs(uv_dy * tex_dims),
        vec2<f32>(1e-4),
        vec2<f32>(1.0),
    );
    let t = clamp(
        (frac_c - vec2<f32>(0.5)) / fw + vec2<f32>(0.5),
        vec2<f32>(0.0),
        vec2<f32>(1.0),
    );
    let smooth_t = base + vec2<f32>(0.5) + t;
    let half_texel = vec2<f32>(0.5) / tex_dims;
    let lo = min(uv_min, uv_max) + half_texel;
    let hi = max(uv_min, uv_max) - half_texel;
    let mid = (uv_min + uv_max) * 0.5;
    return clamp(smooth_t / tex_dims, min(lo, mid), max(hi, mid));
}

fn apply_premul_silhouette(orig_pm: vec4<f32>, sil: vec4<f32>, mask_reveal: f32) -> vec4<f32> {
    let reveal = clamp(mask_reveal, 0.0, 1.0);
    let strength = 1.0 - reveal;
    // 对非透明像素保留原图 Alpha（若 sil.a < 1 则按矩阵公式缩放 Alpha），并在预乘空间平滑插值回原图
    let out_a = orig_pm.a * (reveal + sil.a * strength);
    let sil_pm = vec4<f32>(sil.rgb * out_a, out_a);
    return mix(sil_pm, orig_pm, reveal);
}

fn nv12_to_rgb_with_color(y_raw: f32, uv_raw: vec2<f32>, color_params: vec4<f32>) -> vec3<f32> {
    let full_range = color_params.x > 0.5;
    let is_bt601 = color_params.y > 0.5;
    let is_bt1886 = color_params.z > 0.5;

    var y: f32;
    var cb: f32;
    var cr: f32;
    if (full_range) {
        y = y_raw;
        cb = uv_raw.x - 0.5;
        cr = uv_raw.y - 0.5;
    } else {
        y = (y_raw - 16.0 / 255.0) * (255.0 / 219.0);
        cb = (uv_raw.x - 128.0 / 255.0) * (255.0 / 224.0);
        cr = (uv_raw.y - 128.0 / 255.0) * (255.0 / 224.0);
    }

    let kr = select(0.2126, 0.2990, is_bt601);
    let kg = select(0.7152, 0.5870, is_bt601);
    let kb = select(0.0722, 0.1140, is_bt601);

    let r_raw = y + 2.0 * (1.0 - kr) * cr;
    let b_raw = y + 2.0 * (1.0 - kb) * cb;
    let g_raw = (y - kr * r_raw - kb * b_raw) / kg;
    var rgb = clamp(vec3<f32>(r_raw, g_raw, b_raw), vec3<f32>(0.0), vec3<f32>(1.0));

    if (is_bt1886) {
        // 对齐 liberika wgpu_video.wgsl / metal/apple.rs：
        // BT.1886 源传递函数 (pow 2.4) -> sRGB 目标传递函数 (pow 1/2.2)
        let linear = select(
            vec3<f32>(0.0),
            pow(max(rgb, vec3<f32>(1e-9)), vec3<f32>(2.4)),
            rgb > vec3<f32>(0.0),
        );
        rgb = select(
            vec3<f32>(0.0),
            pow(max(linear, vec3<f32>(1e-9)), vec3<f32>(1.0 / 2.2)),
            linear > vec3<f32>(0.0),
        );
        rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    return rgb;
}

fn linear_to_srgb_ch(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if (x <= 0.0031308) {
        return x * 12.92;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn srgb_to_linear_ch(c: f32) -> f32 {
    let x = clamp(c, 0.0, 1.0);
    if (x <= 0.04045) {
        return x / 12.92;
    }
    return pow((x + 0.055) / 1.055, 2.4);
}

fn linear_to_srgb(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_ch(rgb.r),
        linear_to_srgb_ch(rgb.g),
        linear_to_srgb_ch(rgb.b),
    );
}

fn srgb_to_linear(rgb: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        srgb_to_linear_ch(rgb.r),
        srgb_to_linear_ch(rgb.g),
        srgb_to_linear_ch(rgb.b),
    );
}

fn overlay_channel(dst: f32, src: f32) -> f32 {
    if (dst < 0.5) {
        return 2.0 * dst * src;
    }
    return 1.0 - 2.0 * (1.0 - dst) * (1.0 - src);
}

fn blend_overlay_rgb(dst: vec3<f32>, src: vec3<f32>, src_a: f32) -> vec3<f32> {
    let blended = vec3<f32>(
        overlay_channel(dst.r, src.r),
        overlay_channel(dst.g, src.g),
        overlay_channel(dst.b, src.b),
    );
    return mix(dst, blended, clamp(src_a, 0.0, 1.0));
}

fn sample_glyph_alpha_clamped(
    tex: texture_2d<f32>,
    smp: sampler,
    uv: vec2<f32>,
    uv_dx: vec2<f32>,
    uv_dy: vec2<f32>,
    uv_bounds: vec4<f32>,
    is_r8: bool,
) -> f32 {
    let has_bounds = uv_bounds.z > uv_bounds.x && uv_bounds.w > uv_bounds.y;
    let clamped = select(uv, clamp(uv, uv_bounds.xy, uv_bounds.zw), has_bounds);
    let inside = !has_bounds
        || (uv.x >= uv_bounds.x && uv.x <= uv_bounds.z && uv.y >= uv_bounds.y && uv.y <= uv_bounds.w);
    let s = textureSampleGrad(tex, smp, clamped, uv_dx, uv_dy);
    let a = select(s.a, s.r, is_r8);
    return select(0.0, a, inside);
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
            let sample_uv = select(
                in.uv,
                sharp_bilinear_uv(
                    in.uv,
                    uv_dx,
                    uv_dy,
                    textureDimensions(t_primary, 0),
                    u_quad.uv_rect.xy,
                    u_quad.uv_rect.zw,
                ),
                u_quad.color_adj.w > 1.5,
            );
            let tex = textureSampleGrad(t_primary, s_linear, sample_uv, uv_dx, uv_dy);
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
        // 字形图集（兼容 R8Unorm 单通道主图集与 Rgba8Unorm 备用图集 + 9-tap 各向同性高斯柔光 + 防邻字渗色）
        let is_r8 = u_quad.aux.w > 0.5;
        let s0 = textureSampleGrad(t_primary, s_linear, in.uv, uv_dx, uv_dy);
        var cov = select(s0.a, s0.r, is_r8);
        if (extra > 0.01) {
            let uv_sc = select(vec2<f32>(1.0), u_quad.aux.xy, u_quad.aux.x > 0.01 && u_quad.aux.y > 0.01);
            let off = vec2<f32>(extra * 0.0014, extra * 0.0014) * uv_sc;
            let diag = off * 0.70710678;
            let bounds = u_quad.border_color;
            cov = (
                cov * 0.24 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(off.x, 0.0), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv - vec2<f32>(off.x, 0.0), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(0.0, off.y), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv - vec2<f32>(0.0, off.y), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(diag.x, diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(-diag.x, diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(diag.x, -diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_primary, s_linear, in.uv + vec2<f32>(-diag.x, -diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07
            );
        } else if (extra >= -0.01) {
            // 非 sRGB Surface 上白字黑底做 CoreText 级伽马提亮，避免细笔画发虚发灰
            let luma = dot(col.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            if (luma > 0.45 && cov > 0.001) {
                cov = pow(cov, 0.78);
            }
        }
        // extra < -0.01：图集中已预卷积真二维高斯阴影字形，保持原始线性 Alpha 零畸变混合
        let a = col.a * cov;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 2) {
        // MaskedBackdrop：采样 Kawase 模糊背景 RT + 可选遮罩纹理 + 可选顶部平滑羽化 + 半透明色调叠加
        let bg = textureSampleGrad(t_primary, s_linear, in.screen_uv, suv_dx, suv_dy);
        var mask_a = clamp(u_quad.aux.y, 0.0, 1.0);
        if (u_quad.color_adj.w > 0.5) {
            mask_a = mask_a * textureSampleGrad(t_secondary, s_linear, in.uv, uv_dx, uv_dy).a;
        }
        let feather_top = u_quad.aux.x;
        if (feather_top > 0.001) {
            let t = clamp(in.uv.y / feather_top, 0.0, 1.0);
            // C2 五次 S-curve 叠加柔和幂次：顶部 0%–20% 极轻（<4%），平滑过渡到满强度，彻底消除水平硬切边
            let s = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
            mask_a = mask_a * pow(s, 1.35);
        }
        let mixed_rgb = mix(bg.rgb, col.rgb, col.a);
        out_col = vec4<f32>(mixed_rgb * mask_a, mask_a);
    } else if (mode == 3) {
        // StateBlend / Dissolve：半像素内缩防渗色（支持 Sharp-Bilinear 像素抗闪烁）+ 预乘纹理间线性混合 + 可选色彩矩阵与剪影蒙版
        let dims_a = textureDimensions(t_primary, 0);
        let dims_b = textureDimensions(t_secondary, 0);
        let use_sharp = u_quad.color_adj.w > 1.5;
        let uv_a = select(
            clamp_half_texel(in.uv, dims_a),
            sharp_bilinear_uv(in.uv, uv_dx, uv_dy, dims_a, u_quad.uv_rect.xy, u_quad.uv_rect.zw),
            use_sharp,
        );
        let uv_b = select(
            clamp_half_texel(in.uv, dims_b),
            sharp_bilinear_uv(in.uv, uv_dx, uv_dy, dims_b, u_quad.uv_rect.xy, u_quad.uv_rect.zw),
            use_sharp,
        );
        let a = textureSampleGrad(t_primary, s_linear, uv_a, uv_dx, uv_dy);
        let b = textureSampleGrad(t_secondary, s_linear, uv_b, uv_dx, uv_dy);
        var m = mix(a, b, clamp(extra, 0.0, 1.0));
        let has_cm = abs(u_quad.color_adj.x) > 0.0001
            || abs(u_quad.color_adj.y - 1.0) > 0.0001
            || abs(u_quad.color_adj.z - 1.0) > 0.0001;
        if (has_cm && m.a > 0.0001) {
            let straight = clamp(m.rgb / m.a, vec3<f32>(0.0), vec3<f32>(1.0));
            m = vec4<f32>(apply_color_matrix(straight, u_quad.color_adj) * m.a, m.a);
        }
        if (u_quad.border_color.a > 0.001 && u_quad.aux.w < 0.9999) {
            m = apply_premul_silhouette(m, u_quad.border_color, u_quad.aux.w);
        }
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
        // Pixel：两阶段截帧像素化转场 (pixelate.frag)
        // border_color.xy = 逻辑区域尺寸 (uSize)，border_color.z = maxBlockSize (默认 clamp(shortestSide*0.12, 32, 96))
        // aux = 舞台 UV 范围 (u0, v0, u1, v1)，若无效则退化为全图 (0, 0, 1, 1)
        let p = clamp(extra, 0.0, 1.0);
        let u_size = select(u_quad.rect.zw, u_quad.border_color.xy, u_quad.border_color.x > 1.0 && u_quad.border_color.y > 1.0);
        let default_max_bs = clamp(min(u_size.x, u_size.y) * 0.12, 32.0, 96.0);
        let max_bs = select(default_max_bs, u_quad.border_color.z, u_quad.border_color.z > 1.0);

        let uv_min = select(vec2<f32>(0.0, 0.0), u_quad.aux.xy, u_quad.aux.z > u_quad.aux.x && u_quad.aux.w > u_quad.aux.y);
        let uv_max = select(vec2<f32>(1.0, 1.0), u_quad.aux.zw, u_quad.aux.z > u_quad.aux.x && u_quad.aux.w > u_quad.aux.y);
        let uv_span = max(uv_max - uv_min, vec2<f32>(0.0001, 0.0001));

        var block_size = 1.0;
        if (p <= 0.5) {
            // 阶段 1：旧画面按 easeInCubic 从 1.0 马赛克化至 max_bs
            let t = p * 2.0;
            let eased = t * t * t;
            block_size = mix(1.0, max_bs, eased);
        } else {
            // 阶段 2：中点切换新画面，按 easeOutCubic 从 max_bs 去马赛克化至 1.0
            let t = (p - 0.5) * 2.0;
            let inv = 1.0 - t;
            let eased = 1.0 - inv * inv * inv;
            block_size = mix(max_bs, 1.0, eased);
        }
        let bs = max(block_size, 1.0);
        let local_uv = clamp((in.uv - uv_min) / uv_span, vec2<f32>(0.0), vec2<f32>(1.0));
        let local_coord = local_uv * u_size;
        let block_center = (floor(local_coord / bs) + vec2<f32>(0.5, 0.5)) * bs;
        let raw_q_uv = uv_min + (block_center / max(u_size, vec2<f32>(1.0))) * uv_span;

        let dims_a = max(vec2<f32>(textureDimensions(t_primary)), vec2<f32>(1.0));
        let half_a = vec2<f32>(0.5) / dims_a;
        let q_uv = clamp(raw_q_uv, uv_min + half_a, uv_max - half_a);

        // 零导数采样避免大块边界 Mipmap 渗色
        let tex_a = textureSampleGrad(t_primary, s_linear, q_uv, vec2<f32>(0.0), vec2<f32>(0.0));
        let tex_b = textureSampleGrad(t_secondary, s_linear, q_uv, vec2<f32>(0.0), vec2<f32>(0.0));
        let m = select(tex_b, tex_a, p <= 0.5);
        out_col = vec4<f32>(m.rgb * col.rgb * col.a, m.a * col.a);
    } else if (mode == 10) {
        // SnowMosaic（旧 Quad 兼容路径，保留供单 Quad 调用）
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
    } else if (mode == 11) {
        // Silhouette：纯色剪影与去蒙版（border_color = 剪影色 RGBA，aux.w = mask_reveal 0..1）
        if (u_quad.color_adj.w > 0.5) {
            let sample_uv = select(
                in.uv,
                sharp_bilinear_uv(
                    in.uv,
                    uv_dx,
                    uv_dy,
                    textureDimensions(t_primary, 0),
                    u_quad.uv_rect.xy,
                    u_quad.uv_rect.zw,
                ),
                u_quad.color_adj.w > 1.5,
            );
            let tex = textureSampleGrad(t_primary, s_linear, sample_uv, uv_dx, uv_dy);
            let has_cm = abs(u_quad.color_adj.x) > 0.0001
                || abs(u_quad.color_adj.y - 1.0) > 0.0001
                || abs(u_quad.color_adj.z - 1.0) > 0.0001;
            var orig_pm = tex;
            if (has_cm && tex.a > 0.0001) {
                let straight = clamp(tex.rgb / tex.a, vec3<f32>(0.0), vec3<f32>(1.0));
                orig_pm = vec4<f32>(apply_color_matrix(straight, u_quad.color_adj) * tex.a, tex.a);
            }
            let masked = apply_premul_silhouette(orig_pm, u_quad.border_color, u_quad.aux.w);
            out_col = vec4<f32>(masked.rgb * col.rgb * col.a, masked.a * col.a);
        } else {
            let base_pm = vec4<f32>(col.rgb * col.a, col.a);
            out_col = apply_premul_silhouette(base_pm, u_quad.border_color, u_quad.aux.w);
        }
    }

    // 圆角与边框 SDF（预乘 Porter-Duff OVER 合成）
    if (mode != 1 && mode != 3 && mode != 4 && mode != 5 && mode != 6 && mode != 8 && mode != 9 && mode != 10 && mode != 11 && (radius > 0.01 || border_w > 0.01)) {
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

// ==================== 3. liberika NV12 -> RGB 视频着色器（含色彩元数据与等比 Cover UV） ====================

struct Nv12FullscreenUniform {
    // uv_xform: (scale_x, scale_y, off_x, off_y)
    uv_xform: vec4<f32>,
    // color_params: (full_range, is_bt601, is_bt1886, 0.0)
    color_params: vec4<f32>,
};

@group(0) @binding(0)
var t_y: texture_2d<f32>;
@group(0) @binding(1)
var t_uv: texture_2d<f32>;
@group(0) @binding(2)
var s_vid: sampler;
@group(0) @binding(3)
var<uniform> u_nv12: Nv12FullscreenUniform;

@fragment
fn fs_nv12(in: FullscreenOut) -> @location(0) vec4<f32> {
    let uv = clamp(
        in.uv * u_nv12.uv_xform.xy + u_nv12.uv_xform.zw,
        vec2<f32>(0.0),
        vec2<f32>(1.0),
    );
    let y_raw = textureSample(t_y, s_vid, uv).r;
    let uv_raw = textureSample(t_uv, s_vid, uv).rg;
    let rgb = nv12_to_rgb_with_color(y_raw, uv_raw, u_nv12.color_params);
    return vec4<f32>(rgb, 1.0);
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
    // params4: x=virtual_w, y=virtual_h, z=0, w=0
    params4: vec4<f32>,
    // color_params: (full_range, is_bt601, is_bt1886, 0.0)
    color_params: vec4<f32>,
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
    var rgb = nv12_to_rgb_with_color(y_raw, uv_raw, u_cin.color_params);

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
    } else if (key_mode == 3) {
        // 线性亮度自遮罩（1:1 对齐 Ren'Py `Movie(mask=x, play=x)`，同时保真彩色黑底特效）
        let max_ch = max(rgb.r, max(rgb.g, rgb.b));
        alpha = clamp(max_ch, 0.0, 1.0) * opacity;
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

    // style.09-cinematic.css 扫描线 (::before) 与暗角 (::after) 轻度叠加（动态虚拟画布高度）
    let scan_op = u_cin.params2.y;
    let vig_op = u_cin.params2.z;
    let y_px = in.uv.y * max(u_cin.params4.y, 1.0);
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
    rect: vec4<f32>,         // x, y, w, h (虚拟像素)
    uv_rect: vec4<f32>,      // u0, v0, u1, v1
    alpha: vec4<f32>,        // (alpha, 0, 0, 0)
    color_params: vec4<f32>, // (full_range, is_bt601, is_bt1886, 0.0)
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
    out.uv = mix(u_vrect.uv_rect.xy, u_vrect.uv_rect.zw, c);
    return out;
}

@fragment
fn fs_nv12_rect(in: FullscreenOut) -> @location(0) vec4<f32> {
    let y_raw = textureSample(t_vr_y, s_vr, in.uv).r;
    let uv_raw = textureSample(t_vr_uv, s_vr, in.uv).rg;
    let rgb = nv12_to_rgb_with_color(y_raw, uv_raw, u_vrect.color_params);
    let a = clamp(u_vrect.alpha.x, 0.0, 1.0);
    return vec4<f32>(rgb * a, a);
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
    @location(6) aux: vec4<f32>,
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
    @location(8) @interpolate(flat) aux: vec4<f32>,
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
    let px = quad_vertex_px(inst.rect, inst.params, inst.aux, local);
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
    out.aux = inst.aux;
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
            let sample_uv = select(
                in.uv,
                sharp_bilinear_uv(
                    in.uv,
                    uv_dx,
                    uv_dy,
                    textureDimensions(t_inst_primary, 0),
                    vec2<f32>(0.0),
                    vec2<f32>(1.0),
                ),
                in.color_adj.w > 1.5,
            );
            let tex = textureSampleGrad(t_inst_primary, s_inst, sample_uv, uv_dx, uv_dy);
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
        let is_r8 = in.aux.w > 0.5;
        let s0 = textureSampleGrad(t_inst_primary, s_inst, in.uv, uv_dx, uv_dy);
        var cov = select(s0.a, s0.r, is_r8);
        if (extra > 0.01) {
            let uv_sc = select(vec2<f32>(1.0), in.aux.xy, in.aux.x > 0.01 && in.aux.y > 0.01);
            let off = vec2<f32>(extra * 0.0014, extra * 0.0014) * uv_sc;
            let diag = off * 0.70710678;
            let bounds = in.border_color;
            cov = (
                cov * 0.24 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(off.x, 0.0), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv - vec2<f32>(off.x, 0.0), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(0.0, off.y), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv - vec2<f32>(0.0, off.y), uv_dx, uv_dy, bounds, is_r8) * 0.12 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(diag.x, diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(-diag.x, diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(diag.x, -diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07 +
                sample_glyph_alpha_clamped(t_inst_primary, s_inst, in.uv + vec2<f32>(-diag.x, -diag.y), uv_dx, uv_dy, bounds, is_r8) * 0.07
            );
        } else if (extra >= -0.01) {
            let luma = dot(col.rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
            if (luma > 0.45 && cov > 0.001) {
                cov = pow(cov, 0.78);
            }
        }
        let a = col.a * cov;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 2) {
        let bg = textureSampleGrad(t_inst_primary, s_inst, in.screen_uv, suv_dx, suv_dy);
        var mask_a = clamp(in.aux.y, 0.0, 1.0);
        if (in.color_adj.w > 0.5) {
            mask_a = mask_a * textureSampleGrad(t_inst_secondary, s_inst, in.uv, uv_dx, uv_dy).a;
        }
        let feather_top = in.aux.x;
        if (feather_top > 0.001) {
            let t = clamp(in.uv.y / feather_top, 0.0, 1.0);
            let s = t * t * t * (t * (t * 6.0 - 15.0) + 10.0);
            mask_a = mask_a * pow(s, 1.35);
        }
        let mixed_rgb = mix(bg.rgb, col.rgb, col.a);
        out_col = vec4<f32>(mixed_rgb * mask_a, mask_a);
    } else if (mode == 3) {
        let dims_a = textureDimensions(t_inst_primary, 0);
        let dims_b = textureDimensions(t_inst_secondary, 0);
        let use_sharp = in.color_adj.w > 1.5;
        let uv_a = select(
            clamp_half_texel(in.uv, dims_a),
            sharp_bilinear_uv(in.uv, uv_dx, uv_dy, dims_a, vec2<f32>(0.0), vec2<f32>(1.0)),
            use_sharp,
        );
        let uv_b = select(
            clamp_half_texel(in.uv, dims_b),
            sharp_bilinear_uv(in.uv, uv_dx, uv_dy, dims_b, vec2<f32>(0.0), vec2<f32>(1.0)),
            use_sharp,
        );
        let a = textureSampleGrad(t_inst_primary, s_inst, uv_a, uv_dx, uv_dy);
        let b = textureSampleGrad(t_inst_secondary, s_inst, uv_b, uv_dx, uv_dy);
        var m = mix(a, b, clamp(extra, 0.0, 1.0));
        if (in.border_color.a > 0.001 && in.aux.w < 0.9999) {
            m = apply_premul_silhouette(m, in.border_color, in.aux.w);
        }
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
    } else if (mode == 11) {
        // Silhouette（实例化 UI / 立绘剪影与去蒙版）
        if (in.color_adj.w > 0.5) {
            let sample_uv = select(
                in.uv,
                sharp_bilinear_uv(
                    in.uv,
                    uv_dx,
                    uv_dy,
                    textureDimensions(t_inst_primary, 0),
                    vec2<f32>(0.0),
                    vec2<f32>(1.0),
                ),
                in.color_adj.w > 1.5,
            );
            let tex = textureSampleGrad(t_inst_primary, s_inst, sample_uv, uv_dx, uv_dy);
            let has_cm = abs(in.color_adj.x) > 0.0001
                || abs(in.color_adj.y - 1.0) > 0.0001
                || abs(in.color_adj.z - 1.0) > 0.0001;
            var orig_pm = tex;
            if (has_cm && tex.a > 0.0001) {
                let straight = clamp(tex.rgb / tex.a, vec3<f32>(0.0), vec3<f32>(1.0));
                orig_pm = vec4<f32>(apply_color_matrix(straight, in.color_adj) * tex.a, tex.a);
            }
            let masked = apply_premul_silhouette(orig_pm, in.border_color, in.aux.w);
            out_col = vec4<f32>(masked.rgb * col.rgb * col.a, masked.a * col.a);
        } else {
            let base_pm = vec4<f32>(col.rgb * col.a, col.a);
            out_col = apply_premul_silhouette(base_pm, in.border_color, in.aux.w);
        }
    } else if (mode == 12) {
        // 像素图标纯色剪影（BlendMode.srcATop）+ 真二维高斯模糊外发光（严格对齐 ImageFilter.blur）
        let sig = max(in.aux.xy, vec2<f32>(0.0));
        var acc = 0.0;
        var wsum = 0.0;
        if (sig.x > 0.0002 || sig.y > 0.0002) {
            let step_uv = sig * 0.75;
            for (var dy: i32 = -3; dy <= 3; dy = dy + 1) {
                let fy = f32(dy) * 0.75;
                let wy = exp(-0.5 * fy * fy);
                for (var dx: i32 = -3; dx <= 3; dx = dx + 1) {
                    let fx = f32(dx) * 0.75;
                    let w = exp(-0.5 * fx * fx) * wy;
                    let p = in.uv + vec2<f32>(f32(dx) * step_uv.x, f32(dy) * step_uv.y);
                    let inside = p.x >= 0.0 && p.x <= 1.0 && p.y >= 0.0 && p.y <= 1.0;
                    let s = textureSampleGrad(
                        t_inst_primary,
                        s_inst,
                        clamp(p, vec2<f32>(0.0), vec2<f32>(1.0)),
                        uv_dx,
                        uv_dy
                    ).a;
                    acc += select(0.0, s, inside) * w;
                    wsum += w;
                }
            }
            acc = acc / max(wsum, 0.0001);
        } else {
            let inside = in.uv.x >= 0.0 && in.uv.x <= 1.0 && in.uv.y >= 0.0 && in.uv.y <= 1.0;
            let s = textureSampleGrad(
                t_inst_primary,
                s_inst,
                clamp(in.uv, vec2<f32>(0.0), vec2<f32>(1.0)),
                uv_dx,
                uv_dy
            ).a;
            acc = select(0.0, s, inside);
        }
        let a = col.a * acc;
        out_col = vec4<f32>(col.rgb * a, a);
    } else if (mode == 13) {
        // Wipe：SKS 旋转扇形擦除遮罩（位于 Pass 3 全内容区最顶层，覆盖场景与 UI，不遮挡 Pass 5 顶栏）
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
    }

    if (mode != 1 && mode != 3 && mode != 4 && mode != 5 && mode != 6 && mode != 11 && mode != 12 && mode != 13 && (radius > 0.01 || border_w > 0.01)) {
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

// ==================== 8. 双图异尺寸精确溶解着色器（对齐 Assets/shaders/dissolve.frag） ====================

struct DissolveUniform {
    union_rect: vec4<f32>,    // x, y, w, h (虚拟像素联合包围盒)
    from_rect: vec4<f32>,     // 旧图目标矩形 (x, y, w, h)
    to_rect: vec4<f32>,       // 新图目标矩形 (x, y, w, h)
    from_uv: vec4<f32>,       // 旧图有效 UV (u0, v0, u1, v1)，支持裁切与自底揭示
    to_uv: vec4<f32>,         // 新图有效 UV (u0, v0, u1, v1)
    color: vec4<f32>,         // tint + overallAlpha
    color_adj: vec4<f32>,     // x=brightness, y=contrast, z=saturation, w=progress (0..1)
    silhouette: vec4<f32>,    // 剪影 RGBA（alpha<=0 表示不启用）
    aux: vec4<f32>,           // x=anchor_u, y=anchor_v, z=rotation_rad, w=mask_reveal
    flags: vec4<f32>,         // x=sharp_bilinear (0/1), y/z/w=reserved
};

@group(1) @binding(0)
var<uniform> u_dissolve: DissolveUniform;
@group(1) @binding(1)
var t_dissolve_from: texture_2d<f32>;
@group(1) @binding(2)
var t_dissolve_to: texture_2d<f32>;
@group(1) @binding(3)
var s_dissolve: sampler;

struct DissolveOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) virtual_px: vec2<f32>,
};

@vertex
fn vs_dissolve(@builtin(vertex_index) vid: u32) -> DissolveOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0)
    );
    let c = corners[vid];
    let local = c * u_dissolve.union_rect.zw;
    let unrotated_px = u_dissolve.union_rect.xy + local;
    var px = unrotated_px;
    if (abs(u_dissolve.aux.z) > 0.0001) {
        let pivot = u_dissolve.union_rect.zw * u_dissolve.aux.xy;
        let angle = u_dissolve.aux.z;
        let rel = local - pivot;
        let cs = cos(angle);
        let sn = sin(angle);
        px = u_dissolve.union_rect.xy + pivot + vec2<f32>(rel.x * cs - rel.y * sn, rel.x * sn + rel.y * cs);
    }
    let uv_x = px.x * u_screen.transform.x + u_screen.transform.z;
    let uv_y = px.y * u_screen.transform.y + u_screen.transform.w;
    var out: DissolveOut;
    out.pos = vec4<f32>(uv_x * 2.0 - 1.0, 1.0 - uv_y * 2.0, 0.0, 1.0);
    // 在未旋转的局部逻辑坐标上做 from/to 矩形采样，旋转自然带动作用于两张图
    out.virtual_px = unrotated_px;
    return out;
}

@fragment
fn fs_dissolve(in: DissolveOut) -> @location(0) vec4<f32> {
    let from_norm = (in.virtual_px - u_dissolve.from_rect.xy) / max(u_dissolve.from_rect.zw, vec2<f32>(0.0001));
    let to_norm = (in.virtual_px - u_dissolve.to_rect.xy) / max(u_dissolve.to_rect.zw, vec2<f32>(0.0001));

    let from_uv_raw = mix(u_dissolve.from_uv.xy, u_dissolve.from_uv.zw, from_norm);
    let to_uv_raw = mix(u_dissolve.to_uv.xy, u_dissolve.to_uv.zw, to_norm);

    let from_dx = dpdx(from_uv_raw);
    let from_dy = dpdy(from_uv_raw);
    let to_dx = dpdx(to_uv_raw);
    let to_dy = dpdy(to_uv_raw);

    let inside_from = from_norm.x >= 0.0 && from_norm.x <= 1.0 && from_norm.y >= 0.0 && from_norm.y <= 1.0;
    let inside_to = to_norm.x >= 0.0 && to_norm.x <= 1.0 && to_norm.y >= 0.0 && to_norm.y <= 1.0;

    let from_dims = textureDimensions(t_dissolve_from, 0);
    let to_dims = textureDimensions(t_dissolve_to, 0);
    let use_sharp = u_dissolve.flags.x > 0.5;
    let from_uv = select(
        clamp_half_texel(from_uv_raw, from_dims),
        sharp_bilinear_uv(from_uv_raw, from_dx, from_dy, from_dims, u_dissolve.from_uv.xy, u_dissolve.from_uv.zw),
        use_sharp,
    );
    let to_uv = select(
        clamp_half_texel(to_uv_raw, to_dims),
        sharp_bilinear_uv(to_uv_raw, to_dx, to_dy, to_dims, u_dissolve.to_uv.xy, u_dissolve.to_uv.zw),
        use_sharp,
    );

    var from_col = vec4<f32>(0.0);
    if (inside_from) {
        from_col = textureSampleGrad(t_dissolve_from, s_dissolve, from_uv, from_dx, from_dy);
    }
    var to_col = vec4<f32>(0.0);
    if (inside_to) {
        to_col = textureSampleGrad(t_dissolve_to, s_dissolve, to_uv, to_dx, to_dy);
    }

    let progress = clamp(u_dissolve.color_adj.w, 0.0, 1.0);
    var m = mix(from_col, to_col, progress);

    let has_cm = abs(u_dissolve.color_adj.x) > 0.0001
        || abs(u_dissolve.color_adj.y - 1.0) > 0.0001
        || abs(u_dissolve.color_adj.z - 1.0) > 0.0001;
    if (has_cm && m.a > 0.0001) {
        let straight = clamp(m.rgb / m.a, vec3<f32>(0.0), vec3<f32>(1.0));
        m = vec4<f32>(apply_color_matrix(straight, u_dissolve.color_adj) * m.a, m.a);
    }
    if (u_dissolve.silhouette.a > 0.001 && u_dissolve.aux.w < 0.9999) {
        m = apply_premul_silhouette(m, u_dissolve.silhouette, u_dissolve.aux.w);
    }
    let out_col = vec4<f32>(
        m.rgb * u_dissolve.color.rgb * u_dissolve.color.a,
        m.a * u_dissolve.color.a
    );
    if (out_col.a <= 0.001) {
        discard;
    }
    return out_col;
}

// ==================== 9. 全屏场景后处理滤镜（dreamy / nostalgic / blur / snowmosaic） ====================

struct SceneFilterUniform {
    // params0: x=kind(0=dreamy,1=nostalgic,2=blur,3=snowmosaic), y=intensity, z=phase, w=has_custom_color
    params0: vec4<f32>,
    // params1: x=area_w (逻辑像素宽), y=area_h (逻辑像素高), z=uv_min_x, w=uv_min_y
    params1: vec4<f32>,
    // params2: x=uv_max_x, y=uv_max_y, z=0, w=0
    params2: vec4<f32>,
    custom_color: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_sflt: SceneFilterUniform;
@group(0) @binding(1)
var t_sflt_scene: texture_2d<f32>;
@group(0) @binding(2)
var t_sflt_blur: texture_2d<f32>;
@group(0) @binding(3)
var s_sflt: sampler;

fn sflt_hash_unit(ix: u32, iy: u32, t: u32) -> f32 {
    var h = (ix * 73856093u) ^ (iy * 19349663u) ^ (t * 83492791u);
    h = (h ^ (h >> 13u)) * 1274126177u;
    h = h ^ (h >> 16u);
    return f32(h & 0x00ffffffu) / 16777215.0;
}

fn alpha_over_rgb(dst: vec3<f32>, src: vec3<f32>, alpha: f32) -> vec3<f32> {
    let a = clamp(alpha, 0.0, 1.0);
    return src * a + dst * (1.0 - a);
}

@fragment
fn fs_scene_filter(in: FullscreenOut) -> @location(0) vec4<f32> {
    let scene_pm = textureSample(t_sflt_scene, s_sflt, clamp(in.uv, vec2<f32>(0.0), vec2<f32>(1.0)));
    let blur_pm = textureSample(t_sflt_blur, s_sflt, clamp(in.uv, vec2<f32>(0.0), vec2<f32>(1.0)));

    let kind = i32(u_sflt.params0.x + 0.5);
    let intensity = clamp(u_sflt.params0.y, 0.0, 1.0);
    let phase = u_sflt.params0.z;
    let has_custom = u_sflt.params0.w > 0.5;

    let uv_min = u_sflt.params1.zw;
    let uv_max = u_sflt.params2.xy;
    let uv_span = max(uv_max - uv_min, vec2<f32>(0.0001));
    let local_uv = clamp((in.uv - uv_min) / uv_span, vec2<f32>(0.0), vec2<f32>(1.0));
    let area = max(u_sflt.params1.xy, vec2<f32>(1.0));
    let shortest = min(area.x, area.y);

    let scene_a = max(scene_pm.a, 0.0001);
    var rgb = clamp(scene_pm.rgb / scene_a, vec3<f32>(0.0), vec3<f32>(1.0));
    var out_a = scene_pm.a;

    if (kind == 0) {
        // Dreamy（梦幻柔光）：径向渐变 [white(0.15*I), purple(0.08*I), blue(0.12*I), transparent] + 全屏泛白 0.10*I
        let rad = max(shortest * (1.0 + 0.4 * intensity), 1.0);
        let d = clamp(length((local_uv - vec2<f32>(0.5)) * area) / rad, 0.0, 1.0);
        let c0 = vec4<f32>(1.0, 1.0, 1.0, 0.15 * intensity);
        let c1 = vec4<f32>(0.6118, 0.1529, 0.6902, 0.08 * intensity);
        let c2 = vec4<f32>(0.1294, 0.5882, 0.9529, 0.12 * intensity);
        let c3 = vec4<f32>(0.1294, 0.5882, 0.9529, 0.0);
        var grad = c3;
        if (d < 0.3333) {
            grad = mix(c0, c1, d / 0.3333);
        } else if (d < 0.6667) {
            grad = mix(c1, c2, (d - 0.3333) / 0.3334);
        } else {
            grad = mix(c2, c3, (d - 0.6667) / 0.3333);
        }
        rgb = alpha_over_rgb(rgb, grad.rgb, grad.a);
        rgb = alpha_over_rgb(rgb, vec3<f32>(1.0, 1.0, 1.0), 0.10 * intensity);
    } else if (kind == 1) {
        // Nostalgic（怀旧暖光晕）：径向渐变 [amber(0.25*I), orange(0.20*I), brown(0.15*I), transparent] + 全屏琥珀洗色 0.10*I
        let rad = max(shortest * (1.0 + 0.3 * intensity), 1.0);
        let d = clamp(length((local_uv - vec2<f32>(0.5)) * area) / rad, 0.0, 1.0);
        let c0 = vec4<f32>(1.0, 0.7569, 0.0275, 0.25 * intensity);
        let c1 = vec4<f32>(1.0, 0.5961, 0.0, 0.20 * intensity);
        let c2 = vec4<f32>(0.4745, 0.3333, 0.2824, 0.15 * intensity);
        let c3 = vec4<f32>(0.4745, 0.3333, 0.2824, 0.0);
        var grad = c3;
        if (d < 0.3333) {
            grad = mix(c0, c1, d / 0.3333);
        } else if (d < 0.6667) {
            grad = mix(c1, c2, (d - 0.3333) / 0.3334);
        } else {
            grad = mix(c2, c3, (d - 0.6667) / 0.3333);
        }
        rgb = alpha_over_rgb(rgb, grad.rgb, grad.a);
        rgb = alpha_over_rgb(rgb, vec3<f32>(1.0, 0.7569, 0.0275), 0.10 * intensity);
    } else if (kind == 2) {
        // Blur（全屏高斯模糊，sigma = 5.0 * I）
        let blur_a = max(blur_pm.a, 0.0001);
        let blur_rgb = clamp(blur_pm.rgb / blur_a, vec3<f32>(0.0), vec3<f32>(1.0));
        let mix_w = clamp(intensity * 2.0, 0.0, 1.0);
        rgb = mix(rgb, blur_rgb, mix_w);
        out_a = mix(scene_pm.a, blur_pm.a, mix_w);
    } else if (kind == 3) {
        // SnowMosaic（电视无信号雪花马赛克，严格对齐 spec_effects_window.md §8.2.1 4 层结构）
        let blur_a = max(blur_pm.a, 0.0001);
        let blur_rgb = clamp(blur_pm.rgb / blur_a, vec3<f32>(0.0), vec3<f32>(1.0));

        // 层 1 + 层 2：冷灰蓝底色 + 高斯模糊融合
        let base_gray = (142.0 + intensity * 38.0) / 255.0;
        let base_blue = (154.0 + intensity * 46.0) / 255.0;
        let default_base = vec3<f32>(base_gray, base_gray + 6.0 / 255.0, base_blue);
        let base_rgb = select(default_base, u_sflt.custom_color.rgb, has_custom);
        let base_mix = select(clamp(0.45 + intensity * 0.55, 0.0, 1.0), clamp(u_sflt.custom_color.a, 0.0, 1.0), has_custom);
        rgb = mix(blur_rgb, base_rgb, base_mix);
        out_a = 1.0;

        // 层 3：程序化噪点（整数哈希 ix*73856093 ^ iy*19349663 ^ t*83492791）
        let px = local_uv * area;
        let t_seed = u32(max(floor(phase * 1000.0), 0.0));

        // 3a. 粗色块
        let coarse_step = max(4.0, 14.0 - intensity * 9.0);
        let c_idx = vec2<u32>(floor(px / coarse_step));
        let n1 = sflt_hash_unit(c_idx.x, c_idx.y, t_seed);
        let n2 = sflt_hash_unit(c_idx.x + 17u, c_idx.y + 31u, t_seed + 7u);
        let coarse_density = 0.16 + intensity * 0.64;
        if (n1 < coarse_density) {
            let block_rgb = vec3<f32>((245.0 + 10.0 * n2) / 255.0, 248.0 / 255.0, 1.0);
            let block_a = (0.12 + intensity * 0.42) * (0.5 + n2 * 0.8);
            rgb = alpha_over_rgb(rgb, block_rgb, block_a);
        }

        // 3b. 雪花圆点
        let flake_step = max(3.0, 8.0 - intensity * 4.8);
        let f_cell = floor(px / flake_step);
        let f_local = px - (f_cell + vec2<f32>(0.5)) * flake_step;
        let f_idx = vec2<u32>(f_cell);
        let fn1 = sflt_hash_unit(f_idx.x + 53u, f_idx.y + 97u, t_seed + 13u);
        let fn2 = sflt_hash_unit(f_idx.x + 113u, f_idx.y + 131u, t_seed + 29u);
        let flake_density = 0.08 + intensity * 0.36;
        let flake_r = 0.5 + fn2 * (1.1 + intensity * 2.2);
        if (fn1 < flake_density && length(f_local) <= flake_r) {
            let flake_a = (0.20 + intensity * 0.48) * (0.45 + 0.7 * fn2);
            rgb = alpha_over_rgb(rgb, vec3<f32>(1.0, 1.0, 1.0), flake_a);
        }

        // 3c. 横向扫描干扰线
        let line_gap = max(2.0, 8.0 - intensity * 5.0);
        let scroll = fract(phase * 10.0) * line_gap;
        let y_mod = fract((px.y + scroll) / line_gap) * line_gap;
        if (y_mod < 1.0) {
            let line_id = u32(max(floor((px.y + scroll) / line_gap), 0.0));
            let ln = sflt_hash_unit(line_id, 19u, t_seed + 41u);
            let line_a = min(0.45, clamp(0.03 + intensity * 0.16, 0.0, 0.35) * (0.6 + ln * 0.9));
            rgb = alpha_over_rgb(rgb, vec3<f32>(230.0 / 255.0, 238.0 / 255.0, 1.0), line_a);
        }

        // 层 4：闪烁冷白光罩 #EAF2FF
        let overlay_a = 0.10 + intensity * 0.30;
        let flicker = 0.65 + 0.35 * (0.5 + 0.5 * sin(81.68140899 * phase));
        let final_a = clamp(overlay_a * flicker, 0.0, 0.9);
        rgb = alpha_over_rgb(rgb, vec3<f32>(234.0 / 255.0, 242.0 / 255.0, 1.0), final_a);
    }

    return vec4<f32>(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * out_a, out_a);
}

// ==================== 10. 故障转场黑底抠像视频着色器（黑底亮度抠像滤镜） ====================

struct GlitchVideoUniform {
    // rect: (x, y, w, h) 目标矩形（虚拟像素坐标，经 u_screen.transform 映射到物理像素）
    rect: vec4<f32>,
    // uv_xform: (uv_scale_x, uv_scale_y, uv_off_x, uv_off_y) 目标矩形内 BoxFit.cover 居中 UV
    uv_xform: vec4<f32>,
    // params: (opacity, is_rgba_mode, 0, 0)
    params: vec4<f32>,
    // color_params: (full_range, is_bt601, is_bt1886, 0.0)
    color_params: vec4<f32>,
};

@group(1) @binding(0)
var<uniform> u_glitch: GlitchVideoUniform;
@group(1) @binding(1)
var t_glitch_y: texture_2d<f32>;
@group(1) @binding(2)
var t_glitch_uv: texture_2d<f32>;
@group(1) @binding(3)
var s_glitch: sampler;

@vertex
fn vs_glitch_video(@builtin(vertex_index) vid: u32) -> FullscreenOut {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0)
    );
    let c = corners[vid];
    let px = u_glitch.rect.xy + c * u_glitch.rect.zw;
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
fn fs_glitch_video(in: FullscreenOut) -> @location(0) vec4<f32> {
    let uv = clamp(in.uv * u_glitch.uv_xform.xy + u_glitch.uv_xform.zw, vec2<f32>(0.0), vec2<f32>(1.0));
    let tex0 = textureSample(t_glitch_y, s_glitch, uv);
    let tex1 = textureSample(t_glitch_uv, s_glitch, uv);
    let is_rgba = u_glitch.params.y > 0.5;
    var rgb = vec3<f32>(0.0);
    if (is_rgba) {
        rgb = select(vec3<f32>(0.0), clamp(tex0.rgb / max(tex0.a, 0.0001), vec3<f32>(0.0), vec3<f32>(1.0)), tex0.a > 0.0001);
    } else {
        rgb = nv12_to_rgb_with_color(tex0.r, tex1.rg, u_glitch.color_params);
    }
    // 黑底抠像精确公式：A' = clamp(R + G + B - 24/255, 0, 1)
    let a = clamp(rgb.r + rgb.g + rgb.b - (24.0 / 255.0), 0.0, 1.0) * clamp(u_glitch.params.x, 0.0, 1.0);
    if (a <= 0.001) {
        discard;
    }
    return vec4<f32>(rgb * a, a);
}

// ==================== 11. 全局最顶层 CRT 扫描线双层合成着色器（Packed-Alpha-Right + W3C Overlay） ====================

struct CrtOverlayUniform {
    // params0: (dynamic_opacity, static_opacity, dyn_is_rgba, top_inset_uv)
    params0: vec4<f32>,
    // dyn_uv_xform: (scale_x, scale_y, off_x, off_y) 适配逻辑半宽 (W/2 x H) 的 BoxFit.cover
    dyn_uv_xform: vec4<f32>,
    // stat_uv_xform: (scale_x, scale_y, off_x, off_y) 适配静态扫描线贴图的 BoxFit.cover
    stat_uv_xform: vec4<f32>,
    // params1: (is_srgb_rt, reserved, 0, 0)
    params1: vec4<f32>,
    // dyn_color_params: (full_range, is_bt601, is_bt1886, 0.0)
    dyn_color_params: vec4<f32>,
};

@group(0) @binding(0)
var<uniform> u_crt: CrtOverlayUniform;
@group(0) @binding(1)
var t_crt_base: texture_2d<f32>;
@group(0) @binding(2)
var t_crt_dyn_y: texture_2d<f32>;
@group(0) @binding(3)
var t_crt_dyn_uv: texture_2d<f32>;
@group(0) @binding(4)
var t_crt_static: texture_2d<f32>;
@group(0) @binding(5)
var s_crt_linear: sampler;
@group(0) @binding(6)
var s_crt_nearest: sampler;
@group(0) @binding(7)
var s_crt_static: sampler;

@fragment
fn fs_crt_overlay(in: FullscreenOut) -> @location(0) vec4<f32> {
    let base_uv = clamp(in.uv, vec2<f32>(0.0), vec2<f32>(1.0));
    let base_pm = textureSample(t_crt_base, s_crt_nearest, base_uv);

    // 顶栏下方内容区域归一化坐标（匹配 Positioned.fill(top: topInset)）
    let top_inset_uv = clamp(u_crt.params0.w, 0.0, 0.999);
    let content_uv = vec2<f32>(
        base_uv.x,
        clamp((base_uv.y - top_inset_uv) / max(1.0 - top_inset_uv, 0.0001), 0.0, 1.0)
    );

    // 预计算 Packed-Alpha-Right 左右半区 UV（带半像素内缩避免中线左右串色）
    let dyn_dims = max(vec2<f32>(textureDimensions(t_crt_dyn_y)), vec2<f32>(2.0, 1.0));
    let dyn_half = vec2<f32>(0.5) / dyn_dims;
    let dyn_cover_uv = clamp(content_uv * u_crt.dyn_uv_xform.xy + u_crt.dyn_uv_xform.zw, vec2<f32>(0.0), vec2<f32>(1.0));
    let uv_rgb = vec2<f32>(
        clamp(dyn_cover_uv.x * 0.5, dyn_half.x, 0.5 - dyn_half.x),
        clamp(dyn_cover_uv.y, dyn_half.y, 1.0 - dyn_half.y)
    );
    let uv_alpha = vec2<f32>(
        clamp(0.5 + dyn_cover_uv.x * 0.5, 0.5 + dyn_half.x, 1.0 - dyn_half.x),
        clamp(dyn_cover_uv.y, dyn_half.y, 1.0 - dyn_half.y)
    );

    let dyn_y_rgb = textureSample(t_crt_dyn_y, s_crt_linear, uv_rgb);
    let dyn_uv_rgb = textureSample(t_crt_dyn_uv, s_crt_linear, uv_rgb);
    let dyn_y_a = textureSample(t_crt_dyn_y, s_crt_linear, uv_alpha);
    let dyn_uv_a = textureSample(t_crt_dyn_uv, s_crt_linear, uv_alpha);

    let stat_uv = clamp(content_uv * u_crt.stat_uv_xform.xy + u_crt.stat_uv_xform.zw, vec2<f32>(0.0), vec2<f32>(1.0));
    let stat_pm = textureSample(t_crt_static, s_crt_static, stat_uv);

    // 顶栏保护区域不叠加 CRT 扫描线
    if (base_uv.y < top_inset_uv) {
        return base_pm;
    }

    let is_srgb_rt = u_crt.params1.x > 0.5;
    let base_a = max(base_pm.a, 0.0001);
    var dst_rgb = clamp(base_pm.rgb / base_a, vec3<f32>(0.0), vec3<f32>(1.0));
    // 若渲染目标为 sRGB 格式，采样结果已自动线性化；先转回 sRGB 空间执行标准 W3C Overlay 混合，避免对比度缩水
    if (is_srgb_rt) {
        dst_rgb = linear_to_srgb(dst_rgb);
    }

    // 第 1 层：动态扫描线视频（Packed-Alpha-Right + 标准 W3C Overlay，先于静态扫描线合成）
    let dyn_op = clamp(u_crt.params0.x, 0.0, 1.0);
    if (dyn_op > 0.001) {
        let dyn_is_rgba = u_crt.params0.z > 0.5;
        var dyn_rgb = vec3<f32>(0.0);
        var dyn_mask_a = 0.0;
        if (dyn_is_rgba) {
            let a_left = max(dyn_y_rgb.a, 0.0001);
            let a_right = max(dyn_y_a.a, 0.0001);
            dyn_rgb = clamp(dyn_y_rgb.rgb / a_left, vec3<f32>(0.0), vec3<f32>(1.0));
            let right_rgb = clamp(dyn_y_a.rgb / a_right, vec3<f32>(0.0), vec3<f32>(1.0));
            dyn_mask_a = dot(right_rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        } else {
            dyn_rgb = nv12_to_rgb_with_color(dyn_y_rgb.r, dyn_uv_rgb.rg, u_crt.dyn_color_params);
            let alpha_color_params = vec4<f32>(u_crt.dyn_color_params.xy, 0.0, 0.0);
            let right_rgb = nv12_to_rgb_with_color(dyn_y_a.r, dyn_uv_a.rg, alpha_color_params);
            dyn_mask_a = dot(right_rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
        }
        let eff_dyn_a = clamp(dyn_mask_a, 0.0, 1.0) * dyn_op;
        dst_rgb = blend_overlay_rgb(dst_rgb, dyn_rgb, eff_dyn_a);
    }

    // 第 2 层：静态扫描线纹理（标准 W3C Overlay，彻底消除暗部抬灰与全屏灰白雾）
    let stat_op = clamp(u_crt.params0.y, 0.0, 1.0);
    if (stat_op > 0.001 && stat_pm.a > 0.0001) {
        let stat_rgb = clamp(stat_pm.rgb / stat_pm.a, vec3<f32>(0.0), vec3<f32>(1.0));
        let eff_stat_a = clamp(stat_pm.a * stat_op, 0.0, 1.0);
        dst_rgb = blend_overlay_rgb(dst_rgb, stat_rgb, eff_stat_a);
    }

    if (is_srgb_rt) {
        dst_rgb = srgb_to_linear(dst_rgb);
    }
    return vec4<f32>(clamp(dst_rgb, vec3<f32>(0.0), vec3<f32>(1.0)) * base_pm.a, base_pm.a);
}
