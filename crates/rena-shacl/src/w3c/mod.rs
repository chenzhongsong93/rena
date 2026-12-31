//! W3C data-shapes 套件 runner 基座（批 F T5；沿用批 D T9/批 E T5 治理模式）。
//!
//! 职责：manifest 解析（mf:include 递归 + sht:Validate 条目展开，dogfooding 自家 TurtleParser）、
//! 期望报告解析（mf:result bnode → conforms + 结果条目字段）、报告比对（ADR-F3 口径）、
//! 豁免台账（三列 + `[[类别:xxx]]` 单类别标记，镜像 CI门禁规则.md §5）、门禁报告刷新。
//! rena-shacl 内自建（红线：不依赖 rena-sparql；ADR-F2）。
//!
//! 批 R T1（ADR-R1）扩展：条目类型分派——sht:EvalNodeExpr（shacl12 node-expr 子套件，
//! node expression 求值比对语义，装载面 + rdf:List 期望展开；求值器 T3 落地 = ADR-R2
//! shnex 25 函族）+ sht:Infer（SHACL Rules 推理，sparql/rules/ 17 条——批次 S 范围
//! 装载计数留档不进分母）。
//! 1.1 套件全 sht:Validate，既有路径零变化。

use crate::engine::{CoreValidator, ShaclValidator};
use crate::report::{ValidationReport, ValidationResult};
use crate::shape::property_shape::{parse_path, path_canonical};
use crate::shape::{objects, sh, term_key, walk_list, ShapesGraph, RDF};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// W3C test-manifest 词汇
pub const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
/// SHACL 测试词汇（sht:Validate / sht:dataGraph / sht:shapesGraph）
pub const SHT: &str = "http://www.w3.org/ns/shacl-test#";

/// 设计裁剪单类别清单（镜像 docs/rules/CI门禁规则.md §5 SHACL Core 子表——
/// 两处必须同步，conf_shacl_design_cut_categories_synced_with_ci_rule 机器锁定）。
/// 当前两类别均为预防性注册（零成员预期，批 E「图存在性语义 v1 偏差」先例）：
/// sparql/ 子树按 Skipped 裁剪不走豁免通道。
pub const DESIGN_CUT_CATEGORIES: &[&str] = &["SHACL-SPARQL 约束 v2", "SHACL-AF 特性 v2"];

/// 期望报告结果条目（mf:result 内 sh:result bnode；未出现字段 = 不约束，ADR-F3）
#[derive(Debug, Clone)]
pub struct ExpectedResult {
    pub focus_node: Option<Term>,
    /// canonical 串（IRI → `<iri>`；列表/结构 → path_canonical 同口径）
    pub result_path: Option<String>,
    pub value: Option<Term>,
    pub severity: Option<Term>,
    pub source_shape: Option<Term>,
    pub component: Option<NamedNode>,
    /// SHACL 1.2（批 R T5，ADR-R6）：sh:sourceConstraint（约束位表达式组件的约束项）
    pub source_constraint: Option<Term>,
    /// SHACL 1.2（批 R T5，ADR-R6）：sh:detail 嵌套期望结果（memberShape/
    /// uniqueMembers 期望报告的递归形态）
    pub detail: Vec<ExpectedResult>,
    pub messages: Vec<Literal>,
}

/// 期望验证报告（mf:result bnode）
#[derive(Debug, Clone)]
pub struct ExpectedReport {
    pub conforms: bool,
    pub results: Vec<ExpectedResult>,
    /// SHACL 1.2（批 R T5，ADR-R7）：报告级 sh:conformanceDisallows 覆写集——
    /// 非空时有效 conforms = !actual.results.any(severity ∈ disallows)，再与期望
    /// 比对（引擎报告 conforms 字段本身保持默认集口径，比对侧覆写）
    pub conformance_disallows: Vec<Term>,
}

/// 套件条目（sht:Validate / sht:EvalNodeExpr）
#[derive(Debug, Clone)]
pub struct TestEntry {
    /// 全局唯一 id："{suite}#{subject}"（suite=相对 tests 根目录，如 core/property）
    pub id: String,
    pub suite: String,
    /// Some = 范围外裁剪（原因写入报告；不进通过率分母）
    pub skipped: Option<&'static str>,
    /// mf:result sht:Failure 形态（批 N T4）：期望引擎级失败（SPARQL lint 拒绝等——
    /// unsupported-sparql-001~006 + pre-binding-006 七条）
    pub expect_failure: bool,
    /// 数据图文件绝对路径（sht:dataGraph；`<>` 解析为条目文件自身）
    pub data_graph: String,
    /// shapes 图文件绝对路径（sht:shapesGraph）
    pub shapes_graph: String,
    /// 条目所属 manifest 文件绝对路径（mf:result 空白节点子图同构比对来源）
    pub manifest_file: String,
    pub expected: ExpectedReport,
    /// 条目类型（批 R T1 / ADR-R1）：1.1 套件全 Validate；shacl12 增 EvalNodeExpr
    /// （sht:nodeExpr 求值比对语义，与 sht:Validate 报告比对不同构——新条目臂）
    pub kind: EntryKind,
    /// EvalNodeExpr 载荷（kind=EvalNodeExpr 时 Some；Validate 恒 None）
    pub node_expr: Option<NodeExprCase>,
    /// Infer 载荷（kind=Infer 时 Some；其余恒 None）
    pub infer: Option<InferCase>,
}

/// 条目类型（批 R T1 / ADR-R1；批 S T5 增 Infer 臂 / ADR-S5）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryKind {
    /// sht:Validate：数据图×shapes 图校验 → 报告比对（1.1 同构）
    Validate,
    /// sht:EvalNodeExpr：node expression 求值 → mf:result 节点列表比对
    EvalNodeExpr,
    /// sht:Infer：SHACL Rules 推理（批 S T5）——sh:SPARQLRule 执行 → 派生集
    /// 与 mf:result 期望三元组列表/外部图比对（bnode 同态回溯，批 Q1b 机制复用）
    Infer,
}

/// sht:EvalNodeExpr 条目载荷（批 R T1 装载面；求值器 T3 落地）
#[derive(Debug, Clone)]
pub struct NodeExprCase {
    /// sht:nodeExpr 表达式项：常量（IRI/字面量/三元组项/rdf:nil）| 参数化 bnode |
    /// rdf:List 头（列表表达式 = 成员逐求值拼接）——求值器按形态分发（ADR-R2）
    pub expr: Term,
    /// sht:focusNode（可选求值起点；flatMap 内层逐元素覆写）
    pub focus: Option<Term>,
    /// sht:ignoreOrder true：序不敏感，但基数（含重复）须一致
    pub ignore_order: bool,
    /// sht:scope-* 动态谓语 →（变量名, 绑定值）——shnex:var 可读回
    pub scope: Vec<(String, Term)>,
    /// mf:result rdf:List 展开的期望节点表（默认序敏精确匹配）
    pub expected_nodes: Vec<Term>,
}

/// sht:Infer 条目载荷（批 S T5，ADR-S5）：期望面 = 三元组三形内联列表
/// （`( s p o )` rdf:List 成员）或外部 Turtle 结果图文件路径（layers-example 形态）
#[derive(Debug, Clone)]
pub struct InferCase {
    /// 期望三元组（内联列表形态；s/p/o 可为 BlankNode——同态比对消费）
    pub expected_triples: Vec<(Term, Term, Term)>,
    /// 外部结果图（相对条目文件解析后的绝对路径；与 expected_triples 互斥）
    pub expected_graph: Option<String>,
}

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn as_iri(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        _ => None,
    }
}

fn parse_file(path: &Path) -> Result<Vec<Quad>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读文件失败 {}: {e}", path.display()))?;
    // 批 R T1：TurtleStarParser = TurtleDoc 状态机 star=true（严格超集——仅增
    // `<< >>`/`{| |}` 分支）；shacl12 语料含注解/triple term 词法，1.1 语料同为
    // 1.2 合法子集零影响（装载器非负语法 oracle——负语法面归 rena-rdf 套件）
    let mut quads = TurtleStarParser
        .parse(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Turtle 解析失败 {}: {e}", path.display()))?;
    strip_bnode_session(&mut quads);
    Ok(quads)
}

/// 批 T T10（ADR-T5 联动修复）：runner 装载口径复位。W3C 套件跨文件 bnode
/// 标签对齐约定（期望报告/数据图/shapes 图以同裸标签互指，如 `_:b3`）在批 T
/// 会话域化（`_:b{session}-{local}`，Debt #65）下失配——manifest/数据/shapes
/// 各自独立解析会话 → 标签空间不相交 → 比对全灭（批 T 门禁轮 145 条假红实证，
/// conf_shacl12_004 raw 55.4%）。一次解析会话内前缀均匀（所有 bnode 经
/// scope_bnode_label 单点产出），剥前缀是文件内双射、引用一致性不变——恢复
/// runner 既有跨文件裸标签等比对语义。仅作用于本 runner 装载面；生产装载面
/// （每文档独立会话域化，跨文档不相交 = 正确 RDF 语义）保持不动。
fn strip_bnode_session(quads: &mut [Quad]) {
    let mut prefix: Option<String> = None;
    for q in quads.iter() {
        for t in [&q.s, &q.o] {
            if let Some(p) = sniff_bnode_session_prefix(t) {
                prefix = Some(p);
                break;
            }
        }
        if prefix.is_some() {
            break;
        }
    }
    let Some(prefix) = prefix else { return };
    for q in quads.iter_mut() {
        strip_bnode_term(&mut q.s, &prefix);
        strip_bnode_term(&mut q.o, &prefix);
    }
}

/// 嗅探会话前缀：`_:b{digits}-`（scope_bnode_label 产出形态单点）。
fn sniff_bnode_session_prefix(t: &Term) -> Option<String> {
    match t {
        Term::BlankNode(l) => {
            let rest = l.strip_prefix("_:b")?;
            let digits: usize = rest.chars().take_while(|c| c.is_ascii_digit()).count();
            if digits > 0 && rest[digits..].starts_with('-') {
                Some(format!("_:b{}-", &rest[..digits]))
            } else {
                None
            }
        }
        Term::Triple(tt) => {
            sniff_bnode_session_prefix(&tt.s).or_else(|| sniff_bnode_session_prefix(&tt.o))
        }
        _ => None,
    }
}

fn strip_bnode_term(t: &mut Term, prefix: &str) {
    match t {
        Term::BlankNode(l) => {
            if let Some(stripped) = l.strip_prefix(prefix) {
                *l = format!("_:{stripped}");
            }
        }
        Term::Triple(tt) => {
            let mut inner = (**tt).clone();
            strip_bnode_term(&mut inner.s, prefix);
            strip_bnode_term(&mut inner.o, prefix);
            *tt = std::sync::Arc::new(inner);
        }
        _ => {}
    }
}

fn group_by_subject(quads: &[Quad]) -> HashMap<String, Vec<Quad>> {
    let mut m: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        m.entry(term_key(&q.s)).or_default().push(q.clone());
    }
    m
}

/// 以 tests/manifest.ttl 为根递归 mf:include 展开全部条目（ADR-F2 实测取证 1）
pub fn load_manifest(root: &Path) -> Result<Vec<TestEntry>, String> {
    let mut out = Vec::new();
    walk_includes(&root.join("manifest.ttl"), root, &mut out)?;
    Ok(out)
}

fn walk_includes(manifest: &Path, root: &Path, out: &mut Vec<TestEntry>) -> Result<(), String> {
    let quads = parse_file(manifest)?;
    let includes: Vec<String> = quads
        .iter()
        .filter(|q| q.p.0 == format!("{MF}include"))
        .filter_map(|q| as_iri(&q.o))
        .collect();
    if includes.is_empty() {
        // 叶子 = 测试文件（条目自含于文件内，ADR-F2 取证 2）
        return collect_entries(manifest, root, &quads, out);
    }
    let dir = manifest.parent().ok_or("manifest 无父目录")?;
    for inc in includes {
        walk_includes(&dir.join(&inc), root, out)?;
    }
    Ok(())
}

fn collect_entries(
    file: &Path,
    root: &Path,
    quads: &[Quad],
    out: &mut Vec<TestEntry>,
) -> Result<(), String> {
    let by_subject = group_by_subject(quads);
    let ty = nn(&format!("{RDF}type"));
    let validate_type = Term::NamedNode(nn(&format!("{SHT}Validate")));
    let eval_node_expr_type = Term::NamedNode(nn(&format!("{SHT}EvalNodeExpr")));
    let infer_type = Term::NamedNode(nn(&format!("{SHT}Infer")));
    let suite = file
        .parent()
        .and_then(|p| p.strip_prefix(root).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    for (subj_key, sq) in &by_subject {
        // 批 R T1（ADR-R1）：按条目类型分派——Validate（1.1 同构）/ EvalNodeExpr
        // （求值比对新臂）/ Infer（批 S T5 转计分，ADR-S5）；其余类型跳过
        if sq.iter().any(|q| q.p == ty && q.o == infer_type) {
            let subject_label = match &sq[0].s {
                Term::NamedNode(n) => n.0.clone(),
                other => term_key(other),
            };
            let action = objects(sq, &nn(&format!("{MF}action")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 mf:action"))?;
            let action_qs = by_subject
                .get(&term_key(&action))
                .cloned()
                .unwrap_or_default();
            let data_graph = objects(&action_qs, &nn(&format!("{SHT}dataGraph")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 sht:dataGraph"))
                .and_then(|t| resolve_graph_ref(&t, file))?;
            let shapes_graph = objects(&action_qs, &nn(&format!("{SHT}shapesGraph")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 sht:shapesGraph"))
                .and_then(|t| resolve_graph_ref(&t, file))?;
            // mf:result 三形态：sht:Failure / 内联三元组列表 / 外部结果图 IRI
            let result_head = objects(sq, &nn(&format!("{MF}result")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 mf:result"))?;
            let failure_marker = Term::NamedNode(nn(&format!("{SHT}Failure")));
            let expect_failure = result_head == failure_marker;
            let infer = if expect_failure {
                InferCase {
                    expected_triples: vec![],
                    expected_graph: None,
                }
            } else {
                match &result_head {
                    // 内联：rdf:List 成员各为 `( s p o )` 三形列表
                    t @ (Term::BlankNode(_) | Term::NamedNode(_))
                        if t == &Term::NamedNode(nn(&format!("{RDF}nil")))
                            || by_subject.contains_key(&term_key(t)) =>
                    {
                        let mut triples = Vec::new();
                        if *t != Term::NamedNode(nn(&format!("{RDF}nil"))) {
                            for member in walk_list(&by_subject, t).map_err(|e| e.to_string())? {
                                let row =
                                    walk_list(&by_subject, &member).map_err(|e| e.to_string())?;
                                if row.len() != 3 {
                                    return Err(format!(
                                        "{subj_key} 期望三元组行非三形（实得 {}）",
                                        row.len()
                                    ));
                                }
                                triples.push((row[0].clone(), row[1].clone(), row[2].clone()));
                            }
                        }
                        InferCase {
                            expected_triples: triples,
                            expected_graph: None,
                        }
                    }
                    Term::NamedNode(n) => InferCase {
                        expected_triples: vec![],
                        expected_graph: Some(resolve_graph_ref(&Term::NamedNode(n.clone()), file)?),
                    },
                    other => return Err(format!("{subj_key} mf:result 形态异常: {:?}", other)),
                }
            };
            let entry_file = file.to_string_lossy().into_owned();
            out.push(TestEntry {
                id: format!("{suite}#{subject_label}"),
                suite: suite.clone(),
                skipped: None,
                expect_failure,
                data_graph,
                shapes_graph,
                manifest_file: entry_file,
                expected: ExpectedReport {
                    conforms: true,
                    results: vec![],
                    conformance_disallows: vec![],
                },
                kind: EntryKind::Infer,
                node_expr: None,
                infer: Some(infer),
            });
            continue;
        }
        let is_eval_node_expr = sq.iter().any(|q| q.p == ty && q.o == eval_node_expr_type);
        if !is_eval_node_expr && !sq.iter().any(|q| q.p == ty && q.o == validate_type) {
            continue;
        }
        let action = objects(sq, &nn(&format!("{MF}action")))
            .into_iter()
            .next()
            .ok_or_else(|| format!("{subj_key} 缺 mf:action"))?;
        let action_qs = by_subject
            .get(&term_key(&action))
            .cloned()
            .unwrap_or_default();
        let subject_label = match &sq[0].s {
            Term::NamedNode(n) => n.0.clone(),
            other => term_key(other),
        };
        if is_eval_node_expr {
            // EvalNodeExpr 装载（批 R T1）：sht:nodeExpr 表达式 + focusNode/ignoreOrder/
            // scope-* 动态谓语；mf:result rdf:List 展开为期望节点表；数据图 = 条目文件
            // 自身（数据三元组内联于 manifest 文件，无 sht:dataGraph）
            let expr = objects(&action_qs, &nn(&format!("{SHT}nodeExpr")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 sht:nodeExpr"))?;
            let focus = objects(&action_qs, &nn(&format!("{SHT}focusNode")))
                .into_iter()
                .next();
            let ignore_order = objects(&action_qs, &nn(&format!("{SHT}ignoreOrder")))
                .into_iter()
                .any(|t| matches!(&t, Term::Literal(l) if l.lexical == "true" || l.lexical == "1"));
            let scope_prefix = format!("{SHT}scope-");
            let scope: Vec<(String, Term)> = action_qs
                .iter()
                .filter(|q| q.p.0.starts_with(&scope_prefix))
                .map(|q| (q.p.0[scope_prefix.len()..].to_string(), q.o.clone()))
                .collect();
            let result_head = objects(sq, &nn(&format!("{MF}result")))
                .into_iter()
                .next()
                .ok_or_else(|| format!("{subj_key} 缺 mf:result"))?;
            let failure_marker = Term::NamedNode(nn(&format!("{SHT}Failure")));
            let expect_failure = result_head == failure_marker;
            let expected_nodes = if expect_failure {
                Vec::new()
            } else {
                expand_list(&by_subject, &result_head)
                    .map_err(|e| format!("{subj_key} mf:result 列表展开: {e}"))?
            };
            let entry_file = file.to_string_lossy().into_owned();
            out.push(TestEntry {
                id: format!("{suite}#{subject_label}"),
                suite: suite.clone(),
                skipped: None,
                expect_failure,
                data_graph: entry_file.clone(),
                shapes_graph: entry_file.clone(),
                manifest_file: entry_file,
                expected: ExpectedReport {
                    conforms: true,
                    results: vec![],
                    conformance_disallows: vec![],
                },
                kind: EntryKind::EvalNodeExpr,
                infer: None,
                node_expr: Some(NodeExprCase {
                    expr,
                    focus,
                    ignore_order,
                    scope,
                    expected_nodes,
                }),
            });
            continue;
        }
        let data_ref = objects(&action_qs, &nn(&format!("{SHT}dataGraph")))
            .into_iter()
            .next()
            .ok_or("缺 sht:dataGraph")?;
        let shapes_ref = objects(&action_qs, &nn(&format!("{SHT}shapesGraph")))
            .into_iter()
            .next()
            .ok_or("缺 sht:shapesGraph")?;
        let result = objects(sq, &nn(&format!("{MF}result")))
            .into_iter()
            .next()
            .ok_or("缺 mf:result")?;
        // 批 N T4（Debt #14 清偿）：sparql/ 子树转计分（SHACL-SPARQL 落地，
        // Skipped 裁剪摘除）；mf:result sht:Failure 形态（期望引擎级失败，7 条
        // 见 unsupported-sparql-001~006 + pre-binding-006）→ expect_failure 标记
        let skipped = None;
        let expect_failure = matches!(
            &result,
            Term::NamedNode(n) if n.0 == format!("{SHT}Failure")
        );
        let expected = if expect_failure {
            ExpectedReport {
                conforms: true,
                results: vec![],
                conformance_disallows: vec![],
            }
        } else {
            parse_expected(&by_subject, &result)
                .map_err(|e| format!("{subj_key} 期望报告解析: {e}"))?
        };
        out.push(TestEntry {
            id: format!("{suite}#{subject_label}"),
            suite: suite.clone(),
            skipped,
            expect_failure,
            data_graph: resolve_graph_ref(&data_ref, file)?,
            shapes_graph: resolve_graph_ref(&shapes_ref, file)?,
            manifest_file: file.to_string_lossy().into_owned(),
            expected,
            kind: EntryKind::Validate,
            node_expr: None,
            infer: None,
        });
    }
    Ok(())
}

/// rdf:List 展开（rdf:first/rdf:rest 链 → 节点表；rdf:nil 终止）——
/// EvalNodeExpr 期望结果解析用（批 R T1）
fn expand_list(by_subject: &HashMap<String, Vec<Quad>>, head: &Term) -> Result<Vec<Term>, String> {
    let nil = format!("{RDF}nil");
    let first_p = nn(&format!("{RDF}first"));
    let rest_p = nn(&format!("{RDF}rest"));
    let mut out = Vec::new();
    let mut cur = head.clone();
    loop {
        if let Term::NamedNode(n) = &cur {
            if n.0 == nil {
                break;
            }
        }
        let qs = by_subject
            .get(&term_key(&cur))
            .ok_or_else(|| format!("rdf:List 节点缺定义: {}", term_key(&cur)))?;
        let first = objects(qs, &first_p)
            .into_iter()
            .next()
            .ok_or("缺 rdf:first")?;
        out.push(first);
        cur = objects(qs, &rest_p)
            .into_iter()
            .next()
            .ok_or("缺 rdf:rest")?;
    }
    Ok(out)
}

/// 图引用解析：`<>`（空 IRI）= 条目文件自身；相对 IRI = 条目文件目录拼接（ADR-F2 取证 2）
fn resolve_graph_ref(t: &Term, entry_file: &Path) -> Result<String, String> {
    let Term::NamedNode(n) = t else {
        return Err(format!("图引用须为 IRI: {}", term_key(t)));
    };
    if n.0.is_empty() {
        return Ok(entry_file.to_string_lossy().into_owned());
    }
    let dir = entry_file.parent().ok_or("条目文件无父目录")?;
    Ok(dir.join(&n.0).to_string_lossy().into_owned())
}

/// 期望报告解析（mf:result bnode；字段缺失 = 不约束，ADR-F3）
fn parse_expected(
    by_subject: &HashMap<String, Vec<Quad>>,
    report: &Term,
) -> Result<ExpectedReport, String> {
    let rq = by_subject
        .get(&term_key(report))
        .cloned()
        .unwrap_or_default();
    let conforms_t = objects(&rq, &sh("conforms"))
        .into_iter()
        .next()
        .ok_or("期望报告缺 sh:conforms")?;
    let conforms = match &conforms_t {
        Term::Literal(l) => l.lexical == "true" || l.lexical == "1",
        _ => return Err("sh:conforms 非字面量".into()),
    };
    let mut results = Vec::new();
    for r in objects(&rq, &sh("result")) {
        results.push(parse_expected_result(by_subject, &r, 0)?);
    }
    // SHACL 1.2（批 R T5，ADR-R7）：报告级 sh:conformanceDisallows（多值；
    // conformance-disallows-001 实证——声明后按覆写集重算有效 conforms）
    let conformance_disallows = objects(&rq, &sh("conformanceDisallows"));
    Ok(ExpectedReport {
        conforms,
        results,
        conformance_disallows,
    })
}

/// 单条期望结果解析（批 R T5 抽为递归函数：sh:detail 嵌套形态——memberShape-001/
/// uniqueMembers-001 期望报告实证；depth 护栏防 detail 环）
fn parse_expected_result(
    by_subject: &HashMap<String, Vec<Quad>>,
    r: &Term,
    depth: u32,
) -> Result<ExpectedResult, String> {
    if depth > 64 {
        return Err("sh:detail 嵌套深度超预算 64".into());
    }
    let eq = by_subject.get(&term_key(r)).cloned().unwrap_or_default();
    let get1 = |pred: &NamedNode| objects(&eq, pred).into_iter().next();
    let result_path = match get1(&sh("resultPath")) {
        Some(Term::NamedNode(n)) => Some(format!("<{}>", n.0)),
        // 列表/结构 bnode → 复用 shapes 侧 parse_path + path_canonical 同口径
        // （path-strange-001 的 `sh:resultPath ( ex:p ex:q )` 实证）；
        // parse_path 实签名四参（visited 防环）——任务书三参为示意，以实测签名为准
        Some(t) => parse_path(by_subject, &t, &mut Vec::new(), &mut HashSet::new())
            .ok()
            .map(|p| path_canonical(&p)),
        None => None,
    };
    let mut messages = Vec::new();
    for m in objects(&eq, &sh("resultMessage")) {
        if let Term::Literal(l) = m {
            messages.push(l);
        }
    }
    let mut detail = Vec::new();
    for d in objects(&eq, &sh("detail")) {
        detail.push(parse_expected_result(by_subject, &d, depth + 1)?);
    }
    Ok(ExpectedResult {
        focus_node: get1(&sh("focusNode")),
        result_path,
        value: get1(&sh("value")),
        severity: get1(&sh("resultSeverity")),
        component: match get1(&sh("sourceConstraintComponent")) {
            Some(Term::NamedNode(n)) => Some(n),
            _ => None,
        },
        source_shape: get1(&sh("sourceShape")),
        source_constraint: get1(&sh("sourceConstraint")),
        detail,
        messages,
    })
}

/// 报告比对（ADR-F3：conforms 硬等 + 期望条目字段子集匹配，非注入、宽容重复）
pub fn compare_report(actual: &ValidationReport, expected: &ExpectedReport) -> Result<(), String> {
    compare_report_with_graphs(actual, expected, None, None)
}

fn compare_report_with_graphs(
    actual: &ValidationReport,
    expected: &ExpectedReport,
    shapes_quads: Option<&[Quad]>,
    manifest_quads: Option<&[Quad]>,
) -> Result<(), String> {
    // ADR-R7（批 R T5）：期望报告声明 sh:conformanceDisallows 时按覆写集重算
    // 有效 conforms（引擎报告 conforms 字段保持默认集口径不变——1.1 门禁零扰动，
    // 覆写仅作用比对侧）
    let actual_conforms = if expected.conformance_disallows.is_empty() {
        actual.conforms
    } else {
        !actual.results.iter().any(|r| {
            expected
                .conformance_disallows
                .contains(&Term::NamedNode(r.severity.clone()))
        })
    };
    if actual_conforms != expected.conforms {
        return Err(format!(
            "conforms 不等: actual={}（有效口径） expected={}",
            actual_conforms, expected.conforms
        ));
    }
    for (i, er) in expected.results.iter().enumerate() {
        if !actual
            .results
            .iter()
            .any(|ar| result_matches_with_graphs(ar, er, shapes_quads, manifest_quads))
        {
            return Err(format!("期望结果[{i}] 无匹配实际条目: {er:?}"));
        }
    }
    Ok(())
}

fn extract_bnode_subgraph(quads: &[Quad], root: &Term) -> Vec<(Term, Term, Term)> {
    let mut visited: HashSet<String> = HashSet::new();
    let mut queue: Vec<String> = vec![term_key(root)];
    visited.insert(term_key(root));
    let mut out: Vec<(Term, Term, Term)> = Vec::new();
    let mut idx = 0usize;
    while idx < queue.len() {
        let cur = queue[idx].clone();
        idx += 1;
        for q in quads {
            if q.g.is_none() && term_key(&q.s) == cur {
                out.push((q.s.clone(), Term::NamedNode(q.p.clone()), q.o.clone()));
                if matches!(q.o, Term::BlankNode(_)) {
                    let ok = term_key(&q.o);
                    if visited.insert(ok.clone()) {
                        queue.push(ok);
                    }
                }
            }
        }
    }
    out
}

fn bnode_subgraph_iso(
    actual_quads: &[Quad],
    actual_root: &Term,
    expected_quads: &[Quad],
    expected_root: &Term,
) -> bool {
    let actual_sub = extract_bnode_subgraph(actual_quads, actual_root);
    let expected_sub = extract_bnode_subgraph(expected_quads, expected_root);
    if actual_sub.len() != expected_sub.len() {
        return false;
    }
    let Term::BlankNode(eb) = expected_root else {
        return false;
    };
    let mut used = vec![false; actual_sub.len()];
    let mut mapping: HashMap<String, Term> = HashMap::new();
    mapping.insert(eb.clone(), actual_root.clone());
    let order: Vec<usize> = (0..expected_sub.len()).collect();
    assign_rows(
        &order,
        0,
        &actual_sub,
        &expected_sub,
        &mut used,
        &mut mapping,
    )
}

fn result_matches_with_graphs(
    a: &ValidationResult,
    e: &ExpectedResult,
    shapes_quads: Option<&[Quad]>,
    manifest_quads: Option<&[Quad]>,
) -> bool {
    if let Some(f) = &e.focus_node {
        if &a.focus_node != f {
            return false;
        }
    }
    if let Some(p) = &e.result_path {
        let actual = a.result_path.as_ref().map(path_canonical);
        if actual.as_deref() != Some(p.as_str()) {
            return false;
        }
    }
    if let Some(v) = &e.value {
        if a.value.as_ref() != Some(v) {
            return false;
        }
    }
    if let Some(sv) = &e.severity {
        if &Term::NamedNode(a.severity.clone()) != sv {
            return false;
        }
    }
    if let Some(ss) = &e.source_shape {
        if &a.source_shape != ss {
            return false;
        }
    }
    if let Some(cc) = &e.component {
        if &a.source_constraint_component != cc {
            return false;
        }
    }
    // SHACL 1.2（批 R T5）：sh:sourceConstraint 期望出现时必须相等（空白节点按 rooted 子图同构比对）
    if let Some(sc) = &e.source_constraint {
        match (
            a.source_constraint.as_ref(),
            sc,
            shapes_quads,
            manifest_quads,
        ) {
            (Some(a_sc), e_sc, _, _) if a_sc == e_sc => {}
            (Some(a_sc @ Term::BlankNode(_)), e_sc @ Term::BlankNode(_), Some(sq), Some(mq)) => {
                if !bnode_subgraph_iso(sq, a_sc, mq, e_sc) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    // SHACL 1.2（批 R T5）：sh:detail 子集递归（ADR-F3 同口径——期望条目须各有
    // 匹配实际条目，实际多出宽容）
    for ed in &e.detail {
        if !a
            .detail
            .iter()
            .any(|ad| result_matches_with_graphs(ad, ed, shapes_quads, manifest_quads))
        {
            return false;
        }
    }
    // message-001 实证：期望出现的 resultMessage 必须保留
    for m in &e.messages {
        if !a.messages.contains(m) {
            return false;
        }
    }
    true
}

/// 跑单条：装载数据图 → shapes 解析 → validate → 比对（catch_unwind 隔离 panic，批 D 同例）。
/// 批 N T4：`sparql` 注入时——shapes 三元组物化为 SHAPES_GRAPH_IRI 命名图
/// （$shapesGraph 可达面，评审 M-2 装配定案）+ CoreValidator 委托注入；
/// validate Err ⇔ sht:Failure 期望比对（ADR-N3）
pub fn run_entry(
    e: &TestEntry,
    sparql: Option<std::sync::Arc<dyn crate::sparql_eval::SparqlEvaluator>>,
) -> Result<(), String> {
    if let Some(case) = &e.node_expr {
        // 批 R T3（ADR-R2）+ T4（ADR-R3）：EvalNodeExpr 求值比对臂——shnex 25 函族
        // 求值器 + sparql: 函数委托透传（披露套件装配 ShaclSparqlBridge）
        return run_node_expr_case(case, &e.data_graph, e.expect_failure, sparql.as_deref());
    }
    if let Some(case) = &e.infer {
        // 批 S T5（ADR-S4/S5）：sht:Infer 规则推理比对臂——sh:SPARQLRule 执行
        // （须 SPARQL 桥装配；未注入 = Err，runner 计 fail 不静默跳过）
        let Some(ev) = sparql.as_deref() else {
            return Err("sht:Infer 须 SPARQL 求值桥装配（披露套件恒装配）".to_string());
        };
        return run_infer_case(e, case, ev);
    }
    let data_quads = parse_file(Path::new(&e.data_graph))?;
    let shapes_quads = parse_file(Path::new(&e.shapes_graph))?;
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().map_err(|x| x.to_string())?;
        for q in &data_quads {
            tx.insert(q).map_err(|x| x.to_string())?;
        }
        if sparql.is_some() {
            // shapes 物化为命名图（$shapesGraph 查询可达；默认图视图不受影响）
            for q in &shapes_quads {
                tx.insert(&Quad {
                    g: Some(NamedNode::new(crate::sparql_eval::SHAPES_GRAPH_IRI)),
                    s: q.s.clone(),
                    p: q.p.clone(),
                    o: q.o.clone(),
                })
                .map_err(|x| x.to_string())?;
            }
        }
        tx.commit().map_err(|x| x.to_string())?;
    }
    let sg = ShapesGraph::from_quads(&shapes_quads).map_err(|x| format!("shapes 解析: {x}"))?;
    let g = ds.default_graph().map_err(|x| x.to_string())?;
    let validator = match &sparql {
        Some(ev) => CoreValidator::with_sparql_evaluator(ev.clone()),
        None => CoreValidator::new(),
    };
    let outcome =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| validator.validate(&g, &sg)))
            .map_err(|_| "validate panic".to_string())?;
    // ADR-N3：Err ⇔ sht:Failure 期望比对
    match (outcome, e.expect_failure) {
        (Err(err), true) => {
            let _ = err; // 失败原因留运行日志面（runner 报告 failures 不录 Failure 通过项）
            Ok(())
        }
        (Err(err), false) => Err(format!("validate: {err}")),
        (Ok(_), true) => Err("期望 sht:Failure 但校验正常产出报告".to_string()),
        (Ok(report), false) => {
            let needs_bnode_iso = e.expected.results.iter().any(|r| {
                matches!(r.source_constraint, Some(Term::BlankNode(_)))
                    || r.detail
                        .iter()
                        .any(|d| matches!(d.source_constraint, Some(Term::BlankNode(_))))
            });
            if needs_bnode_iso {
                let manifest_quads = if e.manifest_file == e.shapes_graph {
                    None
                } else {
                    Some(parse_file(Path::new(&e.manifest_file))?)
                };
                let mq = manifest_quads.as_deref().unwrap_or(&shapes_quads);
                compare_report_with_graphs(&report, &e.expected, Some(&shapes_quads), Some(mq))
            } else {
                compare_report(&report, &e.expected)
            }
        }
    }
}

/// EvalNodeExpr 条目执行（批 R T3 / ADR-R2）：条目文件 = 数据图+shapes 图同体
/// （表达式/形状/数据三元组内联）→ shnex 求值 → 期望节点表比对。
/// 比对口径：默认序敏精确等；sht:ignoreOrder true → 多重集（含重复计数）等。
/// bnode 标签同源（期望与求值出自同一文件同一解析），Term 结构等直比。
fn run_node_expr_case(
    case: &NodeExprCase,
    entry_file: &str,
    expect_failure: bool,
    sparql: Option<&dyn crate::sparql_eval::SparqlEvaluator>,
) -> Result<(), String> {
    let quads = parse_file(Path::new(entry_file))?;
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().map_err(|x| x.to_string())?;
        for q in &quads {
            tx.insert(q).map_err(|x| x.to_string())?;
        }
        if sparql.is_some() {
            for q in &quads {
                tx.insert(&Quad {
                    g: Some(NamedNode::new(crate::sparql_eval::SHAPES_GRAPH_IRI)),
                    s: q.s.clone(),
                    p: q.p.clone(),
                    o: q.o.clone(),
                })
                .map_err(|x| x.to_string())?;
            }
        }
        tx.commit().map_err(|x| x.to_string())?;
    }
    let scope = crate::nodeexpr::Scope {
        focus: case.focus.clone(),
        vars: case
            .scope
            .iter()
            .map(|(k, v)| (k.clone(), vec![v.clone()]))
            .collect(),
    };
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sg = ShapesGraph::from_quads(&quads).map_err(|x| format!("shapes 解析: {x}"))?;
        let g = ds.default_graph().map_err(|x| x.to_string())?;
        crate::nodeexpr::eval_node_expr(&case.expr, &g, &sg, &quads, &scope, sparql)
            .map_err(|e| format!("node expression 求值: {e}"))
    }))
    .map_err(|_| "node expression 求值 panic".to_string())?;
    match (outcome, expect_failure) {
        (Err(_), true) => Ok(()),
        (Err(e), false) => Err(e),
        (Ok(actual), true) => Err(format!("期望 sht:Failure 但求值正常产出 {actual:?}")),
        (Ok(actual), false) => compare_node_lists(&actual, &case.expected_nodes, case.ignore_order),
    }
}

/// sht:Infer 条目执行（批 S T5，ADR-S5）：数据图+shapes 图装载 → 规则执行 →
/// 派生集与期望三元组多重集同态比对（bnode 回溯分配——批 Q1b 机制同族）；
/// 外部结果图形态（layers-example）= 文件内全部默认图三元组投影为 (s,p,o)。
fn run_infer_case(
    e: &TestEntry,
    case: &InferCase,
    sparql: &dyn crate::sparql_eval::SparqlEvaluator,
) -> Result<(), String> {
    let data_quads = parse_file(Path::new(&e.data_graph))?;
    let shapes_quads = parse_file(Path::new(&e.shapes_graph))?;
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().map_err(|x| x.to_string())?;
        for q in &data_quads {
            tx.insert(q).map_err(|x| x.to_string())?;
        }
        // shapes 物化命名图（$shapesGraph 可达面——规则查询 GRAPH $shapesGraph 形态）
        for q in &shapes_quads {
            tx.insert(&Quad {
                g: Some(NamedNode::new(crate::sparql_eval::SHAPES_GRAPH_IRI)),
                s: q.s.clone(),
                p: q.p.clone(),
                o: q.o.clone(),
            })
            .map_err(|x| x.to_string())?;
        }
        tx.commit().map_err(|x| x.to_string())?;
    }
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let sg = ShapesGraph::from_quads(&shapes_quads).map_err(|x| format!("shapes 解析: {x}"))?;
        let rules = crate::rule::collect_rules(&shapes_quads).map_err(|x| x.to_string())?;
        let g = ds.default_graph().map_err(|x| x.to_string())?;
        let limits = crate::rule_eval::RuleLimits::default();
        crate::rule_eval::execute_rules(&g, &sg, &shapes_quads, &rules, sparql, &limits)
            .map_err(|x| format!("规则执行: {x}"))
    }))
    .map_err(|_| "规则执行 panic".to_string())?;
    let outcome = match (outcome, e.expect_failure) {
        (Err(_), true) => return Ok(()),
        (Err(err), false) => return Err(err),
        (Ok(_), true) => return Err("期望 sht:Failure 但规则执行正常产出结果".to_string()),
        (Ok(o), false) => o,
    };

    // 期望三元组集（内联 / 外部图两形态归一）
    let expected: Vec<(Term, Term, Term)> = if let Some(graph_path) = &case.expected_graph {
        parse_file(Path::new(graph_path))?
            .into_iter()
            .filter(|q| q.g.is_none())
            .map(|q| (q.s, Term::NamedNode(q.p), q.o))
            .collect()
    } else {
        case.expected_triples.clone()
    };
    let actual: Vec<(Term, Term, Term)> = outcome
        .inferred
        .iter()
        .filter(|q| q.g.is_none())
        .map(|q| (q.s.clone(), Term::NamedNode(q.p.clone()), q.o.clone()))
        .collect();
    compare_triple_sets(&actual, &expected)
}

/// 三元组集比对（多重集 + bnode 同态回溯分配）：逐期望行在实际侧找匹配——
/// 非 bnode 位项等；双 bnode 位建立/复用映射（冲突回溯重试）。
/// bnode 标签跨源（期望出自条目文件、实际为执行 fresh 产物）不可直比——同态
/// 为唯一正确口径（批 Q1b 求值面同族机制；套件 run-once-example 的 _:b1~b8
/// reifier 行即此形态）。
fn compare_triple_sets(
    actual: &[(Term, Term, Term)],
    expected: &[(Term, Term, Term)],
) -> Result<(), String> {
    if actual.len() != expected.len() {
        return Err(format!(
            "派生集基数不等: actual={} expected={}\nactual={:?}\nexpected={:?}",
            actual.len(),
            expected.len(),
            actual,
            expected
        ));
    }
    let mut used = vec![false; actual.len()];
    let mut mapping: HashMap<String, Term> = HashMap::new(); // 期望 bnode 标签 → 实际项
    let order: Vec<usize> = (0..expected.len()).collect();
    if assign_rows(&order, 0, actual, expected, &mut used, &mut mapping) {
        return Ok(());
    }
    Err(format!(
        "派生集与期望不同态（bnode 回溯穷尽）:\nactual={:?}\nexpected={:?}",
        actual, expected
    ))
}

fn assign_rows(
    order: &[usize],
    idx: usize,
    actual: &[(Term, Term, Term)],
    expected: &[(Term, Term, Term)],
    used: &mut [bool],
    mapping: &mut HashMap<String, Term>,
) -> bool {
    if idx == order.len() {
        return true;
    }
    let er = &expected[order[idx]];
    for (ai, ar) in actual.iter().enumerate() {
        if used[ai] {
            continue;
        }
        let mut trial = mapping.clone();
        if row_matches(ar, er, &mut trial) {
            used[ai] = true;
            let prev = std::mem::replace(mapping, trial);
            if assign_rows(order, idx + 1, actual, expected, used, mapping) {
                return true;
            }
            *mapping = prev;
            used[ai] = false;
        }
    }
    false
}

/// 单行三位匹配（bnode 映射就地扩展；冲突 → false 由调用方回溯）
fn row_matches(
    actual: &(Term, Term, Term),
    expected: &(Term, Term, Term),
    mapping: &mut HashMap<String, Term>,
) -> bool {
    term_matches_iso(&actual.0, &expected.0, mapping)
        && term_matches_iso(&actual.1, &expected.1, mapping)
        && term_matches_iso(&actual.2, &expected.2, mapping)
}

fn term_matches_iso(actual: &Term, expected: &Term, mapping: &mut HashMap<String, Term>) -> bool {
    match expected {
        Term::BlankNode(label) => match mapping.get(label) {
            Some(bound) => bound == actual,
            None => {
                // 新鲜映射：同一期望标签不得映射两个实际项；同一实际 bnode 不得
                // 被两期望标签共享（同态单射语义）
                if mapping.values().any(|v| v == actual) {
                    return false;
                }
                mapping.insert(label.clone(), actual.clone());
                true
            }
        },
        // triple term 成员递归（reifier 行 `rdf:reifies <<( s p o )>>` 形态）
        Term::Triple(ett) => match actual {
            Term::Triple(att) => {
                term_matches_iso(&att.s, &ett.s, mapping)
                    && att.p == ett.p
                    && term_matches_iso(&att.o, &ett.o, mapping)
            }
            _ => false,
        },
        _ => actual == expected,
    }
}

fn compare_node_lists(
    actual: &[Term],
    expected: &[Term],
    ignore_order: bool,
) -> Result<(), String> {
    if !ignore_order {
        if actual == expected {
            return Ok(());
        }
        return Err(format!(
            "节点表不等（序敏）: actual={actual:?} expected={expected:?}"
        ));
    }
    // ignoreOrder：多重集（含重复计数）比对——逐期望成员在实际侧消去
    let mut remaining: Vec<&Term> = actual.iter().collect();
    for e in expected {
        let Some(pos) = remaining.iter().position(|a| *a == e) else {
            return Err(format!("期望节点未在结果出现: {e:?}（actual={actual:?}）"));
        };
        remaining.remove(pos);
    }
    if !remaining.is_empty() {
        return Err(format!("结果多出节点: {remaining:?}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 豁免台账（三列 `test_id \t category \t reason[[类别:xxx]]`，镜像批 E 格式）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Exemption {
    pub test_id: String,
    pub category: String,
    pub reason: String,
    /// 设计裁剪单类别（命中 DESIGN_CUT_CATEGORIES；不计入 OVER-EXEMPT 分子）
    pub design_cut: Option<String>,
}

fn parse_category(reason: &str) -> (String, Option<String>) {
    if let Some(idx) = reason.rfind("[[类别:") {
        if reason.ends_with("]]") {
            let cat = &reason[idx + "[[类别:".len()..reason.len() - "]]".len()];
            if DESIGN_CUT_CATEGORIES.contains(&cat) {
                let clean = reason[..idx].trim_end().to_string();
                return (clean, Some(cat.to_string()));
            }
        }
    }
    (reason.to_string(), None)
}

/// 豁免台账加载（理由 ≥10 字符由 conf_shacl_004 校验）
pub fn load_exemptions(path: &Path) -> Result<Vec<Exemption>, String> {
    let Ok(src) = std::fs::read_to_string(path) else {
        return Ok(vec![]);
    };
    Ok(src
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut cols = l.splitn(3, '\t');
            let test_id: String = cols.next().unwrap_or_default().into();
            let category: String = cols.next().unwrap_or_default().into();
            let raw_reason: String = cols.next().unwrap_or_default().into();
            let (reason, design_cut) = parse_category(&raw_reason);
            Exemption {
                test_id,
                category,
                reason,
                design_cut,
            }
        })
        .collect())
}

/// 门禁判定（批 S T6 / ADR-S6；rena-sparql w3c::Gate 同构三态——
/// SHACL 1.2 无 adj 独立阈：豁免为零时 adj≡raw 恒成立）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Pass,
    FailRaw,
    OverExempt,
}

impl Gate {
    pub fn is_pass(self) -> bool {
        self == Gate::Pass
    }
}

/// SHACL 1.2 门禁计算纯函数（批 S T6 / ADR-S6：披露制收官转停线）——
/// raw ≥ 95.0 + 豁免 == 0（零豁免硬线对齐 RDF 1.2 铁律先例；套件实测
/// 325/325 raw 100%/豁免 0，95% 留 16 条回归余量）。conf_shacl12_004
/// （CI 硬门禁）与变异锁 conf_shacl12_005 共用同一判定源（I-1 先例）。
pub fn compute_gate(raw_pct: f64, exempted: usize) -> Gate {
    if exempted > 0 {
        return Gate::OverExempt;
    }
    if raw_pct < 95.0 {
        return Gate::FailRaw;
    }
    Gate::Pass
}

/// 套件结果（门禁判定字段与批 E SuiteResult 同构）
#[derive(Debug, Default)]
pub struct SuiteResult {
    pub total: usize,
    pub pass: usize,
    pub fail: usize,
    pub exempted: usize,
    /// 设计裁剪单类别豁免数（exempted 子集；不计入 OVER-EXEMPT 分子）
    pub exempted_design_cut: usize,
    /// 范围外跳过（不进 total 分母），按原因聚合
    pub skipped: Vec<(&'static str, usize)>,
    pub failures: Vec<String>,
}

/// 跑整个套件：逐 entry 判定，豁免命中计 exempted（豁免只对失败生效，批 E 同口径）
pub fn run_suite(
    entries: &[TestEntry],
    exemptions: &[Exemption],
    sparql: Option<std::sync::Arc<dyn crate::sparql_eval::SparqlEvaluator>>,
) -> SuiteResult {
    let mut r = SuiteResult::default();
    let mut skipped: HashMap<&'static str, usize> = HashMap::new();
    for e in entries {
        if let Some(reason) = e.skipped {
            *skipped.entry(reason).or_default() += 1;
            continue;
        }
        r.total += 1;
        match run_entry(e, sparql.clone()) {
            Ok(()) => r.pass += 1,
            Err(msg) => {
                if let Some(ex) = exemptions.iter().find(|x| x.test_id == e.id) {
                    r.exempted += 1;
                    if ex.design_cut.is_some() {
                        r.exempted_design_cut += 1;
                    }
                } else {
                    r.fail += 1;
                    r.failures.push(format!("{} → {}", e.id, msg));
                }
            }
        }
    }
    let mut skipped: Vec<_> = skipped.into_iter().collect();
    skipped.sort_by_key(|(k, _)| *k);
    r.skipped = skipped;
    r
}

/// 刷新 docs/ledger/conformance-shacl-core.md（人读；conf_shacl_005 自动调用）
pub fn write_report(r: &SuiteResult, out: &Path) -> Result<(), String> {
    let counted = (r.total - r.exempted) as f64;
    let adj = if counted > 0.0 {
        r.pass as f64 / counted
    } else {
        1.0
    };
    let non_dc = (r.exempted - r.exempted_design_cut) as f64 / r.total.max(1) as f64;
    let mut s = String::new();
    s.push_str("# conformance-shacl-core（W3C data-shapes 套件报告）\n\n");
    s.push_str("> 本文件由 conf_shacl_005 自动刷新（批 F T5），手工修改无效。\n\n");
    s.push_str("- 套件版本：tests/conformance/w3c-shacl/VERSION.txt（钉 commit）\n");
    s.push_str(&format!(
        "- 计分条目（core + sparql 子树，批 N T4 转计分）：{}\n",
        r.total
    ));
    s.push_str(&format!(
        "- 通过：{}  失败：{}  豁免：{}（其中设计裁剪单类别 {}）\n",
        r.pass, r.fail, r.exempted, r.exempted_design_cut
    ));
    s.push_str(&format!(
        "- 调整后通过率 adj = pass/(total-exempted) = {adj:.3}（门禁 ≥0.90，ADR-F8）\n"
    ));
    s.push_str(&format!(
        "- 非设计裁剪豁免占比 = {non_dc:.3}（停线 ≤0.05，CI门禁规则 §4-§5）\n"
    ));
    s.push_str("\n## 范围外 Skipped（不计入分母）\n\n");
    for (reason, n) in &r.skipped {
        s.push_str(&format!("- {reason}：{n} 条\n"));
    }
    s.push_str("\n## 失败清单（未豁免）\n\n");
    if r.failures.is_empty() {
        s.push_str("（无）\n");
    } else {
        for f in &r.failures {
            s.push_str(&format!("- {f}\n"));
        }
    }
    s.push_str("\n## 已知限制（v1 范围，如实登记）\n\n");
    s.push_str(
        "- SHACL-SPARQL 约束执行【v2】（详设 F-SHC-2；sparql/ 子树 22 条 Skipped，Debt #14）。\n",
    );
    s.push_str("- 逆路径复杂内层/subclass 闭包为全扫描（Debt #15 性能债；正确性不受影响）。\n");
    s.push_str("- XSD 大整数超 i128/十进制精度边界走 f64 回落（ADR-F5 已登记简化）。\n");
    std::fs::write(out, s).map_err(|e| format!("写报告失败 {}: {e}", out.display()))
}

/// 机读报告刷新：`target/conformance-shacl.json`（批 J T6 / ADR-J4；字段同构
/// SPARQL conformance-sparql.json：total/pass/fail/exempted/exempted_design_cut/
/// skipped/raw_pct/adjusted_pct/non_design_cut_pct/gate/failures）。
/// gate 判定与 conf_shacl_005 断言同口径：adj ≥ 0.90（ADR-F8）且非设计裁剪豁免 ≤ 0.05。
pub fn write_report_json(r: &SuiteResult, out: &Path) -> Result<(), String> {
    let raw = r.pass as f64 / r.total.max(1) as f64 * 100.0;
    let counted = (r.total - r.exempted) as f64;
    let adj = if counted > 0.0 {
        r.pass as f64 / counted * 100.0
    } else {
        100.0
    };
    let non_dc = (r.exempted - r.exempted_design_cut) as f64 / r.total.max(1) as f64 * 100.0;
    let gate_ok = adj >= 90.0 && non_dc <= 5.0;
    let json = serde_json::json!({
        "total": r.total,
        "pass": r.pass,
        "fail": r.fail,
        "exempted": r.exempted,
        "exempted_design_cut": r.exempted_design_cut,
        "raw_pct": raw,
        "adjusted_pct": adj,
        "non_design_cut_pct": non_dc,
        "skipped": r.skipped,
        "gate": if gate_ok { "PASS" } else { "FAIL" },
        "failures": r.failures,
    });
    std::fs::write(
        out,
        serde_json::to_string_pretty(&json).map_err(|e| format!("json 序列化失败: {e}"))?,
    )
    .map_err(|e| format!("写 json 报告失败 {}: {e}", out.display()))
}
