//! SKS 行内多语言文本解析（对齐原版 `ScriptTextLocalizer`）与富文本标签解析（对齐 `RichTextParser`）。
//!
//! - 多语言标签：`/zhs 简体/ /zhc 繁體/ /en English/ /jp 日本語/ /ko 한국어/`，
//!   同时兼容渐进写法 `"你好 /en Hello/"` 与紧贴写法 `...//en .../`。
//! - 富文本标签：`[size=1.3]...[/size]`、`[w=1.0]`、`[pass]...[/pass]`，
//!   以及多语言片段内的全角闭合 `[／size]`、`[／pass]`。

use std::ops::Range;

use serde::{Deserialize, Serialize};

pub const DEFAULT_SCRIPT_LANGUAGE: &str = "zhs";

pub const ALL_SCRIPT_LANGUAGES: &[(&str, &str, &str)] = &[
    ("zhs", "简体中文", "简"),
    ("zhc", "繁體中文", "繁"),
    ("en", "English", "英"),
    ("jp", "日本語", "日"),
    ("ko", "한국어", "韩"),
];

/// 返回语言标签对应的完整显示名称（例如 `"en"` -> `"English"`）。
pub fn language_display_name(tag: &str) -> &'static str {
    let Some(norm) = normalize_language_tag(tag) else {
        return "";
    };
    ALL_SCRIPT_LANGUAGES
        .iter()
        .find(|(t, _, _)| *t == norm)
        .map(|(_, name, _)| *name)
        .unwrap_or("")
}

/// 返回语言标签对应的单字简称（例如 `"zhs"` -> `"简"`）。
pub fn language_short_label(tag: &str) -> &'static str {
    let Some(norm) = normalize_language_tag(tag) else {
        return "";
    };
    ALL_SCRIPT_LANGUAGES
        .iter()
        .find(|(t, _, _)| *t == norm)
        .map(|(_, _, short)| *short)
        .unwrap_or("")
}

/// 规范化语言标签到引擎内部主标签（`zhs` / `zhc` / `en` / `jp` / `ko`）。
pub fn normalize_language_tag(raw: &str) -> Option<&'static str> {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    match cleaned.as_str() {
        "zhs" | "zhhans" | "zhcn" | "sc" | "chs" => Some("zhs"),
        "zhc" | "zht" | "zhhant" | "zhtw" | "zhtc" | "tc" | "cht" => Some("zhc"),
        "en" | "eng" | "enus" | "engb" => Some("en"),
        "jp" | "ja" | "jpn" | "jajp" => Some("jp"),
        "ko" | "kr" | "kor" | "kokr" => Some("ko"),
        _ => None,
    }
}

/// 将语言标签映射为 `parley` / BCP-47 Locale 字符串（用于字形 `locl` 特性）。
pub fn bcp47_locale_for_lang(lang: &str) -> &'static str {
    match normalize_language_tag(lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE) {
        "zhc" => "zh-Hant-TW",
        "en" => "en-US",
        "jp" => "ja-JP",
        "ko" => "ko-KR",
        _ => "zh-Hans-CN",
    }
}

fn is_tag_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// 解析 SKS 行内多语言文本，返回 `selected_lang` 对应的文案（缺失时按 `default_lang` 回退）。
pub fn resolve_localized_text(text: &str, selected_lang: &str, default_lang: &str) -> String {
    if text.is_empty() || !text.contains('/') {
        return text.to_string();
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut plain_buf = String::new();
    let mut tagged_order: Vec<&'static str> = Vec::new();
    let mut tagged_texts: std::collections::HashMap<&'static str, String> =
        std::collections::HashMap::new();
    let mut has_tagged = false;

    let mut cursor = 0usize;
    while cursor < len {
        let Some(rel_slash) = text[cursor..].find('/') else {
            plain_buf.push_str(&text[cursor..]);
            break;
        };
        let slash_idx = cursor + rel_slash;
        if slash_idx > cursor {
            plain_buf.push_str(&text[cursor..slash_idx]);
        }

        let mut tag_end = slash_idx + 1;
        while tag_end < len && is_tag_char(bytes[tag_end]) {
            tag_end += 1;
        }
        if tag_end == slash_idx + 1 {
            plain_buf.push('/');
            cursor = slash_idx + 1;
            continue;
        }

        let raw_tag = &text[slash_idx + 1..tag_end];
        let Some(canonical_tag) = normalize_language_tag(raw_tag) else {
            plain_buf.push('/');
            cursor = slash_idx + 1;
            continue;
        };

        // 查找闭合 `/`，自动跳过富文本闭合标记 `[/size]` / `[/pass]` 内部的 `/`（同时 100% 兼容全角 `[／size]` / `[／pass]`）
        let mut search_from = tag_end;
        let mut found_close = None;
        while let Some(rel_close) = text[search_from..].find('/') {
            let idx = search_from + rel_close;
            let is_rich_closer = idx > tag_end
                && bytes[idx - 1] == b'['
                && (text[idx..].starts_with("/size]") || text[idx..].starts_with("/pass]"));
            if is_rich_closer {
                search_from = idx + 1;
                continue;
            }
            found_close = Some(idx);
            break;
        }
        let Some(close_idx) = found_close else {
            plain_buf.push_str(&text[slash_idx..]);
            break;
        };
        let tagged_slice = text[tag_end..close_idx].trim_start();
        if !tagged_texts.contains_key(canonical_tag) {
            tagged_order.push(canonical_tag);
        }
        tagged_texts
            .entry(canonical_tag)
            .or_default()
            .push_str(tagged_slice);
        has_tagged = true;
        cursor = close_idx + 1;
    }

    if !has_tagged {
        return text.to_string();
    }

    let selected = normalize_language_tag(selected_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let default_tag = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);

    if let Some(val) = tagged_texts.get(selected) {
        if !val.is_empty() {
            return val.clone();
        }
    }

    let plain_has_content = !plain_buf.trim().is_empty();
    if selected == default_tag && plain_has_content {
        return plain_buf;
    }

    if let Some(val) = tagged_texts.get(default_tag) {
        if !val.is_empty() {
            return val.clone();
        }
    }

    if plain_has_content {
        return plain_buf;
    }

    if let Some(first_tag) = tagged_order.first() {
        if let Some(val) = tagged_texts.get(first_tag) {
            return val.clone();
        }
    }

    text.to_string()
}

/// 富文本解析后的逻辑片段（支持 `[size=...]`, `[w=...]`, `[pass]...[/pass]`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RichTextSegment {
    pub text: String,
    /// 字号倍率（`None` 表示 1.0 原字号）。
    pub size_multiplier: Option<f32>,
    /// 等待停顿秒数（打字机走到此处时暂停对应秒数）。
    pub wait_seconds: Option<f32>,
    /// 是否瞬显（`[pass]...[/pass]` 内的字符跳过打字机直接全部显现）。
    pub instant: bool,
}

/// 将语言片段内避免 `/` 冲突的全角闭合标签归一化为标准半角标签。
pub fn normalize_rich_closing_tags(text: &str) -> String {
    text.replace("[／size]", "[/size]")
        .replace("[／pass]", "[/pass]")
}

/// 剥离所有 SKS 富文本控制标签，得到供显示/排版/搜索使用的纯文本。
pub fn clean_rich_text(text: &str) -> String {
    let segs = parse_rich_text_segments(text);
    let mut out = String::with_capacity(text.len());
    for seg in segs {
        out.push_str(&seg.text);
    }
    out
}

/// 完整解析 SKS 富文本标签（`[size=...]...[/size]`、`[w=...]`、`[pass]...[/pass]`）。
pub fn parse_rich_text_segments(raw: &str) -> Vec<RichTextSegment> {
    let text = normalize_rich_closing_tags(raw);
    if !text.contains('[') {
        if text.is_empty() {
            return Vec::new();
        }
        return vec![RichTextSegment {
            text,
            size_multiplier: None,
            wait_seconds: None,
            instant: false,
        }];
    }

    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut plain_start = 0usize;

    let flush_plain = |out: &mut Vec<RichTextSegment>, s: &str| {
        if !s.is_empty() {
            out.push(RichTextSegment {
                text: s.to_string(),
                size_multiplier: None,
                wait_seconds: None,
                instant: false,
            });
        }
    };

    while pos < len {
        if bytes[pos] != b'[' {
            pos += 1;
            continue;
        }
        let rest = &text[pos..];

        // 1. [size=1.3]...[/size]
        if let Some(after_prefix) = rest.strip_prefix("[size=") {
            if let Some(close_bracket) = after_prefix.find(']') {
                let num_str = &after_prefix[..close_bracket];
                if let Ok(mult) = num_str.trim().parse::<f32>() {
                    let body_start = pos + 6 + close_bracket + 1;
                    if let Some(rel_end) = text[body_start..].find("[/size]") {
                        flush_plain(&mut out, &text[plain_start..pos]);
                        let inner = &text[body_start..body_start + rel_end];
                        parse_inner_wait_segments(inner, Some(mult), false, &mut out);
                        pos = body_start + rel_end + "[/size]".len();
                        plain_start = pos;
                        continue;
                    }
                }
            }
        }

        // 2. [pass]...[/pass]
        if rest.starts_with("[pass]") {
            let body_start = pos + "[pass]".len();
            if let Some(rel_end) = text[body_start..].find("[/pass]") {
                flush_plain(&mut out, &text[plain_start..pos]);
                let inner = &text[body_start..body_start + rel_end];
                parse_inner_rich_pass(inner, &mut out);
                pos = body_start + rel_end + "[/pass]".len();
                plain_start = pos;
                continue;
            }
        }

        // 3. [w=1.5]
        if let Some(after_prefix) = rest.strip_prefix("[w=") {
            if let Some(close_bracket) = after_prefix.find(']') {
                let num_str = &after_prefix[..close_bracket];
                if let Ok(wait_s) = num_str.trim().parse::<f32>() {
                    flush_plain(&mut out, &text[plain_start..pos]);
                    out.push(RichTextSegment {
                        text: String::new(),
                        size_multiplier: None,
                        wait_seconds: Some(wait_s.max(0.0)),
                        instant: false,
                    });
                    pos = pos + 3 + close_bracket + 1;
                    plain_start = pos;
                    continue;
                }
            }
        }

        pos += 1;
    }

    flush_plain(&mut out, &text[plain_start..]);
    out
}

fn parse_inner_rich_pass(inner: &str, out: &mut Vec<RichTextSegment>) {
    // `[pass]` 内部可能嵌套 `[size=...]` 或 `[w=...]`
    if !inner.contains("[size=") {
        parse_inner_wait_segments(inner, None, true, out);
        return;
    }
    let mut sub = parse_rich_text_segments(inner);
    for s in &mut sub {
        s.instant = true;
    }
    out.extend(sub);
}

fn parse_inner_wait_segments(
    inner: &str,
    size_mult: Option<f32>,
    instant: bool,
    out: &mut Vec<RichTextSegment>,
) {
    let bytes = inner.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;
    let mut plain_start = 0usize;

    while pos < len {
        if bytes[pos] == b'[' {
            if let Some(after) = inner[pos..].strip_prefix("[w=") {
                if let Some(close_b) = after.find(']') {
                    if let Ok(wait_s) = after[..close_b].trim().parse::<f32>() {
                        if pos > plain_start {
                            out.push(RichTextSegment {
                                text: inner[plain_start..pos].to_string(),
                                size_multiplier: size_mult,
                                wait_seconds: None,
                                instant,
                            });
                        }
                        out.push(RichTextSegment {
                            text: String::new(),
                            size_multiplier: size_mult,
                            wait_seconds: Some(wait_s.max(0.0)),
                            instant,
                        });
                        pos = pos + 3 + close_b + 1;
                        plain_start = pos;
                        continue;
                    }
                }
            }
        }
        pos += 1;
    }
    if plain_start < len {
        out.push(RichTextSegment {
            text: inner[plain_start..].to_string(),
            size_multiplier: size_mult,
            wait_seconds: None,
            instant,
        });
    }
}

// ==================== SKS 行级多语言解析、投影与无损编辑回写 ====================

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SksLineKind {
    Dialogue { speaker: Option<String> },
    Narration,
    MenuOption,
    CharacterDef { alias: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SksLangSpan {
    pub tag: &'static str,
    pub full_bytes: Range<usize>,
    pub content_bytes: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SksLocalizableLine {
    pub kind: SksLineKind,
    pub quote_open_byte: usize,
    pub quote_close_byte: usize,
    pub prefix_bytes: Range<usize>,
    pub suffix_bytes: Range<usize>,
    pub spans: Vec<SksLangSpan>,
    pub plain_bytes: Option<Range<usize>>,
    pub has_any_lang_tag: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedSksLine {
    pub view_text: String,
    pub is_localizable: bool,
    pub target_content_view_chars: Option<Range<usize>>,
    pub target_content_raw_chars: Option<Range<usize>>,
    pub missing_target: bool,
    pub raw_prefix_chars: usize,
    pub raw_suffix_start_char: usize,
    pub raw_suffix_end_char: usize,
}

fn is_escaped_quote(s: &str, byte_idx: usize) -> bool {
    let bytes = s.as_bytes();
    let mut backslashes = 0usize;
    let mut cur = byte_idx;
    while cur > 0 && bytes[cur - 1] == b'\\' {
        backslashes += 1;
        cur -= 1;
    }
    backslashes % 2 == 1
}

fn find_first_quoted_range(line: &str) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut open = None;
    while i < len {
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            return None;
        }
        if bytes[i] == b'"' && !is_escaped_quote(line, i) {
            open = Some(i);
            break;
        }
        i += 1;
    }
    let quote_open = open?;
    let mut j = quote_open + 1;
    while j < len {
        if bytes[j] == b'"' && !is_escaped_quote(line, j) {
            return Some((quote_open, j));
        }
        j += 1;
    }
    None
}

fn strip_suffix_comment(suffix: &str) -> &str {
    let bytes = suffix.as_bytes();
    let mut in_quotes = false;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if b == b'"' && !is_escaped_quote(suffix, i) {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && b == b'/' && bytes[i + 1] == b'/' {
            return suffix[..i].trim();
        }
        i += 1;
    }
    suffix.trim()
}

fn is_non_localizable_sks_keyword(first_tok: &str) -> bool {
    let lower = first_tok.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "label"
            | "jump"
            | "return"
            | "scene"
            | "show"
            | "cg"
            | "hide"
            | "movie"
            | "anime"
            | "stop"
            | "canvas"
            | "nvl"
            | "endnvl"
            | "nvln"
            | "endnvln"
            | "nvlm"
            | "endnvlm"
            | "fx"
            | "play"
            | "voice"
            | "pause"
            | "shake"
            | "bool"
            | "api"
            | "achievement"
            | "menu"
            | "endmenu"
    ) || lower.starts_with("nvl")
        || lower.starts_with("endnvl")
        || lower.starts_with("pause(")
        || lower.starts_with("api(")
}

fn scan_quoted_inner(quoted_inner: &str) -> (Vec<SksLangSpan>, Option<Range<usize>>, bool) {
    let bytes = quoted_inner.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut cursor = 0usize;

    while cursor < len {
        let Some(rel_slash) = quoted_inner[cursor..].find('/') else {
            break;
        };
        let slash_idx = cursor + rel_slash;
        let mut tag_end = slash_idx + 1;
        while tag_end < len && is_tag_char(bytes[tag_end]) {
            tag_end += 1;
        }
        if tag_end == slash_idx + 1 {
            cursor = slash_idx + 1;
            continue;
        }
        let raw_tag = &quoted_inner[slash_idx + 1..tag_end];
        let Some(canonical_tag) = normalize_language_tag(raw_tag) else {
            cursor = slash_idx + 1;
            continue;
        };

        let mut search_from = tag_end;
        let mut found_close = None;
        while let Some(rel_close) = quoted_inner[search_from..].find('/') {
            let idx = search_from + rel_close;
            let is_rich_closer = idx > tag_end
                && bytes[idx - 1] == b'['
                && (quoted_inner[idx..].starts_with("/size]")
                    || quoted_inner[idx..].starts_with("/pass]"));
            if is_rich_closer {
                search_from = idx + 1;
                continue;
            }
            found_close = Some(idx);
            break;
        }
        let Some(close_idx) = found_close else {
            break;
        };
        let mut content_start = tag_end;
        if content_start < close_idx && bytes[content_start] == b' ' {
            content_start += 1;
        }
        spans.push(SksLangSpan {
            tag: canonical_tag,
            full_bytes: slash_idx..(close_idx + 1),
            content_bytes: content_start..close_idx,
        });
        cursor = close_idx + 1;
    }

    let has_any_lang_tag = !spans.is_empty();
    let plain_bytes = if !has_any_lang_tag {
        Some(0..len)
    } else {
        let mut found_plain = None;
        let mut gap_start = 0usize;
        for span in &spans {
            if span.full_bytes.start > gap_start
                && !quoted_inner[gap_start..span.full_bytes.start]
                    .trim()
                    .is_empty()
            {
                let mut s = gap_start;
                let mut e = span.full_bytes.start;
                if s > 0 {
                    while s < e && bytes[s] == b' ' {
                        s += 1;
                    }
                }
                while e > s && bytes[e - 1] == b' ' {
                    e -= 1;
                }
                found_plain = Some(s..e);
                break;
            }
            gap_start = span.full_bytes.end;
        }
        if found_plain.is_none()
            && gap_start < len
            && !quoted_inner[gap_start..len].trim().is_empty()
        {
            let mut s = gap_start;
            while s < len && bytes[s] == b' ' {
                s += 1;
            }
            found_plain = Some(s..len);
        }
        found_plain
    };

    (spans, plain_bytes, has_any_lang_tag)
}

/// 解析单行 SKS 文本是否为可本地化文本行（对白、旁白、菜单选项、`characters.sks` 角色名），
/// 精确记录引号边界、前后缀字节范围与内部语种区间。
pub fn parse_sks_localizable_line(line: &str) -> Option<SksLocalizableLine> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("//")
        || trimmed.starts_with("__saki_source ")
        || trimmed.starts_with("__saki_source_end ")
    {
        return None;
    }

    let (quote_open_byte, quote_close_byte) = find_first_quoted_range(line)?;
    let prefix_bytes = 0..quote_open_byte;
    let suffix_bytes = (quote_close_byte + 1)..line.len();
    let prefix_trimmed = line[prefix_bytes.clone()].trim();
    let suffix_code = strip_suffix_comment(&line[suffix_bytes.clone()]);

    let kind = if prefix_trimmed.is_empty() {
        let suffix_tokens: Vec<&str> = suffix_code.split_whitespace().collect();
        if suffix_tokens.len() == 1 && !suffix_tokens[0].eq_ignore_ascii_case("if") {
            SksLineKind::MenuOption
        } else {
            SksLineKind::Narration
        }
    } else if let Some(before_colon) = prefix_trimmed.strip_suffix(':') {
        let alias = before_colon.trim();
        let after_colon = suffix_code.strip_prefix(':')?.trim();
        if alias.is_empty() || alias.contains(char::is_whitespace) || after_colon.is_empty() {
            return None;
        }
        SksLineKind::CharacterDef {
            alias: alias.to_string(),
        }
    } else {
        if prefix_trimmed.contains(':') {
            return None;
        }
        let first_tok = prefix_trimmed.split_whitespace().next()?;
        if is_non_localizable_sks_keyword(first_tok) {
            return None;
        }
        SksLineKind::Dialogue {
            speaker: Some(first_tok.to_string()),
        }
    };

    let quoted_inner = &line[quote_open_byte + 1..quote_close_byte];
    let (spans, plain_bytes, has_any_lang_tag) = scan_quoted_inner(quoted_inner);

    Some(SksLocalizableLine {
        kind,
        quote_open_byte,
        quote_close_byte,
        prefix_bytes,
        suffix_bytes,
        spans,
        plain_bytes,
        has_any_lang_tag,
    })
}

/// 将原始 SKS 行投影到指定语种视图，返回视图文本与精确的 UTF-8 char 映射区间。
pub fn project_sks_line(line: &str, target_lang: &str, default_lang: &str) -> ProjectedSksLine {
    let target = normalize_language_tag(target_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);

    let Some(parsed) = parse_sks_localizable_line(line) else {
        let total_chars = line.chars().count();
        return ProjectedSksLine {
            view_text: line.to_string(),
            is_localizable: false,
            target_content_view_chars: None,
            target_content_raw_chars: None,
            missing_target: false,
            raw_prefix_chars: total_chars,
            raw_suffix_start_char: total_chars,
            raw_suffix_end_char: total_chars,
        };
    };

    let prefix = &line[parsed.prefix_bytes.clone()];
    let quoted_inner = &line[parsed.quote_open_byte + 1..parsed.quote_close_byte];
    let suffix = &line[parsed.suffix_bytes.clone()];

    let raw_prefix_chars = prefix.chars().count();
    let raw_inner_chars = quoted_inner.chars().count();
    let raw_suffix_start_char = line[..=parsed.quote_close_byte].chars().count();
    let raw_suffix_end_char = line.chars().count();

    if !parsed.has_any_lang_tag {
        let (target_content_view_chars, target_content_raw_chars, missing_target) =
            if target == default {
                let start = raw_prefix_chars + 1;
                let end = start + raw_inner_chars;
                (Some(start..end), Some(start..end), false)
            } else {
                (None, None, true)
            };
        return ProjectedSksLine {
            view_text: line.to_string(),
            is_localizable: true,
            target_content_view_chars,
            target_content_raw_chars,
            missing_target,
            raw_prefix_chars,
            raw_suffix_start_char,
            raw_suffix_end_char,
        };
    }

    if let Some(span) = parsed.spans.iter().find(|s| s.tag == target) {
        let content = &quoted_inner[span.content_bytes.clone()];
        let view_text = format!("{prefix}\"{content}\"{suffix}");
        let view_start = raw_prefix_chars + 1;
        let view_end = view_start + content.chars().count();
        let raw_start =
            raw_prefix_chars + 1 + quoted_inner[..span.content_bytes.start].chars().count();
        let raw_end =
            raw_prefix_chars + 1 + quoted_inner[..span.content_bytes.end].chars().count();
        return ProjectedSksLine {
            view_text,
            is_localizable: true,
            target_content_view_chars: Some(view_start..view_end),
            target_content_raw_chars: Some(raw_start..raw_end),
            missing_target: false,
            raw_prefix_chars,
            raw_suffix_start_char,
            raw_suffix_end_char,
        };
    }

    if target == default {
        if let Some(ref plain_r) = parsed.plain_bytes {
            let content = &quoted_inner[plain_r.clone()];
            let view_text = format!("{prefix}\"{content}\"{suffix}");
            let view_start = raw_prefix_chars + 1;
            let view_end = view_start + content.chars().count();
            let raw_start = raw_prefix_chars + 1 + quoted_inner[..plain_r.start].chars().count();
            let raw_end = raw_prefix_chars + 1 + quoted_inner[..plain_r.end].chars().count();
            return ProjectedSksLine {
                view_text,
                is_localizable: true,
                target_content_view_chars: Some(view_start..view_end),
                target_content_raw_chars: Some(raw_start..raw_end),
                missing_target: false,
                raw_prefix_chars,
                raw_suffix_start_char,
                raw_suffix_end_char,
            };
        }
    }

    let slot = raw_prefix_chars + 1;
    ProjectedSksLine {
        view_text: format!("{prefix}\"\"{suffix}"),
        is_localizable: true,
        target_content_view_chars: Some(slot..slot),
        target_content_raw_chars: None,
        missing_target: true,
        raw_prefix_chars,
        raw_suffix_start_char,
        raw_suffix_end_char,
    }
}

/// 提取引号内指定语种的纯编辑值；缺失目标语种时返回空串 `""`（绝不做默认语种回退）。
pub fn extract_localized_value(
    quoted_inner: &str,
    target_lang: &str,
    default_lang: &str,
) -> String {
    let target = normalize_language_tag(target_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let (spans, plain_bytes, has_any_lang_tag) = scan_quoted_inner(quoted_inner);

    if let Some(span) = spans.iter().find(|s| s.tag == target) {
        return quoted_inner[span.content_bytes.clone()].to_string();
    }
    if target == default {
        if !has_any_lang_tag {
            return quoted_inner.to_string();
        }
        if let Some(plain_r) = plain_bytes {
            return quoted_inner[plain_r].to_string();
        }
    }
    String::new()
}

/// 将编辑输入的富文本闭合标签 `[/size]` / `[/pass]` 自动规范为全角安全闭合 `[／size]` / `[／pass]`。
pub fn normalize_localized_input_slashes(text: &str) -> String {
    text.replace("[/size]", "[／size]")
        .replace("[/pass]", "[／pass]")
}

fn validate_localized_value_with_default(
    quoted_inner: &str,
    target_lang: &str,
    default_lang: &str,
    value: &str,
) -> Result<String, String> {
    if value.contains('\n') || value.contains('\r') {
        return Err("多语言文本不能包含换行符".into());
    }
    for (idx, ch) in value.char_indices() {
        if ch == '"' && !is_escaped_quote(value, idx) {
            return Err("多语言文本不能包含未转义的双引号 \"".into());
        }
    }

    let normalized = normalize_localized_input_slashes(value);
    let target = normalize_language_tag(target_lang)
        .ok_or_else(|| format!("不支持的语言标签: {target_lang}"))?;
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let (_, _, has_any_lang_tag) = scan_quoted_inner(quoted_inner);
    let allow_bare_slash = !has_any_lang_tag && target == default;

    if !allow_bare_slash && normalized.contains('/') {
        return Err("多语言文本中不能包含裸半角 `/`（富文本闭合请用 `[/size]` / `[／size]`）".into());
    }
    Ok(normalized)
}

/// 校验并规范化多语言编辑值（禁止换行、未转义 `"` 与非富文本闭合的裸半角 `/`）。
pub fn validate_localized_value(
    quoted_inner: &str,
    target_lang: &str,
    value: &str,
) -> Result<String, String> {
    validate_localized_value_with_default(quoted_inner, target_lang, DEFAULT_SCRIPT_LANGUAGE, value)
}

/// 在引号内部 `quoted_inner` 中无损写入指定语种文案（保留原始缩写、其它语种及空格边界）。
pub fn set_localized_value(
    quoted_inner: &str,
    target_lang: &str,
    default_lang: &str,
    new_value: &str,
) -> Result<String, String> {
    let target = normalize_language_tag(target_lang)
        .ok_or_else(|| format!("不支持的语言标签: {target_lang}"))?;
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let clean_val =
        validate_localized_value_with_default(quoted_inner, target, default, new_value)?;

    let (spans, plain_bytes, has_any_lang_tag) = scan_quoted_inner(quoted_inner);
    let matching: Vec<&SksLangSpan> = spans.iter().filter(|s| s.tag == target).collect();

    if !matching.is_empty() {
        let mut out = String::with_capacity(quoted_inner.len() + clean_val.len());
        let mut cursor = 0usize;
        for (idx, span) in matching.iter().enumerate() {
            if idx == 0 {
                out.push_str(&quoted_inner[cursor..span.content_bytes.start]);
                let tag_prefix = &quoted_inner[span.full_bytes.start..span.content_bytes.start];
                if !tag_prefix.ends_with(' ') && !clean_val.is_empty() {
                    out.push(' ');
                }
                out.push_str(&clean_val);
                out.push_str(&quoted_inner[span.content_bytes.end..span.full_bytes.end]);
                cursor = span.full_bytes.end;
            } else {
                out.push_str(&quoted_inner[cursor..span.full_bytes.start]);
                if out.ends_with(' ') {
                    out.pop();
                }
                cursor = span.full_bytes.end;
            }
        }
        out.push_str(&quoted_inner[cursor..]);
        return Ok(out);
    }

    if !has_any_lang_tag && target == default {
        return Ok(clean_val);
    }

    if has_any_lang_tag && target == default {
        if let Some(plain_r) = plain_bytes {
            let mut out = String::with_capacity(quoted_inner.len() + clean_val.len());
            out.push_str(&quoted_inner[..plain_r.start]);
            out.push_str(&clean_val);
            let rest = &quoted_inner[plain_r.end..];
            if clean_val.is_empty() && rest.starts_with(' ') && plain_r.start == 0 {
                out.push_str(&rest[1..]);
            } else {
                out.push_str(rest);
            }
            return Ok(out);
        }
    }

    let mut out = String::with_capacity(quoted_inner.len() + clean_val.len() + target.len() + 4);
    out.push_str(quoted_inner);
    if !quoted_inner.is_empty() && !quoted_inner.ends_with(|c: char| c.is_ascii_whitespace()) {
        out.push(' ');
    }
    out.push('/');
    out.push_str(target);
    out.push(' ');
    out.push_str(&clean_val);
    out.push('/');
    Ok(out)
}

/// 无损替换整行 SKS 指定语种文案，完整保留前后缀、尾部参数、菜单目标与行尾 `//` 注释。
pub fn replace_line_localized_value(
    line: &str,
    target_lang: &str,
    default_lang: &str,
    new_value: &str,
) -> Result<String, String> {
    let parsed = parse_sks_localizable_line(line)
        .ok_or_else(|| "当前行不是可本地化的 SKS 文本行".to_string())?;
    let prefix = &line[parsed.prefix_bytes];
    let quoted_inner = &line[parsed.quote_open_byte + 1..parsed.quote_close_byte];
    let suffix = &line[parsed.suffix_bytes];
    let updated_inner = set_localized_value(quoted_inner, target_lang, default_lang, new_value)?;
    Ok(format!("{prefix}\"{updated_inner}\"{suffix}"))
}

/// 扫描多行 SKS 脚本中实际使用的语种集合（按 `ALL_SCRIPT_LANGUAGES` 顺序去重返回）。
pub fn detect_used_languages(lines: &[&str], default_lang: &str) -> Vec<&'static str> {
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let mut seen: Vec<&'static str> = Vec::new();
    let mut push_lang = |tag: &'static str| {
        if !seen.contains(&tag) {
            seen.push(tag);
        }
    };

    for &line in lines {
        let Some(parsed) = parse_sks_localizable_line(line) else {
            continue;
        };
        for span in &parsed.spans {
            push_lang(span.tag);
        }
        if !parsed.has_any_lang_tag || parsed.plain_bytes.is_some() {
            push_lang(default);
        }
    }

    ALL_SCRIPT_LANGUAGES
        .iter()
        .filter_map(|(tag, _, _)| seen.contains(tag).then_some(*tag))
        .collect()
}

/// 为引号内部字符串追加缺失语种的空槽位 `/<target> /`（若已存在则原样返回）。
pub fn add_language_slot_to_quoted(
    quoted_inner: &str,
    target_lang: &str,
    default_lang: &str,
) -> String {
    let target = normalize_language_tag(target_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let default = normalize_language_tag(default_lang).unwrap_or(DEFAULT_SCRIPT_LANGUAGE);
    let (spans, plain_bytes, has_any_lang_tag) = scan_quoted_inner(quoted_inner);

    if spans.iter().any(|s| s.tag == target) {
        return quoted_inner.to_string();
    }
    if target == default && (!has_any_lang_tag || plain_bytes.is_some()) {
        return quoted_inner.to_string();
    }

    let mut out = String::with_capacity(quoted_inner.len() + target.len() + 4);
    out.push_str(quoted_inner);
    if !quoted_inner.is_empty() && !quoted_inner.ends_with(|c: char| c.is_ascii_whitespace()) {
        out.push(' ');
    }
    out.push('/');
    out.push_str(target);
    out.push_str(" /");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_multilingual_and_fallbacks() {
        let s = "/zhs 你好。/ /zhc 你好。/ /en Hello./ /jp こんにちは。/";
        assert_eq!(resolve_localized_text(s, "zhs", "zhs"), "你好。");
        assert_eq!(resolve_localized_text(s, "en", "zhs"), "Hello.");
        assert_eq!(resolve_localized_text(s, "jp", "zhs"), "こんにちは。");
        assert_eq!(resolve_localized_text(s, "ko", "zhs"), "你好。");

        // 渐进写法
        let prog = "你好 /en Hello/";
        assert_eq!(resolve_localized_text(prog, "zhs", "zhs"), "你好 ");
        assert_eq!(resolve_localized_text(prog, "en", "zhs"), "Hello");

        // 无标记文本原样返回
        assert_eq!(resolve_localized_text("普通文本", "en", "zhs"), "普通文本");
    }

    #[test]
    fn parses_rich_text_with_fullwidth_closers() {
        let raw = "[size=1.2]诶？[w=1][／size][pass]瞬间[／pass]";
        let segs = parse_rich_text_segments(raw);
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].text, "诶？");
        assert_eq!(segs[0].size_multiplier, Some(1.2));
        assert_eq!(segs[1].wait_seconds, Some(1.0));
        assert_eq!(segs[2].text, "瞬间");
        assert!(segs[2].instant);
        assert_eq!(clean_rich_text(raw), "诶？瞬间");
    }

    #[test]
    fn language_table_and_helpers_work() {
        assert_eq!(ALL_SCRIPT_LANGUAGES.len(), 5);
        assert_eq!(language_display_name("zhs"), "简体中文");
        assert_eq!(language_display_name("ja"), "日本語");
        assert_eq!(language_display_name("zh-TW"), "繁體中文");
        assert_eq!(language_short_label("en"), "英");
        assert_eq!(language_short_label("ko"), "韩");
        assert_eq!(language_display_name("unknown"), "");
        assert_eq!(language_short_label("unknown"), "");
    }

    #[test]
    fn parses_localizable_sks_lines_and_ignores_commands() {
        // 忽略空行、注释、非多语言指令与 configs.sks
        assert!(parse_sks_localizable_line("").is_none());
        assert!(parse_sks_localizable_line("   // \"注释\"").is_none());
        assert!(parse_sks_localizable_line("label start").is_none());
        assert!(parse_sks_localizable_line("jump next_scene if flag true").is_none());
        assert!(parse_sks_localizable_line("scene bg_park with diss").is_none());
        assert!(parse_sks_localizable_line("show nan smile at center").is_none());
        assert!(parse_sks_localizable_line("cg cg_01").is_none());
        assert!(parse_sks_localizable_line("hide nan").is_none());
        assert!(parse_sks_localizable_line("movie \"intro.mp4\"").is_none());
        assert!(parse_sks_localizable_line("anime nod").is_none());
        assert!(parse_sks_localizable_line("stop music").is_none());
        assert!(parse_sks_localizable_line("canvas title_ui").is_none());
        assert!(parse_sks_localizable_line("nvl replace").is_none());
        assert!(parse_sks_localizable_line("endnvln").is_none());
        assert!(parse_sks_localizable_line("fx blur").is_none());
        assert!(parse_sks_localizable_line("play sound \"click.wav\"").is_none());
        assert!(parse_sks_localizable_line("voice v001.ogg").is_none());
        assert!(parse_sks_localizable_line("pause 1.0").is_none());
        assert!(parse_sks_localizable_line("shake duration 0.5").is_none());
        assert!(parse_sks_localizable_line("bool met_nan true").is_none());
        assert!(parse_sks_localizable_line("api unlock \"id\"").is_none());
        assert!(parse_sks_localizable_line("achievement unlock \"ach_1\"").is_none());
        assert!(parse_sks_localizable_line("window_title : \"我的游戏\"").is_none());

        // characters.sks 保留
        let char_line = r#"nan : "/zhs 楠/ /en Nan/" : nan_res at pose1"#;
        let parsed_char = parse_sks_localizable_line(char_line).expect("character def");
        assert_eq!(
            parsed_char.kind,
            SksLineKind::CharacterDef {
                alias: "nan".to_string()
            }
        );
        assert_eq!(parsed_char.spans.len(), 2);

        // 无空格紧贴前缀 nan"/zhs .../" + 转义引号 + 行尾注释
        let tight_line = r#"  nan"/zhs 她说：\"你好\"/ /ja こんにちは/" happy // 注释"#;
        let parsed_tight = parse_sks_localizable_line(tight_line).expect("tight dialogue");
        assert_eq!(
            parsed_tight.kind,
            SksLineKind::Dialogue {
                speaker: Some("nan".to_string())
            }
        );
        assert_eq!(&tight_line[parsed_tight.prefix_bytes.clone()], "  nan");
        assert_eq!(
            &tight_line[parsed_tight.suffix_bytes.clone()],
            " happy // 注释"
        );
        assert_eq!(parsed_tight.spans.len(), 2);
        assert_eq!(parsed_tight.spans[0].tag, "zhs");
        assert_eq!(parsed_tight.spans[1].tag, "jp");
        let inner = &tight_line[parsed_tight.quote_open_byte + 1..parsed_tight.quote_close_byte];
        assert_eq!(
            &inner[parsed_tight.spans[0].content_bytes.clone()],
            r#"她说：\"你好\""#
        );
        assert_eq!(
            &inner[parsed_tight.spans[1].content_bytes.clone()],
            "こんにちは"
        );

        // 旁白与菜单选项
        let nar = parse_sks_localizable_line("  \"这是一段旁白\"").expect("narration");
        assert_eq!(nar.kind, SksLineKind::Narration);
        assert!(!nar.has_any_lang_tag);

        let opt = parse_sks_localizable_line("  \"/zhs 去公园/ /en Go to park/\" label_park")
            .expect("menu option");
        assert_eq!(opt.kind, SksLineKind::MenuOption);
        assert_eq!(opt.spans.len(), 2);
    }

    #[test]
    fn projects_and_maps_utf8_chars_accurately() {
        // 命中语种（含多字节中文与无空格 prefix 与尾部注释）
        let raw = r#"  nan"/zhs 早上好，世界/ /en Good morning/" happy // 问候"#;
        let proj_zhs = project_sks_line(raw, "zhs", "zhs");
        assert!(proj_zhs.is_localizable);
        assert!(!proj_zhs.missing_target);
        assert_eq!(proj_zhs.view_text, r#"  nan"早上好，世界" happy // 问候"#);
        let vr = proj_zhs.target_content_view_chars.clone().unwrap();
        let rr = proj_zhs.target_content_raw_chars.clone().unwrap();
        let view_slice: String = proj_zhs.view_text.chars().skip(vr.start).take(vr.len()).collect();
        let raw_slice: String = raw.chars().skip(rr.start).take(rr.len()).collect();
        assert_eq!(view_slice, "早上好，世界");
        assert_eq!(raw_slice, "早上好，世界");
        assert_eq!(
            raw.chars()
                .skip(proj_zhs.raw_suffix_start_char)
                .take(proj_zhs.raw_suffix_end_char - proj_zhs.raw_suffix_start_char)
                .collect::<String>(),
            " happy // 问候"
        );

        let proj_en = project_sks_line(raw, "en", "zhs");
        assert_eq!(proj_en.view_text, r#"  nan"Good morning" happy // 问候"#);
        let vr_en = proj_en.target_content_view_chars.unwrap();
        let rr_en = proj_en.target_content_raw_chars.unwrap();
        assert_eq!(
            proj_en
                .view_text
                .chars()
                .skip(vr_en.start)
                .take(vr_en.len())
                .collect::<String>(),
            "Good morning"
        );
        assert_eq!(
            raw.chars()
                .skip(rr_en.start)
                .take(rr_en.len())
                .collect::<String>(),
            "Good morning"
        );

        // 缺失目标语种 -> 投影为 "" 且不覆盖其他语种
        let proj_ko = project_sks_line(raw, "ko", "zhs");
        assert!(proj_ko.missing_target);
        assert_eq!(proj_ko.view_text, r#"  nan"" happy // 问候"#);
        assert_eq!(proj_ko.target_content_raw_chars, None);

        // 渐进写法在 default_lang 下映射到 plain_bytes
        let prog = r#"  "你好世界 /en Hello world/""#;
        let proj_prog = project_sks_line(prog, "zhs", "zhs");
        assert!(!proj_prog.missing_target);
        assert_eq!(proj_prog.view_text, r#"  "你好世界""#);
        let rr_prog = proj_prog.target_content_raw_chars.unwrap();
        assert_eq!(
            prog.chars()
                .skip(rr_prog.start)
                .take(rr_prog.len())
                .collect::<String>(),
            "你好世界"
        );

        // 纯无标签行（如 cp2_*.sks）原样输出，不隐藏字符
        let plain_line = r#"  nan "这是第二章无标签台词""#;
        let proj_plain_en = project_sks_line(plain_line, "en", "zhs");
        assert_eq!(proj_plain_en.view_text, plain_line);
        assert!(proj_plain_en.missing_target);
        let proj_plain_zhs = project_sks_line(plain_line, "zhs", "zhs");
        assert_eq!(proj_plain_zhs.view_text, plain_line);
        assert!(!proj_plain_zhs.missing_target);
    }

    #[test]
    fn extract_validate_and_replace_preserve_format_and_reject_invalid() {
        // extract_localized_value: 缺失语言返回空串，绝不回退
        let q = "/zhs 你好/ /ja こんにちは/";
        assert_eq!(extract_localized_value(q, "zhs", "zhs"), "你好");
        assert_eq!(extract_localized_value(q, "jp", "zhs"), "こんにちは");
        assert_eq!(extract_localized_value(q, "en", "zhs"), "");
        assert_eq!(extract_localized_value("纯中文", "en", "zhs"), "");
        assert_eq!(extract_localized_value("纯中文", "zhs", "zhs"), "纯中文");
        assert_eq!(extract_localized_value("你好 /en Hello/", "zhs", "zhs"), "你好");

        // normalize_localized_input_slashes + validate
        assert_eq!(
            normalize_localized_input_slashes("[size=1.2]测试[/size][pass]快[/pass]"),
            "[size=1.2]测试[／size][pass]快[／pass]"
        );
        assert!(validate_localized_value(q, "zhs", "换行\n不行").is_err());
        assert!(validate_localized_value(q, "zhs", "回车\r不行").is_err());
        assert!(validate_localized_value(q, "zhs", "未转义\"引号").is_err());
        assert!(validate_localized_value(q, "zhs", "裸/斜杠").is_err());
        assert_eq!(
            validate_localized_value(q, "zhs", r#"已转义\"引号\"与[size=1.2]放大[/size]"#).unwrap(),
            r#"已转义\"引号\"与[size=1.2]放大[／size]"#
        );
        // 纯无标签默认语言允许裸半角 /
        assert_eq!(
            validate_localized_value("纯无标签", "zhs", "1/2的概率").unwrap(),
            "1/2的概率"
        );

        // 替换已有 span 时保留原始 /ja 缩写与其它语种一字不动
        let updated_ja = set_localized_value(q, "jp", "zhs", "こんばんは").unwrap();
        assert_eq!(updated_ja, "/zhs 你好/ /ja こんばんは/");

        // 重复 span 时替换首个并清空多余
        let dup = "/en First/ /zhs 中文/ /en Second/";
        assert_eq!(
            set_localized_value(dup, "en", "zhs", "OnlyOne").unwrap(),
            "/en OnlyOne/ /zhs 中文/"
        );

        // 缺失时追加 /<target> <value>/，末尾已是空格时不双空格
        assert_eq!(
            set_localized_value(q, "en", "zhs", "Hello").unwrap(),
            "/zhs 你好/ /ja こんにちは/ /en Hello/"
        );
        assert_eq!(
            set_localized_value("/zhs 你好/ ", "en", "zhs", "Hello").unwrap(),
            "/zhs 你好/ /en Hello/"
        );

        // 渐进写法替换默认语言时保留与后续 /en 的空格边界
        assert_eq!(
            set_localized_value("你好 /en Hello/", "zhs", "zhs", "你们好").unwrap(),
            "你们好 /en Hello/"
        );

        // 整行无损替换保留 prefix / suffix / 注释 / 富文本闭合转换
        let full_line = r#"  nan"/zhs 原文/ /ja 原文/" happy // 注释"#;
        let replaced =
            replace_line_localized_value(full_line, "zhs", "zhs", "[size=1.2]新版[/size]").unwrap();
        assert_eq!(
            replaced,
            r#"  nan"/zhs [size=1.2]新版[／size]/ /ja 原文/" happy // 注释"#
        );
    }

    #[test]
    fn detects_used_languages_and_adds_slots() {
        let lines = [
            "// comment",
            "label s1",
            "scene bg",
            "  nan\"/zhs 你好/ /ja こんにちは/\"",
            "  \"选项\" next_lbl",
        ];
        assert_eq!(detect_used_languages(&lines, "zhs"), vec!["zhs", "jp"]);

        let untagged = ["  \"纯无标签旁白\""];
        assert_eq!(detect_used_languages(&untagged, "zhs"), vec!["zhs"]);

        assert_eq!(
            add_language_slot_to_quoted("/zhs 你好/", "en", "zhs"),
            "/zhs 你好/ /en /"
        );
        assert_eq!(
            add_language_slot_to_quoted("/zhs 你好/ /en Hi/", "en", "zhs"),
            "/zhs 你好/ /en Hi/"
        );
        assert_eq!(
            add_language_slot_to_quoted("/en Hi/", "zhs", "zhs"),
            "/en Hi/ /zhs /"
        );
    }
}
