//! Ren'Py 演出 `.rpy` + 空壳 `screen` 声明缩进感知解析器。

use std::collections::HashMap;

use thiserror::Error;

use crate::ast::*;
use crate::expr::{parse_dollar, parse_expr};

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("{file}:{line}: {message}")]
    Syntax {
        file: String,
        line: usize,
        message: String,
    },
}

#[derive(Debug, Clone)]
struct LogicalLine {
    line_no: usize,
    indent: usize,
    text: String,
}

/// 合并跨行括号与三引号字符串，去除注释与空行，返回逻辑行列表。
fn logical_lines(source: &str) -> Vec<LogicalLine> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let raw_lines: Vec<&str> = source.lines().collect();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < raw_lines.len() {
        let first_no = i + 1;
        let line = raw_lines[i];
        let expanded = line.replace('\t', "    ");
        let trimmed = strip_comment_outside_strings(&expanded).trim().to_string();
        if trimmed.is_empty() {
            i += 1;
            continue;
        }
        let indent = expanded.len() - expanded.trim_start_matches(' ').len();
        let mut combined = expanded.trim_start_matches(' ').to_string();
        let mut depth = paren_balance(&combined);
        let mut in_triple = unmatched_triple_quote(&combined);

        while (depth > 0 || in_triple.is_some() || combined.trim_end().ends_with('\\'))
            && i + 1 < raw_lines.len()
        {
            if combined.trim_end().ends_with('\\') && in_triple.is_none() {
                let cut = combined.trim_end().len() - 1;
                combined.truncate(cut);
            } else {
                combined.push('\n');
            }
            i += 1;
            combined.push_str(raw_lines[i]);
            in_triple = unmatched_triple_quote(&combined);
            if in_triple.is_none() {
                depth = paren_balance(&combined);
            }
        }

        let cleaned = if unmatched_triple_quote(&combined).is_none() {
            strip_comment_outside_strings(&combined).trim().to_string()
        } else {
            combined.trim().to_string()
        };
        if !cleaned.is_empty() {
            out.push(LogicalLine {
                line_no: first_no,
                indent,
                text: cleaned,
            });
        }
        i += 1;
    }

    out
}

fn strip_comment_outside_strings(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut triple = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && !triple {
                i += 2;
                continue;
            }
            if triple {
                if i + 2 < bytes.len() && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    quote = None;
                    triple = false;
                    i += 3;
                    continue;
                }
            } else if b == q {
                quote = None;
            }
            i += 1;
        } else {
            if b == b'#' {
                return &s[..i];
            }
            if b == b'"' || b == b'\'' {
                if i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b {
                    quote = Some(b);
                    triple = true;
                    i += 3;
                    continue;
                }
                quote = Some(b);
                triple = false;
            }
            i += 1;
        }
    }
    s
}

fn paren_balance(s: &str) -> i32 {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    let mut triple = false;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && !triple {
                i += 2;
                continue;
            }
            if triple {
                if i + 2 < bytes.len() && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                    quote = None;
                    triple = false;
                    i += 3;
                    continue;
                }
            } else if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'"' | b'\'' => {
                if i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b {
                    quote = Some(b);
                    triple = true;
                    i += 3;
                    continue;
                }
                quote = Some(b);
                triple = false;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            _ => {}
        }
        i += 1;
    }
    depth
}

fn unmatched_triple_quote(s: &str) -> Option<u8> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut in_single: Option<u8> = None;
    let mut in_triple: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_triple {
            if i + 2 < bytes.len() && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                in_triple = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        if let Some(q) = in_single {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                in_single = None;
            }
            i += 1;
            continue;
        }
        if b == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            if i + 2 < bytes.len() && bytes[i + 1] == b && bytes[i + 2] == b {
                in_triple = Some(b);
                i += 3;
                continue;
            }
            in_single = Some(b);
        }
        i += 1;
    }
    in_triple
}

struct RpyParser<'a> {
    file: &'a str,
    lines: Vec<LogicalLine>,
    raw_lines: Vec<&'a str>,
    pos: usize,
    init_offset: i32,
    occ: HashMap<String, usize>,
}

impl<'a> RpyParser<'a> {
    fn new(file: &'a str, source: &'a str) -> Self {
        let source = source.strip_prefix('\u{feff}').unwrap_or(source);
        Self {
            file,
            lines: logical_lines(source),
            raw_lines: source.lines().collect(),
            pos: 0,
            init_offset: 0,
            occ: HashMap::new(),
        }
    }

    fn err(&self, line: usize, message: impl Into<String>) -> ParseError {
        ParseError::Syntax {
            file: self.file.to_string(),
            line,
            message: message.into(),
        }
    }

    fn make_node(&mut self, line: usize, stmt: Stmt) -> Node {
        let ident = statement_identity(&stmt);
        let count = {
            let entry = self.occ.entry(ident.clone()).or_insert(0);
            let cur = *entry;
            *entry += 1;
            cur
        };
        let id = make_node_id(self.file, &ident, count);
        Node {
            id,
            span: SourceSpan {
                file: self.file.to_string(),
                line,
            },
            stmt,
        }
    }

    fn parse_block(&mut self, min_indent: usize) -> Result<Vec<Node>, ParseError> {
        let mut nodes = Vec::new();
        while self.pos < self.lines.len() {
            let cur_indent = self.lines[self.pos].indent;
            if cur_indent < min_indent {
                break;
            }
            if let Some(node) = self.parse_stmt(cur_indent)? {
                nodes.push(node);
            }
        }
        Ok(nodes)
    }

    fn consume_raw_indented_block(&mut self, parent_indent: usize, start_line_no: usize) -> String {
        let mut collected = Vec::new();
        while self.pos < self.lines.len() && self.lines[self.pos].indent > parent_indent {
            self.pos += 1;
        }
        let end_line_no = if self.pos < self.lines.len() {
            self.lines[self.pos].line_no.saturating_sub(1)
        } else {
            self.raw_lines.len()
        };
        for lno in start_line_no..end_line_no {
            if let Some(raw) = self.raw_lines.get(lno) {
                collected.push(*raw);
            }
        }
        collected.join("\n")
    }

    fn parse_stmt(&mut self, indent: usize) -> Result<Option<Node>, ParseError> {
        let ll = self.lines[self.pos].clone();
        self.pos += 1;
        let text = ll.text.trim();

        // init offset = N
        if let Some(rest) = text.strip_prefix("init offset") {
            let rest = rest.trim();
            if let Some(val) = rest.strip_prefix('=') {
                self.init_offset = val.trim().parse::<i32>().unwrap_or(0);
                return Ok(None);
            }
        }

        // python / init python / python early
        if is_python_header(text) {
            let (prio, early) = parse_python_header(text, self.init_offset);
            let raw = self.consume_raw_indented_block(indent, ll.line_no);
            let recognized = recognize_config_stmts(&raw);
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::PythonBlock {
                    priority: prio,
                    early,
                    raw,
                    recognized,
                },
            )));
        }

        // init [priority]: block
        if text.starts_with("init") && text.ends_with(':') {
            let inner = text[4..text.len() - 1].trim();
            if inner.is_empty() || inner.parse::<i32>().is_ok() {
                let body = self.parse_block(indent + 1)?;
                // 扁平化归入节点序列
                if body.len() == 1 {
                    return Ok(body.into_iter().next());
                }
                return Ok(Some(self.make_node(
                    ll.line_no,
                    Stmt::Label {
                        name: format!("__init_{}", ll.line_no),
                        body,
                    },
                )));
            }
        }

        // $ inline python
        if let Some(rest) = text.strip_prefix('$') {
            let code = rest.trim().to_string();
            let parsed = parse_dollar(&code)
                .map_err(|e| self.err(ll.line_no, format!("$ 表达式错误: {e}")))?;
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::Dollar { code, parsed }),
            ));
        }

        // label foo:
        if let Some(rest) = strip_kw(text, "label") {
            let name = rest
                .trim_end_matches(':')
                .split('(')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            let body = if text.ends_with(':') {
                self.parse_block(indent + 1)?
            } else {
                Vec::new()
            };
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::Label { name, body }),
            ));
        }

        // screen name(...):
        if let Some(rest) = strip_kw(text, "screen") {
            let decl = self.parse_screen_decl(rest, indent)?;
            return Ok(Some(self.make_node(ll.line_no, Stmt::ScreenDecl(decl))));
        }

        // style name:
        if let Some(rest) = strip_kw(text, "style") {
            let name = rest
                .trim_end_matches(':')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            if text.ends_with(':') {
                let _ = self.consume_raw_indented_block(indent, ll.line_no);
            }
            return Ok(Some(self.make_node(ll.line_no, Stmt::StyleDecl { name })));
        }

        // layeredimage name:
        if let Some(rest) = strip_kw(text, "layeredimage") {
            let decl = self.parse_layeredimage(rest, indent, ll.line_no)?;
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::LayeredImageDef(decl)),
            ));
        }

        // transform name[(params)]:
        if let Some(rest) = strip_kw(text, "transform") {
            let header = rest.trim_end_matches(':').trim();
            let (name, params) = split_name_params(header);
            let atl = if text.ends_with(':') {
                self.parse_atl_block(indent + 1)?
            } else {
                Vec::new()
            };
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::TransformDef { name, params, atl },
            )));
        }

        // image ... = ... or image ...:
        if let Some(rest) = strip_kw(text, "image") {
            if let Some((lhs, rhs)) = split_top_level_eq(rest) {
                let name: Vec<String> = lhs.split_whitespace().map(str::to_string).collect();
                let value = parse_expr(rhs.trim())
                    .map_err(|e| self.err(ll.line_no, format!("image 表达式错误: {e}")))?;
                return Ok(Some(self.make_node(
                    ll.line_no,
                    Stmt::ImageDef {
                        name,
                        value: Some(value),
                        atl: Vec::new(),
                    },
                )));
            } else if rest.ends_with(':') {
                let name: Vec<String> = rest
                    .trim_end_matches(':')
                    .split_whitespace()
                    .map(str::to_string)
                    .collect();
                let atl = self.parse_atl_block(indent + 1)?;
                return Ok(Some(self.make_node(
                    ll.line_no,
                    Stmt::ImageDef {
                        name,
                        value: None,
                        atl,
                    },
                )));
            }
        }

        // define [prio] target = expr
        if let Some(rest) = strip_kw(text, "define") {
            let (prio, body) = split_optional_priority(rest, self.init_offset);
            let (lhs, rhs) = split_top_level_eq(body)
                .ok_or_else(|| self.err(ll.line_no, "define 缺少 '='"))?;
            let value = parse_expr(rhs.trim())
                .map_err(|e| self.err(ll.line_no, format!("define 表达式错误: {e}")))?;
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Define {
                    priority: prio,
                    target: lhs.trim().to_string(),
                    value,
                },
            )));
        }

        // default target = expr
        if let Some(rest) = strip_kw(text, "default") {
            let (lhs, rhs) = split_top_level_eq(rest)
                .ok_or_else(|| self.err(ll.line_no, "default 缺少 '='"))?;
            let value = parse_expr(rhs.trim())
                .map_err(|e| self.err(ll.line_no, format!("default 表达式错误: {e}")))?;
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Default {
                    target: lhs.trim().to_string(),
                    value,
                },
            )));
        }

        // scene ...
        if text == "scene" || text.starts_with("scene ") {
            let has_block = text.ends_with(':');
            let body = text
                .strip_prefix("scene")
                .unwrap_or("")
                .trim()
                .trim_end_matches(':')
                .trim();
            let (imspec, with_expr) = if body.is_empty() {
                (None, None)
            } else {
                let (spec, w) = parse_image_spec(body, ll.line_no, self.file)?;
                (Some(spec), w)
            };
            let layer = imspec.as_ref().and_then(|s| s.onlayer.clone());
            let atl = if has_block {
                self.parse_atl_block(indent + 1)?
            } else {
                Vec::new()
            };
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Scene {
                    imspec,
                    layer,
                    with_expr,
                    atl,
                },
            )));
        }

        // show layer <name> [at ...] [:]
        if let Some(rest) = strip_kw(text, "show layer") {
            let has_block = rest.ends_with(':');
            let body = rest.trim_end_matches(':').trim();
            let mut parts = body.splitn(2, " at ");
            let layer = parts.next().unwrap_or("master").trim().to_string();
            let at = if let Some(at_str) = parts.next() {
                parse_comma_exprs(at_str, ll.line_no, self.file)?
            } else {
                Vec::new()
            };
            let atl = if has_block {
                self.parse_atl_block(indent + 1)?
            } else {
                Vec::new()
            };
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::ShowLayer { layer, at, atl },
            )));
        }

        // show ...
        if let Some(rest) = strip_kw(text, "show") {
            let has_block = rest.ends_with(':');
            let body = rest.trim_end_matches(':').trim();
            let (imspec, with_expr) = parse_image_spec(body, ll.line_no, self.file)?;
            let atl = if has_block {
                self.parse_atl_block(indent + 1)?
            } else {
                Vec::new()
            };
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Show {
                    imspec,
                    with_expr,
                    atl,
                },
            )));
        }

        // hide ...
        if let Some(rest) = strip_kw(text, "hide") {
            let (imspec, with_expr) = parse_image_spec(rest, ll.line_no, self.file)?;
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Hide {
                    name: imspec.name,
                    layer: imspec.onlayer,
                    with_expr,
                },
            )));
        }

        // with ...
        if let Some(rest) = strip_kw(text, "with") {
            let expr = parse_expr(rest)
                .map_err(|e| self.err(ll.line_no, format!("with 表达式错误: {e}")))?;
            return Ok(Some(self.make_node(ll.line_no, Stmt::With { expr })));
        }

        // play / stop / queue / voice
        if let Some(rest) = strip_kw(text, "play") {
            return Ok(Some(self.parse_play(rest, ll.line_no)?));
        }
        if let Some(rest) = strip_kw(text, "stop") {
            return Ok(Some(self.parse_stop(rest, ll.line_no)?));
        }
        if let Some(rest) = strip_kw(text, "queue") {
            return Ok(Some(self.parse_queue(rest, ll.line_no)?));
        }
        if let Some(rest) = strip_kw(text, "voice") {
            if rest.trim() == "sustain" {
                return Ok(Some(self.make_node(ll.line_no, Stmt::VoiceSustain)));
            }
            let file = parse_expr(rest)
                .map_err(|e| self.err(ll.line_no, format!("voice 表达式错误: {e}")))?;
            return Ok(Some(self.make_node(ll.line_no, Stmt::Voice { file })));
        }

        // window show/hide/auto
        if let Some(rest) = strip_kw(text, "window") {
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Window {
                    mode: rest.trim().to_string(),
                },
            )));
        }

        // pause [dur] / pause(dur)
        if text == "pause" || text.starts_with("pause ") || text.starts_with("pause(") {
            let rest = text.strip_prefix("pause").unwrap_or("").trim();
            let duration = if rest.is_empty() {
                None
            } else {
                Some(
                    parse_expr(rest)
                        .map_err(|e| self.err(ll.line_no, format!("pause 表达式错误: {e}")))?,
                )
            };
            return Ok(Some(self.make_node(ll.line_no, Stmt::Pause { duration })));
        }

        // jump / call / return
        if let Some(rest) = strip_kw(text, "jump") {
            let (target, expression) = if let Some(r) = strip_kw(rest, "expression") {
                (r.to_string(), true)
            } else {
                (rest.trim().to_string(), false)
            };
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::Jump { target, expression }),
            ));
        }
        if let Some(rest) = strip_kw(text, "call") {
            // 跳过 call screen ... 空壳调用
            if let Some(scr) = strip_kw(rest, "screen") {
                return Ok(Some(self.make_node(
                    ll.line_no,
                    Stmt::Call {
                        target: format!("screen:{}", scr.trim()),
                        expression: false,
                    },
                )));
            }
            let (target, expression) = if let Some(r) = strip_kw(rest, "expression") {
                (r.to_string(), true)
            } else {
                (
                    rest.split_whitespace().next().unwrap_or("").to_string(),
                    false,
                )
            };
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::Call { target, expression }),
            ));
        }
        if text == "return" || text.starts_with("return ") {
            let rest = text.strip_prefix("return").unwrap_or("").trim();
            let expr = if rest.is_empty() {
                None
            } else {
                Some(parse_expr(rest).map_err(|e| self.err(ll.line_no, e.to_string()))?)
            };
            return Ok(Some(self.make_node(ll.line_no, Stmt::Return { expr })));
        }

        // if / elif / else
        if let Some(rest) = strip_kw(text, "if") {
            let cond_str = rest.trim_end_matches(':').trim();
            let cond = parse_expr(cond_str)
                .map_err(|e| self.err(ll.line_no, format!("if 条件错误: {e}")))?;
            let first_body = self.parse_block(indent + 1)?;
            let mut branches = vec![(Some(cond), first_body)];
            while self.pos < self.lines.len() && self.lines[self.pos].indent == indent {
                let next_txt = self.lines[self.pos].text.trim().to_string();
                let next_line = self.lines[self.pos].line_no;
                if let Some(erest) = strip_kw(&next_txt, "elif") {
                    self.pos += 1;
                    let c = parse_expr(erest.trim_end_matches(':').trim())
                        .map_err(|e| self.err(next_line, format!("elif 条件错误: {e}")))?;
                    let b = self.parse_block(indent + 1)?;
                    branches.push((Some(c), b));
                } else if next_txt == "else:" {
                    self.pos += 1;
                    let b = self.parse_block(indent + 1)?;
                    branches.push((None, b));
                    break;
                } else {
                    break;
                }
            }
            return Ok(Some(self.make_node(ll.line_no, Stmt::If { branches })));
        }

        // while
        if let Some(rest) = strip_kw(text, "while") {
            let cond = parse_expr(rest.trim_end_matches(':').trim())
                .map_err(|e| self.err(ll.line_no, format!("while 条件错误: {e}")))?;
            let body = self.parse_block(indent + 1)?;
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::While {
                    condition: cond,
                    body,
                },
            )));
        }

        // menu
        if text == "menu:" || (text.starts_with("menu ") && text.ends_with(':')) {
            let name = text
                .strip_prefix("menu")
                .unwrap_or("")
                .trim_end_matches(':')
                .trim();
            let name = if name.is_empty() {
                None
            } else {
                Some(name.to_string())
            };
            let (caption, items) = self.parse_menu_block(indent + 1)?;
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Menu {
                    name,
                    caption,
                    items,
                },
            )));
        }

        // nvl / nvl2..6 / nvl* end / nvl clear
        if let Some((mode, end)) = parse_nvl_stmt(text) {
            return Ok(Some(
                self.make_node(ll.line_no, Stmt::NvlMode { mode, end }),
            ));
        }

        // web text "..." [preset ...] [duration ...] / web text hide
        if let Some(rest) = strip_kw(text, "web text") {
            let action = parse_web_text(rest, ll.line_no, self.file)?;
            return Ok(Some(self.make_node(ll.line_no, Stmt::WebText { action })));
        }

        if text == "pass" {
            return Ok(Some(self.make_node(ll.line_no, Stmt::Pass)));
        }

        // Say statement: `"..." [with ...]` or `who "..." [with ...]`
        if let Some((who, what, with_expr)) = parse_say_line(text, ll.line_no, self.file)? {
            return Ok(Some(self.make_node(
                ll.line_no,
                Stmt::Say {
                    who,
                    what,
                    with_expr,
                },
            )));
        }

        // 兜底：忽略未知空壳行（如某些 Ren'Py 杂项指令）并记录为 Pass，避免被非演出行卡死
        if text.ends_with(':') {
            let _ = self.consume_raw_indented_block(indent, ll.line_no);
        }
        Ok(Some(self.make_node(ll.line_no, Stmt::Pass)))
    }

    fn parse_menu_block(
        &mut self,
        min_indent: usize,
    ) -> Result<(Option<(Option<String>, String)>, Vec<MenuItem>), ParseError> {
        let mut caption = None;
        let mut items = Vec::new();
        while self.pos < self.lines.len() && self.lines[self.pos].indent >= min_indent {
            let ll = self.lines[self.pos].clone();
            let text = ll.text.trim();
            if text.ends_with(':') && (text.starts_with('"') || text.starts_with('\'')) {
                self.pos += 1;
                let (cap, rem) = split_leading_string(text)
                    .ok_or_else(|| self.err(ll.line_no, "menu 选项标题解析失败"))?;
                let rem = rem.trim().trim_end_matches(':').trim();
                let condition = if let Some(cond_str) = strip_kw(rem, "if") {
                    Some(
                        parse_expr(cond_str)
                            .map_err(|e| self.err(ll.line_no, format!("menu 条件错误: {e}")))?,
                    )
                } else {
                    None
                };
                let body = self.parse_block(ll.indent + 1)?;
                items.push(MenuItem {
                    caption: cap,
                    condition,
                    body,
                });
            } else {
                self.pos += 1;
                if let Some((who, what, _)) = parse_say_line(text, ll.line_no, self.file)? {
                    caption = Some((who, what));
                }
            }
        }
        Ok((caption, items))
    }

    fn parse_atl_block(&mut self, min_indent: usize) -> Result<Vec<AtlStmt>, ParseError> {
        let mut stmts = Vec::new();
        while self.pos < self.lines.len() && self.lines[self.pos].indent >= min_indent {
            let ll = self.lines[self.pos].clone();
            self.pos += 1;
            let text = ll.text.trim();
            if text == "repeat" || text.starts_with("repeat ") {
                let rest = text.strip_prefix("repeat").unwrap_or("").trim();
                let count = if rest.is_empty() {
                    None
                } else {
                    Some(parse_expr(rest).map_err(|e| self.err(ll.line_no, e.to_string()))?)
                };
                stmts.push(AtlStmt::Repeat(count));
                continue;
            }
            if let Some(rest) = strip_kw(text, "pause") {
                let dur = parse_expr(rest).map_err(|e| self.err(ll.line_no, e.to_string()))?;
                stmts.push(AtlStmt::Pause(dur));
                continue;
            }
            if let Some((warper, rest)) = strip_warper(text) {
                let (dur_str, props_str) = split_first_expr_token(rest);
                let duration =
                    parse_expr(dur_str).map_err(|e| self.err(ll.line_no, e.to_string()))?;
                let properties = parse_atl_properties(props_str, ll.line_no, self.file)?;
                stmts.push(AtlStmt::Interpolate {
                    warper: warper.to_string(),
                    duration,
                    properties,
                });
                continue;
            }
            let properties = parse_atl_properties(text, ll.line_no, self.file)?;
            if !properties.is_empty() {
                stmts.push(AtlStmt::Properties(properties));
            }
        }
        Ok(stmts)
    }

    fn parse_layeredimage(
        &mut self,
        header: &str,
        indent: usize,
        _line_no: usize,
    ) -> Result<LayeredImageDecl, ParseError> {
        let name = header.trim_end_matches(':').trim().to_string();
        let mut decl = LayeredImageDecl {
            name,
            zoom: None,
            always: Vec::new(),
            groups: Vec::new(),
            standalone_attrs: Vec::new(),
        };
        while self.pos < self.lines.len() && self.lines[self.pos].indent > indent {
            let ll = self.lines[self.pos].clone();
            self.pos += 1;
            let text = ll.text.trim();
            if let Some(z) = strip_kw(text, "zoom") {
                decl.zoom = Some(parse_expr(z).map_err(|e| self.err(ll.line_no, e.to_string()))?);
            } else if text == "always:" {
                while self.pos < self.lines.len() && self.lines[self.pos].indent > ll.indent {
                    let sub = self.lines[self.pos].clone();
                    self.pos += 1;
                    let expr = parse_expr(sub.text.trim())
                        .map_err(|e| self.err(sub.line_no, e.to_string()))?;
                    decl.always.push(expr);
                }
            } else if let Some(g) = strip_kw(text, "group") {
                let gname = g
                    .trim_end_matches(':')
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string();
                let mut attrs = Vec::new();
                while self.pos < self.lines.len() && self.lines[self.pos].indent > ll.indent {
                    let sub = self.lines[self.pos].clone();
                    self.pos += 1;
                    let st = sub.text.trim();
                    if let Some(arest) = strip_kw(st, "attribute") {
                        let attr = self.parse_layered_attr(arest, sub.indent, sub.line_no)?;
                        attrs.push(attr);
                    }
                }
                decl.groups.push(LayeredGroup {
                    name: gname,
                    attributes: attrs,
                });
            } else if let Some(arest) = strip_kw(text, "attribute") {
                let attr = self.parse_layered_attr(arest, ll.indent, ll.line_no)?;
                decl.standalone_attrs.push(attr);
            }
        }
        Ok(decl)
    }

    fn parse_layered_attr(
        &mut self,
        rest: &str,
        indent: usize,
        line_no: usize,
    ) -> Result<LayeredAttribute, ParseError> {
        let has_block = rest.ends_with(':');
        let body = rest.trim_end_matches(':').trim();
        let tokens = split_shell_like(body);
        let name = tokens.first().cloned().unwrap_or_default();
        let mut is_default = false;
        let mut if_all = Vec::new();
        let mut if_any = Vec::new();
        let mut if_not = Vec::new();
        let mut i = 1usize;
        while i < tokens.len() {
            match tokens[i].as_str() {
                "default" => {
                    is_default = true;
                    i += 1;
                }
                "if_all" => {
                    i += 1;
                    if let Some(val) = tokens.get(i) {
                        if_all.extend(val.split_whitespace().map(str::to_string));
                        i += 1;
                    }
                }
                "if_any" => {
                    i += 1;
                    if let Some(val) = tokens.get(i) {
                        if_any.extend(val.split_whitespace().map(str::to_string));
                        i += 1;
                    }
                }
                "if_not" => {
                    i += 1;
                    if let Some(val) = tokens.get(i) {
                        if_not.extend(val.split_whitespace().map(str::to_string));
                        i += 1;
                    }
                }
                _ => i += 1,
            }
        }
        let mut displayable = None;
        if has_block {
            while self.pos < self.lines.len() && self.lines[self.pos].indent > indent {
                let sub = self.lines[self.pos].clone();
                self.pos += 1;
                let st = sub.text.trim();
                if displayable.is_none() && !st.is_empty() {
                    displayable = Some(
                        parse_expr(st).map_err(|e| self.err(sub.line_no, e.to_string()))?,
                    );
                }
            }
        } else if tokens.len() >= 2 && !is_default && if_all.is_empty() && if_any.is_empty() {
            let _ = line_no;
        }
        Ok(LayeredAttribute {
            name,
            is_default,
            if_all,
            if_any,
            if_not,
            displayable,
        })
    }

    fn parse_screen_decl(&mut self, rest: &str, indent: usize) -> Result<ScreenDecl, ParseError> {
        let header = rest.trim_end_matches(':').trim();
        let (name, params) = split_name_params(header);
        let mut decl = ScreenDecl {
            name,
            params,
            tag: None,
            zorder: None,
            keys: Vec::new(),
            on_show: Vec::new(),
            on_hide: Vec::new(),
        };
        while self.pos < self.lines.len() && self.lines[self.pos].indent > indent {
            let ll = self.lines[self.pos].clone();
            self.pos += 1;
            let text = ll.text.trim();
            if let Some(t) = strip_kw(text, "tag") {
                decl.tag = Some(t.trim().to_string());
            } else if let Some(z) = strip_kw(text, "zorder") {
                decl.zorder = z.trim().parse::<i32>().ok();
            } else if let Some(k) = strip_kw(text, "key") {
                if let Some((key_str, rem)) = split_leading_string(k) {
                    let act = strip_kw(rem.trim(), "action")
                        .unwrap_or(rem.trim())
                        .to_string();
                    decl.keys.push((key_str, act));
                }
            } else if let Some(on) = strip_kw(text, "on") {
                if let Some((ev, rem)) = split_leading_string(on) {
                    let act = strip_kw(rem.trim(), "action")
                        .unwrap_or(rem.trim())
                        .to_string();
                    if ev == "show" {
                        decl.on_show.push(act);
                    } else if ev == "hide" {
                        decl.on_hide.push(act);
                    }
                }
            }
        }
        Ok(decl)
    }

    fn parse_play(&mut self, rest: &str, line_no: usize) -> Result<Node, ParseError> {
        let mut split = rest.splitn(2, char::is_whitespace);
        let channel = split.next().unwrap_or("music").trim().to_string();
        let tail = split.next().unwrap_or("").trim();
        let (file_str, opts) = split_first_expr_token(tail);
        let file = parse_expr(file_str).map_err(|e| self.err(line_no, e.to_string()))?;
        let mut fadein = None;
        let mut fadeout = None;
        let mut looping = None;
        let mut volume = None;
        let mut rem = opts.trim();
        while !rem.is_empty() {
            if let Some(r) = strip_kw(rem, "fadein") {
                let (v, next) = split_first_expr_token(r);
                fadein = Some(parse_expr(v).map_err(|e| self.err(line_no, e.to_string()))?);
                rem = next.trim();
            } else if let Some(r) = strip_kw(rem, "fadeout") {
                let (v, next) = split_first_expr_token(r);
                fadeout = Some(parse_expr(v).map_err(|e| self.err(line_no, e.to_string()))?);
                rem = next.trim();
            } else if let Some(r) = strip_kw(rem, "volume") {
                let (v, next) = split_first_expr_token(r);
                volume = Some(parse_expr(v).map_err(|e| self.err(line_no, e.to_string()))?);
                rem = next.trim();
            } else if rem == "loop" || rem.starts_with("loop ") {
                looping = Some(true);
                rem = rem.strip_prefix("loop").unwrap_or("").trim();
            } else if rem == "noloop" || rem.starts_with("noloop ") {
                looping = Some(false);
                rem = rem.strip_prefix("noloop").unwrap_or("").trim();
            } else {
                let (_, next) = split_first_expr_token(rem);
                rem = next.trim();
            }
        }
        Ok(self.make_node(
            line_no,
            Stmt::Play {
                channel,
                file,
                fadein,
                fadeout,
                looping,
                volume,
            },
        ))
    }

    fn parse_stop(&mut self, rest: &str, line_no: usize) -> Result<Node, ParseError> {
        let mut split = rest.splitn(2, char::is_whitespace);
        let channel = split.next().unwrap_or("music").trim().to_string();
        let tail = split.next().unwrap_or("").trim();
        let fadeout = if let Some(r) = strip_kw(tail, "fadeout") {
            let (v, _) = split_first_expr_token(r);
            Some(parse_expr(v).map_err(|e| self.err(line_no, e.to_string()))?)
        } else {
            None
        };
        Ok(self.make_node(line_no, Stmt::Stop { channel, fadeout }))
    }

    fn parse_queue(&mut self, rest: &str, line_no: usize) -> Result<Node, ParseError> {
        let mut split = rest.splitn(2, char::is_whitespace);
        let channel = split.next().unwrap_or("music").trim().to_string();
        let tail = split.next().unwrap_or("").trim();
        let (file_str, opts) = split_first_expr_token(tail);
        let file = parse_expr(file_str).map_err(|e| self.err(line_no, e.to_string()))?;
        let looping = if opts.contains("noloop") {
            Some(false)
        } else if opts.contains("loop") {
            Some(true)
        } else {
            None
        };
        Ok(self.make_node(
            line_no,
            Stmt::Queue {
                channel,
                file,
                looping,
            },
        ))
    }
}

pub fn parse_rpy_file(path: &str, source: &str) -> Result<ScriptFile, ParseError> {
    let mut parser = RpyParser::new(path, source);
    let statements = parser.parse_block(0)?;
    Ok(ScriptFile {
        path: path.to_string(),
        init_offset: parser.init_offset,
        statements,
    })
}

fn strip_kw<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let rest = s.strip_prefix(kw)?;
    if rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with(':') {
        Some(rest.trim())
    } else {
        None
    }
}

fn is_python_header(text: &str) -> bool {
    if !text.ends_with(':') {
        return false;
    }
    let body = text.trim_end_matches(':').trim();
    let words: Vec<&str> = body.split_whitespace().collect();
    words.contains(&"python") && matches!(words.first().copied(), Some("python" | "init"))
}

fn parse_python_header(text: &str, init_offset: i32) -> (i32, bool) {
    let body = text.trim_end_matches(':').trim();
    let words: Vec<&str> = body.split_whitespace().collect();
    let early = words.contains(&"early");
    let mut prio = init_offset;
    for w in &words {
        if let Ok(n) = w.parse::<i32>() {
            prio = init_offset + n;
        }
    }
    (prio, early)
}

fn recognize_config_stmts(raw: &str) -> Vec<RecognizedConfigStmt> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let s = strip_comment_outside_strings(line).trim();
        if s.is_empty() {
            continue;
        }
        // config.tag_transform["cg1"] = cg1_default
        if let Some(rest) = s.strip_prefix("config.tag_transform[") {
            if let Some((key_part, after_bracket)) = rest.split_once(']') {
                if let Some(rhs) = after_bracket.trim_start().strip_prefix('=') {
                    let tag = key_part
                        .trim()
                        .trim_matches(|c| c == '"' || c == '\'')
                        .to_string();
                    let tr = rhs.trim().to_string();
                    if !tag.is_empty() && !tr.is_empty() {
                        out.push(RecognizedConfigStmt::TagTransform { tag, transform: tr });
                    }
                }
            }
        } else if let Some(rest) = s.strip_prefix("build.") {
            if let Some((k, v)) = split_top_level_eq(rest) {
                if let Ok(val) = parse_expr(v.trim()) {
                    out.push(RecognizedConfigStmt::BuildField {
                        key: k.trim().to_string(),
                        value: val,
                    });
                }
            }
        } else if let Some(rest) = s.strip_prefix("config.") {
            if let Some((k, v)) = split_top_level_eq(rest) {
                if let Ok(val) = parse_expr(v.trim()) {
                    out.push(RecognizedConfigStmt::ConfigField {
                        key: k.trim().to_string(),
                        value: val,
                    });
                }
            }
        }
    }
    // 识别 config.mouse_parallax_tag_depths.update({ "foo": 0.0 })
    if let Some(idx) = raw.find("config.mouse_parallax_tag_depths.update(") {
        if let Some(sub) = raw[idx..].find('{') {
            if let Some(end) = raw[idx + sub..].find('}') {
                let dict_src = &raw[idx + sub..=idx + sub + end];
                if let Ok(Expr::Dict(pairs)) = parse_expr(dict_src) {
                    for (k, v) in pairs {
                        if let (Expr::Str(tag), Some(depth)) = (k, expr_as_f64(&v)) {
                            out.push(RecognizedConfigStmt::MouseParallaxTagDepth { tag, depth });
                        }
                    }
                }
            }
        }
    }
    out
}

fn expr_as_f64(e: &Expr) -> Option<f64> {
    match e {
        Expr::Float(f) => Some(*f),
        Expr::Int(i) => Some(*i as f64),
        Expr::Unary {
            op: UnaryOp::Neg,
            operand,
        } => expr_as_f64(operand).map(|x| -x),
        _ => None,
    }
}

fn split_name_params(header: &str) -> (String, Vec<String>) {
    if let Some(idx) = header.find('(') {
        let name = header[..idx].trim().to_string();
        let inside = header[idx + 1..].trim_end_matches(')').trim();
        let params = if inside.is_empty() {
            Vec::new()
        } else {
            inside
                .split(',')
                .map(|p| p.split('=').next().unwrap_or("").trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        (name, params)
    } else {
        (header.trim().to_string(), Vec::new())
    }
}

fn split_optional_priority(rest: &str, offset: i32) -> (i32, &str) {
    let mut parts = rest.splitn(2, char::is_whitespace);
    if let Some(first) = parts.next() {
        if let Ok(p) = first.parse::<i32>() {
            return (offset + p, parts.next().unwrap_or("").trim());
        }
    }
    (offset, rest)
}

fn split_top_level_eq(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b'=' if depth == 0 => {
                if bytes.get(i + 1) != Some(&b'=')
                    && (i == 0 || !matches!(bytes[i - 1], b'!' | b'<' | b'>' | b'='))
                {
                    return Some((&s[..i], &s[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_image_spec(
    body: &str,
    line_no: usize,
    file: &str,
) -> Result<(ImageSpec, Option<Expr>), ParseError> {
    let mut spec = ImageSpec {
        name: Vec::new(),
        at: Vec::new(),
        alias: None,
        behind: Vec::new(),
        onlayer: None,
        zorder: None,
    };
    let mut with_expr = None;
    let tokens = tokenize_clauses(body);
    let mut idx = 0usize;
    while idx < tokens.len() {
        match tokens[idx].as_str() {
            "at" => {
                idx += 1;
                let chunk = collect_until_clause(&tokens, &mut idx);
                spec.at = parse_comma_exprs(&chunk, line_no, file)?;
            }
            "as" => {
                idx += 1;
                if let Some(t) = tokens.get(idx) {
                    spec.alias = Some(t.clone());
                    idx += 1;
                }
            }
            "behind" => {
                idx += 1;
                let chunk = collect_until_clause(&tokens, &mut idx);
                spec.behind = chunk
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
            }
            "onlayer" => {
                idx += 1;
                if let Some(t) = tokens.get(idx) {
                    spec.onlayer = Some(t.clone());
                    idx += 1;
                }
            }
            "zorder" => {
                idx += 1;
                let chunk = collect_until_clause(&tokens, &mut idx);
                spec.zorder = Some(parse_expr(&chunk).map_err(|e| ParseError::Syntax {
                    file: file.to_string(),
                    line: line_no,
                    message: e.to_string(),
                })?);
            }
            "with" => {
                idx += 1;
                let chunk = collect_until_clause(&tokens, &mut idx);
                with_expr = Some(parse_expr(&chunk).map_err(|e| ParseError::Syntax {
                    file: file.to_string(),
                    line: line_no,
                    message: e.to_string(),
                })?);
            }
            other => {
                spec.name.push(other.to_string());
                idx += 1;
            }
        }
    }
    Ok((spec, with_expr))
}

fn tokenize_clauses(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            cur.push(c);
            if c == '\\' {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' | '[' | '{' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                cur.push(c);
            }
            w if w.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn collect_until_clause(tokens: &[String], idx: &mut usize) -> String {
    let mut parts = Vec::new();
    while *idx < tokens.len() {
        if matches!(
            tokens[*idx].as_str(),
            "at" | "as" | "behind" | "onlayer" | "zorder" | "with"
        ) {
            break;
        }
        parts.push(tokens[*idx].as_str());
        *idx += 1;
    }
    parts.join(" ")
}

fn parse_comma_exprs(s: &str, line_no: usize, file: &str) -> Result<Vec<Expr>, ParseError> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        if let Some(q) = quote {
            cur.push(c);
            if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => {
                quote = Some(c);
                cur.push(c);
            }
            '(' | '[' | '{' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                cur.push(c);
            }
            ',' if depth == 0 => {
                if !cur.trim().is_empty() {
                    out.push(parse_expr(cur.trim()).map_err(|e| ParseError::Syntax {
                        file: file.to_string(),
                        line: line_no,
                        message: e.to_string(),
                    })?);
                }
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(parse_expr(cur.trim()).map_err(|e| ParseError::Syntax {
            file: file.to_string(),
            line: line_no,
            message: e.to_string(),
        })?);
    }
    Ok(out)
}

fn strip_warper(text: &str) -> Option<(&'static str, &str)> {
    for w in [
        "easein_quad",
        "easeout_quad",
        "easein_cubic",
        "easeout_cubic",
        "easein",
        "easeout",
        "ease",
        "linear",
    ] {
        if let Some(r) = strip_kw(text, w) {
            return Some((w, r));
        }
    }
    None
}

fn split_first_expr_token(s: &str) -> (&str, &str) {
    let s = s.trim();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            b' ' | b'\t' if depth == 0 => {
                return (&s[..i], s[i..].trim());
            }
            _ => {}
        }
        i += 1;
    }
    (s, "")
}

fn parse_atl_properties(
    s: &str,
    line_no: usize,
    file: &str,
) -> Result<Vec<(String, Expr)>, ParseError> {
    let mut props = Vec::new();
    let mut rem = s.trim();
    while !rem.is_empty() {
        let (prop, after_prop) = split_first_expr_token(rem);
        if after_prop.is_empty() {
            break;
        }
        let (val_str, next) = split_first_expr_token(after_prop);
        let expr = parse_expr(val_str).map_err(|e| ParseError::Syntax {
            file: file.to_string(),
            line: line_no,
            message: format!("ATL 属性 '{prop}' 表达式错误: {e}"),
        })?;
        props.push((prop.to_string(), expr));
        rem = next.trim();
    }
    Ok(props)
}

fn parse_nvl_stmt(text: &str) -> Option<(String, bool)> {
    let words: Vec<&str> = text.split_whitespace().collect();
    match words.as_slice() {
        ["nvl"] => Some(("nvl".into(), false)),
        ["nvl2"] => Some(("nvl2".into(), false)),
        ["nvl3"] => Some(("nvl3".into(), false)),
        ["nvl4"] => Some(("nvl4".into(), false)),
        ["nvl5"] => Some(("nvl5".into(), false)),
        ["nvl6"] => Some(("nvl6".into(), false)),
        ["nvl", "end"] => Some(("nvl".into(), true)),
        ["nvl2", "end"] => Some(("nvl2".into(), true)),
        ["nvl3", "end"] => Some(("nvl3".into(), true)),
        ["nvl4", "end"] => Some(("nvl4".into(), true)),
        ["nvl5", "end"] => Some(("nvl5".into(), true)),
        ["nvl6", "end"] => Some(("nvl6".into(), true)),
        ["nvl", "clear"] => Some(("clear".into(), false)),
        _ => None,
    }
}

fn parse_web_text(rest: &str, line_no: usize, file: &str) -> Result<WebTextAction, ParseError> {
    let rest = rest.trim();
    if rest == "hide" || rest == "clear" {
        return Ok(WebTextAction::Hide);
    }
    let (text, rem) = split_leading_string(rest).ok_or_else(|| ParseError::Syntax {
        file: file.to_string(),
        line: line_no,
        message: "web text 需要字符串或 hide".into(),
    })?;
    let mut preset = "whisper".to_string();
    let mut duration = None;
    let words: Vec<&str> = rem.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        match words[i] {
            "preset" if i + 1 < words.len() => {
                preset = words[i + 1].to_string();
                i += 2;
            }
            "duration" if i + 1 < words.len() => {
                duration = words[i + 1].parse::<f64>().ok();
                i += 2;
            }
            _ => i += 1,
        }
    }
    Ok(WebTextAction::Show {
        text,
        preset,
        duration,
    })
}

fn parse_say_line(
    text: &str,
    line_no: usize,
    file: &str,
) -> Result<Option<(Option<String>, String, Option<Expr>)>, ParseError> {
    if text.starts_with('"') || text.starts_with('\'') {
        if let Some((what, rem)) = split_leading_string(text) {
            let with_expr = parse_trailing_with(rem, line_no, file)?;
            return Ok(Some((None, what, with_expr)));
        }
    }
    // `who "..." [with ...]`
    let (head, rem) = split_first_expr_token(text);
    if !rem.is_empty() && (rem.starts_with('"') || rem.starts_with('\'')) {
        if head
            .chars()
            .all(|c| c == '_' || c.is_alphanumeric())
            && !head.is_empty()
        {
            if let Some((what, tail)) = split_leading_string(rem) {
                let with_expr = parse_trailing_with(tail, line_no, file)?;
                return Ok(Some((Some(head.to_string()), what, with_expr)));
            }
        }
    }
    Ok(None)
}

fn parse_trailing_with(rem: &str, line_no: usize, file: &str) -> Result<Option<Expr>, ParseError> {
    let rem = rem.trim();
    if let Some(w) = strip_kw(rem, "with") {
        let e = parse_expr(w).map_err(|e| ParseError::Syntax {
            file: file.to_string(),
            line: line_no,
            message: e.to_string(),
        })?;
        return Ok(Some(e));
    }
    Ok(None)
}

fn split_leading_string(s: &str) -> Option<(String, &str)> {
    let mut chars = s.char_indices();
    let (_, quote) = chars.next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            let (_, esc) = chars.next()?;
            match esc {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '\\' => out.push('\\'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else if ch == quote {
            return Some((out, &s[idx + ch.len_utf8()..]));
        } else {
            out.push(ch);
        }
    }
    None
}

fn split_shell_like(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in s.chars() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else {
                cur.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
