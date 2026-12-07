//! SakiEngine2 统一剧本编译器前端：原生双支持 Ren'Py `.rpy` 与 SakiEngine `.sks`，
//! 编译至统一 AST / 预编译字节码（`scripts.sakibc`），含安全表达式求值、行内多语言与富文本解析。

pub mod ast;
pub mod bytecode;
pub mod config_edit;
pub mod convert;
pub mod discovery;
pub mod expr;
pub mod locale;
pub mod parser;
pub mod sks;

pub use ast::{
    AtlStmt, BinOp, DollarStmt, Expr, ImageSpec, LayeredAttribute, LayeredGroup, LayeredImageDecl,
    MenuItem, Node, RecognizedConfigStmt, ScreenDecl, ScriptFile, SksAnimKeyframe,
    SksAnimationDecl, SksCharacterDecl, SksPoseDecl, SksSayStmt, SourceSpan, Stmt, UnaryOp,
    WebTextAction,
};
pub use bytecode::{
    BytecodeError, BytecodeOptions, BytecodeStats, COMPILED_SCRIPTS_ASSET_PATH, SAKIBC_MAGIC,
    SAKIBC_VERSION, decode_script_bundle, encode_script_bundle,
};
pub use config_edit::{
    SKS_ANIM_WARPERS, SKS_POSE_ANCHORS, delete_animation_in_sks_text, delete_pose_in_sks_text,
    format_sks_animation_block, format_sks_float, format_sks_pose_line, format_sks_signed_delta,
    upsert_animation_in_sks_text, upsert_pose_in_sks_text, validate_sks_config_id,
};
pub use convert::{
    ConvertDiagnostic, ConvertError, ConvertOptions, ConvertOutput, ConvertSeverity, ConvertTarget,
    convert_project_dir, convert_project_dir_to_memory, convert_script_text,
};
pub use discovery::{
    ScriptFormatFilter, discover_script_files, discover_script_rel_paths,
    filter_discoverable_script_paths, is_discoverable_script_path_in_root,
    is_discoverable_script_rel_path, is_ignored_script_dir_name, is_standard_gamescript_dir,
};
pub use expr::{EvalContext, ExprError, MapEvalContext, Value, eval_expr, parse_dollar, parse_expr};
pub use locale::{
    DEFAULT_SCRIPT_LANGUAGE, RichTextSegment, bcp47_locale_for_lang, clean_rich_text,
    normalize_language_tag, normalize_rich_closing_tags, parse_rich_text_segments,
    resolve_localized_text,
};
pub use parser::{ParseError, parse_rpy_file};
pub use sks::{
    CharacterExpressionLayer, CharacterExpressionLayers, SksFileKind, detect_sks_file_kind,
    parse_sks_file, strip_line_comment_outside_quotes,
};

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 引擎支持的剧本源码格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScriptFormat {
    Rpy,
    Sks,
}

/// 根据文件路径后缀识别脚本格式（不区分大小写）。
pub fn detect_script_format(path: &str) -> Option<ScriptFormat> {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".sks") {
        Some(ScriptFormat::Sks)
    } else if lower.ends_with(".rpy") {
        Some(ScriptFormat::Rpy)
    } else {
        None
    }
}

/// 判断逻辑路径是否为受支持的剧本文件（`.rpy` 或 `.sks`）。
pub fn is_script_path(path: &str) -> bool {
    detect_script_format(path).is_some()
}

/// 统一剧本解析入口：自动根据文件后缀分派给 `.sks` 或 `.rpy` 解析器。
pub fn parse_script_file(path: &str, src: &str) -> Result<ScriptFile, ParseError> {
    match detect_script_format(path) {
        Some(ScriptFormat::Sks) => parse_sks_file(path, src),
        _ => parse_rpy_file(path, src),
    }
}

/// 已编译并索引的项目剧本集合（同时容纳 `.rpy` 与 `.sks` 声明，供 `saki_vm` 直接执行与热重载）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompiledScript {
    pub files: Vec<ScriptFile>,
    /// 所有可跳转的 `label` -> 对应语句列表
    pub labels: BTreeMap<String, Vec<Node>>,
    /// 全局 `define` 声明（按优先级排序）
    pub defines: Vec<(i32, String, ast::Expr)>,
    /// 全局 `default` 声明
    pub defaults: Vec<(String, ast::Expr)>,
    /// `image` 定义（名称空格拼接 -> (expr, atl)）
    pub images: BTreeMap<String, (Option<ast::Expr>, Vec<ast::AtlStmt>)>,
    /// `transform` 定义
    pub transforms: BTreeMap<String, (Vec<String>, Vec<ast::AtlStmt>)>,
    /// `layeredimage` 定义
    pub layered_images: BTreeMap<String, LayeredImageDecl>,
    /// 空壳 `screen` 声明
    pub screens: BTreeMap<String, ScreenDecl>,
    /// 从 `init python` 块静态识别的配置项（如 `config.tag_transform`、`mouse_parallax_tag_depths`）
    pub recognized_configs: Vec<RecognizedConfigStmt>,
    /// SKS `configs/characters.sks` 角色声明
    pub sks_characters: BTreeMap<String, SksCharacterDecl>,
    /// SKS `configs/poses.sks` 姿势/站位声明
    pub sks_poses: BTreeMap<String, SksPoseDecl>,
    /// SKS `configs/animation.sks` 关键帧动画声明
    pub sks_animations: BTreeMap<String, SksAnimationDecl>,
    /// SKS `configs/configs.sks` 全局配置键值
    pub sks_configs: BTreeMap<String, String>,
    /// 内容寻址节点 ID -> (label_name, 扁平索引路径)
    pub node_index: BTreeMap<String, (String, Vec<usize>)>,
}

impl CompiledScript {
    pub fn compile_sources(sources: &[(&str, &str)]) -> Result<Self, ParseError> {
        let mut script = Self::default();
        for (path, src) in sources {
            let file = parse_script_file(path, src)?;
            script.ingest_file(file);
        }
        script.defines.sort_by_key(|(prio, _, _)| *prio);
        script.rebuild_node_index();
        Ok(script)
    }

    fn ingest_file(&mut self, file: ScriptFile) {
        for node in &file.statements {
            self.ingest_top_node(node);
        }
        self.files.push(file);
    }

    fn ingest_top_node(&mut self, node: &Node) {
        match &node.stmt {
            Stmt::Label { name, body } => {
                self.labels.insert(name.clone(), body.clone());
                // 也收集嵌套在 label 内的顶层子 label（如果存在）
                for child in body {
                    if let Stmt::Label {
                        name: sub,
                        body: sub_body,
                    } = &child.stmt
                    {
                        self.labels.insert(sub.clone(), sub_body.clone());
                    }
                }
            }
            Stmt::Define {
                priority,
                target,
                value,
            } => {
                self.defines
                    .push((*priority, target.clone(), value.clone()));
            }
            Stmt::Default { target, value } => {
                self.defaults.push((target.clone(), value.clone()));
            }
            Stmt::ImageDef { name, value, atl } => {
                self.images
                    .insert(name.join(" "), (value.clone(), atl.clone()));
            }
            Stmt::TransformDef { name, params, atl } => {
                self.transforms
                    .insert(name.clone(), (params.clone(), atl.clone()));
            }
            Stmt::LayeredImageDef(decl) => {
                self.layered_images.insert(decl.name.clone(), decl.clone());
            }
            Stmt::ScreenDecl(decl) => {
                self.screens.insert(decl.name.clone(), decl.clone());
            }
            Stmt::PythonBlock { recognized, .. } => {
                self.recognized_configs.extend(recognized.iter().cloned());
            }
            Stmt::SksCharacterDecl(c) => {
                self.sks_characters.insert(c.id.clone(), c.clone());
            }
            Stmt::SksPoseDecl(p) => {
                self.sks_poses.insert(p.id.clone(), p.clone());
            }
            Stmt::SksAnimationDecl(a) => {
                self.sks_animations.insert(a.name.clone(), a.clone());
            }
            Stmt::SksConfigEntry { key, value } => {
                self.sks_configs.insert(key.clone(), value.clone());
            }
            _ => {}
        }
    }

    fn rebuild_node_index(&mut self) {
        self.node_index.clear();
        let labels: Vec<(String, Vec<Node>)> = self
            .labels
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (label_name, body) in labels {
            let mut path = Vec::new();
            self.index_nodes(&label_name, &body, &mut path);
        }
    }

    fn index_nodes(&mut self, label: &str, nodes: &[Node], path: &mut Vec<usize>) {
        for (idx, node) in nodes.iter().enumerate() {
            path.push(idx);
            self.node_index
                .insert(node.id.clone(), (label.to_string(), path.clone()));
            match &node.stmt {
                Stmt::If { branches } => {
                    for (bi, (_, b)) in branches.iter().enumerate() {
                        path.push(bi);
                        self.index_nodes(label, b, path);
                        path.pop();
                    }
                }
                Stmt::While { body, .. } => {
                    self.index_nodes(label, body, path);
                }
                Stmt::Menu { items, .. } => {
                    for (mi, item) in items.iter().enumerate() {
                        path.push(mi);
                        self.index_nodes(label, &item.body, path);
                        path.pop();
                    }
                }
                _ => {}
            }
            path.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn collect_ext_files(dir: &Path, ext: &str, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    collect_ext_files(&p, ext, out);
                } else if p
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(ext))
                {
                    out.push(p);
                }
            }
        }
    }

    #[test]
    fn mixed_rpy_and_sks_compile_and_bytecode_roundtrip() {
        let rpy_src = r#"
define hero = Character("主角")
label rpy_intro:
    hero "从 RPY 启动"
    jump sks_scene
"#;
        let sks_chars = r#"
//chara//
yk : "/zhs 雪/ /en Yuki/" : yuki at pose
"#;
        let sks_poses = r#"
//pos//
pose: scale=1.5 xcenter=0.5 ycenter=0.8 anchor=center
"#;
        let sks_anims = r#"
//animation//
jump
ease 0.2 ycenter-0.05
ease 0.2 ycenter+0
"#;
        let sks_story = r#"
//label//
label sks_scene
scene bg school with diss
yk pose2 happy mask an jump repeat 2 "/zhs 你好[w=0.5][size=1.2]世界[／size]/ /en Hello World/"
x [wakuwaku2,0.5,think] an jump "我去。"
cg cg1 happy with fade
shake duration 0.6 intensity 10 target background
anime flash loop keep
movie op.mp4
fx dreamy intensity:0.6 animation:pulse
achievement unlock ACH_TEST
bool flag_a true
yk "条件句" if flag_a true
jump end_branch if flag_a true
menu
"/zhs 选项A/ /en Option A/" rpy_intro
endmenu
label end_branch
nvlm
"电影旁白"
endnvlm
return
"#;

        let compiled = CompiledScript::compile_sources(&[
            ("codes/intro.rpy", rpy_src),
            ("GameScript/configs/characters.sks", sks_chars),
            ("GameScript/configs/poses.sks", sks_poses),
            ("GameScript/configs/animation.sks", sks_anims),
            ("GameScript/labels/start.sks", sks_story),
        ])
        .expect("RPY + SKS 混合编译应通过");

        assert!(compiled.labels.contains_key("rpy_intro"));
        assert!(compiled.labels.contains_key("sks_scene"));
        assert!(compiled.labels.contains_key("end_branch"));
        assert_eq!(compiled.sks_characters["yk"].resource_id, "yuki");
        assert!((compiled.sks_poses["pose"].scale - 1.5).abs() < 1e-6);
        assert_eq!(compiled.sks_animations["jump"].keyframes.len(), 2);

        // 验证预编译字节码 round-trip 100% 无损
        let (bytes, stats) = encode_script_bundle(
            &compiled.files,
            &BytecodeOptions {
                strip_source: false,
                compress: true,
                obfuscate: true,
            },
        )
        .expect("encode scripts.sakibc");
        assert_eq!(stats.file_count, 5);
        let decoded = decode_script_bundle(&bytes).expect("decode scripts.sakibc");
        assert_eq!(decoded, compiled.files);
    }

    #[test]
    fn parse_all_real_sks_project_files() {
        let Ok(project_root) = std::env::var("SAKI_TEST_SKS_PROJECT") else {
            return;
        };
        let root = Path::new(&project_root).join("GameScript");
        if !root.is_dir() {
            return;
        }
        let files = discover_script_files(&root, ScriptFormatFilter::SksOnly);
        assert!(!files.is_empty(), "expected .sks files in {}", root.display());

        let loaded: Vec<(String, String)> = files
            .iter()
            .map(|p| {
                (
                    p.strip_prefix(root.parent().unwrap())
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read_to_string(p).unwrap(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = loaded
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect();
        let compiled = CompiledScript::compile_sources(&refs)
            .unwrap_or_else(|e| panic!("解析 {} 失败: {e}", root.display()));
        assert!(compiled.labels.contains_key("start"), "应含 start label");
        assert!(!compiled.sks_characters.is_empty());
        assert!(!compiled.sks_poses.is_empty());
        assert!(!compiled.sks_animations.is_empty());

        // 字节码全量编解码 round-trip 验证
        let (bc, stats) = encode_script_bundle(&compiled.files, &BytecodeOptions::default())
            .expect("encode real SKS bundle");
        let dec = decode_script_bundle(&bc).expect("decode real SKS bundle");
        assert_eq!(dec.len(), compiled.files.len());
        eprintln!(
            "[saki_script] {}: {} files, {} labels, {} chars, {} poses, {} anims, sakibc={} KB",
            root.display(),
            compiled.files.len(),
            compiled.labels.len(),
            compiled.sks_characters.len(),
            compiled.sks_poses.len(),
            compiled.sks_animations.len(),
            stats.encoded_bytes / 1024
        );
    }

    #[test]
    fn parse_all_real_rpy_project_files() {
        let Ok(project_root) = std::env::var("SAKI_TEST_RPY_PROJECT") else {
            return;
        };
        let root = Path::new(&project_root).join("game/codes");
        if !root.is_dir() {
            return;
        }
        let mut files = Vec::new();
        collect_ext_files(&root, "rpy", &mut files);
        files.sort();
        assert!(!files.is_empty(), "expected .rpy files in {}", root.display());

        let loaded: Vec<(String, String)> = files
            .iter()
            .map(|p| {
                (
                    p.strip_prefix(root.parent().unwrap())
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                    std::fs::read_to_string(p).unwrap(),
                )
            })
            .collect();
        let refs: Vec<(&str, &str)> = loaded
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect();

        let compiled = CompiledScript::compile_sources(&refs)
            .expect("真实 .rpy 工程应零错误解析");
        assert!(compiled.labels.contains_key("start"));
        assert!(!compiled.node_index.is_empty());
    }
}
