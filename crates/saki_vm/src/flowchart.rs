//! 脚本剧情流程图全量静态分析、可见性传播与 BFS 最短深度坐标布局。
//! 对齐原版 Flutter `story_flowchart_analyzer.dart` 与 `story_flowchart_layout.dart`。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use saki_script::{Stmt, clean_rich_text, resolve_localized_text};

use crate::ui_contract::{
    FlowchartChapterOption, FlowchartEdgeView, FlowchartNodeKind, FlowchartNodeView,
    LOCKED_FLOWCHART_PLACEHOLDER,
};
use crate::{FlatOp, strip_renpy_text_tags};

const LARGE_NODE_W: f32 = 280.0;
const LARGE_NODE_H: f32 = 76.0;
const SMALL_NODE_W: f32 = 200.0;
const SMALL_NODE_H: f32 = 38.0;
const LAYER_X_STEP: f32 = 400.0;
const SIBLING_Y_STEP: f32 = 200.0;

#[derive(Debug, Clone)]
pub(crate) struct FlowNode {
    pub id: String,
    pub kind: FlowchartNodeKind,
    pub display_name: String,
    pub type_label: String,
    pub chapter_id: String,
    #[allow(dead_code)]
    pub chapter_label: String,
    pub target_label: String,
    pub unlock_on_labels: Vec<String>,
    pub always_unlocked: bool,
    pub show_locked_placeholder: bool,
    pub custom_x: Option<f32>,
    pub custom_y: Option<f32>,
    pub code: String,
    pub kicker: String,
    pub recap: String,
    pub node_tag: String,
    pub preview_kind: Option<String>,
    pub preview_image: Option<String>,
    pub preview_lines: Vec<String>,
    pub preview_badge: Option<String>,
    pub script_index: usize,
    pub parent_ids: Vec<String>,
    pub child_ids: Vec<String>,
    pub clickable: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FlowChapterMeta {
    pub id: String,
    pub label: String,
    pub always_visible: bool,
    pub layout: String,
    pub macro_tag: String,
    pub locked: bool,
    pub unlock_on_labels: Vec<String>,
    pub locked_label: String,
    pub show_when_locked: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct FlowchartGraph {
    pub nodes: HashMap<String, FlowNode>,
    pub node_order: Vec<String>,
    pub chapter_order: Vec<(String, String)>,
    pub chapter_meta: HashMap<String, FlowChapterMeta>,
    pub always_visible_chapters: HashSet<String>,
    pub is_declarative: bool,
    pub pc_to_node_id: HashMap<usize, String>,
    pub label_to_chapter: HashMap<String, String>,
}

impl FlowchartGraph {
    pub fn find_node(&self, id: &str) -> Option<&FlowNode> {
        self.nodes.get(id)
    }

    pub fn is_node_unlocked(&self, node: &FlowNode, unlocked_nodes: &[String]) -> bool {
        if node.always_unlocked {
            return true;
        }
        if unlocked_nodes.iter().any(|u| u == &node.id) {
            return true;
        }
        if self.is_declarative || !node.unlock_on_labels.is_empty() {
            if !node.target_label.is_empty()
                && unlocked_nodes.iter().any(|u| u == &node.target_label)
            {
                return true;
            }
            if node
                .unlock_on_labels
                .iter()
                .any(|lbl| unlocked_nodes.iter().any(|u| u == lbl))
            {
                return true;
            }
        }
        false
    }

    pub fn node_ids_unlocked_by_label(&self, label: &str) -> Vec<String> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for id in &self.node_order {
            let Some(node) = self.nodes.get(id) else {
                continue;
            };
            let matches_target = self.is_declarative && node.target_label == trimmed;
            let matches_unlock = node.unlock_on_labels.iter().any(|l| l == trimmed);
            if (matches_target || matches_unlock) && !out.iter().any(|x| x == &node.id) {
                out.push(node.id.clone());
            }
        }
        out
    }

    pub fn find_node_by_target_label(&self, label: &str) -> Option<&FlowNode> {
        // 优先返回可跳转的主节点（Chapter / Branch / Ending），避免被 Option/Merge 掩盖
        let mut fallback = None;
        for id in &self.node_order {
            if let Some(node) = self.nodes.get(id) {
                if node.target_label == label {
                    if !inherits_unlock(node.kind) {
                        return Some(node);
                    }
                    if fallback.is_none() {
                        fallback = Some(node);
                    }
                }
            }
        }
        fallback
    }

    pub fn node_for_pc(&self, pc: usize) -> Option<&str> {
        self.pc_to_node_id.get(&pc).map(String::as_str)
    }

    pub fn chapter_for_label(&self, label: &str) -> Option<&str> {
        self.label_to_chapter.get(label).map(String::as_str)
    }

    pub fn chapter_end_node_id(&self, chapter_id: &str) -> Option<String> {
        let candidate = format!("chapter_end_{chapter_id}");
        if self.nodes.contains_key(&candidate) {
            Some(candidate)
        } else {
            None
        }
    }

    pub fn is_chapter_locked(&self, chapter_id: &str, unlocked_nodes: &[String]) -> bool {
        let Some(meta) = self.chapter_meta.get(chapter_id) else {
            return false;
        };
        let unlocked_ids = compute_unlocked_node_ids(self, unlocked_nodes);
        let has_unlocked_node = self.node_order.iter().any(|nid| {
            self.nodes
                .get(nid)
                .is_some_and(|n| n.chapter_id == chapter_id && unlocked_ids.contains(n.id.as_str()))
        });
        let unlocked_by_label = meta
            .unlock_on_labels
            .iter()
            .any(|l| unlocked_nodes.iter().any(|u| u == l));
        if meta.locked {
            !(has_unlocked_node || unlocked_by_label)
        } else {
            !(has_unlocked_node || unlocked_by_label || meta.always_visible)
        }
    }

    fn insert_node(&mut self, node: FlowNode) {
        let id = node.id.clone();
        if !self.nodes.contains_key(&id) {
            self.node_order.push(id.clone());
        }
        self.nodes.insert(id, node);
    }

    fn link_edge(&mut self, parent_id: &str, child_id: &str) {
        if let Some(parent) = self.nodes.get_mut(parent_id) {
            if !parent.child_ids.iter().any(|c| c == child_id) {
                parent.child_ids.push(child_id.to_string());
            }
        }
        if let Some(child) = self.nodes.get_mut(child_id) {
            if !child.parent_ids.iter().any(|p| p == parent_id) {
                child.parent_ids.push(parent_id.to_string());
            }
        }
    }
}

pub(crate) fn inherits_unlock(kind: FlowchartNodeKind) -> bool {
    matches!(kind, FlowchartNodeKind::Option | FlowchartNodeKind::Merge)
}

/// 从背景/图层名中识别规范章节 `(chapter_id, chapter_label)`。
pub(crate) fn detect_chapter_identity(raw: &str) -> Option<(String, String)> {
    let lower = raw.to_ascii_lowercase();

    // 1. `chapter[_\s-]?(\d+)`
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find("chapter") {
        let after = search_from + rel + "chapter".len();
        let rest = &lower[after..];
        let after_sep = rest
            .strip_prefix(|c: char| c == '_' || c == '-' || c.is_ascii_whitespace())
            .unwrap_or(rest);
        let digits: String = after_sep
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !digits.is_empty() {
            if let Ok(num) = digits.parse::<usize>() {
                return Some(canonical_chapter(num));
            }
        }
        search_from = after;
    }

    // 2. `\bch(\d+)\b`（允许非字母数字前缀如 `_` / `-` / `[`）
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i] == b'c' && bytes[i + 1] == b'h' {
            let prev_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if prev_ok {
                let mut j = i + 2;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let next_ok = j >= bytes.len() || !bytes[j].is_ascii_alphanumeric();
                if j > i + 2 && next_ok {
                    if let Ok(num) = lower[i + 2..j].parse::<usize>() {
                        return Some(canonical_chapter(num));
                    }
                }
            }
        }
        i += 1;
    }

    // 3. `prologue` / `epilogue`
    if lower.contains("prologue") {
        return Some(("prologue".into(), "第0章".into()));
    }
    if lower.contains("epilogue") {
        return Some(("epilogue".into(), "终章".into()));
    }

    None
}

pub(crate) fn canonical_chapter(num: usize) -> (String, String) {
    match num {
        0 => ("prologue".into(), "第0章".into()),
        n => (
            format!("chapter{n}"),
            format!("第{}章", crate::save::chinese_chapter_number(n)),
        ),
    }
}

/// 从章节 ID、标签或中文章节名中解析章号（支持 `chapter2`、`chapter_2`、`ch2`、`cp2_001`、`第二章`、`第2章`、`2`、`prologue`/`序章`）。
pub(crate) fn parse_chapter_number(raw: &str) -> Option<usize> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "prologue" | "start" | "序章" | "第0章" | "第零章") {
        return Some(0);
    }
    if let Ok(n) = lower.parse::<usize>() {
        return Some(n);
    }
    for prefix in ["chapter_", "chapter-", "chapter", "ch_", "ch-", "ch", "cp_", "cp-", "cp"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digits.is_empty() {
                let after = &rest[digits.len()..];
                if after.is_empty()
                    || after.starts_with('_')
                    || after.starts_with('-')
                    || after == "start"
                {
                    if let Ok(n) = digits.parse::<usize>() {
                        return Some(n);
                    }
                }
            }
        }
    }
    if let Some(inner) = trimmed.strip_prefix('第').and_then(|s| s.strip_suffix('章')) {
        if let Ok(n) = inner.parse::<usize>() {
            return Some(n);
        }
        return parse_chinese_chapter_numeral(inner);
    }
    None
}

fn parse_chinese_chapter_numeral(s: &str) -> Option<usize> {
    let digit = |c: char| -> Option<usize> {
        match c {
            '零' | '〇' => Some(0),
            '一' => Some(1),
            '二' => Some(2),
            '三' => Some(3),
            '四' => Some(4),
            '五' => Some(5),
            '六' => Some(6),
            '七' => Some(7),
            '八' => Some(8),
            '九' => Some(9),
            _ => None,
        }
    };
    let chars: Vec<char> = s.chars().collect();
    match chars.as_slice() {
        [c] if *c == '十' => Some(10),
        [c] => digit(*c),
        ['十', u] => digit(*u).map(|v| 10 + v),
        [t, '十'] => digit(*t).map(|v| v * 10),
        [t, '十', u] => Some(digit(*t)? * 10 + digit(*u)?),
        _ => None,
    }
}

/// 将规范章节 ID（如 `"prologue"`、`"chapter1"`、`"chapter2"`、`"epilogue"`）格式化为显示标题。
pub(crate) fn chapter_label_for_id(chapter_id: &str) -> String {
    let trimmed = chapter_id.trim();
    if trimmed.eq_ignore_ascii_case("epilogue") {
        return "终章".to_string();
    }
    if let Some(n) = parse_chapter_number(trimmed) {
        return canonical_chapter(n).1;
    }
    if let Some((_, label)) = detect_chapter_identity(trimmed) {
        return label;
    }
    "第0章".to_string()
}

fn detect_chapter_in_stmt(stmt: &Stmt) -> Option<(String, String)> {
    match stmt {
        Stmt::SksScene {
            background, layers, ..
        } => {
            if let Some(found) = detect_chapter_identity(background) {
                return Some(found);
            }
            for layer in layers {
                let name = layer.split(':').next().unwrap_or(layer).trim();
                if !name.is_empty() {
                    if let Some(found) = detect_chapter_identity(name) {
                        return Some(found);
                    }
                }
            }
            None
        }
        Stmt::Scene {
            imspec: Some(spec), ..
        } => {
            let joined = spec.name.join("_");
            detect_chapter_identity(&joined)
        }
        _ => None,
    }
}

fn extract_first_jump_in_nodes(nodes: &[saki_script::Node]) -> Option<String> {
    for node in nodes {
        match &node.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => return Some(target.clone()),
            Stmt::If { branches } => {
                for (_, body) in branches {
                    if let Some(t) = extract_first_jump_in_nodes(body) {
                        return Some(t);
                    }
                }
            }
            Stmt::While { body, .. } => {
                if let Some(t) = extract_first_jump_in_nodes(body) {
                    return Some(t);
                }
            }
            _ => {}
        }
    }
    None
}

fn collect_all_jumps_in_nodes(nodes: &[saki_script::Node], out: &mut Vec<String>) {
    for node in nodes {
        match &node.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => out.push(target.clone()),
            Stmt::If { branches } => {
                for (_, body) in branches {
                    collect_all_jumps_in_nodes(body, out);
                }
            }
            Stmt::While { body, .. } => {
                collect_all_jumps_in_nodes(body, out);
            }
            Stmt::Menu { items, .. } => {
                for item in items {
                    collect_all_jumps_in_nodes(&item.body, out);
                }
            }
            _ => {}
        }
    }
}

fn is_rock_paper_scissors_menu(
    current_label: &str,
    items: &[saki_script::MenuItem],
    script_language: &str,
    default_script_language: &str,
) -> bool {
    let is_known_rps_label =
        current_label.starts_with("cp1_002") || current_label.starts_with("cp2_009");
    let mut has_rock = false;
    let mut has_scissors = false;
    let mut has_paper = false;
    let mut has_self_loop = false;

    for item in items {
        if !current_label.is_empty() {
            let mut jumps = Vec::new();
            collect_all_jumps_in_nodes(&item.body, &mut jumps);
            if jumps.iter().any(|t| t == current_label) {
                has_self_loop = true;
            }
        }
        let localized = resolve_localized_text(
            &item.caption,
            script_language,
            default_script_language,
        );
        for candidate in [item.caption.as_str(), localized.as_str()] {
            let trimmed = candidate.trim();
            let lower = trimmed.to_ascii_lowercase();
            let rock_hit = trimmed.contains("石头")
                || trimmed.contains("石頭")
                || trimmed.contains("グー")
                || lower == "rock"
                || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "rock");
            let scissors_hit = trimmed.contains("剪刀")
                || trimmed.contains("チョキ")
                || lower == "scissors"
                || lower
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|w| w == "scissors");
            let paper_hit = trimmed == "布"
                || trimmed.contains("出布")
                || trimmed.contains("パー")
                || lower == "paper"
                || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == "paper")
                || (is_known_rps_label && trimmed.contains("布"));

            if rock_hit {
                has_rock = true;
            }
            if scissors_hit {
                has_scissors = true;
            }
            if paper_hit {
                has_paper = true;
            }
        }
    }

    let kind_count = usize::from(has_rock) + usize::from(has_scissors) + usize::from(has_paper);
    if is_known_rps_label && kind_count >= 1 {
        return true;
    }
    // 通用石头/剪刀/布菜单识别（含自环或完整猜拳选项）
    kind_count >= 2 || (has_self_loop && kind_count >= 1)
}

struct OrderedOp<'a> {
    order_idx: usize,
    op_pc: usize,
    enclosing_label: String,
    stmt: &'a Stmt,
    reset_chapter: bool,
}

fn build_ordered_ops<'a>(
    ops: &'a [FlatOp],
    labels: &HashMap<String, usize>,
    label_locations: &'a BTreeMap<String, (String, usize, usize)>,
    pc_labels: &[(usize, String)],
    start_label: Option<&str>,
) -> Vec<OrderedOp<'a>> {
    // 按源码文件分组，同时记录每个文件的出现顺序
    let mut file_order: Vec<&'a str> = Vec::new();
    let mut file_ops: HashMap<&'a str, Vec<(usize, &'a Stmt)>> = HashMap::new();
    for (pc, op) in ops.iter().enumerate() {
        if let FlatOp::Node { file, stmt, .. } = op {
            let f = file.as_str();
            if !file_ops.contains_key(f) {
                file_order.push(f);
            }
            file_ops.entry(f).or_default().push((pc, stmt));
        }
    }

    if file_order.is_empty() {
        return Vec::new();
    }

    let mut label_to_file: HashMap<&str, &str> = HashMap::new();
    for (lbl, (file, _, _)) in label_locations {
        label_to_file.insert(lbl.as_str(), file.as_str());
    }
    for (lbl, &pc) in labels {
        if !label_to_file.contains_key(lbl.as_str()) {
            if let Some(FlatOp::Node { file, .. }) = ops.get(pc) {
                label_to_file.insert(lbl.as_str(), file.as_str());
            }
        }
    }

    let resolve_label_for_pc = |pc: usize, file: &str| -> String {
        let upper = pc_labels.partition_point(|(lpc, _)| *lpc <= pc);
        for idx in (0..upper).rev() {
            let name = &pc_labels[idx].1;
            if label_locations
                .get(name)
                .is_some_and(|(f, _, _)| f == file)
            {
                return name.clone();
            }
        }
        if upper > 0 {
            pc_labels[upper - 1].1.clone()
        } else {
            String::new()
        }
    };

    // 确定入口文件（优先 start_label -> "start" -> 首个 label -> 首个文件）
    let entry_file: &str = start_label
        .and_then(|l| label_to_file.get(l).copied())
        .or_else(|| label_to_file.get("start").copied())
        .or_else(|| {
            pc_labels
                .first()
                .and_then(|(_, l)| label_to_file.get(l.as_str()).copied())
        })
        .unwrap_or(file_order[0]);

    let mut visited_files: HashSet<&'a str> = HashSet::new();
    let mut ordered_files: Vec<(&'a str, bool)> = Vec::new();

    fn visit_file<'a>(
        file: &'a str,
        reset_chapter: bool,
        file_ops: &HashMap<&'a str, Vec<(usize, &'a Stmt)>>,
        label_to_file: &HashMap<&str, &'a str>,
        visited: &mut HashSet<&'a str>,
        out: &mut Vec<(&'a str, bool)>,
    ) {
        if !visited.insert(file) {
            return;
        }
        let Some(entries) = file_ops.get(file) else {
            return;
        };
        out.push((file, reset_chapter));

        let mut next_files: Vec<&'a str> = Vec::new();
        for (_, stmt) in entries {
            match stmt {
                Stmt::Jump {
                    target,
                    expression: false,
                }
                | Stmt::Call {
                    target,
                    expression: false,
                } => {
                    if let Some(&tf) = label_to_file.get(target.as_str()) {
                        if tf != file && !next_files.contains(&tf) {
                            next_files.push(tf);
                        }
                    }
                }
                Stmt::Menu { items, .. } => {
                    let mut jumps = Vec::new();
                    for item in items {
                        collect_all_jumps_in_nodes(&item.body, &mut jumps);
                    }
                    for target in jumps {
                        if let Some(&tf) = label_to_file.get(target.as_str()) {
                            if tf != file && !next_files.contains(&tf) {
                                next_files.push(tf);
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        for tf in next_files {
            visit_file(tf, false, file_ops, label_to_file, visited, out);
        }
    }

    visit_file(
        entry_file,
        false,
        &file_ops,
        &label_to_file,
        &mut visited_files,
        &mut ordered_files,
    );

    // 不可达的独立脚本文件在断章边界后继续扫描，若其显式声明章节背景仍可被识别，
    // 但不会继承上一章的章节上下文（避免未接入的草稿脚本污染上一章流程图）。
    for file in file_order {
        if !visited_files.contains(file) {
            visit_file(
                file,
                true,
                &file_ops,
                &label_to_file,
                &mut visited_files,
                &mut ordered_files,
            );
        }
    }

    let mut result = Vec::new();
    for (file, reset_chapter) in ordered_files {
        if let Some(entries) = file_ops.get(file) {
            let mut is_first_in_file = reset_chapter;
            for &(op_pc, stmt) in entries {
                let order_idx = result.len();
                let enclosing_label = resolve_label_for_pc(op_pc, file);
                result.push(OrderedOp {
                    order_idx,
                    op_pc,
                    enclosing_label,
                    stmt,
                    reset_chapter: is_first_in_file,
                });
                is_first_in_file = false;
            }
        }
    }
    result
}

#[derive(Debug, Clone)]
struct PendingOption {
    id: String,
    chapter_id: String,
    chapter_label: String,
    target_label: String,
    display_name: String,
    script_index: usize,
}

#[derive(Debug, Clone)]
struct PendingBranch {
    id: String,
    enclosing_label: String,
    chapter_id: String,
    chapter_label: String,
    script_index: usize,
    op_pc: usize,
    options: Vec<PendingOption>,
}

#[derive(Debug, Clone)]
struct PendingReturn {
    id: String,
    enclosing_label: String,
    chapter_id: String,
    chapter_label: String,
    script_index: usize,
    op_pc: usize,
}

pub(crate) fn analyze_flowchart(
    ops: &[FlatOp],
    labels: &HashMap<String, usize>,
    label_locations: &BTreeMap<String, (String, usize, usize)>,
    pc_labels: &[(usize, String)],
    start_label: Option<&str>,
    script_language: &str,
    default_script_language: &str,
) -> FlowchartGraph {
    let mut graph = FlowchartGraph::default();
    let ordered = build_ordered_ops(ops, labels, label_locations, pc_labels, start_label);
    if ordered.is_empty() {
        return graph;
    }

    // 第 1 遍：统计全量 Jump 次数（顶层 + MenuItem.body），筛选候选汇合点
    let mut jump_counts: HashMap<String, usize> = HashMap::new();
    for item in &ordered {
        match item.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => {
                if labels.contains_key(target) {
                    *jump_counts.entry(target.clone()).or_default() += 1;
                }
            }
            Stmt::Menu { items, .. } => {
                let mut inner_jumps = Vec::new();
                for choice in items {
                    collect_all_jumps_in_nodes(&choice.body, &mut inner_jumps);
                }
                for target in inner_jumps {
                    if labels.contains_key(&target) {
                        *jump_counts.entry(target).or_default() += 1;
                    }
                }
            }
            _ => {}
        }
    }
    let candidate_merges: HashSet<String> = jump_counts
        .into_iter()
        .filter(|(_, count)| *count >= 2)
        .map(|(lbl, _)| lbl)
        .collect();

    // 第 2 遍：收集章节、分支、选项、Return 与每个 label 的所属章节/首个线性跳转
    let mut current_chapter: Option<(String, String)> = None;
    let mut label_chapter: HashMap<String, String> = HashMap::new();
    let mut label_order_idx: HashMap<String, usize> = HashMap::new();
    let mut label_first_jump: HashMap<String, String> = HashMap::new();
    let mut label_blocked_linear_jump: HashSet<String> = HashSet::new();
    let mut last_valid_label_per_chapter: HashMap<String, String> = HashMap::new();

    let mut branches: Vec<PendingBranch> = Vec::new();
    let mut returns: Vec<PendingReturn> = Vec::new();

    for item in &ordered {
        if item.reset_chapter {
            current_chapter = None;
        }

        if let Some((ch_id, ch_label)) = detect_chapter_in_stmt(item.stmt) {
            current_chapter = Some((ch_id.clone(), ch_label.clone()));
            if !graph.nodes.contains_key(&ch_id) {
                let target_label = if item.enclosing_label.is_empty() {
                    ch_id.clone()
                } else {
                    item.enclosing_label.clone()
                };
                graph.chapter_order.push((ch_id.clone(), ch_label.clone()));
                graph.pc_to_node_id.insert(item.op_pc, ch_id.clone());
                graph.insert_node(FlowNode {
                    id: ch_id.clone(),
                    kind: FlowchartNodeKind::Chapter,
                    display_name: ch_label.clone(),
                    type_label: "章节".into(),
                    chapter_id: ch_id.clone(),
                    chapter_label: ch_label.clone(),
                    target_label,
                    unlock_on_labels: Vec::new(),
                    always_unlocked: false,
                    show_locked_placeholder: false,
                    custom_x: None,
                    custom_y: None,
                    code: String::new(),
                    kicker: String::new(),
                    recap: String::new(),
                    node_tag: String::new(),
                    preview_kind: None,
                    preview_image: None,
                    preview_lines: Vec::new(),
                    preview_badge: None,
                    script_index: item.order_idx,
                    parent_ids: Vec::new(),
                    child_ids: Vec::new(),
                    clickable: true,
                });
            }
        }

        if !item.enclosing_label.is_empty() {
            label_order_idx
                .entry(item.enclosing_label.clone())
                .or_insert(item.order_idx);
            if let Some((ref ch_id, _)) = current_chapter {
                label_chapter
                    .entry(item.enclosing_label.clone())
                    .or_insert_with(|| ch_id.clone());
                graph
                    .label_to_chapter
                    .entry(item.enclosing_label.clone())
                    .or_insert_with(|| ch_id.clone());
                last_valid_label_per_chapter.insert(ch_id.clone(), item.enclosing_label.clone());
            }
        }

        match item.stmt {
            Stmt::Jump {
                target,
                expression: false,
            } => {
                if !item.enclosing_label.is_empty()
                    && !label_blocked_linear_jump.contains(&item.enclosing_label)
                    && !label_first_jump.contains_key(&item.enclosing_label)
                    && labels.contains_key(target)
                {
                    label_first_jump.insert(item.enclosing_label.clone(), target.clone());
                }
            }
            Stmt::Return { .. } => {
                if !item.enclosing_label.is_empty() {
                    label_blocked_linear_jump.insert(item.enclosing_label.clone());
                }
                if let Some((ref ch_id, ref ch_label)) = current_chapter {
                    returns.push(PendingReturn {
                        id: format!("ending_{}", item.order_idx),
                        enclosing_label: item.enclosing_label.clone(),
                        chapter_id: ch_id.clone(),
                        chapter_label: ch_label.clone(),
                        script_index: item.order_idx,
                        op_pc: item.op_pc,
                    });
                }
            }
            Stmt::Menu { items, .. } => {
                if !item.enclosing_label.is_empty() {
                    label_blocked_linear_jump.insert(item.enclosing_label.clone());
                }
                let Some((ref ch_id, ref ch_label)) = current_chapter else {
                    continue;
                };
                if is_rock_paper_scissors_menu(
                    &item.enclosing_label,
                    items,
                    script_language,
                    default_script_language,
                ) {
                    continue;
                }
                let branch_id = format!("branch_{}", item.order_idx);
                let mut opts = Vec::with_capacity(items.len());
                for (opt_idx, menu_item) in items.iter().enumerate() {
                    let target_label = extract_first_jump_in_nodes(&menu_item.body)
                        .filter(|t| labels.contains_key(t))
                        .unwrap_or_else(|| item.enclosing_label.clone());
                    let localized = resolve_localized_text(
                        &menu_item.caption,
                        script_language,
                        default_script_language,
                    );
                    let clean_caption =
                        strip_renpy_text_tags(&clean_rich_text(&localized)).trim().to_string();
                    let option_id = format!("option_{branch_id}_{opt_idx}_{target_label}");
                    let opt_script_index = label_order_idx
                        .get(&target_label)
                        .copied()
                        .unwrap_or(item.order_idx);
                    opts.push(PendingOption {
                        id: option_id,
                        chapter_id: ch_id.clone(),
                        chapter_label: ch_label.clone(),
                        target_label,
                        display_name: clean_caption,
                        script_index: opt_script_index,
                    });
                }
                branches.push(PendingBranch {
                    id: branch_id,
                    enclosing_label: item.enclosing_label.clone(),
                    chapter_id: ch_id.clone(),
                    chapter_label: ch_label.clone(),
                    script_index: item.order_idx,
                    op_pc: item.op_pc,
                    options: opts,
                });
            }
            _ => {}
        }
    }

    // 更新选项的 script_index（确保目标 label 在后方时也能取到准确索引）
    for br in &mut branches {
        for opt in &mut br.options {
            if let Some(&idx) = label_order_idx.get(&opt.target_label) {
                opt.script_index = idx;
            }
        }
    }

    // 第 3 遍：追踪每个选项（及有效汇合点）沿线性流到达的同章节候选汇合点
    // 仅当同一章节内确有 >= 2 个不同上游来源到达该候选汇合点时才真正生成 Merge 节点
    let mut option_direct_merge: HashMap<String, String> = HashMap::new();
    let mut merge_sources: HashMap<(String, String), Vec<String>> = HashMap::new();

    let trace_next_merge = |start_label: &str, ch_id: &str, skip_start: bool| -> Option<String> {
        let mut cur = if skip_start {
            label_first_jump.get(start_label)?.clone()
        } else {
            start_label.to_string()
        };
        let mut visited = HashSet::new();
        for _ in 0..16 {
            if !visited.insert(cur.clone()) {
                break;
            }
            if label_chapter.get(&cur).map(String::as_str) != Some(ch_id) {
                break;
            }
            if candidate_merges.contains(&cur) {
                return Some(cur);
            }
            let Some(next) = label_first_jump.get(&cur) else {
                break;
            };
            cur = next.clone();
        }
        None
    };

    // 标记哪些选项内部包含子 Branch（若选项直接带子分支，则跳过直连 Merge，由子分支出口汇合）
    let mut option_target_has_branch: HashSet<(String, String)> = HashSet::new();
    for br in &branches {
        option_target_has_branch.insert((br.chapter_id.clone(), br.enclosing_label.clone()));
    }

    for br in &branches {
        for opt in &br.options {
            if opt.target_label != br.enclosing_label
                && option_target_has_branch.contains(&(opt.chapter_id.clone(), opt.target_label.clone()))
            {
                continue;
            }
            if let Some(merge_lbl) = trace_next_merge(&opt.target_label, &opt.chapter_id, false) {
                option_direct_merge.insert(opt.id.clone(), merge_lbl.clone());
                let entry = merge_sources
                    .entry((opt.chapter_id.clone(), merge_lbl))
                    .or_default();
                if !entry.contains(&opt.id) {
                    entry.push(opt.id.clone());
                }
            }
        }
    }

    // 迭代传播嵌套汇合点（Merge -> 下一个 Merge），确保多级汇合也有完整来源计数
    let mut valid_merges: HashMap<(String, String), Vec<String>> = HashMap::new();
    loop {
        let mut changed = false;
        let current_valid: HashSet<(String, String)> = merge_sources
            .iter()
            .filter(|(_, srcs)| srcs.len() >= 2)
            .map(|(k, _)| k.clone())
            .collect();

        for (ch_id, merge_lbl) in &current_valid {
            let merge_id = format!("merge_{merge_lbl}");
            if let Some(next_merge_lbl) = trace_next_merge(merge_lbl, ch_id, true) {
                let key = (ch_id.clone(), next_merge_lbl);
                let entry = merge_sources.entry(key).or_default();
                if !entry.contains(&merge_id) {
                    entry.push(merge_id);
                    changed = true;
                }
            }
        }

        if !changed {
            for (k, srcs) in &merge_sources {
                if srcs.len() >= 2 {
                    valid_merges.insert(k.clone(), srcs.clone());
                }
            }
            break;
        }
    }

    // 生成所有分支、选项与已验证的汇合点，并按 script_index 组织章节内连接
    let mut option_by_target: HashMap<(String, String), String> = HashMap::new();
    for br in &branches {
        for opt in &br.options {
            option_by_target
                .entry((opt.chapter_id.clone(), opt.target_label.clone()))
                .or_insert_with(|| opt.id.clone());
        }
    }

    // 先插入所有 Merge 节点（暂不连父子边，随后按统一顺序建边）
    let mut valid_merge_ids_by_chapter_label: HashMap<(String, String), String> = HashMap::new();
    let mut sorted_merges: Vec<((String, String), usize)> = valid_merges
        .keys()
        .map(|(ch_id, lbl)| {
            let sidx = label_order_idx.get(lbl).copied().unwrap_or(usize::MAX);
            ((ch_id.clone(), lbl.clone()), sidx)
        })
        .collect();
    sorted_merges.sort_by_key(|((_, lbl), sidx)| (*sidx, lbl.clone()));

    let chapter_label_map: HashMap<String, String> = graph
        .chapter_order
        .iter()
        .map(|(id, lbl)| (id.clone(), lbl.clone()))
        .collect();

    for ((ch_id, merge_lbl), sidx) in &sorted_merges {
        let merge_id = format!("merge_{merge_lbl}");
        let ch_label = chapter_label_map.get(ch_id).cloned().unwrap_or_default();
        valid_merge_ids_by_chapter_label.insert((ch_id.clone(), merge_lbl.clone()), merge_id.clone());
        graph.insert_node(FlowNode {
            id: merge_id,
            kind: FlowchartNodeKind::Merge,
            display_name: "汇合".into(),
            type_label: "汇合".into(),
            chapter_id: ch_id.clone(),
            chapter_label: ch_label,
            target_label: merge_lbl.clone(),
            unlock_on_labels: Vec::new(),
            always_unlocked: false,
            show_locked_placeholder: false,
            custom_x: None,
            custom_y: None,
            code: String::new(),
            kicker: String::new(),
            recap: String::new(),
            node_tag: String::new(),
            preview_kind: None,
            preview_image: None,
            preview_lines: Vec::new(),
            preview_badge: None,
            script_index: *sidx,
            parent_ids: Vec::new(),
            child_ids: Vec::new(),
            clickable: false,
        });
    }

    // 为每章按顺序建立 Branch 与 Option，并连接线性父节点
    let mut last_linear_by_chapter: HashMap<String, String> = HashMap::new();
    for br in &branches {
        let parent_id = if let Some(merge_id) =
            valid_merge_ids_by_chapter_label.get(&(br.chapter_id.clone(), br.enclosing_label.clone()))
        {
            merge_id.clone()
        } else if let Some(opt_id) =
            option_by_target.get(&(br.chapter_id.clone(), br.enclosing_label.clone()))
        {
            opt_id.clone()
        } else {
            // 若在此分支前已有更早的汇合点尚未接后续节点，优先接入该汇合点
            let earlier_merge = sorted_merges
                .iter()
                .filter(|((c, _), sidx)| c == &br.chapter_id && *sidx < br.script_index)
                .map(|((c, l), _)| valid_merge_ids_by_chapter_label[&(c.clone(), l.clone())].clone())
                .last();
            earlier_merge
                .or_else(|| last_linear_by_chapter.get(&br.chapter_id).cloned())
                .unwrap_or_else(|| br.chapter_id.clone())
        };

        graph.pc_to_node_id.insert(br.op_pc, br.id.clone());
        graph.insert_node(FlowNode {
            id: br.id.clone(),
            kind: FlowchartNodeKind::Branch,
            display_name: "剧情分支".into(),
            type_label: "分支".into(),
            chapter_id: br.chapter_id.clone(),
            chapter_label: br.chapter_label.clone(),
            target_label: br.enclosing_label.clone(),
            unlock_on_labels: Vec::new(),
            always_unlocked: false,
            show_locked_placeholder: false,
            custom_x: None,
            custom_y: None,
            code: String::new(),
            kicker: String::new(),
            recap: String::new(),
            node_tag: String::new(),
            preview_kind: None,
            preview_image: None,
            preview_lines: Vec::new(),
            preview_badge: None,
            script_index: br.script_index,
            parent_ids: Vec::new(),
            child_ids: Vec::new(),
            clickable: true,
        });
        graph.link_edge(&parent_id, &br.id);

        for opt in &br.options {
            graph.insert_node(FlowNode {
                id: opt.id.clone(),
                kind: FlowchartNodeKind::Option,
                display_name: opt.display_name.clone(),
                type_label: "选项".into(),
                chapter_id: opt.chapter_id.clone(),
                chapter_label: opt.chapter_label.clone(),
                target_label: opt.target_label.clone(),
                unlock_on_labels: Vec::new(),
                always_unlocked: false,
                show_locked_placeholder: false,
                custom_x: None,
                custom_y: None,
                code: String::new(),
                kicker: String::new(),
                recap: String::new(),
                node_tag: String::new(),
                preview_kind: None,
                preview_image: None,
                preview_lines: Vec::new(),
                preview_badge: None,
                script_index: opt.script_index,
                parent_ids: Vec::new(),
                child_ids: Vec::new(),
                clickable: false,
            });
            graph.link_edge(&br.id, &opt.id);
        }
        last_linear_by_chapter.insert(br.chapter_id.clone(), br.id.clone());
    }

    // 连接上游来源 -> 已验证的 Merge 节点
    for ((ch_id, merge_lbl), srcs) in &valid_merges {
        let merge_id = format!("merge_{merge_lbl}");
        for src_id in srcs {
            graph.link_edge(src_id, &merge_id);
        }
        let _ = ch_id;
    }

    // 第 4 遍：处理分支链上的 Stmt::Return 结局节点
    for ret in &returns {
        let parent_id = if let Some(merge_id) = valid_merge_ids_by_chapter_label
            .get(&(ret.chapter_id.clone(), ret.enclosing_label.clone()))
        {
            Some(merge_id.clone())
        } else if let Some(opt_id) =
            option_by_target.get(&(ret.chapter_id.clone(), ret.enclosing_label.clone()))
        {
            if !option_direct_merge.contains_key(opt_id) {
                Some(opt_id.clone())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(pid) = parent_id {
            graph.pc_to_node_id.insert(ret.op_pc, ret.id.clone());
            graph.insert_node(FlowNode {
                id: ret.id.clone(),
                kind: FlowchartNodeKind::Ending,
                display_name: format!("结局: {}", ret.enclosing_label),
                type_label: "结局".into(),
                chapter_id: ret.chapter_id.clone(),
                chapter_label: ret.chapter_label.clone(),
                target_label: ret.enclosing_label.clone(),
                unlock_on_labels: Vec::new(),
                always_unlocked: false,
                show_locked_placeholder: false,
                custom_x: None,
                custom_y: None,
                code: String::new(),
                kicker: String::new(),
                recap: String::new(),
                node_tag: String::new(),
                preview_kind: None,
                preview_image: None,
                preview_lines: Vec::new(),
                preview_badge: None,
                script_index: ret.script_index,
                parent_ids: Vec::new(),
                child_ids: Vec::new(),
                clickable: true,
            });
            graph.link_edge(&pid, &ret.id);
        }
    }

    // 第 5 遍：为每个拥有子节点且末端节点无子节点的章节追加 `chapter_end_{chapter_id}`
    let chapters_snapshot = graph.chapter_order.clone();
    for (ch_id, ch_label) in chapters_snapshot {
        let mut chapter_children: Vec<(usize, usize, String, bool, FlowchartNodeKind)> = graph
            .node_order
            .iter()
            .enumerate()
            .filter_map(|(pos, nid)| {
                let n = graph.nodes.get(nid)?;
                if n.chapter_id == ch_id && n.id != ch_id {
                    Some((
                        n.script_index,
                        pos,
                        n.id.clone(),
                        n.child_ids.is_empty(),
                        n.kind,
                    ))
                } else {
                    None
                }
            })
            .collect();

        if chapter_children.is_empty() {
            continue;
        }
        chapter_children.sort_by_key(|(sidx, pos, _, _, _)| (*sidx, *pos));
        if let Some((last_sidx, _, last_id, no_children, last_kind)) = chapter_children.pop() {
            if no_children && last_kind != FlowchartNodeKind::Ending {
                let end_id = format!("chapter_end_{ch_id}");
                let target_label = last_valid_label_per_chapter
                    .get(&ch_id)
                    .cloned()
                    .unwrap_or_else(|| format!("end_{ch_id}"));
                graph.insert_node(FlowNode {
                    id: end_id.clone(),
                    kind: FlowchartNodeKind::Ending,
                    display_name: format!("{ch_label}末尾"),
                    type_label: "结局".into(),
                    chapter_id: ch_id.clone(),
                    chapter_label: ch_label.clone(),
                    target_label,
                    unlock_on_labels: Vec::new(),
                    always_unlocked: false,
                    show_locked_placeholder: false,
                    custom_x: None,
                    custom_y: None,
                    code: String::new(),
                    kicker: String::new(),
                    recap: String::new(),
                    node_tag: String::new(),
                    preview_kind: None,
                    preview_image: None,
                    preview_lines: Vec::new(),
                    preview_badge: None,
                    script_index: last_sidx + 1,
                    parent_ids: Vec::new(),
                    child_ids: Vec::new(),
                    clickable: true,
                });
                graph.link_edge(&last_id, &end_id);
            }
        }
    }

    graph
}

/// 从项目配置中的声明式 `flowchart` 字段构建 `FlowchartGraph`（未配置坐标时自动走 BFS 布局）。
pub(crate) fn build_declarative_flowchart(
    cfg: &saki_assets::FlowchartConfig,
    labels: &HashMap<String, usize>,
) -> FlowchartGraph {
    let mut graph = FlowchartGraph {
        is_declarative: true,
        ..FlowchartGraph::default()
    };

    let mut chapters_sorted: Vec<(usize, &saki_assets::FlowchartChapterConfig)> =
        cfg.chapters.iter().enumerate().collect();
    chapters_sorted.sort_by_key(|(idx, ch)| (ch.order, *idx));

    let mut chapter_labels: HashMap<String, String> = HashMap::new();
    for (_, ch) in chapters_sorted {
        let ch_id = ch.id.trim().to_string();
        if ch_id.is_empty() || chapter_labels.contains_key(&ch_id) {
            continue;
        }
        let ch_label = if ch.label.trim().is_empty() {
            chapter_label_for_id(&ch_id)
        } else {
            ch.label.trim().to_string()
        };
        if ch.always_visible {
            graph.always_visible_chapters.insert(ch_id.clone());
        }
        let layout = ch
            .layout
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .filter(|s| matches!(s.as_str(), "graph" | "cards_row" | "cards_grid"))
            .unwrap_or_else(|| "graph".into());
        let macro_tag = ch
            .macro_tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&ch_id)
            .to_string();
        let locked_label = ch
            .locked_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("？？")
            .to_string();
        let ch_unlock_labels: Vec<String> = ch
            .unlock_on_labels
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        for ul in &ch_unlock_labels {
            graph
                .label_to_chapter
                .entry(ul.clone())
                .or_insert_with(|| ch_id.clone());
        }
        graph.chapter_meta.insert(
            ch_id.clone(),
            FlowChapterMeta {
                id: ch_id.clone(),
                label: ch_label.clone(),
                always_visible: ch.always_visible,
                layout,
                macro_tag,
                locked: ch.locked,
                unlock_on_labels: ch_unlock_labels,
                locked_label,
                show_when_locked: ch.show_when_locked,
            },
        );
        chapter_labels.insert(ch_id.clone(), ch_label.clone());
        graph.chapter_order.push((ch_id, ch_label));
    }

    for (idx, n) in cfg.nodes.iter().enumerate() {
        let id = n.id.trim().to_string();
        let chapter_id = n.chapter.trim().to_string();
        if id.is_empty() || chapter_id.is_empty() {
            continue;
        }
        if !chapter_labels.contains_key(&chapter_id) {
            let lbl = chapter_label_for_id(&chapter_id);
            chapter_labels.insert(chapter_id.clone(), lbl.clone());
            graph.chapter_order.push((chapter_id.clone(), lbl));
        }
        let chapter_label = chapter_labels
            .get(&chapter_id)
            .cloned()
            .unwrap_or_else(|| chapter_label_for_id(&chapter_id));
        let (kind, type_label) = match n.kind.trim().to_ascii_lowercase().as_str() {
            "chapter" => (FlowchartNodeKind::Chapter, "章节"),
            "option" => (FlowchartNodeKind::Option, "选项"),
            "merge" => (FlowchartNodeKind::Merge, "汇合"),
            "ending" => (FlowchartNodeKind::Ending, "结局"),
            _ => (FlowchartNodeKind::Branch, "分支"),
        };
        let target_label = n
            .target_label
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let unlock_on_labels: Vec<String> = n
            .unlock_on_labels
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !target_label.is_empty() {
            graph
                .label_to_chapter
                .entry(target_label.clone())
                .or_insert_with(|| chapter_id.clone());
            if let Some(&pc) = labels.get(&target_label) {
                graph.pc_to_node_id.entry(pc).or_insert_with(|| id.clone());
            }
        }
        for ul in &unlock_on_labels {
            graph
                .label_to_chapter
                .entry(ul.clone())
                .or_insert_with(|| chapter_id.clone());
            if let Some(&pc) = labels.get(ul) {
                graph.pc_to_node_id.entry(pc).or_insert_with(|| id.clone());
            }
        }
        let clickable = !inherits_unlock(kind) && !target_label.is_empty();
        let code = n
            .code
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let kicker = n
            .kicker
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let recap = n
            .recap
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let node_tag = n
            .node_tag
            .as_deref()
            .map(str::trim)
            .unwrap_or_default()
            .to_string();
        let preview_kind = n
            .preview_kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase);
        let preview_image = n
            .preview_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let preview_lines: Vec<String> = n
            .preview_lines
            .iter()
            .map(|s| s.trim_end().to_string())
            .collect();
        let preview_badge = n
            .preview_badge
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        graph.insert_node(FlowNode {
            id,
            kind,
            display_name: n.label.trim().to_string(),
            type_label: type_label.into(),
            chapter_id,
            chapter_label,
            target_label,
            unlock_on_labels,
            always_unlocked: n.always_unlocked,
            show_locked_placeholder: n.show_locked_placeholder,
            custom_x: n.x.filter(|v| v.is_finite()),
            custom_y: n.y.filter(|v| v.is_finite()),
            code,
            kicker,
            recap,
            node_tag,
            preview_kind,
            preview_image,
            preview_lines,
            preview_badge,
            script_index: idx,
            parent_ids: Vec::new(),
            child_ids: Vec::new(),
            clickable,
        });
    }

    for edge in &cfg.edges {
        let from = edge.from.trim();
        let to = edge.to.trim();
        if graph.nodes.contains_key(from) && graph.nodes.contains_key(to) {
            graph.link_edge(from, to);
        }
    }

    graph
}

pub(crate) struct FlowchartViewOutput {
    pub chapters: Vec<FlowchartChapterOption>,
    pub nodes: Vec<FlowchartNodeView>,
    pub edges: Vec<FlowchartEdgeView>,
    pub active_layout: String,
    pub active_macro_text: String,
    pub selected_node_id: Option<String>,
    pub selected_code: String,
    pub selected_state: String,
    pub selected_title: String,
    pub selected_recap: String,
    pub selected_can_jump: bool,
    pub unlocked_count: usize,
    pub total_count: usize,
    pub progress_unlocked_padded: String,
    pub progress_total_padded: String,
}

fn compute_unlocked_node_ids<'a>(
    graph: &'a FlowchartGraph,
    unlocked_nodes: &[String],
) -> HashSet<&'a str> {
    let mut dependents: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut unlocked_ids: HashSet<&str> = HashSet::new();
    let mut pending: VecDeque<&str> = VecDeque::new();

    for id in &graph.node_order {
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        if !inherits_unlock(node.kind) {
            if graph.is_node_unlocked(node, unlocked_nodes)
                && unlocked_ids.insert(node.id.as_str())
            {
                pending.push_back(node.id.as_str());
            }
        } else {
            for pid in &node.parent_ids {
                dependents
                    .entry(pid.as_str())
                    .or_default()
                    .push(node.id.as_str());
            }
        }
    }

    // 仅从已解锁的 Chapter / Branch / Ending 出发向 Option / Merge 传播解锁状态，环状结构不会自解锁
    while let Some(id) = pending.pop_front() {
        if let Some(children) = dependents.get(id) {
            for &cid in children {
                if unlocked_ids.insert(cid) {
                    pending.push_back(cid);
                }
            }
        }
    }
    unlocked_ids
}

/// 根据已解锁节点集合与当前选中章节，执行可见性传播、严格防剧透锁定占位与 BFS/自定义坐标布局。
pub(crate) fn build_flowchart_view(
    graph: &FlowchartGraph,
    selected_chapter: &str,
    unlocked_nodes: &[String],
    current_node_id: Option<&str>,
    selected_node_id: Option<&str>,
) -> FlowchartViewOutput {
    // 1. 判定真正已解锁节点（含 Option / Merge 沿父边继承解锁）
    let unlocked_ids = compute_unlocked_node_ids(graph, unlocked_nodes);

    // 统计全局主节点解锁进度（排除继承型 Option / Merge 辅助节点）
    let mut total_count = 0usize;
    let mut unlocked_count = 0usize;
    for id in &graph.node_order {
        if let Some(node) = graph.nodes.get(id) {
            if !inherits_unlock(node.kind) {
                total_count += 1;
                if unlocked_ids.contains(node.id.as_str()) {
                    unlocked_count += 1;
                }
            }
        }
    }
    let progress_unlocked_padded = format!("{:02}", unlocked_count);
    let progress_total_padded = format!("{:02}", total_count);

    // 2. 判定可见的未解锁防剧透占位节点：
    //    `show_locked_placeholder == true` 或（声明式配置下）存在任意已解锁上游父节点
    let mut visible_ids: HashSet<&str> = unlocked_ids.clone();
    for id in &graph.node_order {
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        if unlocked_ids.contains(node.id.as_str()) {
            continue;
        }
        let parent_unlocked = graph.is_declarative
            && node
                .parent_ids
                .iter()
                .any(|pid| unlocked_ids.contains(pid.as_str()));
        if node.show_locked_placeholder || parent_unlocked {
            visible_ids.insert(node.id.as_str());
        }
    }

    // 3. 组装章节列表：含已解锁章节、always_visible 章节以及 show_when_locked 锁定占位章
    let mut chapters: Vec<FlowchartChapterOption> = Vec::new();
    for (ch_id, ch_label) in &graph.chapter_order {
        let meta = graph.chapter_meta.get(ch_id);
        let has_unlocked = graph.node_order.iter().any(|nid| {
            graph
                .nodes
                .get(nid)
                .is_some_and(|n| n.chapter_id == *ch_id && unlocked_ids.contains(n.id.as_str()))
        });
        let unlocked_by_label = meta.is_some_and(|m| {
            m.unlock_on_labels
                .iter()
                .any(|l| unlocked_nodes.iter().any(|u| u == l))
        });
        let always_vis = if graph.is_declarative {
            graph.always_visible_chapters.contains(ch_id)
        } else {
            ch_id == "prologue"
        };
        let is_locked = if let Some(m) = meta {
            if m.locked {
                !(has_unlocked || unlocked_by_label)
            } else {
                !(has_unlocked || unlocked_by_label || always_vis)
            }
        } else {
            !(has_unlocked || always_vis)
        };
        let show_when_locked = meta.is_some_and(|m| m.show_when_locked);
        if !is_locked || show_when_locked {
            let index_padded = format!("{:02}", chapters.len() + 1);
            let display_label = if is_locked {
                meta.map(|m| m.locked_label.clone())
                    .unwrap_or_else(|| "？？".into())
            } else {
                ch_label.clone()
            };
            let layout = meta
                .map(|m| m.layout.clone())
                .unwrap_or_else(|| "graph".into());
            let macro_tag = if is_locked {
                String::new()
            } else {
                meta.map(|m| m.macro_tag.clone())
                    .unwrap_or_else(|| ch_id.clone())
            };
            let selected = !is_locked && ch_id == selected_chapter;
            chapters.push(FlowchartChapterOption {
                id: ch_id.clone(),
                label: display_label,
                layout,
                macro_tag,
                locked: is_locked,
                index_padded,
                selected,
            });
        }
    }
    if chapters.is_empty() {
        chapters.push(FlowchartChapterOption {
            id: "prologue".into(),
            label: "第0章".into(),
            layout: "graph".into(),
            macro_tag: "prologue".into(),
            locked: false,
            index_padded: "01".into(),
            selected: selected_chapter == "prologue",
        });
    }

    let active_chapter_opt = chapters
        .iter()
        .find(|c| c.id == selected_chapter && !c.locked);
    let active_layout = active_chapter_opt
        .map(|c| c.layout.clone())
        .or_else(|| {
            graph
                .chapter_meta
                .get(selected_chapter)
                .map(|m| m.layout.clone())
        })
        .unwrap_or_else(|| "graph".into());
    let active_macro_tag = active_chapter_opt
        .map(|c| c.macro_tag.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            graph
                .chapter_meta
                .get(selected_chapter)
                .map(|m| m.macro_tag.as_str())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(selected_chapter);
    let active_macro_text = format!("#[cfg(arc = \"{active_macro_tag}\")]");

    // 4. 过滤当前选中章节下的可见节点（已解锁 + 防剧透占位）
    let chapter_visible: HashMap<&str, &FlowNode> = graph
        .node_order
        .iter()
        .filter_map(|id| {
            let n = graph.nodes.get(id)?;
            if n.chapter_id == selected_chapter && visible_ids.contains(n.id.as_str()) {
                Some((n.id.as_str(), n))
            } else {
                None
            }
        })
        .collect();

    if chapter_visible.is_empty() {
        return FlowchartViewOutput {
            chapters,
            nodes: Vec::new(),
            edges: Vec::new(),
            active_layout,
            active_macro_text,
            selected_node_id: None,
            selected_code: "--".into(),
            selected_state: "LOCKED".into(),
            selected_title: LOCKED_FLOWCHART_PLACEHOLDER.into(),
            selected_recap: String::new(),
            selected_can_jump: false,
            unlocked_count,
            total_count,
            progress_unlocked_padded,
            progress_total_padded,
        };
    }

    // 5. BFS 最短深度遍历（若声明式节点显式提供了 x/y，优先使用显式坐标）
    let mut depth_buckets: BTreeMap<usize, Vec<&FlowNode>> = BTreeMap::new();
    let mut visited: HashSet<&str> = HashSet::new();
    let mut bfs: VecDeque<(&FlowNode, usize)> = VecDeque::new();

    for id in &graph.node_order {
        if let Some(&node) = chapter_visible.get(id.as_str()) {
            let is_root = node.kind == FlowchartNodeKind::Chapter
                || !node
                    .parent_ids
                    .iter()
                    .any(|p| chapter_visible.contains_key(p.as_str()));
            if is_root && visited.insert(node.id.as_str()) {
                bfs.push_back((node, 0));
            }
        }
    }

    while let Some((node, depth)) = bfs.pop_front() {
        depth_buckets.entry(depth).or_default().push(node);
        for cid in &node.child_ids {
            if let Some(&child) = chapter_visible.get(cid.as_str()) {
                if visited.insert(child.id.as_str()) {
                    bfs.push_back((child, depth + 1));
                }
            }
        }
    }

    // 兜底：若存在环状孤立可见节点未被 BFS 触达，补充到最深层之后
    let fallback_depth = depth_buckets.keys().last().map(|d| d + 1).unwrap_or(0);
    for id in &graph.node_order {
        if let Some(&node) = chapter_visible.get(id.as_str()) {
            if visited.insert(node.id.as_str()) {
                depth_buckets.entry(fallback_depth).or_default().push(node);
            }
        }
    }

    let mut nodes: Vec<FlowchartNodeView> = Vec::with_capacity(visited.len());
    let mut laid_out_ids: HashSet<String> = HashSet::with_capacity(visited.len());

    for (depth, bucket) in depth_buckets {
        let count = bucket.len();
        let start_y = -((count.saturating_sub(1)) as f32) * (SIBLING_Y_STEP * 0.5);
        for (i, node) in bucket.into_iter().enumerate() {
            let small = inherits_unlock(node.kind);
            let (w, h) = if small {
                (SMALL_NODE_W, SMALL_NODE_H)
            } else {
                (LARGE_NODE_W, LARGE_NODE_H)
            };
            let bfs_x = depth as f32 * LAYER_X_STEP;
            let bfs_y = start_y
                + i as f32 * SIBLING_Y_STEP
                + if small {
                    (LARGE_NODE_H - SMALL_NODE_H) * 0.5
                } else {
                    0.0
                };
            let x = node.custom_x.unwrap_or(bfs_x);
            let y = node.custom_y.unwrap_or(bfs_y);
            let is_unlocked = unlocked_ids.contains(node.id.as_str());
            laid_out_ids.insert(node.id.clone());
            if is_unlocked {
                nodes.push(FlowchartNodeView {
                    id: node.id.clone(),
                    kind: node.kind,
                    display_name: node.display_name.clone(),
                    type_label: node.type_label.clone(),
                    chapter_id: node.chapter_id.clone(),
                    target_label: node.target_label.clone(),
                    x,
                    y,
                    w,
                    h,
                    unlocked: true,
                    is_current: current_node_id == Some(node.id.as_str()),
                    clickable: node.clickable,
                    code: node.code.clone(),
                    kicker: node.kicker.clone(),
                    recap: node.recap.clone(),
                    node_tag: node.node_tag.clone(),
                    preview_kind: node.preview_kind.clone(),
                    preview_image: node.preview_image.clone(),
                    preview_lines: node.preview_lines.clone(),
                    preview_badge: node.preview_badge.clone(),
                    is_selected: false,
                });
            } else {
                // 严格零剧透保证：未解锁节点绝不下发真实标题/target/recap/preview_* 内容
                nodes.push(FlowchartNodeView {
                    id: node.id.clone(),
                    kind: node.kind,
                    display_name: LOCKED_FLOWCHART_PLACEHOLDER.to_string(),
                    type_label: String::new(),
                    chapter_id: node.chapter_id.clone(),
                    target_label: String::new(),
                    x,
                    y,
                    w,
                    h,
                    unlocked: false,
                    is_current: false,
                    clickable: false,
                    code: node.code.clone(),
                    kicker: String::new(),
                    recap: String::new(),
                    node_tag: String::new(),
                    preview_kind: None,
                    preview_image: None,
                    preview_lines: Vec::new(),
                    preview_badge: None,
                    is_selected: false,
                });
            }
        }
    }

    // 6. 解析当前选中节点（优先显式选中 -> 当前所在节点 -> 本章最新到达已解锁节点）
    let resolved_selected_idx = selected_node_id
        .and_then(|sid| nodes.iter().position(|n| n.id == sid && n.unlocked))
        .or_else(|| {
            current_node_id.and_then(|cid| nodes.iter().position(|n| n.id == cid && n.unlocked))
        })
        .or_else(|| nodes.iter().rposition(|n| n.unlocked));

    let (
        resolved_selected_id,
        selected_code,
        selected_state,
        selected_title,
        selected_recap,
        selected_can_jump,
    ) = if let Some(sidx) = resolved_selected_idx {
        nodes[sidx].is_selected = true;
        let sel = &nodes[sidx];
        let code = if !sel.code.is_empty() {
            sel.code.clone()
        } else {
            format!("{:02}", sidx + 1)
        };
        let state_str = if sel.is_current {
            "CURRENT".to_string()
        } else {
            "PASSED".to_string()
        };
        (
            Some(sel.id.clone()),
            code,
            state_str,
            sel.display_name.clone(),
            sel.recap.clone(),
            sel.unlocked && sel.clickable,
        )
    } else {
        (
            None,
            "--".into(),
            "LOCKED".into(),
            LOCKED_FLOWCHART_PLACEHOLDER.into(),
            String::new(),
            false,
        )
    };

    let mut edges: Vec<FlowchartEdgeView> = Vec::new();
    let mut seen_edges: HashSet<(String, String)> = HashSet::new();
    for node_view in &nodes {
        if let Some(node) = graph.nodes.get(&node_view.id) {
            for cid in &node.child_ids {
                if laid_out_ids.contains(cid) && seen_edges.insert((node.id.clone(), cid.clone())) {
                    edges.push(FlowchartEdgeView {
                        from_id: node.id.clone(),
                        to_id: cid.clone(),
                    });
                }
            }
        }
    }

    FlowchartViewOutput {
        chapters,
        nodes,
        edges,
        active_layout,
        active_macro_text,
        selected_node_id: resolved_selected_id,
        selected_code,
        selected_state,
        selected_title,
        selected_recap,
        selected_can_jump,
        unlocked_count,
        total_count,
        progress_unlocked_padded,
        progress_total_padded,
    }
}
