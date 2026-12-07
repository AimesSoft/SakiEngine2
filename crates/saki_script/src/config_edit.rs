//! SKS 配置文件（`poses.sks` / `animation.sks`）保留注释的格式化、校验、增改与删除工具。

use crate::ast::{SksAnimKeyframe, SksAnimationDecl, SksPoseDecl};
use crate::sks::strip_line_comment_outside_quotes;

/// `poses.sks` 支持的锚点枚举值。
pub const SKS_POSE_ANCHORS: &[&str] = &[
    "topLeft",
    "topCenter",
    "topRight",
    "centerLeft",
    "center",
    "centerRight",
    "bottomLeft",
    "bottomCenter",
    "bottomRight",
    "auto",
];

/// `animation.sks` 支持的关键帧插值器 / 动作类型。
pub const SKS_ANIM_WARPERS: &[&str] = &["ease", "easein", "easeout", "linear", "hold"];

/// 校验 SKS 配置项标识（pose id / animation name）：
/// - 非空
/// - 不能包含空白字符、冒号 `:`、双引号 `"`、斜杠 `/` 或 `\`
/// - 首字符不能为数字或 `-`（允许 ASCII 字母、`_` 或非 ASCII 字符开头）
/// - 后续字符仅允许字母、数字、`_`、`-`
pub fn validate_sks_config_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("标识符不能为空".to_string());
    }
    for ch in id.chars() {
        if ch.is_whitespace() {
            return Err(format!("标识符 `{id}` 不能包含空白字符"));
        }
        if matches!(ch, ':' | '"' | '/' | '\\') {
            return Err(format!("标识符 `{id}` 不能包含 `{ch}`"));
        }
    }
    let mut chars = id.chars();
    let first = chars.next().expect("non-empty checked above");
    if first.is_ascii_digit() || first.is_numeric() || first == '-' {
        return Err(format!("标识符 `{id}` 不能以数字或 `-` 开头"));
    }
    let valid_first = first.is_ascii_alphabetic() || first == '_' || !first.is_ascii();
    if !valid_first {
        return Err(format!(
            "标识符 `{id}` 首字符 `{first}` 不合法（仅允许字母、`_` 或非 ASCII 字符）"
        ));
    }
    for ch in chars {
        let valid_rest = ch.is_alphanumeric() || ch == '_' || ch == '-';
        if !valid_rest {
            return Err(format!(
                "标识符 `{id}` 包含非法字符 `{ch}`（仅允许字母、数字、`_`、`-`）"
            ));
        }
    }
    Ok(())
}

/// 格式化 SKS 浮点数：最多保留 3 位小数、去除无意义尾零，避免输出 `-0`。
pub fn format_sks_float(v: f64) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let mut s = format!("{v:.3}");
    if s.contains('.') {
        while s.ends_with('0') {
            s.pop();
        }
        if s.ends_with('.') {
            s.pop();
        }
    }
    if s == "-0" || s.is_empty() {
        "0".to_string()
    } else {
        s
    }
}

/// 格式化带正负号的 SKS 动画属性增量（如 `+0`、`+0.3`、`-0.05`）。
pub fn format_sks_signed_delta(v: f64) -> String {
    let formatted = format_sks_float(v);
    if formatted.starts_with('-') {
        formatted
    } else {
        format!("+{formatted}")
    }
}

/// 将 `SksPoseDecl` 格式化为标准 `poses.sks` 单行声明。
pub fn format_sks_pose_line(pose: &SksPoseDecl) -> String {
    let anchor = if pose.anchor.trim().is_empty() {
        "bottomCenter"
    } else {
        pose.anchor.trim()
    };
    format!(
        "{}: scale={} xcenter={} ycenter={} anchor={}",
        pose.id.trim(),
        format_sks_float(pose.scale),
        format_sks_float(pose.xcenter),
        format_sks_float(pose.ycenter),
        anchor,
    )
}

fn parse_pose_line_id(raw_line: &str) -> Option<&str> {
    let no_bom = raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line);
    let clean = strip_line_comment_outside_quotes(no_bom).trim();
    if clean.is_empty() || clean.starts_with("//") {
        return None;
    }
    let (id_raw, _) = clean.split_once(':')?;
    let id = id_raw.trim();
    if id.is_empty() { None } else { Some(id) }
}

fn detect_eol(text: &str) -> &'static str {
    if text.contains("\r\n") { "\r\n" } else { "\n" }
}

fn join_lines(lines: &[String], eol: &str, trailing_newline: bool) -> String {
    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join(eol);
    if trailing_newline {
        out.push_str(eol);
    }
    out
}

/// 在 `poses.sks` 文本中新增或原地更新指定站位定义，完整保留所有注释与其他站位。
///
/// - 若 `text` 为空或仅含空白，自动初始化 `//pos//\n`。
/// - 若 `text` 非空但无 `//pos//` 头，保留原文不强行插入头标记。
/// - 若存在与 `original_id`（优先）或 `pose.id` 匹配的站位行，原地替换；否则在末尾追加。
pub fn upsert_pose_in_sks_text(text: &str, original_id: Option<&str>, pose: &SksPoseDecl) -> String {
    let formatted_line = format_sks_pose_line(pose);
    if text.trim().is_empty() {
        return format!("//pos//\n{formatted_line}\n");
    }

    let eol = detect_eol(text);
    let had_trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let pose_id = pose.id.trim();

    let target_idx = original_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|orig| lines.iter().position(|l| parse_pose_line_id(l) == Some(orig)))
        .or_else(|| lines.iter().position(|l| parse_pose_line_id(l) == Some(pose_id)));

    if let Some(idx) = target_idx {
        lines[idx] = formatted_line;
        join_lines(&lines, eol, had_trailing_newline)
    } else {
        lines.push(formatted_line);
        join_lines(&lines, eol, true)
    }
}

/// 从 `poses.sks` 文本中删除指定 `id` 的站位定义行，保留所有注释与其余站位。
pub fn delete_pose_in_sks_text(text: &str, id: &str) -> String {
    let target = id.trim();
    if text.is_empty() || target.is_empty() {
        return text.to_string();
    }

    let eol = detect_eol(text);
    let had_trailing_newline = text.ends_with('\n');
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let kept: Vec<String> = lines
        .into_iter()
        .filter(|l| parse_pose_line_id(l) != Some(target))
        .collect();

    join_lines(&kept, eol, had_trailing_newline)
}

fn format_anim_keyframe_line(kf: &SksAnimKeyframe) -> String {
    let dur = format_sks_float(kf.duration.max(0.0));
    let raw_kind = kf.kind.trim().to_ascii_lowercase();
    if raw_kind == "hold" {
        return format!("hold {dur}");
    }

    let props: Vec<String> = kf
        .properties
        .iter()
        .filter_map(|(k, v)| {
            let key = k.trim();
            if key.is_empty() {
                None
            } else {
                Some(format!("{key}{}", format_sks_signed_delta(*v)))
            }
        })
        .collect();

    if props.is_empty() {
        return format!("hold {dur}");
    }

    let kind = match raw_kind.as_str() {
        "ease" | "easein" | "easeout" | "linear" => raw_kind.as_str(),
        _ => "ease",
    };
    format!("{kind} {dur} {}", props.join(" "))
}

/// 将 `SksAnimationDecl` 格式化为标准 `animation.sks` 动画块文本（不含末尾多余换行）。
pub fn format_sks_animation_block(anim: &SksAnimationDecl) -> String {
    let mut lines = Vec::new();
    lines.push(anim.name.trim().to_string());

    let profile = anim.profile.trim();
    if !profile.is_empty() && profile != "saki" {
        lines.push(format!("profile {profile}"));
    }

    for (prop, val) in &anim.preset_properties {
        let key = prop.trim();
        if !key.is_empty() {
            lines.push(format!("{key}{}", format_sks_signed_delta(*val)));
        }
    }

    for kf in &anim.keyframes {
        lines.push(format_anim_keyframe_line(kf));
    }

    lines.join("\n")
}

fn is_word_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

fn is_anim_prop_delta(token: &str) -> bool {
    let Some(op_idx) = token.find(['+', '-']) else {
        return false;
    };
    if op_idx == 0 {
        return false;
    }
    let name = &token[..op_idx];
    if !is_word_ident(name) {
        return false;
    }
    token[op_idx + 1..].parse::<f64>().is_ok()
}

fn is_animation_body_line(trimmed: &str) -> bool {
    if trimmed.strip_prefix("profile ").is_some() {
        return true;
    }
    if is_anim_prop_delta(trimmed) {
        return true;
    }
    let Some(first) = trimmed.split_whitespace().next() else {
        return false;
    };
    matches!(first, "ease" | "easein" | "easeout" | "linear" | "hold")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AnimationBlockSpan {
    name: String,
    start_line: usize,
    end_line: usize,
}

fn locate_animation_blocks(lines: &[String]) -> Vec<AnimationBlockSpan> {
    let mut blocks: Vec<AnimationBlockSpan> = Vec::new();
    let mut current: Option<AnimationBlockSpan> = None;

    for (idx, raw_line) in lines.iter().enumerate() {
        let no_bom = if idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line.as_str()
        };
        let trimmed = strip_line_comment_outside_quotes(no_bom).trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }

        if is_animation_body_line(trimmed) {
            if let Some(cur) = current.as_mut() {
                cur.end_line = idx;
            }
            continue;
        }

        if let Some(prev) = current.take() {
            blocks.push(prev);
        }
        current = Some(AnimationBlockSpan {
            name: trimmed.to_string(),
            start_line: idx,
            end_line: idx,
        });
    }

    if let Some(last) = current.take() {
        blocks.push(last);
    }

    blocks
}

/// 在 `animation.sks` 文本中新增或原地更新指定动画块，完整保留所有注释与其他动画块。
///
/// - 若 `text` 为空或仅含空白，自动初始化 `//animation//\n`。
/// - 若命中 `original_name`（优先）或 `anim.name`，原地替换该动画块；否则空一行后追加至末尾。
pub fn upsert_animation_in_sks_text(
    text: &str,
    original_name: Option<&str>,
    anim: &SksAnimationDecl,
) -> String {
    let block = format_sks_animation_block(anim);
    if text.trim().is_empty() {
        return format!("//animation//\n{block}\n");
    }

    let eol = detect_eol(text);
    let had_trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let block_lines: Vec<String> = block.lines().map(str::to_string).collect();
    let blocks = locate_animation_blocks(&lines);
    let anim_name = anim.name.trim();

    let target = original_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|orig| blocks.iter().find(|b| b.name == orig))
        .or_else(|| blocks.iter().find(|b| b.name == anim_name))
        .cloned();

    if let Some(span) = target {
        lines.splice(span.start_line..=span.end_line, block_lines);
        join_lines(&lines, eol, had_trailing_newline)
    } else {
        if lines.last().is_some_and(|l| !l.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.extend(block_lines);
        join_lines(&lines, eol, true)
    }
}

/// 从 `animation.sks` 文本中删除指定 `name` 的动画块，完整保留所有注释与其他动画块。
pub fn delete_animation_in_sks_text(text: &str, name: &str) -> String {
    let target = name.trim();
    if text.is_empty() || target.is_empty() {
        return text.to_string();
    }

    let eol = detect_eol(text);
    let had_trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let blocks: Vec<AnimationBlockSpan> = locate_animation_blocks(&lines)
        .into_iter()
        .filter(|b| b.name == target)
        .collect();

    if blocks.is_empty() {
        return text.to_string();
    }

    for span in blocks.into_iter().rev() {
        lines.drain(span.start_line..=span.end_line);
        // 清理紧邻删除位置的冗余空行（不触碰任何注释或正文行）
        if span.start_line < lines.len()
            && lines[span.start_line].trim().is_empty()
            && (span.start_line == 0 || lines[span.start_line - 1].trim().is_empty())
        {
            lines.remove(span.start_line);
        } else if span.start_line == lines.len()
            && span.start_line > 0
            && lines[span.start_line - 1].trim().is_empty()
        {
            lines.remove(span.start_line - 1);
        }
    }

    join_lines(&lines, eol, had_trailing_newline)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Stmt;
    use crate::sks::parse_sks_file;

    fn extract_poses(src: &str) -> Vec<SksPoseDecl> {
        let sf = parse_sks_file("GameScript/configs/poses.sks", src).expect("parse poses.sks");
        sf.statements
            .into_iter()
            .filter_map(|n| match n.stmt {
                Stmt::SksPoseDecl(p) => Some(p),
                _ => None,
            })
            .collect()
    }

    fn extract_animations(src: &str) -> Vec<SksAnimationDecl> {
        let sf = parse_sks_file("GameScript/configs/animation.sks", src)
            .expect("parse animation.sks");
        sf.statements
            .into_iter()
            .filter_map(|n| match n.stmt {
                Stmt::SksAnimationDecl(a) => Some(a),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn validate_config_id_accepts_existing_and_unicode_and_rejects_invalid() {
        for valid in [
            "cp2zoom",
            "cp2_005",
            "xiayo1posezoom",
            "cp2from_right2_to_center",
            "pose-1",
            "_internal_pose",
            "左侧站位_1",
            "中心-远景",
        ] {
            assert!(
                validate_sks_config_id(valid).is_ok(),
                "expected `{valid}` to be valid"
            );
        }

        for invalid in [
            "",
            "   ",
            "1pose",
            "-pose",
            "pose 1",
            "pose\t1",
            "pose:1",
            "pose\"1",
            "pose/1",
            "pose\\1",
            "pose+1",
            "pose.1",
            "!pose",
        ] {
            assert!(
                validate_sks_config_id(invalid).is_err(),
                "expected `{invalid}` to be rejected"
            );
        }
    }

    #[test]
    fn format_float_and_signed_delta_handles_precision_and_negative_zero() {
        assert_eq!(format_sks_float(1.6), "1.6");
        assert_eq!(format_sks_float(0.5), "0.5");
        assert_eq!(format_sks_float(1.0), "1");
        assert_eq!(format_sks_float(10.0), "10");
        assert_eq!(format_sks_float(0.0), "0");
        assert_eq!(format_sks_float(-0.0), "0");
        assert_eq!(format_sks_float(-0.0001), "0");
        assert_eq!(format_sks_float(0.1234), "0.123");
        assert_eq!(format_sks_float(0.1236), "0.124");
        assert_eq!(format_sks_float(-0.05), "-0.05");
        assert_eq!(format_sks_float(f64::NAN), "0");

        assert_eq!(format_sks_signed_delta(0.0), "+0");
        assert_eq!(format_sks_signed_delta(-0.0), "+0");
        assert_eq!(format_sks_signed_delta(-0.0002), "+0");
        assert_eq!(format_sks_signed_delta(0.3), "+0.3");
        assert_eq!(format_sks_signed_delta(-0.05), "-0.05");
        assert_eq!(format_sks_signed_delta(1.0), "+1");
    }

    #[test]
    fn pose_empty_init_create_edit_rename_delete_and_roundtrip() {
        let p1 = SksPoseDecl {
            id: "cp2zoom".into(),
            scale: 1.6,
            xcenter: 0.5,
            ycenter: 0.85,
            anchor: "bottomCenter".into(),
        };
        assert_eq!(
            format_sks_pose_line(&p1),
            "cp2zoom: scale=1.6 xcenter=0.5 ycenter=0.85 anchor=bottomCenter"
        );

        // 1. 空文件与纯空白文件自动带 //pos// 头
        let text = upsert_pose_in_sks_text("   \n\t ", None, &p1);
        assert_eq!(
            text,
            "//pos//\ncp2zoom: scale=1.6 xcenter=0.5 ycenter=0.85 anchor=bottomCenter\n"
        );
        assert_eq!(extract_poses(&text), vec![p1.clone()]);

        // 2. 含注释与多站位：原地编辑、重命名、新增、删除均保留注释与顺序
        let initial = "\
//pos//
// 主角站位组
cp2zoom: scale=1.6 xcenter=0.5 ycenter=0.85 anchor=bottomCenter
// 侧边站位
cp2_005: scale=1.2 xcenter=0.25 ycenter=1 anchor=centerLeft
";
        let edited_p1 = SksPoseDecl {
            id: "cp2zoom".into(),
            scale: 1.8,
            xcenter: 0.55,
            ycenter: 0.9,
            anchor: "center".into(),
        };
        let after_edit = upsert_pose_in_sks_text(initial, None, &edited_p1);
        assert_eq!(
            after_edit,
            "\
//pos//
// 主角站位组
cp2zoom: scale=1.8 xcenter=0.55 ycenter=0.9 anchor=center
// 侧边站位
cp2_005: scale=1.2 xcenter=0.25 ycenter=1 anchor=centerLeft
"
        );

        // 重命名（优先匹配 original_id 并原地替换）
        let renamed_p2 = SksPoseDecl {
            id: "xiayo1posezoom".into(),
            scale: 1.35,
            xcenter: 0.75,
            ycenter: 1.0,
            anchor: "bottomRight".into(),
        };
        let after_rename = upsert_pose_in_sks_text(&after_edit, Some("cp2_005"), &renamed_p2);
        assert_eq!(
            after_rename,
            "\
//pos//
// 主角站位组
cp2zoom: scale=1.8 xcenter=0.55 ycenter=0.9 anchor=center
// 侧边站位
xiayo1posezoom: scale=1.35 xcenter=0.75 ycenter=1 anchor=bottomRight
"
        );

        // 追加新站位
        let p3 = SksPoseDecl {
            id: "cp2from_right2_to_center".into(),
            scale: 1.0,
            xcenter: 0.5,
            ycenter: 1.0,
            anchor: "auto".into(),
        };
        let after_append = upsert_pose_in_sks_text(&after_rename, None, &p3);
        let parsed = extract_poses(&after_append);
        assert_eq!(parsed, vec![edited_p1.clone(), renamed_p2.clone(), p3.clone()]);
        assert!(after_append.contains("// 主角站位组"));
        assert!(after_append.contains("// 侧边站位"));

        // 删除指定站位并保留其余注释和定义
        let after_delete = delete_pose_in_sks_text(&after_append, "xiayo1posezoom");
        assert_eq!(
            after_delete,
            "\
//pos//
// 主角站位组
cp2zoom: scale=1.8 xcenter=0.55 ycenter=0.9 anchor=center
// 侧边站位
cp2from_right2_to_center: scale=1 xcenter=0.5 ycenter=1 anchor=auto
"
        );
        assert_eq!(extract_poses(&after_delete), vec![edited_p1, p3]);
    }

    #[test]
    fn pose_non_empty_without_header_preserves_original_text() {
        let raw = "// 自定义头\npose_a: scale=1 xcenter=0.5 ycenter=1 anchor=center";
        let p_b = SksPoseDecl {
            id: "pose_b".into(),
            scale: 1.25,
            xcenter: 0.3,
            ycenter: 0.9,
            anchor: "topLeft".into(),
        };
        let out = upsert_pose_in_sks_text(raw, None, &p_b);
        assert!(!out.starts_with("//pos//"));
        assert_eq!(
            out,
            "// 自定义头\npose_a: scale=1 xcenter=0.5 ycenter=1 anchor=center\npose_b: scale=1.25 xcenter=0.3 ycenter=0.9 anchor=topLeft\n"
        );
        assert_eq!(extract_poses(&out).len(), 2);
    }

    #[test]
    fn animation_format_and_empty_keyframe_degradation() {
        let anim = SksAnimationDecl {
            name: "dramatic_zoom".into(),
            profile: "cinematic".into(),
            preset_properties: vec![("alpha".into(), -0.5), ("xcenter".into(), 0.1)],
            keyframes: vec![
                SksAnimKeyframe {
                    kind: "easein".into(),
                    duration: 0.25,
                    properties: vec![("alpha".into(), 0.0), ("scale".into(), 0.3)],
                },
                SksAnimKeyframe {
                    kind: "hold".into(),
                    duration: 0.1,
                    properties: vec![],
                },
                SksAnimKeyframe {
                    // 非 hold 但属性为空时应退化为 hold 保证合法可解析
                    kind: "linear".into(),
                    duration: 0.15,
                    properties: vec![],
                },
                SksAnimKeyframe {
                    kind: "easeout".into(),
                    duration: 0.3,
                    properties: vec![("scale".into(), -0.05)],
                },
            ],
        };

        let block = format_sks_animation_block(&anim);
        assert_eq!(
            block,
            "\
dramatic_zoom
profile cinematic
alpha-0.5
xcenter+0.1
easein 0.25 alpha+0 scale+0.3
hold 0.1
hold 0.15
easeout 0.3 scale-0.05"
        );

        let full = upsert_animation_in_sks_text("", None, &anim);
        assert!(full.starts_with("//animation//\n"));
        let parsed = extract_animations(&full);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, "dramatic_zoom");
        assert_eq!(parsed[0].profile, "cinematic");
        assert_eq!(parsed[0].preset_properties, anim.preset_properties);
        assert_eq!(parsed[0].keyframes.len(), 4);
        assert_eq!(parsed[0].keyframes[2].kind, "hold");
        assert!((parsed[0].keyframes[2].duration - 0.15).abs() < 1e-6);
    }

    #[test]
    fn animation_default_saki_profile_omitted_and_roundtrips() {
        let anim = SksAnimationDecl {
            name: "jump".into(),
            profile: "saki".into(),
            preset_properties: vec![],
            keyframes: vec![
                SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.2,
                    properties: vec![("ycenter".into(), -0.05)],
                },
                SksAnimKeyframe {
                    kind: "ease".into(),
                    duration: 0.2,
                    properties: vec![("ycenter".into(), 0.0)],
                },
            ],
        };
        let block = format_sks_animation_block(&anim);
        assert!(!block.contains("profile "));
        assert_eq!(block, "jump\nease 0.2 ycenter-0.05\nease 0.2 ycenter+0");

        let full = upsert_animation_in_sks_text("   ", None, &anim);
        assert_eq!(extract_animations(&full), vec![anim]);
    }

    #[test]
    fn animation_upsert_rename_delete_preserves_comments_and_other_blocks() {
        let initial = "\
//animation//
// 基础弹跳
jump
ease 0.2 ycenter-0.05
ease 0.2 ycenter+0

// 入场滑动
slide_in
xcenter-0.2
// 内部注释
easeout 0.4 xcenter+0
hold 0.05

// 尾部注释
";
        // 1. 原地更新 jump，不破坏前后注释和 slide_in
        let updated_jump = SksAnimationDecl {
            name: "jump".into(),
            profile: "saki".into(),
            preset_properties: vec![],
            keyframes: vec![
                SksAnimKeyframe {
                    kind: "easeout".into(),
                    duration: 0.15,
                    properties: vec![("ycenter".into(), -0.08)],
                },
                SksAnimKeyframe {
                    kind: "easein".into(),
                    duration: 0.15,
                    properties: vec![("ycenter".into(), 0.0)],
                },
            ],
        };
        let after_edit = upsert_animation_in_sks_text(initial, None, &updated_jump);
        assert_eq!(
            after_edit,
            "\
//animation//
// 基础弹跳
jump
easeout 0.15 ycenter-0.08
easein 0.15 ycenter+0

// 入场滑动
slide_in
xcenter-0.2
// 内部注释
easeout 0.4 xcenter+0
hold 0.05

// 尾部注释
"
        );

        // 2. 重命名 slide_in -> cp2from_right2_to_center
        let renamed_slide = SksAnimationDecl {
            name: "cp2from_right2_to_center".into(),
            profile: "renpy".into(),
            preset_properties: vec![("xcenter".into(), 0.3)],
            keyframes: vec![SksAnimKeyframe {
                kind: "ease".into(),
                duration: 0.35,
                properties: vec![("xcenter".into(), 0.0)],
            }],
        };
        let after_rename =
            upsert_animation_in_sks_text(&after_edit, Some("slide_in"), &renamed_slide);
        assert_eq!(
            after_rename,
            "\
//animation//
// 基础弹跳
jump
easeout 0.15 ycenter-0.08
easein 0.15 ycenter+0

// 入场滑动
cp2from_right2_to_center
profile renpy
xcenter+0.3
ease 0.35 xcenter+0

// 尾部注释
"
        );

        // 3. 追加全新动画块（空一行追加到末尾）
        let appended = SksAnimationDecl {
            name: "pulse".into(),
            profile: "saki".into(),
            preset_properties: vec![],
            keyframes: vec![
                SksAnimKeyframe {
                    kind: "linear".into(),
                    duration: 0.1,
                    properties: vec![("scale".into(), 0.05)],
                },
                SksAnimKeyframe {
                    kind: "linear".into(),
                    duration: 0.1,
                    properties: vec![("scale".into(), 0.0)],
                },
            ],
        };
        let after_append = upsert_animation_in_sks_text(&after_rename, None, &appended);
        assert!(after_append.contains("// 基础弹跳"));
        assert!(after_append.contains("// 入场滑动"));
        assert!(after_append.contains("// 尾部注释"));
        let parsed = extract_animations(&after_append);
        assert_eq!(
            parsed,
            vec![updated_jump.clone(), renamed_slide.clone(), appended.clone()]
        );

        // 4. 删除中间块 cp2from_right2_to_center，其余块与注释完整保留
        let after_delete_mid =
            delete_animation_in_sks_text(&after_append, "cp2from_right2_to_center");
        assert!(after_delete_mid.contains("// 基础弹跳"));
        assert!(after_delete_mid.contains("// 入场滑动"));
        assert!(after_delete_mid.contains("// 尾部注释"));
        assert_eq!(
            extract_animations(&after_delete_mid),
            vec![updated_jump.clone(), appended.clone()]
        );

        // 5. 删除末尾块 pulse，无多余尾部空行残留
        let after_delete_last = delete_animation_in_sks_text(&after_delete_mid, "pulse");
        assert_eq!(extract_animations(&after_delete_last), vec![updated_jump]);
        assert!(after_delete_last.contains("// 尾部注释"));

        // 6. 删除不存在的名称时原文完全不变
        assert_eq!(
            delete_animation_in_sks_text(&after_delete_last, "nonexistent"),
            after_delete_last
        );
    }
}
