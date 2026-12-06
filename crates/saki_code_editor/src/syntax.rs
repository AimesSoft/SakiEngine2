//! `.rpy` 剧本词法高亮着色器（零正则、单遍扫描、完整支持中英文混排与转义字符串）。

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EditorTheme {
    #[default]
    Dark,
    Light,
    MisarinLight,
    MisarinDark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    Directive,
    StringLit,
    Comment,
    Number,
    IdentifierGold,
    PythonDollar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub kind: TokenKind,
}

const fn rgb(r: u8, g: u8, b: u8) -> [f32; 4] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, 1.0]
}

impl TokenKind {
    pub fn color(self) -> [f32; 4] {
        self.color_for(EditorTheme::Dark)
    }

    pub fn color_for(self, theme: EditorTheme) -> [f32; 4] {
        match theme {
            EditorTheme::Dark => match self {
                Self::Plain => [0.87, 0.90, 0.96, 1.0],
                Self::Keyword => [0.78, 0.58, 0.95, 1.0],        // 柔紫：label / jump / if / menu / scene / show
                Self::Directive => [0.50, 0.72, 0.99, 1.0],      // 天蓝：with / at / play / stop / nvl / web text
                Self::StringLit => [0.75, 0.90, 0.56, 1.0],      // 嫩绿：对白与资源路径字符串
                Self::Comment => [0.46, 0.52, 0.64, 1.0],        // 灰蓝：# 注释
                Self::Number => [0.97, 0.62, 0.44, 1.0],         // 暖橙：数字
                Self::IdentifierGold => [0.96, 0.80, 0.46, 1.0], // 琥珀金：label 名 / 角色 tag
                Self::PythonDollar => [0.48, 0.86, 0.79, 1.0],   // 青碧：$ 内联 Python
            },
            EditorTheme::Light => match self {
                Self::Plain => rgb(0x1E, 0x35, 0x30),          // #1E3530 深森林板岩：普通文本
                Self::Keyword => rgb(0x26, 0x6A, 0x7A),        // #266A7A 莫兰迪矿物青：流程关键字
                Self::Directive => rgb(0x5B, 0x50, 0x8A),      // #5B508A 矿物灰紫：舞台指令
                Self::StringLit => rgb(0x3A, 0x76, 0x4A),      // #3A764A 鼠尾草深绿：对白与资源路径字符串
                Self::Comment => rgb(0x65, 0x72, 0x6D),        // #65726D 暖灰绿：注释（#FAF8F2 上对比度 >= 4.5）
                Self::Number => rgb(0xA6, 0x42, 0x4B),         // #A6424B 矿物砖红：数字 / 十六进制颜色
                Self::IdentifierGold => rgb(0x8F, 0x57, 0x1E), // #8F571E 暖赭棕：label 名 / 角色 tag
                Self::PythonDollar => rgb(0x2C, 0x72, 0x82),   // #2C7282 深矿物青：$ 内联 Python / [...] 标记
            },
            EditorTheme::MisarinLight => match self {
                Self::Plain => rgb(0x2D, 0x22, 0x38),          // #2D2238 深莓紫黑：普通文本
                Self::Keyword => rgb(0x9E, 0x35, 0x6C),        // #9E356C 玫瑰莓红：流程关键字
                Self::Directive => rgb(0x65, 0x46, 0x99),      // #654699 紫罗兰：舞台指令
                Self::StringLit => rgb(0x2E, 0x70, 0x56),      // #2E7056 深翠绿：对白字符串
                Self::Comment => rgb(0x74, 0x68, 0x82),        // #746882 雾灰紫：注释
                Self::Number => rgb(0xB3, 0x47, 0x36),         // #B34736 暖珊瑚红：数字 / 颜色
                Self::IdentifierGold => rgb(0x8C, 0x52, 0x1A), // #8C521A 琥珀棕：角色 / label
                Self::PythonDollar => rgb(0x2A, 0x6D, 0x8F),   // #2A6D8F 钴青：[...] 富文本标记
            },
            EditorTheme::MisarinDark => match self {
                Self::Plain => rgb(0xEE, 0xE6, 0xF5),          // #EEE6F5 柔紫白：普通文本
                Self::Keyword => rgb(0xF0, 0x8C, 0xBE),        // #F08CBE 樱粉：流程关键字
                Self::Directive => rgb(0xB9, 0x9A, 0xF5),      // #B99AF5 薰衣草紫：舞台指令
                Self::StringLit => rgb(0x9C, 0xDC, 0xAA),      // #9CDCAA 薄荷嫩绿：对白字符串
                Self::Comment => rgb(0x85, 0x79, 0x99),        // #857999 暮灰紫：注释
                Self::Number => rgb(0xF7, 0xA8, 0x7C),         // #F7A87C 柔杏橙：数字 / 颜色
                Self::IdentifierGold => rgb(0xF6, 0xD2, 0x86), // #F6D286 香槟金：角色 / label
                Self::PythonDollar => rgb(0x7D, 0xD6, 0xE3),   // #7DD6E3 冰青：[...] 富文本标记
            },
        }
    }
}

const FLOW_KEYWORDS: &[&str] = &[
    "label",
    "jump",
    "call",
    "return",
    "menu",
    "if",
    "elif",
    "else",
    "while",
    "pass",
    "define",
    "default",
    "image",
    "layeredimage",
    "group",
    "attribute",
    "transform",
    "init",
    "python",
    "screen",
    "style",
    "True",
    "False",
    "None",
    "and",
    "or",
    "not",
];

const STAGE_DIRECTIVES: &[&str] = &[
    "scene",
    "show",
    "hide",
    "with",
    "at",
    "as",
    "behind",
    "onlayer",
    "zorder",
    "play",
    "stop",
    "queue",
    "music",
    "sound",
    "voice",
    "pause",
    "window",
    "nvl",
    "nvl2",
    "nvl3",
    "nvl4",
    "nvl5",
    "nvl6",
    "web",
    "text",
    "fadein",
    "fadeout",
    "loop",
    "noloop",
    "clear",
    "end",
    "ease",
    "linear",
    "repeat",
];

const SKS_FLOW_KEYWORDS: &[&str] = &[
    "label",
    "jump",
    "return",
    "menu",
    "endmenu",
    "if",
    "true",
    "false",
    "bool",
    "api",
    "achievement",
];

const SKS_STAGE_DIRECTIVES: &[&str] = &[
    "scene",
    "show",
    "cg",
    "hide",
    "movie",
    "anime",
    "stop",
    "canvas",
    "nvl",
    "endnvl",
    "nvln",
    "endnvln",
    "nvlm",
    "endnvlm",
    "fx",
    "play",
    "music",
    "sound",
    "voice",
    "pause",
    "shake",
    "with",
    "at",
    "an",
    "repeat",
    "timer",
    "loop",
    "keep",
    "immediate",
    "fade",
    "diss",
    "dissolve",
    "wipe",
    "blink",
    "eyeopen",
    "eye",
    "pixel",
    "none",
    "clear",
];

/// 按文件扩展名自动选择 `.sks` 或 `.rpy` 词法高亮器。
pub fn highlight_script_line(rel_path: Option<&str>, line: &str) -> Vec<TokenSpan> {
    highlight_script_line_with_rich_tags(rel_path, line, false)
}

/// 按文件扩展名自动选择词法高亮器；`color_rich_tags = true` 时在 `.sks` 源码直出模式下
/// 将字符串字面量内的 `[size=...]` / `[w=...]` / `[pass]` / `[/size]` / `[／size]` 等富文本标记
/// 单独着色为 `TokenKind::PythonDollar`（仅改颜色，不改字号、不隐藏字符）。
pub fn highlight_script_line_with_rich_tags(
    rel_path: Option<&str>,
    line: &str,
    color_rich_tags: bool,
) -> Vec<TokenSpan> {
    if rel_path.is_some_and(|p| p.to_ascii_lowercase().ends_with(".sks")) {
        let spans = highlight_sks_line(line);
        if !color_rich_tags {
            return spans;
        }
        let mut expanded = Vec::with_capacity(spans.len());
        for span in spans {
            if span.kind == TokenKind::StringLit {
                split_sks_rich_tags_in_string(line, span.byte_start, span.byte_end, &mut expanded);
            } else {
                expanded.push(span);
            }
        }
        expanded
    } else {
        highlight_rpy_line(line)
    }
}

fn match_sks_rich_tag_at(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first().copied() != Some(b'[') {
        return None;
    }
    let after = &s[1..];
    // 固定闭合或开关标签
    for fixed in [
        "/size]",
        "／size]",
        "/pass]",
        "／pass]",
        "pass]",
    ] {
        if after
            .get(..fixed.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(fixed))
        {
            return Some(1 + fixed.len());
        }
    }
    // 参数型标签：[size=...] 或 [w=...]
    let is_param_tag = after
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("size="))
        || after
            .get(..2)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("w="));
    if is_param_tag {
        if let Some(close_rel) = after.find(']') {
            let inner = &after[..close_rel];
            if !inner.contains('[') && !inner.contains('\n') && !inner.contains('\r') {
                return Some(1 + close_rel + 1);
            }
        }
    }
    None
}

fn split_sks_rich_tags_in_string(
    line: &str,
    byte_start: usize,
    byte_end: usize,
    out: &mut Vec<TokenSpan>,
) {
    let mut plain_start = byte_start;
    let mut i = byte_start;
    while i < byte_end {
        if line.as_bytes()[i] == b'[' {
            if let Some(tag_len) = match_sks_rich_tag_at(&line[i..byte_end]) {
                if i > plain_start {
                    out.push(TokenSpan {
                        byte_start: plain_start,
                        byte_end: i,
                        kind: TokenKind::StringLit,
                    });
                }
                out.push(TokenSpan {
                    byte_start: i,
                    byte_end: i + tag_len,
                    kind: TokenKind::PythonDollar,
                });
                i += tag_len;
                plain_start = i;
                continue;
            }
        }
        i += next_char_len(line, i);
    }
    if plain_start < byte_end {
        out.push(TokenSpan {
            byte_start: plain_start,
            byte_end: byte_end,
            kind: TokenKind::StringLit,
        });
    }
}

/// 对单行 `.sks` 源码切分语法高亮片段（支持 `//` 注释、多语言对白、`[...]` 时序/富文本标记与舞台修饰符）。
pub fn highlight_sks_line(line: &str) -> Vec<TokenSpan> {
    let mut out = Vec::new();
    let trimmed_start = line.len() - line.trim_start().len();
    if trimmed_start == line.len() {
        return out;
    }

    let bytes = line.as_bytes();
    let mut i = trimmed_start;

    if bytes.get(i..i + 2) == Some(b"//") {
        out.push(TokenSpan {
            byte_start: i,
            byte_end: line.len(),
            kind: TokenKind::Comment,
        });
        return out;
    }

    let mut expect_gold_ident = false;
    let mut is_first_word = true;

    while i < line.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }
        if bytes.get(i..i + 2) == Some(b"//") {
            out.push(TokenSpan {
                byte_start: i,
                byte_end: line.len(),
                kind: TokenKind::Comment,
            });
            break;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_string(line, i);
            out.push(TokenSpan {
                byte_start: i,
                byte_end: end,
                kind: TokenKind::StringLit,
            });
            i = end;
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if b == b'[' {
            let start = i;
            i += 1;
            while i < line.len() && bytes[i] != b']' {
                i += next_char_len(line, i);
            }
            if i < line.len() && bytes[i] == b']' {
                i += 1;
            }
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind: TokenKind::PythonDollar,
            });
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if b == b'#' {
            // `#hex` 颜色字面量
            let start = i;
            i += 1;
            while i < line.len() && bytes[i].is_ascii_hexdigit() {
                i += 1;
            }
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind: TokenKind::Number,
            });
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let start = i;
            i += 1;
            while i < line.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind: TokenKind::Number,
            });
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if is_ident_start(line, i) {
            let start = i;
            while i < line.len()
                && (is_ident_continue(line, i) || bytes[i] == b'-' || bytes[i] == b':')
            {
                i += next_char_len(line, i);
            }
            let word = &line[start..i];
            let lower = word.to_ascii_lowercase();
            let rest_trimmed = line[i..].trim_start();
            let kind = if expect_gold_ident {
                expect_gold_ident = false;
                TokenKind::IdentifierGold
            } else if SKS_FLOW_KEYWORDS.contains(&lower.as_str()) {
                if matches!(lower.as_str(), "label" | "jump" | "bool" | "api" | "achievement") {
                    expect_gold_ident = true;
                }
                TokenKind::Keyword
            } else if SKS_STAGE_DIRECTIVES.contains(&lower.as_str()) {
                if matches!(
                    lower.as_str(),
                    "scene" | "show" | "cg" | "hide" | "movie" | "anime" | "canvas"
                ) {
                    expect_gold_ident = true;
                }
                TokenKind::Directive
            } else if is_first_word
                && (rest_trimmed.contains('"') || rest_trimmed.starts_with(':'))
            {
                TokenKind::IdentifierGold
            } else {
                TokenKind::Plain
            };
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind,
            });
            is_first_word = false;
            continue;
        }
        let start = i;
        i += next_char_len(line, i);
        out.push(TokenSpan {
            byte_start: start,
            byte_end: i,
            kind: TokenKind::Plain,
        });
        is_first_word = false;
    }

    out
}

/// 对单行 `.rpy` 源码切分语法高亮片段。
pub fn highlight_rpy_line(line: &str) -> Vec<TokenSpan> {
    let mut out = Vec::new();
    let trimmed_start = line.len() - line.trim_start().len();
    if trimmed_start == line.len() {
        return out;
    }

    let bytes = line.as_bytes();
    let mut i = trimmed_start;

    // 整行注释
    if bytes[i] == b'#' {
        out.push(TokenSpan {
            byte_start: i,
            byte_end: line.len(),
            kind: TokenKind::Comment,
        });
        return out;
    }

    // `$` 内联 Python 语句
    if bytes[i] == b'$' {
        out.push(TokenSpan {
            byte_start: i,
            byte_end: i + 1,
            kind: TokenKind::PythonDollar,
        });
        i += 1;
        while i < line.len() {
            if bytes[i] == b'#' {
                out.push(TokenSpan {
                    byte_start: i,
                    byte_end: line.len(),
                    kind: TokenKind::Comment,
                });
                break;
            }
            if bytes[i] == b'"' || bytes[i] == b'\'' {
                let end = scan_string(line, i);
                out.push(TokenSpan {
                    byte_start: i,
                    byte_end: end,
                    kind: TokenKind::StringLit,
                });
                i = end;
                continue;
            }
            let start = i;
            while i < line.len() && bytes[i] != b'#' && bytes[i] != b'"' && bytes[i] != b'\'' {
                i += next_char_len(line, i);
            }
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind: TokenKind::PythonDollar,
            });
        }
        return out;
    }

    let mut expect_gold_ident = false;
    let mut is_first_word = true;

    while i < line.len() {
        let b = bytes[i];
        if b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }
        if b == b'#' {
            out.push(TokenSpan {
                byte_start: i,
                byte_end: line.len(),
                kind: TokenKind::Comment,
            });
            break;
        }
        if b == b'"' || b == b'\'' {
            let end = scan_string(line, i);
            out.push(TokenSpan {
                byte_start: i,
                byte_end: end,
                kind: TokenKind::StringLit,
            });
            i = end;
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if b.is_ascii_digit() || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)) {
            let start = i;
            i += 1;
            while i < line.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind: TokenKind::Number,
            });
            expect_gold_ident = false;
            is_first_word = false;
            continue;
        }
        if is_ident_start(line, i) {
            let start = i;
            while i < line.len() && is_ident_continue(line, i) {
                i += next_char_len(line, i);
            }
            let word = &line[start..i];
            let rest_trimmed = line[i..].trim_start();
            let kind = if expect_gold_ident {
                expect_gold_ident = false;
                TokenKind::IdentifierGold
            } else if FLOW_KEYWORDS.contains(&word) {
                if matches!(word, "label" | "jump" | "call" | "define" | "default" | "layeredimage" | "transform") {
                    expect_gold_ident = true;
                }
                TokenKind::Keyword
            } else if STAGE_DIRECTIVES.contains(&word) {
                if matches!(word, "scene" | "show" | "hide") {
                    expect_gold_ident = true;
                }
                TokenKind::Directive
            } else if is_first_word
                && (rest_trimmed.starts_with('"') || rest_trimmed.starts_with('\''))
            {
                // 说话人缩写（如 `y "台词"`）
                TokenKind::IdentifierGold
            } else {
                TokenKind::Plain
            };
            out.push(TokenSpan {
                byte_start: start,
                byte_end: i,
                kind,
            });
            is_first_word = false;
            continue;
        }
        let start = i;
        i += next_char_len(line, i);
        out.push(TokenSpan {
            byte_start: start,
            byte_end: i,
            kind: TokenKind::Plain,
        });
        is_first_word = false;
    }

    out
}

fn scan_string(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn next_char_len(s: &str, byte_idx: usize) -> usize {
    s[byte_idx..].chars().next().map_or(1, char::len_utf8)
}

fn is_ident_start(s: &str, byte_idx: usize) -> bool {
    let Some(ch) = s[byte_idx..].chars().next() else {
        return false;
    };
    ch.is_alphabetic() || ch == '_'
}

fn is_ident_continue(s: &str, byte_idx: usize) -> bool {
    let Some(ch) = s[byte_idx..].chars().next() else {
        return false;
    };
    ch.is_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sks_rich_tags_adjacent_to_cjk_do_not_panic() {
        let cases = [
            "\"主系统盘——硬盘0读取失败。[w=0.3]接口脱轨。\"",
            "\"按她自己的话来说，应该是[人工智能]才对。\"",
            "\"[size=1.3]放大[／size]恢复[/size]继续\"",
            "\"[pass]瞬显[/pass]与[／pass]普通\"",
            "\"[笑]\"",
        ];
        for line in cases {
            let spans = highlight_script_line_with_rich_tags(Some("prologue.sks"), line, true);
            assert!(!spans.is_empty());
            for span in spans {
                assert!(line.is_char_boundary(span.byte_start));
                assert!(line.is_char_boundary(span.byte_end));
            }
        }

        let line = "\"失败。[w=0.3]接口\"";
        let spans = highlight_script_line_with_rich_tags(Some("prologue.sks"), line, true);
        let rich: Vec<&str> = spans
            .iter()
            .filter(|s| s.kind == TokenKind::PythonDollar)
            .map(|s| &line[s.byte_start..s.byte_end])
            .collect();
        assert_eq!(rich, vec!["[w=0.3]"]);
    }
}
