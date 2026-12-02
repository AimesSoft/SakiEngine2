//! SakiEngine `.sks` 脚本与配置前端解析器。
//!
//! 精确对齐原版 `SksParser`、`ConfigParser`、`AnimationConfigParser`、
//! `CharacterAttributeParser` 与 `CharacterExpressionLayers`，
//! 并编译到 SakiEngine2 统一的 `ScriptFile` / `Stmt` 中间表示，供 `saki_vm` 与 `scripts.sakibc` 共用。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::ast::{
    DollarStmt, Expr, MenuItem, Node, SksAnimKeyframe, SksAnimationDecl, SksCharacterDecl,
    SksPoseDecl, SksSayStmt, SourceSpan, Stmt, make_node_id, statement_identity,
};
use crate::parser::ParseError;

// ==================== 1. 行注释与词法辅助 ====================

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

fn count_unescaped_double_quotes(s: &str) -> usize {
    let bytes = s.as_bytes();
    let mut count = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' && !is_escaped_quote(s, idx) {
            count += 1;
        }
    }
    count
}

/// 移除双引号外的 `//` 行注释，保留引号内的 `//`（与 `SksLineUtils.stripLineCommentOutsideQuotes` 等价）。
pub fn strip_line_comment_outside_quotes(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_quotes = false;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        let b = bytes[i];
        if b == b'"' && !is_escaped_quote(line, i) {
            in_quotes = !in_quotes;
            i += 1;
            continue;
        }
        if !in_quotes && b == b'/' && bytes[i + 1] == b'/' {
            return line[..i].trim_end();
        }
        i += 1;
    }
    line
}

fn unescape_quoted(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('"') => out.push('"'),
                Some('\'') => out.push('\''),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn strip_matching_quotes(s: &str) -> &str {
    let b = s.as_bytes();
    if b.len() >= 2 && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\'')) {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn find_first_whitespace_outside_quotes(input: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (idx, ch) in input.char_indices() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            return Some(idx);
        }
    }
    None
}

fn split_whitespace_respecting_quotes(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut buf = String::new();
    let mut quote: Option<char> = None;
    for ch in input.chars() {
        if let Some(q) = quote {
            buf.push(ch);
            if ch == q {
                quote = None;
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            buf.push(ch);
        } else if ch.is_whitespace() {
            if !buf.is_empty() {
                tokens.push(std::mem::take(&mut buf));
            }
        } else {
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        tokens.push(buf);
    }
    tokens
}

fn is_simple_token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_word_ident(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_alphanumeric() || c == '_')
}

// ==================== 2. 多层角色差分表达式解析 ====================

/// 单层差分描述（第一层基础表情，第二层及以上叠加层）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CharacterExpressionLayer {
    pub name: String,
    pub level: usize,
    pub explicit: bool,
}

impl CharacterExpressionLayer {
    pub fn asset_token(&self) -> String {
        if self.level <= 1 {
            self.name.clone()
        } else {
            format!("{}{}", "-".repeat(self.level), self.name)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CharacterExpressionLayers {
    pub layers: Vec<CharacterExpressionLayer>,
    pub cleared_levels: BTreeSet<usize>,
    pub passthrough_tokens: Vec<String>,
}

impl CharacterExpressionLayers {
    pub fn level_of_token(token: &str) -> usize {
        let dashes = token.bytes().take_while(|&b| b == b'-').count();
        if dashes <= 1 { 1 } else { dashes }
    }

    pub fn strip_prefixes(token: &str) -> &str {
        token.trim_start_matches('-')
    }

    pub fn is_removal_token(token: &str) -> bool {
        let t = token.trim();
        if t.is_empty() {
            return false;
        }
        if t == "--" || t == "-" {
            return true;
        }
        let lower = Self::strip_prefixes(t).to_ascii_lowercase();
        matches!(lower.as_str(), "none" | "clear" | "remove" | "off")
    }

    pub fn has_explicit_level_prefix(token: &str) -> bool {
        Self::level_of_token(token.trim()) >= 2
    }

    pub fn parse(raw: &str) -> Self {
        Self::parse_with_max(raw, 2)
    }

    pub fn parse_with_max(raw: &str, max_level: usize) -> Self {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Self::default();
        }
        let tokens: Vec<&str> = trimmed
            .split(|c: char| c.is_whitespace() || c == '+')
            .filter(|s| !s.is_empty())
            .collect();
        Self::from_tokens(&tokens, max_level)
    }

    pub fn from_tokens<S: AsRef<str>>(tokens: &[S], max_level: usize) -> Self {
        let mut by_level: BTreeMap<usize, CharacterExpressionLayer> = BTreeMap::new();
        let mut cleared = BTreeSet::new();
        let mut passthrough = Vec::new();

        for raw in tokens {
            let token = raw.as_ref().trim();
            if token.is_empty() || token == "+" {
                continue;
            }
            if token == "__none" {
                passthrough.push(token.to_string());
                continue;
            }
            let first_free = (1..=max_level)
                .find(|lvl| !by_level.contains_key(lvl) && !cleared.contains(lvl))
                .unwrap_or(max_level + 1);
            let level = if Self::has_explicit_level_prefix(token) {
                Self::level_of_token(token)
            } else {
                first_free
            };
            if level < 1 || level > max_level {
                continue;
            }
            if Self::is_removal_token(token) {
                cleared.insert(level);
                by_level.remove(&level);
            } else {
                let name = Self::strip_prefixes(token);
                if name.is_empty() {
                    continue;
                }
                by_level.insert(
                    level,
                    CharacterExpressionLayer {
                        name: name.to_string(),
                        level,
                        explicit: token.starts_with('-'),
                    },
                );
            }
        }

        Self {
            layers: by_level.into_values().collect(),
            cleared_levels: cleared,
            passthrough_tokens: passthrough,
        }
    }

    /// 合并已有差分与新请求差分（仅写第一层时保留当前第二层；显式 `--none` 则清除对应层）。
    pub fn merge(&self, requested: &Self, max_level: usize) -> Self {
        let mut by_level: BTreeMap<usize, CharacterExpressionLayer> = BTreeMap::new();
        for layer in &self.layers {
            if requested.cleared_levels.contains(&layer.level) || layer.level > max_level {
                continue;
            }
            by_level.insert(layer.level, layer.clone());
        }
        for layer in &requested.layers {
            if layer.level > max_level {
                continue;
            }
            by_level.insert(layer.level, layer.clone());
        }
        Self {
            layers: by_level.into_values().collect(),
            cleared_levels: requested.cleared_levels.clone(),
            passthrough_tokens: requested.passthrough_tokens.clone(),
        }
    }

    pub fn encode_script_form(&self) -> String {
        let mut parts: Vec<String> = self.layers.iter().map(|l| l.asset_token()).collect();
        for &lvl in &self.cleared_levels {
            // 仅在清除标记没有同层新值时保留清除语义，便于下游 merge 识别 `--none`
            if !self.layers.iter().any(|l| l.level == lvl) {
                if lvl <= 1 {
                    parts.push("none".into());
                } else {
                    parts.push(format!("{}none", "-".repeat(lvl)));
                }
            }
        }
        parts.extend(self.passthrough_tokens.iter().cloned());
        parts.join(" ")
    }
}

fn is_inline_api_token(token: &str) -> bool {
    let t = token.trim();
    !t.is_empty() && t.to_ascii_lowercase().starts_with("api")
}

fn is_pose_token(token: &str) -> bool {
    let t = token.trim();
    !t.is_empty() && t.contains("pose")
}

fn resolve_character_attributes(attrs: &[&str]) -> (Option<String>, Option<String>) {
    let mut pose: Option<String> = None;
    let mut expr_tokens: Vec<&str> = Vec::new();
    for &attr in attrs {
        let t = attr.trim();
        if t.is_empty() || is_inline_api_token(t) {
            continue;
        }
        if is_pose_token(t) {
            pose = Some(t.to_string());
        } else {
            expr_tokens.push(t);
        }
    }
    if expr_tokens.is_empty() {
        return (pose, None);
    }
    let merged = CharacterExpressionLayers::from_tokens(&expr_tokens, 2);
    let encoded = merged.encode_script_form();
    let expr = if encoded.is_empty() {
        None
    } else {
        Some(encoded)
    };
    (pose, expr)
}

// ==================== 3. SKS 文件类型识别与统一入口 ====================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SksFileKind {
    CharactersConfig,
    PosesConfig,
    AnimationConfig,
    GeneralConfig,
    Story,
}

/// 根据路径与首行标记识别 `.sks` 文件类别（对齐 SakiEngine `GameScript/configs/` 约定）。
pub fn detect_sks_file_kind(path: &str, src: &str) -> SksFileKind {
    let norm = path.replace('\\', "/").to_ascii_lowercase();
    let fname = norm.rsplit('/').next().unwrap_or(norm.as_str());
    match fname {
        "characters.sks" => return SksFileKind::CharactersConfig,
        "poses.sks" => return SksFileKind::PosesConfig,
        "animation.sks" | "animations.sks" => return SksFileKind::AnimationConfig,
        "configs.sks" | "config.sks" => return SksFileKind::GeneralConfig,
        _ => {}
    }
    let first = src
        .trim_start_matches('\u{feff}')
        .lines()
        .find(|l| !l.trim().is_empty())
        .map(str::trim)
        .unwrap_or("");
    if first.starts_with("//chara//") {
        SksFileKind::CharactersConfig
    } else if first.starts_with("//pos//") {
        SksFileKind::PosesConfig
    } else if first.starts_with("//animation//") {
        SksFileKind::AnimationConfig
    } else if first.starts_with("//config//") {
        SksFileKind::GeneralConfig
    } else {
        SksFileKind::Story
    }
}

/// 解析任意 `.sks` 文件（自动分派配置类与剧情类）为统一的 `ScriptFile`。
pub fn parse_sks_file(path: &str, src: &str) -> Result<crate::ast::ScriptFile, ParseError> {
    let clean_src = src.strip_prefix('\u{feff}').unwrap_or(src);
    let kind = detect_sks_file_kind(path, clean_src);
    let mut id_gen = NodeIdGen::new(path);
    let statements = match kind {
        SksFileKind::CharactersConfig => parse_characters_config(clean_src, &mut id_gen),
        SksFileKind::PosesConfig => parse_poses_config(clean_src, &mut id_gen),
        SksFileKind::AnimationConfig => parse_animation_config(clean_src, &mut id_gen),
        SksFileKind::GeneralConfig => parse_general_config(clean_src, &mut id_gen),
        SksFileKind::Story => parse_story_sks(clean_src, &mut id_gen)?,
    };

    Ok(crate::ast::ScriptFile {
        path: path.to_string(),
        init_offset: 0,
        statements,
    })
}

struct NodeIdGen {
    file: String,
    occ: HashMap<String, usize>,
}

impl NodeIdGen {
    fn new(file: &str) -> Self {
        Self {
            file: file.to_string(),
            occ: HashMap::new(),
        }
    }

    fn make(&mut self, line: usize, stmt: Stmt) -> Node {
        let ident = statement_identity(&stmt);
        let entry = self.occ.entry(ident.clone()).or_insert(0);
        let idx = *entry;
        *entry += 1;
        Node {
            id: make_node_id(&self.file, &ident, idx),
            span: SourceSpan {
                file: self.file.clone(),
                line,
            },
            stmt,
        }
    }
}

// ==================== 4. 四类 configs/*.sks 解析器 ====================

fn parse_characters_config(src: &str, id_gen: &mut NodeIdGen) -> Vec<Node> {
    let mut out = Vec::new();
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_line_comment_outside_quotes(raw_line).trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        // 格式：`id : "display_name" : resource_id [at pose] [slot:x] [an anim] [repeat n]`
        let Some((id, name, resource_spec)) = split_character_config_line(line) else {
            continue;
        };
        let tokens: Vec<&str> = resource_spec.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let resource_id = tokens[0].to_string();
        let mut default_pose_id = None;
        let mut slot_id = None;
        let mut default_animation = None;
        let mut default_animation_repeat = None;

        let mut i = 1usize;
        while i < tokens.len() {
            match tokens[i] {
                "an" if i + 1 < tokens.len() => {
                    default_animation = Some(tokens[i + 1].to_string());
                    i += 2;
                }
                "repeat" if i + 1 < tokens.len() => {
                    default_animation_repeat = tokens[i + 1].parse::<i32>().ok();
                    i += 2;
                }
                "at" if i + 1 < tokens.len() => {
                    default_pose_id = Some(tokens[i + 1].to_string());
                    i += 2;
                }
                tok => {
                    if let Some(slot) = tok.strip_prefix("slot:") {
                        if !slot.is_empty() {
                            slot_id = Some(slot.to_string());
                        }
                    }
                    i += 1;
                }
            }
        }

        out.push(id_gen.make(
            line_no,
            Stmt::SksCharacterDecl(SksCharacterDecl {
                id,
                display_name: name,
                resource_id,
                default_pose_id,
                slot_id,
                default_animation,
                default_animation_repeat,
            }),
        ));
    }
    out
}

fn split_character_config_line(line: &str) -> Option<(String, String, String)> {
    // 优先匹配 `id : "quoted" : rest`
    let first_colon = line.find(':')?;
    let id = line[..first_colon].trim();
    if id.is_empty() {
        return None;
    }
    let after_first = line[first_colon + 1..].trim_start();
    if let Some(after_q) = after_first.strip_prefix('"') {
        let mut end_q = None;
        for (i, ch) in after_q.char_indices() {
            if ch == '"' && !is_escaped_quote(after_q, i) {
                end_q = Some(i);
                break;
            }
        }
        if let Some(eq) = end_q {
            let name = unescape_quoted(&after_q[..eq]);
            let rest = after_q[eq + 1..].trim_start();
            if let Some(spec) = rest.strip_prefix(':') {
                let spec = spec.trim();
                if !spec.is_empty() {
                    return Some((id.to_string(), name, spec.to_string()));
                }
            }
        }
    }
    // 回退按冒号分割
    let parts: Vec<&str> = line.split(':').map(str::trim).collect();
    if parts.len() < 3 {
        return None;
    }
    let name = parts[1].replace('"', "");
    let spec = parts[2..].join(":").trim().to_string();
    if spec.is_empty() {
        return None;
    }
    Some((parts[0].to_string(), name, spec))
}

fn parse_poses_config(src: &str, id_gen: &mut NodeIdGen) -> Vec<Node> {
    let mut out = Vec::new();
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_line_comment_outside_quotes(raw_line).trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let Some((id_raw, params_raw)) = line.split_once(':') else {
            continue;
        };
        let id = id_raw.trim();
        if id.is_empty() {
            continue;
        }
        let mut scale = 0.0f64;
        let mut xcenter = 0.5f64;
        let mut ycenter = 1.0f64;
        let mut anchor = "bottomCenter".to_string();

        for param in params_raw.split_whitespace() {
            if let Some((k, v)) = param.split_once('=') {
                match k.trim() {
                    "scale" => {
                        if let Ok(n) = v.trim().parse::<f64>() {
                            scale = n;
                        }
                    }
                    "xcenter" => {
                        if let Ok(n) = v.trim().parse::<f64>() {
                            xcenter = n;
                        }
                    }
                    "ycenter" => {
                        if let Ok(n) = v.trim().parse::<f64>() {
                            ycenter = n;
                        }
                    }
                    "anchor" => {
                        anchor = v.trim().to_string();
                    }
                    _ => {}
                }
            }
        }

        out.push(id_gen.make(
            line_no,
            Stmt::SksPoseDecl(SksPoseDecl {
                id: id.to_string(),
                scale,
                xcenter,
                ycenter,
                anchor,
            }),
        ));
    }
    out
}

fn parse_anim_prop_delta(token: &str) -> Option<(String, f64)> {
    let op_idx = token.find(['+', '-'])?;
    if op_idx == 0 {
        return None;
    }
    let name = &token[..op_idx];
    if !is_word_ident(name) {
        return None;
    }
    let sign = if token.as_bytes()[op_idx] == b'-' {
        -1.0
    } else {
        1.0
    };
    let num: f64 = token[op_idx + 1..].parse().ok()?;
    Some((name.to_string(), sign * num))
}

fn parse_animation_config(src: &str, id_gen: &mut NodeIdGen) -> Vec<Node> {
    let mut out = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_line: usize = 1;
    let mut cur_profile = "saki".to_string();
    let mut cur_presets: Vec<(String, f64)> = Vec::new();
    let mut cur_keyframes: Vec<SksAnimKeyframe> = Vec::new();

    let flush = |out: &mut Vec<Node>,
                 id_gen: &mut NodeIdGen,
                 name: &mut Option<String>,
                 line: usize,
                 profile: &mut String,
                 presets: &mut Vec<(String, f64)>,
                 kfs: &mut Vec<SksAnimKeyframe>| {
        if let Some(n) = name.take() {
            if !kfs.is_empty() || !presets.is_empty() {
                out.push(id_gen.make(
                    line,
                    Stmt::SksAnimationDecl(SksAnimationDecl {
                        name: n,
                        profile: std::mem::replace(profile, "saki".to_string()),
                        preset_properties: std::mem::take(presets),
                        keyframes: std::mem::take(kfs),
                    }),
                ));
            } else {
                *profile = "saki".to_string();
                presets.clear();
                kfs.clear();
            }
        }
    };

    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = strip_line_comment_outside_quotes(raw_line).trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if let Some(prof) = trimmed.strip_prefix("profile ") {
            cur_profile = prof.trim().to_string();
            continue;
        }
        if let Some((k, v)) = parse_anim_prop_delta(trimmed) {
            if let Some(existing) = cur_presets.iter_mut().find(|(ek, _)| ek == &k) {
                existing.1 = v;
            } else {
                cur_presets.push((k, v));
            }
            continue;
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let first = parts[0];
        if matches!(first, "ease" | "easein" | "easeout" | "linear" | "hold") {
            if first == "hold" && parts.len() >= 2 {
                if let Ok(dur) = parts[1].parse::<f64>() {
                    cur_keyframes.push(SksAnimKeyframe {
                        kind: "hold".into(),
                        duration: dur,
                        properties: Vec::new(),
                    });
                }
            } else if parts.len() >= 3 {
                if let Ok(dur) = parts[1].parse::<f64>() {
                    let mut props = Vec::new();
                    for tok in &parts[2..] {
                        if let Some((k, v)) = parse_anim_prop_delta(tok) {
                            props.push((k, v));
                        }
                    }
                    cur_keyframes.push(SksAnimKeyframe {
                        kind: first.to_string(),
                        duration: dur,
                        properties: props,
                    });
                }
            }
            continue;
        }

        // 新的动画名称声明
        flush(
            &mut out,
            id_gen,
            &mut cur_name,
            cur_line,
            &mut cur_profile,
            &mut cur_presets,
            &mut cur_keyframes,
        );
        cur_name = Some(trimmed.to_string());
        cur_line = line_no;
    }

    flush(
        &mut out,
        id_gen,
        &mut cur_name,
        cur_line,
        &mut cur_profile,
        &mut cur_presets,
        &mut cur_keyframes,
    );
    out
}

fn parse_general_config(src: &str, id_gen: &mut NodeIdGen) -> Vec<Node> {
    let mut out = Vec::new();
    for (idx, raw_line) in src.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_line_comment_outside_quotes(raw_line).trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() && !val.is_empty() {
                out.push(id_gen.make(
                    line_no,
                    Stmt::SksConfigEntry {
                        key: key.to_string(),
                        value: val.to_string(),
                    },
                ));
            }
        }
    }
    out
}

// ==================== 5. SKS 剧情文件解析器 ====================

fn parse_story_sks(src: &str, id_gen: &mut NodeIdGen) -> Result<Vec<Node>, ParseError> {
    let lines: Vec<&str> = src.lines().collect();
    let mut top_nodes: Vec<Node> = Vec::new();
    let mut current_label: Option<(String, usize, Vec<Node>)> = None;

    let push_stmt = |top_nodes: &mut Vec<Node>,
                     current_label: &mut Option<(String, usize, Vec<Node>)>,
                     node: Node| {
        if let Some((_, _, body)) = current_label.as_mut() {
            body.push(node);
        } else {
            top_nodes.push(node);
        }
    };

    let flush_label = |top_nodes: &mut Vec<Node>,
                       current_label: &mut Option<(String, usize, Vec<Node>)>,
                       id_gen: &mut NodeIdGen| {
        if let Some((name, line, body)) = current_label.take() {
            top_nodes.push(id_gen.make(line, Stmt::Label { name, body }));
        }
    };

    let mut i = 0usize;
    while i < lines.len() {
        let line_no = i + 1;
        let original = lines[i];
        let trimmed = strip_line_comment_outside_quotes(original).trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            i += 1;
            continue;
        }
        // 跳过 SakiEngine 合并标记
        if trimmed.starts_with("__saki_source ") || trimmed.starts_with("__saki_source_end ") {
            i += 1;
            continue;
        }

        if count_unescaped_double_quotes(trimmed) % 2 == 1 {
            return Err(ParseError::Syntax {
                file: id_gen.file.clone(),
                line: line_no,
                message: format!("SKS 双引号未闭合: {trimmed}"),
            });
        }

        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        if parts.is_empty() {
            i += 1;
            continue;
        }

        match parts[0] {
            "label" if parts.len() >= 2 => {
                flush_label(&mut top_nodes, &mut current_label, id_gen);
                current_label = Some((parts[1].to_string(), line_no, Vec::new()));
            }
            "jump" => {
                if parts.len() == 5 && parts[2] == "if" {
                    let target = parts[1].to_string();
                    let var_name = parts[3].to_string();
                    let expected = match parts[4].to_ascii_lowercase().as_str() {
                        "true" => true,
                        "false" => false,
                        other => {
                            return Err(ParseError::Syntax {
                                file: id_gen.file.clone(),
                                line: line_no,
                                message: format!(
                                    "SKS jump 条件值必须是 true 或 false，收到: {other}"
                                ),
                            });
                        }
                    };
                    let cond = if expected {
                        Expr::Ident(var_name)
                    } else {
                        Expr::Unary {
                            op: crate::ast::UnaryOp::Not,
                            operand: Box::new(Expr::Ident(var_name)),
                        }
                    };
                    let jump_node = id_gen.make(
                        line_no,
                        Stmt::Jump {
                            target,
                            expression: false,
                        },
                    );
                    let if_node = id_gen.make(
                        line_no,
                        Stmt::If {
                            branches: vec![(Some(cond), vec![jump_node])],
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, if_node);
                } else if parts.len() == 2 {
                    let node = id_gen.make(
                        line_no,
                        Stmt::Jump {
                            target: parts[1].to_string(),
                            expression: false,
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                } else {
                    return Err(ParseError::Syntax {
                        file: id_gen.file.clone(),
                        line: line_no,
                        message: format!("非法 SKS jump 语法: {trimmed}"),
                    });
                }
            }
            "return" => {
                let node = id_gen.make(line_no, Stmt::Return { expr: None });
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "menu" => {
                let mut items = Vec::new();
                i += 1;
                while i < lines.len() {
                    let mline_no = i + 1;
                    let mline = strip_line_comment_outside_quotes(lines[i]).trim();
                    if mline.is_empty() || mline.starts_with("//") {
                        i += 1;
                        continue;
                    }
                    if mline.starts_with("endmenu") {
                        break;
                    }
                    let mquotes = count_unescaped_double_quotes(mline);
                    if mquotes % 2 == 1 {
                        return Err(ParseError::Syntax {
                            file: id_gen.file.clone(),
                            line: mline_no,
                            message: format!("SKS 菜单选项双引号未闭合: {mline}"),
                        });
                    }
                    if let Some((caption, target_label, condition)) = parse_menu_choice_line(mline)
                    {
                        let jump_node = id_gen.make(
                            mline_no,
                            Stmt::Jump {
                                target: target_label,
                                expression: false,
                            },
                        );
                        items.push(MenuItem {
                            caption,
                            condition,
                            body: vec![jump_node],
                        });
                    } else if mquotes > 0 {
                        return Err(ParseError::Syntax {
                            file: id_gen.file.clone(),
                            line: mline_no,
                            message: format!("非法 SKS 菜单选项语法: {mline}"),
                        });
                    }
                    i += 1;
                }
                let node = id_gen.make(
                    line_no,
                    Stmt::Menu {
                        name: None,
                        caption: None,
                        items,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "endmenu" => {}
            "scene" => {
                let (bg, layers, timer, transition, animation, repeat_count, fx_opt) =
                    parse_scene_or_movie_params(&parts[1..]);
                let scene_node = id_gen.make(
                    line_no,
                    Stmt::SksScene {
                        background: bg,
                        layers,
                        timer,
                        transition,
                        animation,
                        repeat_count,
                        fx: fx_opt,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, scene_node);
            }
            "movie" => {
                let (file, layers, timer, transition, animation, repeat_count, fx_opt) =
                    parse_scene_or_movie_params(&parts[1..]);
                let movie_node = id_gen.make(
                    line_no,
                    Stmt::SksMovie {
                        file,
                        timer,
                        layers,
                        transition,
                        animation,
                        repeat_count,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, movie_node);
                if let Some(fx_str) = fx_opt {
                    let fx_node = id_gen.make(line_no, Stmt::SksFx { filter: fx_str });
                    push_stmt(&mut top_nodes, &mut current_label, fx_node);
                }
            }
            "anime" if parts.len() >= 2 => {
                let name = parts[1].to_string();
                let mut looping = false;
                let mut keep = false;
                let mut transition = None;
                let mut timer = None;
                let mut j = 2usize;
                while j < parts.len() {
                    if parts[j].eq_ignore_ascii_case("loop") {
                        looping = true;
                        j += 1;
                    } else if parts[j].eq_ignore_ascii_case("keep") {
                        keep = true;
                        j += 1;
                    } else if parts[j] == "with" && j + 1 < parts.len() {
                        transition = Some(parts[j + 1].to_string());
                        j += 2;
                    } else if parts[j] == "timer" && j + 1 < parts.len() {
                        timer = parts[j + 1].parse::<f64>().ok();
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                let node = id_gen.make(
                    line_no,
                    Stmt::SksAnime {
                        name,
                        looping,
                        keep,
                        transition,
                        timer,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "canvas" if parts.len() >= 2 => {
                let id = parts[1..].join(" ");
                let node = id_gen.make(line_no, Stmt::SksCanvas { id: Some(id) });
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "show" if parts.len() >= 2 => {
                let stmt = parse_sks_show(&parts[1..]);
                let node = id_gen.make(line_no, stmt);
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "cg" if parts.len() >= 2 => {
                let stmt = parse_sks_cg(&parts[1..]);
                let node = id_gen.make(line_no, stmt);
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "hide" if parts.len() >= 2 => {
                if parts[1].eq_ignore_ascii_case("canvas") {
                    let node = id_gen.make(line_no, Stmt::SksCanvas { id: None });
                    push_stmt(&mut top_nodes, &mut current_label, node);
                } else {
                    let immediate =
                        parts.len() > 2 && parts[2].eq_ignore_ascii_case("immediate");
                    let node = id_gen.make(
                        line_no,
                        Stmt::SksHide {
                            character: parts[1].to_string(),
                            immediate,
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
            }
            "nvl" => {
                // 保留 SKS nvl 参数到 mode 编码，无参数时即 "nvl"
                let mut mode = "nvl".to_string();
                if parts.contains(&"replace") {
                    mode.push_str(":replace");
                }
                if parts.contains(&"preserve") {
                    mode.push_str(":preserve");
                }
                for p in &parts[1..] {
                    if p.starts_with("style:") || p.starts_with("layout:") {
                        mode.push(':');
                        mode.push_str(p);
                    }
                }
                let node = id_gen.make(line_no, Stmt::NvlMode { mode, end: false });
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "endnvl" => {
                let node = id_gen.make(
                    line_no,
                    Stmt::NvlMode {
                        mode: "nvl".into(),
                        end: true,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "nvln" => {
                let node = id_gen.make(
                    line_no,
                    Stmt::NvlMode {
                        mode: "nvln".into(),
                        end: false,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "endnvln" => {
                let node = id_gen.make(
                    line_no,
                    Stmt::NvlMode {
                        mode: "nvln".into(),
                        end: true,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "nvlm" => {
                let node = id_gen.make(
                    line_no,
                    Stmt::NvlMode {
                        mode: "nvlm".into(),
                        end: false,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "endnvlm" => {
                let node = id_gen.make(
                    line_no,
                    Stmt::NvlMode {
                        mode: "nvlm".into(),
                        end: true,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "fx" if parts.len() >= 2 => {
                let filter = parts[1..].join(" ");
                let node = id_gen.make(line_no, Stmt::SksFx { filter });
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "play" if parts.len() >= 3 => {
                if parts[1] == "music" {
                    let music_file = parts[2..].join(" ");
                    let node = id_gen.make(
                        line_no,
                        Stmt::Play {
                            channel: "music".into(),
                            file: Expr::Str(music_file),
                            fadein: None,
                            fadeout: None,
                            looping: Some(true),
                            volume: None,
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                } else if parts[1] == "sound" {
                    let sound_file = parts[2].to_string();
                    let looping = parts.get(3).is_some_and(|&p| p == "loop");
                    let node = id_gen.make(
                        line_no,
                        Stmt::Play {
                            channel: "sound".into(),
                            file: Expr::Str(sound_file),
                            fadein: None,
                            fadeout: None,
                            looping: Some(looping),
                            volume: None,
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
            }
            "voice" => {
                let vf = trimmed["voice".len()..].trim();
                if !vf.is_empty() {
                    let node = id_gen.make(
                        line_no,
                        Stmt::Voice {
                            file: Expr::Str(vf.to_string()),
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
            }
            "stop" if parts.len() >= 2 => match parts[1] {
                "music" | "sound" | "voice" => {
                    let node = id_gen.make(
                        line_no,
                        Stmt::Stop {
                            channel: parts[1].to_string(),
                            fadeout: None,
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
                "anime" => {
                    let node = id_gen.make(line_no, Stmt::SksStopAnime);
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
                _ => {}
            },
            "bool" if parts.len() >= 3 => {
                let var = parts[1].to_string();
                let val = parts[2].eq_ignore_ascii_case("true");
                let node = id_gen.make(
                    line_no,
                    Stmt::Dollar {
                        code: trimmed.to_string(),
                        parsed: DollarStmt::Assign {
                            target: var,
                            value: Expr::Bool(val),
                        },
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            "api" => {
                let payload = trimmed["api".len()..].trim();
                if !payload.is_empty() {
                    let (api_name, raw_params) = match find_first_whitespace_outside_quotes(payload)
                    {
                        Some(idx) => (payload[..idx].trim(), payload[idx + 1..].trim()),
                        None => (payload, ""),
                    };
                    if !api_name.is_empty() {
                        let params = parse_api_params(raw_params);
                        let node = id_gen.make(
                            line_no,
                            Stmt::SksApiCall {
                                name: api_name.to_string(),
                                params,
                            },
                        );
                        push_stmt(&mut top_nodes, &mut current_label, node);
                    }
                }
            }
            "achievement" if parts.len() >= 2 => {
                let (action, id) = if parts.len() >= 3 {
                    (parts[1].to_ascii_lowercase(), parts[2..].join(" "))
                } else {
                    ("unlock".to_string(), parts[1].to_string())
                };
                if !id.is_empty() {
                    let api_name = match action.as_str() {
                        "register" => "steam.achievement.register",
                        "clear" | "reset" | "cancel" => "steam.achievement.clear",
                        _ => "steam.achievement.unlock",
                    };
                    let node = id_gen.make(
                        line_no,
                        Stmt::SksApiCall {
                            name: api_name.to_string(),
                            params: vec![("id".into(), id)],
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
            }
            "pause" => {
                if let Some(dur) = parse_pause_duration(trimmed, &parts) {
                    let node = id_gen.make(
                        line_no,
                        Stmt::Pause {
                            duration: Some(Expr::Float(dur)),
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                }
            }
            "shake" => {
                let mut duration = None;
                let mut intensity = None;
                let mut target = None;
                let mut j = 1usize;
                while j < parts.len() {
                    if parts[j] == "duration" && j + 1 < parts.len() {
                        duration = parts[j + 1].parse::<f64>().ok();
                        j += 2;
                    } else if parts[j] == "intensity" && j + 1 < parts.len() {
                        intensity = parts[j + 1].parse::<f64>().ok();
                        j += 2;
                    } else if parts[j] == "target" && j + 1 < parts.len() {
                        target = Some(parts[j + 1].to_string());
                        j += 2;
                    } else {
                        j += 1;
                    }
                }
                let node = id_gen.make(
                    line_no,
                    Stmt::SksShake {
                        duration,
                        intensity,
                        target,
                    },
                );
                push_stmt(&mut top_nodes, &mut current_label, node);
            }
            _ => {
                // 支持紧贴括号写法 `pause(0.5)`
                if let Some(dur) = parse_paren_pause_only(trimmed) {
                    let node = id_gen.make(
                        line_no,
                        Stmt::Pause {
                            duration: Some(Expr::Float(dur)),
                        },
                    );
                    push_stmt(&mut top_nodes, &mut current_label, node);
                } else if let Some(say) = parse_sks_say(trimmed) {
                    let node = id_gen.make(line_no, Stmt::SksSay(say));
                    push_stmt(&mut top_nodes, &mut current_label, node);
                } else if count_unescaped_double_quotes(trimmed) > 0 {
                    return Err(ParseError::Syntax {
                        file: id_gen.file.clone(),
                        line: line_no,
                        message: format!("无法解析包含双引号的 SKS 语句: {trimmed}"),
                    });
                }
            }
        }
        i += 1;
    }

    flush_label(&mut top_nodes, &mut current_label, id_gen);
    Ok(top_nodes)
}

fn parse_optional_sks_condition(tokens: &[&str]) -> Option<Expr> {
    if tokens.first().copied() != Some("if") {
        return None;
    }
    if tokens.len() >= 3 && is_word_ident(tokens[1]) {
        if tokens[2].eq_ignore_ascii_case("true") {
            return Some(Expr::Ident(tokens[1].to_string()));
        }
        if tokens[2].eq_ignore_ascii_case("false") {
            return Some(Expr::Unary {
                op: crate::ast::UnaryOp::Not,
                operand: Box::new(Expr::Ident(tokens[1].to_string())),
            });
        }
    }
    if tokens.len() >= 3 && tokens[1].eq_ignore_ascii_case("not") && is_word_ident(tokens[2]) {
        return Some(Expr::Unary {
            op: crate::ast::UnaryOp::Not,
            operand: Box::new(Expr::Ident(tokens[2].to_string())),
        });
    }
    if tokens.len() >= 2 {
        if let Some(var) = tokens[1].strip_prefix('!') {
            if is_word_ident(var) {
                return Some(Expr::Unary {
                    op: crate::ast::UnaryOp::Not,
                    operand: Box::new(Expr::Ident(var.to_string())),
                });
            }
        } else if is_word_ident(tokens[1]) {
            return Some(Expr::Ident(tokens[1].to_string()));
        }
    }
    None
}

fn parse_menu_choice_line(line: &str) -> Option<(String, String, Option<Expr>)> {
    let start_q = line.find('"')?;
    let rest = &line[start_q + 1..];
    let mut end_q = None;
    for (idx, ch) in rest.char_indices() {
        if ch == '"' && !is_escaped_quote(rest, idx) {
            end_q = Some(idx);
            break;
        }
    }
    let eq = end_q?;
    let caption = unescape_quoted(&rest[..eq]);
    let after = rest[eq + 1..].trim();
    let tokens: Vec<&str> = after.split_whitespace().collect();
    let target = *tokens.first()?;
    if target.is_empty() {
        return None;
    }
    let condition = parse_optional_sks_condition(&tokens[1..]);
    Some((caption, target.to_string(), condition))
}

fn parse_scene_or_movie_params(
    params: &[&str],
) -> (
    String,
    Vec<String>,
    Option<f64>,
    Option<String>,
    Option<String>,
    Option<i32>,
    Option<String>,
) {
    let mut main_name = String::new();
    let mut layers = Vec::new();
    let mut timer = None;
    let mut transition = None;
    let mut animation = None;
    let mut repeat_count = None;
    let mut fx_str = None;

    let joined = params.join(" ");
    if params.first().is_some_and(|p| p.starts_with('[')) && joined.contains(']') {
        if let (Some(sb), Some(eb)) = (joined.find('['), joined.find(']')) {
            if eb > sb {
                layers = joined[sb + 1..eb]
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if let Some(first) = layers.first() {
                    main_name = first.split(':').next().unwrap_or("").to_string();
                }
                let rem: Vec<&str> = joined[eb + 1..].split_whitespace().collect();
                parse_scene_modifiers(
                    &rem,
                    &mut timer,
                    &mut transition,
                    &mut animation,
                    &mut repeat_count,
                    &mut fx_str,
                );
                return (
                    main_name,
                    layers,
                    timer,
                    transition,
                    animation,
                    repeat_count,
                    fx_str,
                );
            }
        }
    }

    let first_kw = params
        .iter()
        .position(|p| matches!(*p, "timer" | "with" | "an" | "repeat" | "fx"))
        .unwrap_or(params.len());
    main_name = params[..first_kw].join(" ");
    parse_scene_modifiers(
        &params[first_kw..],
        &mut timer,
        &mut transition,
        &mut animation,
        &mut repeat_count,
        &mut fx_str,
    );

    (
        main_name,
        layers,
        timer,
        transition,
        animation,
        repeat_count,
        fx_str,
    )
}

fn parse_scene_modifiers(
    tokens: &[&str],
    timer: &mut Option<f64>,
    transition: &mut Option<String>,
    animation: &mut Option<String>,
    repeat_count: &mut Option<i32>,
    fx_str: &mut Option<String>,
) {
    let mut i = 0usize;
    while i < tokens.len() {
        match tokens[i] {
            "timer" if i + 1 < tokens.len() => {
                *timer = tokens[i + 1].parse::<f64>().ok();
                i += 2;
            }
            "with" if i + 1 < tokens.len() => {
                *transition = Some(tokens[i + 1].to_string());
                i += 2;
            }
            "an" if i + 1 < tokens.len() => {
                *animation = Some(tokens[i + 1].to_string());
                i += 2;
            }
            "repeat" if i + 1 < tokens.len() => {
                *repeat_count = tokens[i + 1].parse::<i32>().ok();
                i += 2;
            }
            "fx" => {
                let mut fx_parts = Vec::new();
                let mut j = i + 1;
                while j < tokens.len() {
                    if matches!(tokens[j], "with" | "timer" | "an" | "repeat" | "fx") {
                        break;
                    }
                    fx_parts.push(tokens[j]);
                    j += 1;
                }
                if !fx_parts.is_empty() {
                    *fx_str = Some(fx_parts.join(" "));
                }
                i = j;
            }
            _ => i += 1,
        }
    }
}

fn parse_sks_show(args: &[&str]) -> Stmt {
    let character = args[0].to_string();
    let rest = &args[1..];
    let mut at_idx = None;
    let mut an_idx = None;
    let mut repeat_idx = None;
    for (idx, &tok) in rest.iter().enumerate() {
        if tok == "at" {
            at_idx = Some(idx);
        } else if tok == "an" {
            an_idx = Some(idx);
        } else if tok == "repeat" {
            repeat_idx = Some(idx);
            break;
        }
    }
    let repeat_count = repeat_idx
        .and_then(|ri| rest.get(ri + 1))
        .and_then(|s| s.parse::<i32>().ok());
    let end_idx = repeat_idx.unwrap_or(rest.len());

    let mut pose = None;
    let mut expression = None;
    let mut position = None;
    let mut animation = None;

    if let Some(an) = an_idx.filter(|&a| a < end_idx) {
        if an + 1 < end_idx {
            animation = Some(rest[an + 1].to_string());
        }
        if let Some(at) = at_idx.filter(|&a| a < an) {
            let (p, e) = resolve_character_attributes(&rest[..at]);
            pose = p;
            expression = e;
            if at + 1 < an {
                position = Some(rest[at + 1].to_string());
            }
        } else {
            let (p, e) = resolve_character_attributes(&rest[..an]);
            pose = p;
            expression = e;
        }
    } else if let Some(at) = at_idx.filter(|&a| a < end_idx) {
        let (p, e) = resolve_character_attributes(&rest[..at]);
        pose = p;
        expression = e;
        if at + 1 < end_idx {
            position = Some(rest[at + 1].to_string());
        }
    } else {
        let mut plain = Vec::new();
        for &tok in &rest[..end_idx] {
            if let Some(p) = tok.strip_prefix("pose:") {
                pose = Some(p.to_string());
            } else if let Some(e) = tok.strip_prefix("expression:") {
                expression = Some(e.to_string());
            } else {
                plain.push(tok);
            }
        }
        if !plain.is_empty() {
            let (p, e) = resolve_character_attributes(&plain);
            pose = p.or(pose);
            expression = e.or(expression);
        }
    }

    Stmt::SksShow {
        character,
        pose,
        expression,
        position,
        animation,
        repeat_count,
    }
}

fn parse_sks_cg(args: &[&str]) -> Stmt {
    let character = args[0].to_string();
    let rest = &args[1..];
    let mut first_mod = rest.len();
    let mut has_pos = false;
    let mut position = None;
    let mut transition = None;
    let mut animation = None;
    let mut repeat_count = None;

    let is_mod = |s: &str| matches!(s, "at" | "with" | "an" | "repeat");
    let mut i = 0usize;
    while i < rest.len() {
        let m = rest[i];
        if !is_mod(m) {
            i += 1;
            continue;
        }
        if i < first_mod {
            first_mod = i;
        }
        if i + 1 >= rest.len() || is_mod(rest[i + 1]) {
            i += 1;
            continue;
        }
        let val = rest[i + 1];
        match m {
            "at" => {
                position = Some(val.to_string());
                has_pos = true;
            }
            "with" => transition = Some(val.to_string()),
            "an" => animation = Some(val.to_string()),
            "repeat" => repeat_count = val.parse::<i32>().ok(),
            _ => {}
        }
        i += 2;
    }

    let attr_parts = &rest[..first_mod];
    let mut pose = None;
    let mut expr_tokens: Vec<&str> = Vec::new();
    let mut plain_tokens: Vec<&str> = Vec::new();
    let mut has_explicit_prefix = false;
    for &a in attr_parts {
        if let Some(p) = a.strip_prefix("pose:") {
            if !p.is_empty() {
                pose = Some(p.to_string());
            }
            has_explicit_prefix = true;
        } else if let Some(e) = a.strip_prefix("expression:") {
            if !e.is_empty() {
                expr_tokens.push(e);
            }
            has_explicit_prefix = true;
        } else {
            plain_tokens.push(a);
        }
    }
    if !plain_tokens.is_empty() {
        if !has_explicit_prefix && has_pos && plain_tokens.len() >= 2 {
            pose = Some(plain_tokens[0].to_string());
            expr_tokens.extend_from_slice(&plain_tokens[1..]);
        } else if pose.is_none() && is_pose_token(plain_tokens[0]) {
            pose = Some(plain_tokens[0].to_string());
            expr_tokens.extend_from_slice(&plain_tokens[1..]);
        } else {
            expr_tokens.extend_from_slice(&plain_tokens);
        }
    }
    let expression = if expr_tokens.is_empty() {
        None
    } else {
        let encoded = CharacterExpressionLayers::from_tokens(&expr_tokens, 2).encode_script_form();
        if encoded.is_empty() {
            None
        } else {
            Some(encoded)
        }
    };

    Stmt::SksCg {
        character,
        pose,
        expression,
        position,
        transition,
        animation,
        repeat_count,
    }
}

fn parse_api_params(raw: &str) -> Vec<(String, String)> {
    let mut params = Vec::new();
    if raw.trim().is_empty() {
        return params;
    }
    for tok in split_whitespace_respecting_quotes(raw) {
        if tok.is_empty() {
            continue;
        }
        if let Some(eq) = tok.find('=') {
            if eq > 0 {
                let k = tok[..eq].trim().to_string();
                let v = unescape_quoted(strip_matching_quotes(tok[eq + 1..].trim()));
                if !k.is_empty() {
                    params.push((k, v));
                }
                continue;
            }
        }
        params.push((tok.trim().to_string(), "true".to_string()));
    }
    params
}

fn parse_paren_pause_only(line: &str) -> Option<f64> {
    let inner = line.strip_prefix("pause(")?.strip_suffix(')')?;
    let d: f64 = inner.trim().parse().ok()?;
    if d > 0.0 { Some(d) } else { None }
}

fn parse_pause_duration(trimmed: &str, parts: &[&str]) -> Option<f64> {
    if let Some(d) = parse_paren_pause_only(trimmed) {
        return Some(d);
    }
    parts.get(1)?.parse::<f64>().ok().filter(|&d| d > 0.0)
}

#[derive(Default)]
struct ParsedAttrs {
    pose: Option<String>,
    expression: Option<String>,
    position: Option<String>,
    inline_api_token: Option<String>,
    animation: Option<String>,
    repeat_count: Option<i32>,
}

fn parse_prefix_attr_tokens(attrs: &[&str]) -> ParsedAttrs {
    if attrs.is_empty() {
        return ParsedAttrs::default();
    }
    let mut at_idx = None;
    let mut an_idx = None;
    let mut repeat_idx = None;
    for (idx, &tok) in attrs.iter().enumerate() {
        if tok == "at" {
            at_idx = Some(idx);
        } else if tok == "an" {
            an_idx = Some(idx);
        } else if tok == "repeat" {
            repeat_idx = Some(idx);
            break;
        }
    }
    let repeat_count = repeat_idx
        .and_then(|ri| attrs.get(ri + 1))
        .and_then(|s| s.parse::<i32>().ok());
    let end_idx = repeat_idx.unwrap_or(attrs.len());

    let mut animation = None;
    let mut position = None;
    let regular: &[&str] = if let Some(an) = an_idx.filter(|&a| a < end_idx) {
        if an + 1 < end_idx {
            animation = Some(attrs[an + 1].to_string());
        }
        if let Some(at) = at_idx.filter(|&a| a < an) {
            if at + 1 < an {
                position = Some(attrs[at + 1].to_string());
            }
            &attrs[..at]
        } else {
            &attrs[..an]
        }
    } else if let Some(at) = at_idx.filter(|&a| a < end_idx) {
        if at + 1 < end_idx {
            position = Some(attrs[at + 1].to_string());
        }
        &attrs[..at]
    } else {
        &attrs[..end_idx]
    };

    let (pose, expression) = resolve_character_attributes(regular);
    let mut inline_api_token = None;
    for &t in regular {
        if is_inline_api_token(t) {
            inline_api_token = Some(t.to_string());
        }
    }

    ParsedAttrs {
        pose,
        expression,
        position,
        inline_api_token,
        animation,
        repeat_count,
    }
}

#[derive(Default)]
struct TailMeta {
    dialogue_tag: Option<String>,
    dialogue_tags: Vec<String>,
    tail_character: Option<String>,
    tail_pose: Option<String>,
    tail_expression: Option<String>,
    tail_animation: Option<String>,
    tail_repeat_count: Option<i32>,
}

/// 判定是否为对白播控/提示类专用行尾标签（绝不会作为角色名或角色立绘表情出现）。
fn is_dialogue_mode_tag(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "cinematic_auto"
            | "cinematic_manual"
            | "dense_fast"
            | "dense_fast_happy"
            | "dense_fast_flustered"
            | "knowledge_notice"
            | "shake"
    ) || lower.starts_with("cinematic_")
        || lower.starts_with("dense_fast")
        || lower.starts_with("shake_")
        || lower.ends_with("_notice")
        || lower.contains("_then_")
}

/// 判定是否为已知对白行尾标签（包含播控标签与常见通用情绪头像标签）。
fn is_known_dialogue_tag(token: &str) -> bool {
    if is_dialogue_mode_tag(token) {
        return true;
    }
    let lower = token.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "anxious"
            | "sad"
            | "shocked"
            | "flustered"
            | "angry"
            | "happy"
            | "shy"
            | "avert"
            | "ehe"
            | "base"
    )
}

fn is_tail_pose_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    lower.starts_with("pose")
}

fn parse_tail_control(tokens: &[&str]) -> TailMeta {
    if tokens.is_empty() {
        return TailMeta::default();
    }
    let mut base = Vec::new();
    let mut tail_animation = None;
    let mut tail_repeat_count = None;
    let mut i = 0usize;
    while i < tokens.len() {
        if tokens[i] == "repeat" && i + 1 < tokens.len() {
            tail_repeat_count = tokens[i + 1].parse::<i32>().ok();
            i += 2;
        } else if tokens[i] == "an" && i + 1 < tokens.len() {
            tail_animation = Some(tokens[i + 1].to_string());
            i += 2;
        } else {
            base.push(tokens[i]);
            i += 1;
        }
    }
    if base.is_empty() {
        return TailMeta {
            tail_animation,
            tail_repeat_count,
            ..Default::default()
        };
    }
    let tail_character = Some(base[0].to_string());
    let rest = &base[1..];
    let (tail_pose, tail_expression) = if rest.len() == 1 {
        if rest[0].to_ascii_lowercase().starts_with("pose") {
            (Some(rest[0].to_string()), None)
        } else {
            (None, Some(rest[0].to_string()))
        }
    } else if rest.len() > 1 {
        (Some(rest[0].to_string()), Some(rest[1..].join("_")))
    } else {
        (None, None)
    };
    TailMeta {
        dialogue_tag: None,
        dialogue_tags: Vec::new(),
        tail_character,
        tail_pose,
        tail_expression,
        tail_animation,
        tail_repeat_count,
    }
}

fn parse_dialogue_tail(raw_tail: &str) -> TailMeta {
    let tail = raw_tail.trim();
    if tail.is_empty() {
        return TailMeta::default();
    }
    let tokens: Vec<&str> = tail.split_whitespace().collect();
    if tokens.is_empty() || !tokens.iter().all(|t| is_simple_token(t)) {
        return TailMeta::default();
    }
    if tokens.len() == 1 {
        let tag = tokens[0].to_string();
        return TailMeta {
            dialogue_tag: Some(tag.clone()),
            dialogue_tags: vec![tag],
            ..Default::default()
        };
    }

    // 1. 若存在 `pose*` 标记（位于 idx >= 1），则 `tokens[idx - 1]` 必为尾随角色名，`tokens[..idx - 1]` 全部为行尾标签。
    //    例：`res_a1 pose1 happysmile an bounce` -> tags=[], control=[res_a1, pose1, ...]
    //    例：`happy char_b pose1 happy an bounce` -> tags=[happy], control=[char_b, pose1, ...]
    //    例：`happy cinematic_auto char_b pose1 smile` -> tags=[happy, cinematic_auto], control=[char_b, pose1, ...]
    if let Some(pose_idx) = tokens.iter().enumerate().skip(1).find_map(|(idx, &tok)| {
        is_tail_pose_token(tok).then_some(idx)
    }) {
        let ctrl_start = pose_idx - 1;
        let tags: Vec<String> = tokens[..ctrl_start].iter().map(|s| (*s).to_string()).collect();
        let mut meta = parse_tail_control(&tokens[ctrl_start..]);
        meta.dialogue_tag = tags.first().cloned();
        meta.dialogue_tags = tags;
        return meta;
    }

    // 2. 若不含 `pose*`，但存在 `an <anim>`（或 `repeat <n>`）角色控制关键字，分离前导对白标签与尾随角色控制。
    if let Some(an_idx) = tokens
        .iter()
        .enumerate()
        .find_map(|(idx, &tok)| (tok == "an" && idx + 1 < tokens.len()).then_some(idx))
    {
        if an_idx == 0 {
            return parse_tail_control(&tokens);
        }
        // `an` 之前至少保留 1 个 token 作为 `tail_character`；
        // 若前导序列包含播控/变脸模式标签（如 `<custom_mood> cinematic_auto`），则其及之前项一并归入 `dialogue_tags`。
        let last_mode_end = tokens[..an_idx]
            .iter()
            .rposition(|t| is_dialogue_mode_tag(t))
            .map(|idx| idx + 1)
            .unwrap_or(0)
            .min(an_idx - 1);
        let mut tag_end = last_mode_end;
        while tag_end + 1 < an_idx && is_known_dialogue_tag(tokens[tag_end]) {
            tag_end += 1;
        }
        let tags: Vec<String> = tokens[..tag_end].iter().map(|s| (*s).to_string()).collect();
        let mut meta = parse_tail_control(&tokens[tag_end..]);
        meta.dialogue_tag = tags.first().cloned();
        meta.dialogue_tags = tags;
        return meta;
    }

    // 3. 无 `pose*` 也无 `an`：区分“纯多行尾标签”（如 `anxious cinematic_auto`、`sad knowledge_notice`、
    //    `neutral neutral_then_away`）与传统 2-token 尾随立绘控制（如 `heroine smile`）。
    let all_known_tags = tokens.iter().all(|t| is_known_dialogue_tag(t));
    let has_mode_tag = tokens.iter().any(|t| is_dialogue_mode_tag(t));
    if all_known_tags || has_mode_tag {
        // 最后一个播控/变脸模式标签（含 `*_then_*`）及其之前的任意简单标识符均属于对白标签（无需硬编码作品专属表情名），
        // 随后继续吸收连续已知标签；若剩余恰含 2+ 非模式项（如 `cinematic_auto heroine smile`），则解析为尾随立绘控制。
        let last_mode_end = tokens
            .iter()
            .rposition(|t| is_dialogue_mode_tag(t))
            .map(|idx| idx + 1)
            .unwrap_or(0);
        let mut tag_end = last_mode_end;
        while tag_end < tokens.len() && is_known_dialogue_tag(tokens[tag_end]) {
            tag_end += 1;
        }
        let remaining = &tokens[tag_end..];
        if remaining.len() >= 2 && remaining.iter().all(|t| !is_dialogue_mode_tag(t)) {
            let tags: Vec<String> = tokens[..tag_end].iter().map(|s| (*s).to_string()).collect();
            let mut meta = parse_tail_control(remaining);
            meta.dialogue_tag = tags.first().cloned();
            meta.dialogue_tags = tags;
            return meta;
        }
        let tags: Vec<String> = tokens.iter().map(|s| (*s).to_string()).collect();
        return TailMeta {
            dialogue_tag: tags.first().cloned(),
            dialogue_tags: tags,
            ..Default::default()
        };
    }

    // 4. 传统 2-token 尾随立绘控制（如 `"旁白" heroine smile`）或前导未知 tag + 尾随控制
    if tokens.len() == 2 {
        return parse_tail_control(&tokens);
    }
    let mut meta = parse_tail_control(&tokens[1..]);
    let first = tokens[0].to_string();
    meta.dialogue_tag = Some(first.clone());
    meta.dialogue_tags = vec![first];
    meta
}

/// 抽取行中的主双引号对，返回 `(before_quote, dialogue_text, after_quote)`。
fn split_quoted_dialogue(line: &str) -> Option<(&str, String, &str)> {
    let first_q = line.find('"')?;
    let after_first = &line[first_q + 1..];
    let mut end_q = None;
    for (idx, ch) in after_first.char_indices() {
        if ch == '"' && !is_escaped_quote(after_first, idx) {
            end_q = Some(idx);
            break;
        }
    }
    let eq = end_q?;
    let before = line[..first_q].trim();
    let dialogue = unescape_quoted(&after_first[..eq]);
    let after = after_first[eq + 1..].trim();
    Some((before, dialogue, after))
}

fn extract_trailing_condition(after: &str) -> (&str, Option<(String, bool)>) {
    let tokens: Vec<&str> = after.split_whitespace().collect();
    if tokens.len() >= 3 {
        let n = tokens.len();
        if tokens[n - 3] == "if"
            && is_word_ident(tokens[n - 2])
            && matches!(tokens[n - 1], "true" | "false")
        {
            let var = tokens[n - 2].to_string();
            let val = tokens[n - 1] == "true";
            // 定位最后一个 "if <var> <bool>" 之前的后缀
            let prefix_len = tokens[..n - 3].len();
            if prefix_len == 0 {
                return ("", Some((var, val)));
            }
            // 重新从原字符串切出尾部条件前的内容
            if let Some(if_pos) = after.rfind(" if ") {
                return (after[..if_pos].trim(), Some((var, val)));
            }
        }
    }
    (after, None)
}

fn parse_sks_say(line: &str) -> Option<SksSayStmt> {
    let (before, dialogue, after_raw) = split_quoted_dialogue(line)?;
    let (tail_str, condition) = extract_trailing_condition(after_raw);
    let tail_meta = parse_dialogue_tail(tail_str);

    if before.is_empty() {
        return Some(SksSayStmt {
            character: None,
            dialogue,
            dialogue_tag: tail_meta.dialogue_tag,
            dialogue_tags: tail_meta.dialogue_tags,
            tail_character: tail_meta.tail_character,
            tail_pose: tail_meta.tail_pose,
            tail_expression: tail_meta.tail_expression,
            tail_animation: tail_meta.tail_animation,
            tail_repeat_count: tail_meta.tail_repeat_count,
            condition,
            ..Default::default()
        });
    }

    // 检查时序差分切换：`x [start,delay,end] ... "dialogue"`
    if let (Some(lb), Some(rb)) = (before.find('['), before.find(']')) {
        if rb > lb {
            let before_bracket = before[..lb].trim();
            let inside = before[lb + 1..rb].trim();
            let after_bracket = before[rb + 1..].trim();
            let segs: Vec<&str> = inside.split(',').map(str::trim).collect();
            let pre_tokens: Vec<&str> = before_bracket.split_whitespace().collect();
            if segs.len() == 3 && !pre_tokens.is_empty() {
                if let Ok(delay) = segs[1].parse::<f64>() {
                    if delay > 0.0 {
                        let character = pre_tokens[0].to_string();
                        let b_attrs = parse_prefix_attr_tokens(&pre_tokens[1..]);
                        let a_tokens: Vec<&str> = after_bracket.split_whitespace().collect();
                        let a_attrs = parse_prefix_attr_tokens(&a_tokens);
                        return Some(SksSayStmt {
                            character: Some(character),
                            dialogue,
                            pose: a_attrs.pose.or(b_attrs.pose),
                            expression: a_attrs.expression.or(b_attrs.expression),
                            position: a_attrs.position.or(b_attrs.position),
                            animation: a_attrs.animation.or(b_attrs.animation),
                            repeat_count: a_attrs.repeat_count.or(b_attrs.repeat_count),
                            inline_api_token: a_attrs.inline_api_token.or(b_attrs.inline_api_token),
                            timed_expression: Some((
                                segs[0].to_string(),
                                delay,
                                segs[2].to_string(),
                            )),
                            dialogue_tag: tail_meta.dialogue_tag,
                            dialogue_tags: tail_meta.dialogue_tags,
                            tail_character: tail_meta.tail_character,
                            tail_pose: tail_meta.tail_pose,
                            tail_expression: tail_meta.tail_expression,
                            tail_animation: tail_meta.tail_animation,
                            tail_repeat_count: tail_meta.tail_repeat_count,
                            condition,
                        });
                    }
                }
            }
        }
    }

    let parts: Vec<&str> = before.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    let character = parts[0].to_string();
    let attrs = parse_prefix_attr_tokens(&parts[1..]);

    Some(SksSayStmt {
        character: Some(character),
        dialogue,
        pose: attrs.pose,
        expression: attrs.expression,
        position: attrs.position,
        animation: attrs.animation,
        repeat_count: attrs.repeat_count,
        timed_expression: None,
        inline_api_token: attrs.inline_api_token,
        dialogue_tag: tail_meta.dialogue_tag,
        dialogue_tags: tail_meta.dialogue_tags,
        tail_character: tail_meta.tail_character,
        tail_pose: tail_meta.tail_pose,
        tail_expression: tail_meta.tail_expression,
        tail_animation: tail_meta.tail_animation,
        tail_repeat_count: tail_meta.tail_repeat_count,
        condition,
    })
}

#[cfg(test)]
mod tests {
    use crate::Stmt;

    #[test]
    fn sks_scene_fx_stops_before_with_and_other_modifiers() {
        let src = r#"
label start
scene sky fx blur with diss
scene forest fx dreamy intensity:0.6 timer 2.5 with wipe
"#;
        let sf = crate::parse_script_file("GameScript/labels/test_fx.sks", src).unwrap();
        let Stmt::Label { body, .. } = &sf.statements[0].stmt else {
            panic!("expected label");
        };
        assert_eq!(body.len(), 2);

        match &body[0].stmt {
            Stmt::SksScene {
                background,
                fx,
                transition,
                ..
            } => {
                assert_eq!(background, "sky");
                assert_eq!(fx.as_deref(), Some("blur"));
                assert_eq!(transition.as_deref(), Some("diss"));
            }
            other => panic!("expected SksScene, got {other:?}"),
        }

        match &body[1].stmt {
            Stmt::SksScene {
                background,
                fx,
                timer,
                transition,
                ..
            } => {
                assert_eq!(background, "forest");
                assert_eq!(fx.as_deref(), Some("dreamy intensity:0.6"));
                assert_eq!(*timer, Some(2.5));
                assert_eq!(transition.as_deref(), Some("wipe"));
            }
            other => panic!("expected SksScene, got {other:?}"),
        }
    }

    #[test]
    fn sks_dialogue_tags_and_tail_controls_are_distinguished_accurately() {
        let src = r#"
label start
me "单标签测试/jp 単一タグ/" anxious
me "双标签播控测试/jp 二重タグ/" anxious cinematic_auto
me "双标签提示测试/jp /" sad knowledge_notice
me "双标签表情过渡/jp /" neutral neutral_then_away
me "双标签高速打字/jp /" dense_fast_happy cinematic_manual
"然后同时笑出了声。/jp /" happy char_b pose1 happy an bounce_a
"双标签加尾随控制。/jp /" happy cinematic_auto char_b pose1 smile an turn_leave
"旅伴点了点头。/jp 仲間が頷く。/" res_a1 pose1 happysmile an bounce_b
"她笑了笑，转身离开。/jp /" char_b pose1 smile an turn_leave
"传统二元旁白尾控。/jp /" heroine smile
me "自定义表情配播控/jp /" custom_mood cinematic_auto
"#;
        let sf = crate::parse_script_file("GameScript/labels/test_tags.sks", src).unwrap();
        let Stmt::Label { body, .. } = &sf.statements[0].stmt else {
            panic!("expected label");
        };
        assert_eq!(body.len(), 11);

        let as_say = |idx: usize| match &body[idx].stmt {
            Stmt::SksSay(s) => s,
            other => panic!("expected SksSay at {idx}, got {other:?}"),
        };

        // 1. 单标签 + /jp .../ 保留原文并可被 locale 解析
        let s0 = as_say(0);
        assert_eq!(s0.dialogue_tag.as_deref(), Some("anxious"));
        assert_eq!(s0.dialogue_tags, vec!["anxious"]);
        assert!(s0.tail_character.is_none());
        assert_eq!(
            crate::resolve_localized_text(&s0.dialogue, "zhs", "zhs"),
            "单标签测试"
        );
        assert_eq!(
            crate::resolve_localized_text(&s0.dialogue, "jp", "zhs"),
            "単一タグ"
        );

        // 2-5. 双标签不被误判为 tail_character/tail_expression
        let s1 = as_say(1);
        assert_eq!(s1.dialogue_tag.as_deref(), Some("anxious"));
        assert_eq!(s1.dialogue_tags, vec!["anxious", "cinematic_auto"]);
        assert!(s1.tail_character.is_none());
        assert!(s1.tail_expression.is_none());

        let s2 = as_say(2);
        assert_eq!(s2.dialogue_tag.as_deref(), Some("sad"));
        assert_eq!(s2.dialogue_tags, vec!["sad", "knowledge_notice"]);
        assert!(s2.tail_character.is_none());

        let s3 = as_say(3);
        assert_eq!(s3.dialogue_tag.as_deref(), Some("neutral"));
        assert_eq!(s3.dialogue_tags, vec!["neutral", "neutral_then_away"]);
        assert!(s3.tail_character.is_none());

        let s4 = as_say(4);
        assert_eq!(s4.dialogue_tag.as_deref(), Some("dense_fast_happy"));
        assert_eq!(s4.dialogue_tags, vec!["dense_fast_happy", "cinematic_manual"]);
        assert!(s4.tail_character.is_none());

        // 6. 单标签 + 尾随角色控制
        let s5 = as_say(5);
        assert_eq!(s5.dialogue_tag.as_deref(), Some("happy"));
        assert_eq!(s5.dialogue_tags, vec!["happy"]);
        assert_eq!(s5.tail_character.as_deref(), Some("char_b"));
        assert_eq!(s5.tail_pose.as_deref(), Some("pose1"));
        assert_eq!(s5.tail_expression.as_deref(), Some("happy"));
        assert_eq!(s5.tail_animation.as_deref(), Some("bounce_a"));

        // 7. 双标签 + 尾随角色控制
        let s6 = as_say(6);
        assert_eq!(s6.dialogue_tag.as_deref(), Some("happy"));
        assert_eq!(s6.dialogue_tags, vec!["happy", "cinematic_auto"]);
        assert_eq!(s6.tail_character.as_deref(), Some("char_b"));
        assert_eq!(s6.tail_pose.as_deref(), Some("pose1"));
        assert_eq!(s6.tail_expression.as_deref(), Some("smile"));
        assert_eq!(s6.tail_animation.as_deref(), Some("turn_leave"));

        // 8-9. 纯旁白尾随角色控制（无 dialogue_tag）
        let s7 = as_say(7);
        assert!(s7.dialogue_tag.is_none());
        assert!(s7.dialogue_tags.is_empty());
        assert_eq!(s7.tail_character.as_deref(), Some("res_a1"));
        assert_eq!(s7.tail_pose.as_deref(), Some("pose1"));
        assert_eq!(s7.tail_expression.as_deref(), Some("happysmile"));
        assert_eq!(s7.tail_animation.as_deref(), Some("bounce_b"));

        let s8 = as_say(8);
        assert!(s8.dialogue_tag.is_none());
        assert_eq!(s8.tail_character.as_deref(), Some("char_b"));
        assert_eq!(s8.tail_pose.as_deref(), Some("pose1"));
        assert_eq!(s8.tail_expression.as_deref(), Some("smile"));
        assert_eq!(s8.tail_animation.as_deref(), Some("turn_leave"));

        // 10. 传统二元尾控保持向后兼容
        let s9 = as_say(9);
        assert!(s9.dialogue_tag.is_none());
        assert_eq!(s9.tail_character.as_deref(), Some("heroine"));
        assert_eq!(s9.tail_expression.as_deref(), Some("smile"));

        // 11. 任意未列举的自定义情绪标签 + 播控模式标签通用识别
        let s10 = as_say(10);
        assert_eq!(s10.dialogue_tag.as_deref(), Some("custom_mood"));
        assert_eq!(s10.dialogue_tags, vec!["custom_mood", "cinematic_auto"]);
        assert!(s10.tail_character.is_none());

        // 12. 字节码编解码完整保留多行尾标签
        let (encoded, _) =
            crate::encode_script_bundle(&[sf.clone()], &crate::BytecodeOptions::default()).unwrap();
        let decoded = crate::decode_script_bundle(&encoded).unwrap();
        assert_eq!(decoded, vec![sf]);
    }

    #[test]
    fn sks_cg_hide_canvas_api_and_conditional_menu_parsing() {
        let src = r#"
label start
cg cg001 pose:pose1 expression:1
cg cg001 pose:pose1 2 --blush with diss
cg cg001 pose:pose1 expression:3 --tears an cg_zoom_closer
cg cg001 expression:4
canvas memory_veil
hide memory_veil
api stage.mask target=slot:char_b color=#FF66CC
api stage.fullscreen_text text="测试/jp テスト/" bg=#120040 fontScale=0.8 wait=true
api stat.evaluate id=char_a mode=rounds rounds=3
menu
    "普通选项/jp 通常/" target_normal
    "条件真选项" target_true if flag_a true
    "条件假选项" target_false if flag_b false
    "否定简写选项" target_not if !flag_c
endmenu
"#;
        let sf = crate::parse_script_file("GameScript/labels/test_vn.sks", src).unwrap();
        let Stmt::Label { body, .. } = &sf.statements[0].stmt else {
            panic!("expected label");
        };
        assert_eq!(body.len(), 10);

        match &body[0].stmt {
            Stmt::SksCg {
                character,
                pose,
                expression,
                ..
            } => {
                assert_eq!(character, "cg001");
                assert_eq!(pose.as_deref(), Some("pose1"));
                assert_eq!(expression.as_deref(), Some("1"));
            }
            other => panic!("expected SksCg[0], got {other:?}"),
        }

        match &body[1].stmt {
            Stmt::SksCg {
                character,
                pose,
                expression,
                transition,
                ..
            } => {
                assert_eq!(character, "cg001");
                assert_eq!(pose.as_deref(), Some("pose1"));
                assert_eq!(expression.as_deref(), Some("2 --blush"));
                assert_eq!(transition.as_deref(), Some("diss"));
            }
            other => panic!("expected SksCg[1], got {other:?}"),
        }

        match &body[2].stmt {
            Stmt::SksCg {
                character,
                pose,
                expression,
                animation,
                ..
            } => {
                assert_eq!(character, "cg001");
                assert_eq!(pose.as_deref(), Some("pose1"));
                assert_eq!(expression.as_deref(), Some("3 --tears"));
                assert_eq!(animation.as_deref(), Some("cg_zoom_closer"));
            }
            other => panic!("expected SksCg[2], got {other:?}"),
        }

        match &body[3].stmt {
            Stmt::SksCg {
                character,
                pose,
                expression,
                ..
            } => {
                assert_eq!(character, "cg001");
                assert_eq!(pose.as_deref(), None);
                assert_eq!(expression.as_deref(), Some("4"));
            }
            other => panic!("expected SksCg[3], got {other:?}"),
        }

        assert_eq!(
            body[4].stmt,
            Stmt::SksCanvas {
                id: Some("memory_veil".into())
            }
        );
        assert_eq!(
            body[5].stmt,
            Stmt::SksHide {
                character: "memory_veil".into(),
                immediate: false
            }
        );

        match &body[6].stmt {
            Stmt::SksApiCall { name, params } => {
                assert_eq!(name, "stage.mask");
                assert_eq!(
                    params,
                    &vec![
                        ("target".into(), "slot:char_b".into()),
                        ("color".into(), "#FF66CC".into()),
                    ]
                );
            }
            other => panic!("expected SksApiCall[6], got {other:?}"),
        }

        match &body[7].stmt {
            Stmt::SksApiCall { name, params } => {
                assert_eq!(name, "stage.fullscreen_text");
                assert!(params.iter().any(|(k, v)| k == "text" && v == "测试/jp テスト/"));
                assert!(params.iter().any(|(k, v)| k == "fontScale" && v == "0.8"));
            }
            other => panic!("expected SksApiCall[7], got {other:?}"),
        }

        match &body[8].stmt {
            Stmt::SksApiCall { name, params } => {
                assert_eq!(name, "stat.evaluate");
                assert_eq!(params.len(), 3);
            }
            other => panic!("expected SksApiCall[8], got {other:?}"),
        }

        match &body[9].stmt {
            Stmt::Menu { items, .. } => {
                assert_eq!(items.len(), 4);
                assert_eq!(items[0].caption, "普通选项/jp 通常/");
                assert_eq!(items[0].condition, None);
                assert_eq!(
                    items[1].condition,
                    Some(crate::Expr::Ident("flag_a".into()))
                );
                assert_eq!(
                    items[2].condition,
                    Some(crate::Expr::Unary {
                        op: crate::UnaryOp::Not,
                        operand: Box::new(crate::Expr::Ident("flag_b".into())),
                    })
                );
                assert_eq!(
                    items[3].condition,
                    Some(crate::Expr::Unary {
                        op: crate::UnaryOp::Not,
                        operand: Box::new(crate::Expr::Ident("flag_c".into())),
                    })
                );
            }
            other => panic!("expected Menu, got {other:?}"),
        }
    }

    #[test]
    fn sks_unclosed_double_quotes_return_syntax_error_without_false_positives() {
        // 1. 旁白未闭合双引号应返回 ParseError::Syntax 且行号精确
        let err1 = crate::parse_script_file(
            "GameScript/labels/unclosed_narration.sks",
            "label start\n\"你好\n",
        )
        .expect_err("未闭合旁白引号必须报错");
        match err1 {
            crate::ParseError::Syntax { line, message, .. } => {
                assert_eq!(line, 2);
                assert!(message.contains("双引号未闭合"), "unexpected msg: {message}");
            }
        }

        // 2. 角色台词未闭合双引号应返回 ParseError::Syntax
        let err2 = crate::parse_script_file(
            "GameScript/labels/unclosed_say.sks",
            "label start\nlh \"还没写完\n",
        )
        .expect_err("未闭合角色台词引号必须报错");
        match err2 {
            crate::ParseError::Syntax { line, message, .. } => {
                assert_eq!(line, 2);
                assert!(message.contains("双引号未闭合"), "unexpected msg: {message}");
            }
        }

        // 3. 含转义引号但仍未闭合应报错
        let err3 = crate::parse_script_file(
            "GameScript/labels/unclosed_escaped.sks",
            "label start\nlh \"她说\\\"还没闭合\\\"\n",
        )
        .expect_err("结尾为转义引号时实际未闭合必须报错");
        match err3 {
            crate::ParseError::Syntax { line, .. } => assert_eq!(line, 2),
        }

        // 4. menu 项未闭合双引号应报错
        let err4 = crate::parse_script_file(
            "GameScript/labels/unclosed_menu.sks",
            "label start\nmenu\n    \"未闭合选项 target_a\nendmenu\n",
        )
        .expect_err("菜单项未闭合引号必须报错");
        match err4 {
            crate::ParseError::Syntax { line, .. } => assert_eq!(line, 3),
        }

        // 5. 补全闭合双引号 + 注释中的双引号 + 合法转义引号均应正常解析
        let valid_src = r#"
// "独立注释里的单个双引号不应报错
label start
"你好" // "行尾注释里的单个双引号也不应报错
lh "她说\"你好\"，然后笑了。"
lh "结尾带反斜杠\\"
scene bg_sky with diss // "背景注释
play music theme.ogg
api stage.fullscreen_text text="测试\"转义\"" wait=true
menu
    "选项\"A\"" target_a // "菜单注释
endmenu
"#;
        let sf = crate::parse_script_file("GameScript/labels/valid_quotes.sks", valid_src)
            .expect("合法 SKS 双引号、转义引号与注释引号不应误报");
        let Stmt::Label { body, .. } = &sf.statements[0].stmt else {
            panic!("expected label");
        };
        assert_eq!(body.len(), 7);
        match &body[1].stmt {
            Stmt::SksSay(s) => {
                assert_eq!(s.character.as_deref(), Some("lh"));
                assert_eq!(s.dialogue, "她说\"你好\"，然后笑了。");
            }
            other => panic!("expected SksSay, got {other:?}"),
        }
        match &body[2].stmt {
            Stmt::SksSay(s) => {
                assert_eq!(s.dialogue, "结尾带反斜杠\\");
            }
            other => panic!("expected SksSay, got {other:?}"),
        }
    }
}
