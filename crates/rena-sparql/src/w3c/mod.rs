//! W3C SPARQL 1.1 套件 runner 基座（批 D T9 / 决策 D10；沿用批 C 决策 D2 vendoring 模式）
//!
//! 职责：manifest 解析（mf:include 递归 + mf:entries 展开，dogfooding 用自家 TurtleParser）、
//! 测试类型分类（PositiveSyntax/NegativeSyntax/Eval/NegativeEval + v1 范围外 Skipped）、
//! 豁免台账（三列 + `[[类别:xxx]]` 单类别标记，镜像 CI门禁规则.md §5）、
//! 结果比较（SELECT 绑定多重集 / ASK 布尔 / CONSTRUCT·DESCRIBE 图同构——
//! bnode 回溯双射移植自批 C rena-rdf/tests/w3c_runner，保持两侧判定口径一致）。
//!
//! 范围裁剪（记 Skipped，不进通过率分母，报告登记）：
//! - 批 E：Update 类（UpdateEvaluationTest/±UpdateSyntaxTest11）接入计分
//!   （UpdateEval 图状态同构比对，ut: 词汇解析）；
//! - Protocol/GraphStoreProtocol/ServiceDescription：HTTP 协议层，非查询引擎职责；
//! - CSVResultFormatTest：CSV/TSV 结果格式 v1 未实现；
//! - entailment regime 非 simple（action 带 sd:entailmentRegime 且非 ent:Simple）：
//!   v1 不做推理（RDF/RDFS/OWL/D 蕴含属路线图后段）。

use crate::algebra;
use crate::error::QueryError;
use crate::exec::{execute_query, QueryResult};
use crate::parser::parse_query;
use rena_rdf::parser::{
    ntriples::NTriplesParser, rdfxml::RdfXmlParser, turtle::TurtleParser, RdfParser,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
pub const QT: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-query#";
pub const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// SPARQL Service Description 词汇（entailment regime 声明）
pub const SD: &str = "http://www.w3.org/ns/sparql-service-description#";
/// entailment regime 词汇
pub const ENT: &str = "http://www.w3.org/ns/entailment/";
/// SPARQL Update 测试词汇（UpdateEvaluationTest 的 action/result 结构）
pub const UT: &str = "http://www.w3.org/2009/sparql/tests/test-update#";
/// RDFS 词汇（ut:graphData 的图名标注 rdfs:label）
pub const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";

/// bnode 回溯规模上限（超过则记 isomorphism 失败，防 O(n!) 超时；对齐批 C）
const BNODE_BACKTRACK_LIMIT: usize = 10;

/// 设计裁剪单类别清单（镜像 docs/rules/CI门禁规则.md §5 治理模式）。
/// 归入这些类别的豁免允许超 5% 停线（路线图范围外，v2 决策项）；
/// 非单类别豁免占比 > 5% 才触发 OVER-EXEMPT 阻断。
///
/// reason 字段内嵌 `[[类别:xxx]]` 标记单类别（xxx 须匹配下列名称）。
pub const DESIGN_CUT_CATEGORIES: &[&str] = &[
    "内置函数求值 v1 裁剪",
    "RAND 非确定性",
    "SERVICE 真实联邦",
    "NegatedPropertySet v1 裁剪", // T3 已清零（5 条转绿摘除），预防性保留——参照 L62 先例
    "CSV/TSV 结果格式",
    "bnode 结果标签比较",
    "bnode 回溯规模限制",
    "静态作用域校验裁剪", // T4 已清零（4 条转绿摘除），预防性保留——参照 L62 先例
    "PN_LOCAL 词法偏差",
    "图上下文关联语义 v1 裁剪",
    "数据文档基址解析",
    "FROM 数据集子句执行裁剪", // T3 已清零（4 条转绿摘除），预防性保留——参照 L62 先例
    "图存在性语义 v1 偏差", // 预防性注册：当前零成员——update-silent 的 copy/move-silent 因 SILENT 语义自然通过，首例豁免出现时启用
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestKind {
    /// 正语法：查询应解析成功
    PositiveSyntax,
    /// 负语法：查询应解析失败（Parse/Unsupported）
    NegativeSyntax,
    /// 求值：解析 + 执行 + 结果比较
    Eval,
    /// 负求值：解析或执行应报错
    NegativeEval,
    /// Update 求值：parse_update + execute_update + 图状态同构比较（批 E，ADR-E7）
    UpdateEval,
    /// Update 正语法：update 文本应解析成功（走 parse_update 非 parse_query）
    PositiveUpdateSyntax,
    /// Update 负语法：update 文本应解析失败
    NegativeUpdateSyntax,
    /// v1 范围外：跳过不计入通过率分母（原因写入报告）
    Skipped(&'static str),
}

#[derive(Debug, Clone)]
pub struct TestEntry {
    /// 全局唯一 id："{suite}#{frag}"（frag 取自条目 IRI 片段）
    pub id: String,
    /// 所属套件目录名（aggregates/syntax-query/...），报告按此聚合
    pub suite: String,
    pub kind: TestKind,
    /// 查询文件绝对路径（.rq）
    pub query: String,
    /// 默认图数据文件（qt:data，.ttl/.nt/.rdf）
    pub data: Vec<String>,
    /// 命名图数据文件（qt:graphData；图名取 manifest 中的原始 IRI 字符串）
    pub graph_data: Vec<(String, String)>, // (graph_name, abs_path)
    /// 期望结果文件（.srx/.srj/.ttl）
    pub result: Option<String>,
    /// Update 求值测试规格（kind=UpdateEval 时存在；ut: 词汇，ADR-E7）
    pub update: Option<UpdateTestSpec>,
    /// SERVICE 端点数据映射（批 CE-A1，P3 #4 移门回拉）：qt:serviceData
    /// bnode 的 (endpoint IRI, 数据文件绝对路径)——runner 据此构造 loopback
    /// 自宿主 ServiceExecutor（W3C 套件预期 harness 提供端点）
    pub service_data: Vec<(String, String)>,
}

/// Update 求值测试规格（ut: 词汇；mf:action/mf:result 均为 bnode 结构）
#[derive(Debug, Clone)]
pub struct UpdateTestSpec {
    /// .ru 请求文件绝对路径（ut:request）
    pub request: String,
    /// 初始默认图数据文件（ut:data）
    pub data: Vec<String>,
    /// 初始命名图数据（ut:graphData [ ut:graph 文件 ; rdfs:label 图IRI ]）
    pub graph_data: Vec<(String, String)>,
    /// 期望默认图数据文件（mf:result 内 ut:data）
    pub result_data: Vec<String>,
    /// 期望命名图数据（mf:result 内 ut:graphData；空 bnode result = 空图状态期望）
    pub result_graph_data: Vec<(String, String)>,
}

pub struct Manifest {
    pub entries: Vec<TestEntry>,
}

// ---------------------------------------------------------------------------
// manifest 解析
// ---------------------------------------------------------------------------

/// 加载 manifest 根（通常 manifest-all.ttl）：递归展开 mf:include，汇总 mf:entries。
pub fn load_manifest(path: &Path) -> Result<Manifest, String> {
    let mut visited = HashSet::new();
    let mut entries = Vec::new();
    load_manifest_rec(path, &mut visited, &mut entries)?;
    Ok(Manifest { entries })
}

fn load_manifest_rec(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
    entries: &mut Vec<TestEntry>,
) -> Result<(), String> {
    let canon = path
        .canonicalize()
        .map_err(|e| format!("manifest {}: {e}", path.display()))?;
    if !visited.insert(canon) {
        return Ok(()); // 防 include 环/重复
    }
    let base = path.parent().unwrap().to_path_buf();
    let suite = base
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let src = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let quads: Vec<Quad> = TurtleParser
        .parse(src.as_slice())
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
    let by_subject = group_by_subject(&quads);

    // 递归 mf:include（列表项为相对 manifest 路径）
    for manifest_node in subjects_with(&by_subject, &format!("{MF}include")) {
        for head in props_of(&by_subject, &manifest_node, &format!("{MF}include")) {
            for item in walk_list(&by_subject, &head) {
                let inc = resolve_path(&base, &term_string(&item))?;
                load_manifest_rec(Path::new(&inc), visited, entries)?;
            }
        }
    }

    // 展开 mf:entries
    for manifest_node in subjects_with(&by_subject, &format!("{MF}entries")) {
        for head in props_of(&by_subject, &manifest_node, &format!("{MF}entries")) {
            for item in walk_list(&by_subject, &head) {
                if let Some(e) = build_entry(&by_subject, &item, &base, &suite)? {
                    entries.push(e);
                }
            }
        }
    }
    Ok(())
}

/// 单条 manifest 条目 → TestEntry；类型不在 v1 分类内（如 mf:Manifest 自身）返回 None
fn build_entry(
    by_subject: &HashMap<String, Vec<Quad>>,
    subject: &Term,
    base: &Path,
    suite: &str,
) -> Result<Option<TestEntry>, String> {
    let subj = term_string(subject);
    let props = match by_subject.get(&subj) {
        Some(p) => p,
        None => return Ok(None),
    };
    let type_iri = props
        .iter()
        .find(|q| q.p.0 == format!("{RDF}type"))
        .map(|q| term_string(&q.o))
        .unwrap_or_default();
    let kind = match classify(&type_iri) {
        Some(k) => k,
        None => return Ok(None),
    };
    let frag = subj
        .rsplit('#')
        .next()
        .map(|s| s.to_string())
        .unwrap_or_else(|| subj.clone());
    let id = format!("{suite}#{frag}");

    // v1 范围外（Protocol/CSV）：不解析 action 结构，
    // query 置空——Skipped 分流不进入 run_entry
    if let TestKind::Skipped(_) = kind {
        return Ok(Some(TestEntry {
            id,
            suite: suite.to_string(),
            kind,
            query: String::new(),
            data: vec![],
            graph_data: vec![],
            result: None,
            update: None,
            service_data: vec![],
        }));
    }

    // UpdateEval：action/result 均为 ut: 词汇 bnode 结构，独立解析（ADR-E7）；
    // entailment regime 非 simple 与查询类同口径降级 Skipped（v1 不做推理）
    if kind == TestKind::UpdateEval {
        let (spec, non_simple_entailment) = build_update_spec(by_subject, props, base, &id)?;
        let kind = if non_simple_entailment {
            TestKind::Skipped("entailment regime v1 裁剪（非 simple）")
        } else {
            kind
        };
        return Ok(Some(TestEntry {
            id,
            suite: suite.to_string(),
            kind,
            query: String::new(),
            data: vec![],
            graph_data: vec![],
            result: None,
            update: Some(spec),
            service_data: vec![],
        }));
    }

    let action = props
        .iter()
        .find(|q| q.p.0 == format!("{MF}action"))
        .ok_or_else(|| format!("entry {id} no mf:action"))?;
    let result = props
        .iter()
        .find(|q| q.p.0 == format!("{MF}result"))
        .map(|q| resolve_path(base, &term_string(&q.o)))
        .transpose()?;

    let query;
    let mut data = Vec::new();
    let mut graph_data = Vec::new();
    let mut service_data = Vec::new();
    let mut kind = kind;
    match &action.o {
        // 语法类：action 直接是查询文件 IRI
        Term::NamedNode(n) => query = resolve_path(base, &n.0)?,
        // 求值类：action 为 bnode，qt:query/qt:data/qt:graphData/sd:entailmentRegime
        Term::BlankNode(b) => {
            let aprops = by_subject
                .get(b)
                .ok_or_else(|| format!("entry {id} action bnode no props"))?;
            let q = aprops
                .iter()
                .find(|q| q.p.0 == format!("{QT}query"))
                .ok_or_else(|| format!("entry {id} no qt:query"))?;
            query = resolve_path(base, &term_string(&q.o))?;
            for d in aprops.iter().filter(|q| q.p.0 == format!("{QT}data")) {
                data.push(resolve_path(base, &term_string(&d.o))?);
            }
            for g in aprops.iter().filter(|q| q.p.0 == format!("{QT}graphData")) {
                let iri = term_string(&g.o);
                // 图名基址解析（批 J T5 基址子项，M-4）：相对 IRI 图名以 manifest 所在
                // 目录为基址解析为绝对路径串（与数据文档侧 base 注入同源一致——
                // 数据文档内 `<>` 空 IRI 解析为文档路径，两侧匹配图存在性）；
                // 绝对 http(s) IRI 图名保持原样（既有 1.1 用例图名，零回归）
                let name = if iri.contains("://") {
                    iri.clone()
                } else {
                    resolve_path(base, &iri)?
                };
                graph_data.push((name, resolve_path(base, &iri)?));
            }
            // 批 CE-A1：qt:serviceData bnode 族（SERVICE 套件端点→数据映射；
            // W3C 预期 harness 供端点——runner loopback 自宿主实现的输入）
            for sd in aprops
                .iter()
                .filter(|q| q.p.0 == format!("{QT}serviceData"))
            {
                if let Term::BlankNode(sb) = &sd.o {
                    if let Some(sprops) = by_subject.get(sb) {
                        let ep = sprops
                            .iter()
                            .find(|q| q.p.0 == format!("{QT}endpoint"))
                            .map(|q| term_string(&q.o));
                        let file = sprops
                            .iter()
                            .find(|q| q.p.0 == format!("{QT}data"))
                            .map(|q| resolve_path(base, &term_string(&q.o)))
                            .transpose()?;
                        if let (Some(ep), Some(file)) = (ep, file) {
                            service_data.push((ep, file));
                        }
                    }
                }
            }
            // entailment regime：非 ent:Simple 一律按设计裁剪跳过（v1 不做推理）
            if let Some(reg) = aprops
                .iter()
                .find(|q| q.p.0 == format!("{SD}entailmentRegime"))
            {
                let regimes: Vec<String> = match &reg.o {
                    Term::NamedNode(n) => vec![n.0.clone()],
                    _ => walk_list(by_subject, &reg.o)
                        .iter()
                        .map(term_string)
                        .collect(),
                };
                if regimes.iter().any(|r| r != &format!("{ENT}Simple")) {
                    kind = TestKind::Skipped("entailment regime v1 裁剪（非 simple）");
                }
            }
        }
        _ => return Ok(None),
    }
    Ok(Some(TestEntry {
        id,
        suite: suite.to_string(),
        kind,
        query,
        data,
        graph_data,
        result,
        update: None,
        service_data,
    }))
}

/// UpdateEvaluationTest 的 action/result bnode → UpdateTestSpec。
/// 返回 (spec, 是否非 simple entailment 降级)。
fn build_update_spec(
    by_subject: &HashMap<String, Vec<Quad>>,
    props: &[Quad],
    base: &Path,
    id: &str,
) -> Result<(UpdateTestSpec, bool), String> {
    let action = props
        .iter()
        .find(|q| q.p.0 == format!("{MF}action"))
        .ok_or_else(|| format!("entry {id} no mf:action"))?;
    let Term::BlankNode(ab) = &action.o else {
        return Err(format!("entry {id} update action not bnode"));
    };
    let aprops = by_subject
        .get(ab)
        .ok_or_else(|| format!("entry {id} action bnode no props"))?;
    let request = {
        let q = aprops
            .iter()
            .find(|q| q.p.0 == format!("{UT}request"))
            .ok_or_else(|| format!("entry {id} no ut:request"))?;
        resolve_path(base, &term_string(&q.o))?
    };
    let data = aprops
        .iter()
        .filter(|q| q.p.0 == format!("{UT}data"))
        .map(|d| resolve_path(base, &term_string(&d.o)))
        .collect::<Result<Vec<_>, String>>()?;
    let graph_data = collect_ut_graph_data(by_subject, aprops, base)?;
    // entailment regime：非 ent:Simple 降级（与查询类 build_entry 同口径）
    let mut non_simple = false;
    if let Some(reg) = aprops
        .iter()
        .find(|q| q.p.0 == format!("{SD}entailmentRegime"))
    {
        let regimes: Vec<String> = match &reg.o {
            Term::NamedNode(n) => vec![n.0.clone()],
            _ => walk_list(by_subject, &reg.o)
                .iter()
                .map(term_string)
                .collect(),
        };
        non_simple = regimes.iter().any(|r| r != &format!("{ENT}Simple"));
    }
    // mf:result：bnode（ut:data/ut:graphData；空 bnode [] = 空图状态期望）
    let mut result_data = Vec::new();
    let mut result_graph_data = Vec::new();
    if let Some(result) = props.iter().find(|q| q.p.0 == format!("{MF}result")) {
        if let Term::BlankNode(rb) = &result.o {
            if let Some(rprops) = by_subject.get(rb) {
                result_data = rprops
                    .iter()
                    .filter(|q| q.p.0 == format!("{UT}data"))
                    .map(|d| resolve_path(base, &term_string(&d.o)))
                    .collect::<Result<Vec<_>, String>>()?;
                result_graph_data = collect_ut_graph_data(by_subject, rprops, base)?;
            }
        }
    }
    Ok((
        UpdateTestSpec {
            request,
            data,
            graph_data,
            result_data,
            result_graph_data,
        },
        non_simple,
    ))
}

/// ut:graphData [ ut:graph <文件> ; rdfs:label "图名IRI" ] 列表收集 → (图名, 绝对路径)。
/// graphData bnode 存在但 ut:graph 或 rdfs:label 缺失属畸形条目 → 硬 Err（不静默丢弃）。
fn collect_ut_graph_data(
    by_subject: &HashMap<String, Vec<Quad>>,
    props: &[Quad],
    base: &Path,
) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for gd in props.iter().filter(|q| q.p.0 == format!("{UT}graphData")) {
        if let Term::BlankNode(gb) = &gd.o {
            let gprops = by_subject
                .get(gb)
                .ok_or_else(|| format!("ut:graphData bnode {gb} no props"))?;
            let file = gprops
                .iter()
                .find(|q| q.p.0 == format!("{UT}graph"))
                .map(|q| term_string(&q.o));
            let label = gprops
                .iter()
                .find(|q| q.p.0 == format!("{RDFS}label"))
                .map(|q| term_string(&q.o));
            match (file, label) {
                (Some(f), Some(l)) => out.push((l, resolve_path(base, &f)?)),
                _ => {
                    return Err(format!(
                        "ut:graphData bnode {gb} 畸形：ut:graph 或 rdfs:label 缺失"
                    ));
                }
            }
        }
    }
    Ok(out)
}

/// 测试类型分类：mf:Test* IRI → TestKind；无法分类（mf:Manifest 等）返回 None
fn classify(type_iri: &str) -> Option<TestKind> {
    let name = type_iri.rsplit('#').next().unwrap_or(type_iri);
    match name {
        "PositiveSyntaxTest11" | "PositiveSyntaxTest" => Some(TestKind::PositiveSyntax),
        "NegativeSyntaxTest11" | "NegativeSyntaxTest" => Some(TestKind::NegativeSyntax),
        "QueryEvaluationTest" => Some(TestKind::Eval),
        "NegativeEvaluationTest" => Some(TestKind::NegativeEval),
        "UpdateEvaluationTest" => Some(TestKind::UpdateEval),
        "PositiveUpdateSyntaxTest11" => Some(TestKind::PositiveUpdateSyntax),
        "NegativeUpdateSyntaxTest11" => Some(TestKind::NegativeUpdateSyntax),
        "ProtocolTest" | "GraphStoreProtocolTest" | "ServiceDescriptionTest" => {
            Some(TestKind::Skipped("Protocol/HTTP v1 裁剪"))
        }
        "CSVResultFormatTest" => Some(TestKind::Eval),
        _ => None,
    }
}

/// manifest 内 IRI 引用 → 本地绝对路径（canonicalize 规范化 + base 目录内前缀校验）。
/// 相对 IRI（多数）：base 拼接；绝对 http(s) IRI：取 path 末段文件名映射 base
/// （sparql11 各套件文件平铺在套件目录，无子目录层级）。
/// 深审 I-3（批 J 终审，2026-08-13）：canonicalize 消解 `..`/`.`/符号链接歧义，
/// 且解析结果须落在 base 目录内（`starts_with` 组件级比较）——否则 Err。
/// 面：测试基建（FROM 桥接以查询文档目录为基址读数据文件，此前可经相对 IRI
/// 读任意路径）；图名侧（graphData/装载）与查询侧同函数同源，规范化后双侧
/// 一致，匹配语义零变化。
fn resolve_path(base: &Path, iri: &str) -> Result<String, String> {
    let raw = if iri.contains("://") {
        let file = iri.rsplit('/').next().unwrap_or(iri);
        base.join(file)
    } else {
        base.join(iri)
    };
    let canonical = raw
        .canonicalize()
        .map_err(|e| format!("resolve {}: {e}", raw.display()))?;
    let canonical_base = base
        .canonicalize()
        .map_err(|e| format!("resolve base {}: {e}", base.display()))?;
    if !canonical.starts_with(&canonical_base) {
        return Err(format!(
            "resolve {}: path escapes manifest base {}",
            raw.display(),
            canonical_base.display()
        ));
    }
    Ok(canonical.to_string_lossy().into_owned())
}

fn group_by_subject(quads: &[Quad]) -> HashMap<String, Vec<Quad>> {
    let mut m: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        m.entry(term_string(&q.s)).or_default().push(q.clone());
    }
    m
}

fn subjects_with(by_subject: &HashMap<String, Vec<Quad>>, pred: &str) -> Vec<String> {
    by_subject
        .iter()
        .filter(|(_, qs)| qs.iter().any(|q| q.p.0 == pred))
        .map(|(s, _)| s.clone())
        .collect()
}

fn props_of(by_subject: &HashMap<String, Vec<Quad>>, subj: &str, pred: &str) -> Vec<Term> {
    by_subject
        .get(subj)
        .map(|qs| {
            qs.iter()
                .filter(|q| q.p.0 == pred)
                .map(|q| q.o.clone())
                .collect()
        })
        .unwrap_or_default()
}

fn term_string(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => b.clone(),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(_) => "<triple>".into(),
    }
}

/// RDF 列表遍历（rdf:first/rdf:rest 链至 rdf:nil）
fn walk_list(by_subject: &HashMap<String, Vec<Quad>>, head: &Term) -> Vec<Term> {
    let mut out = Vec::new();
    let mut cur = term_string(head);
    let nil = format!("{RDF}nil");
    while cur != nil {
        let props = match by_subject.get(&cur) {
            Some(p) => p,
            None => break,
        };
        if let Some(f) = props.iter().find(|q| q.p.0 == format!("{RDF}first")) {
            out.push(f.o.clone());
        }
        match props.iter().find(|q| q.p.0 == format!("{RDF}rest")) {
            Some(r) => cur = term_string(&r.o),
            None => break,
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 豁免台账（CONF-004）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Exemption {
    pub test_id: String,
    pub category: String,
    pub reason: String,
    /// 设计裁剪单类别（从 reason 末尾 `[[类别:xxx]]` 解析；命中 DESIGN_CUT_CATEGORIES 即单类别）
    pub design_cut: Option<String>,
}

/// 从 reason 末尾解析 `[[类别:xxx]]` 标记，返回 (净 reason, 单类别)。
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

/// 豁免台账：三列 `test_id \t category \t reason[[类别:xxx]]`（理由 ≥10 字符由 conf004 校验）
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

// ---------------------------------------------------------------------------
// 同构比较器（CONF-003 口径：移植批 C rena-rdf/tests/w3c_runner，保持两侧一致）
// ---------------------------------------------------------------------------

/// 图同构：无 bnode 多重集比较；有 bnode 回溯双射（n>10 退化记失败，防 O(n!) 超时）
pub fn isomorphic(a: &[Quad], b: &[Quad]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.is_empty() {
        return true;
    }
    let bnodes_a = collect_bnodes(a);
    if bnodes_a.is_empty() {
        let mut sa: Vec<String> = a.iter().map(canonical).collect();
        let mut sb: Vec<String> = b.iter().map(canonical).collect();
        sa.sort();
        sb.sort();
        return sa == sb;
    }
    let bnodes_b = collect_bnodes(b);
    if bnodes_a.len() != bnodes_b.len() || bnodes_a.len() > BNODE_BACKTRACK_LIMIT {
        return false;
    }
    let va: Vec<String> = bnodes_a.into_iter().collect();
    let vb: Vec<String> = bnodes_b.into_iter().collect();
    let mut map: HashMap<String, String> = HashMap::new();
    let mut used = HashSet::new();
    backtrack(a, b, &va, &vb, 0, &mut map, &mut used)
}

/// bnode 收集：扫 s/o 两位。Quad.g 为 Option<NamedNode>（类型上无 bnode 可能），
/// g 位无需入集——quad 级语义的 g 分量由 canonical/rename 承担（批 E C1）；
/// 批 Q1b：Triple 项成员递归（expr-01 锚——CONSTRUCT 产物的 triple term 内嵌
/// reifier bnode，顶层收集遗漏致同构判定假负）
fn collect_bnodes(qs: &[Quad]) -> HashSet<String> {
    let mut s = HashSet::new();
    for q in qs {
        collect_bnodes_term(&q.s, &mut s);
        collect_bnodes_term(&q.o, &mut s);
    }
    s
}

fn collect_bnodes_term(t: &Term, out: &mut HashSet<String>) {
    match t {
        Term::BlankNode(b) => {
            out.insert(b.clone());
        }
        Term::Triple(tt) => {
            collect_bnodes_term(tt.s(), out);
            collect_bnodes_term(tt.o(), out);
        }
        _ => {}
    }
}

/// quad 规范化：前置 g 分量（图名敏感，默认图记 DEFAULT；批 E C1——
/// UpdateEval 图状态比对须区分「同三元组落不同图」；两侧 g 全 None 时
/// 仅多一段恒定 "DEFAULT|" 前缀，既有 CONSTRUCT 三元组比对行为不变）
fn canonical(q: &Quad) -> String {
    format!(
        "{}|{}|{}|{}",
        q.g.as_ref().map(|n| n.0.as_str()).unwrap_or("DEFAULT"),
        norm_t(&q.s),
        q.p.0,
        norm_t(&q.o)
    )
}

/// bnode 重命名后的 quad 规范化：g 分量同 canonical（g 恒为 NamedNode 不参与重命名）
fn rename(q: &Quad, map: &HashMap<String, String>) -> String {
    let rt = |t: &Term| rename_term(t, map);
    format!(
        "{}|{}|{}|{}",
        q.g.as_ref().map(|n| n.0.as_str()).unwrap_or("DEFAULT"),
        rt(&q.s),
        q.p.0,
        rt(&q.o)
    )
}

/// 项级重命名（批 Q1b：Triple 成员递归——与 norm_t 的 `T|s|N|p|o` 格式同构，
/// 仅 bnode 叶走映射；未命中映射的 bnode 保原标签——backtrack 的 b 侧空调用同此）
fn rename_term(t: &Term, map: &HashMap<String, String>) -> String {
    match t {
        Term::BlankNode(b) => format!("B|{}", map.get(b).cloned().unwrap_or_else(|| b.clone())),
        Term::Triple(tt) => format!(
            "T|{}|N|{}|{}",
            rename_term(tt.s(), map),
            tt.p.0,
            rename_term(tt.o(), map)
        ),
        _ => norm_t(t),
    }
}

/// 项规范化：无 datatype 视作 xsd:string（RDF 1.1 语义等价）；lang tag 小写归一（大小写不敏感）。
/// 数值字面量按值规范化（integer 取 i64；decimal/double/float 取 f64 科学计数）——
/// DAWG 结果比较为数值值比较（`"32100"^^xsd:double` ≡ `"3.21E4"^^xsd:double`），
/// datatype 家族仍参与比较（integer ≠ decimal，词法形式不参与）。
fn norm_t(t: &Term) -> String {
    match t {
        Term::Literal(l) => norm_literal_parts(
            &l.lexical,
            l.datatype
                .as_ref()
                .map(|d| d.0.as_str())
                .unwrap_or("http://www.w3.org/2001/XMLSchema#string"),
            l.lang.as_deref().unwrap_or(""),
            l.dir.map(|d| d.as_str()).unwrap_or(""),
        ),
        Term::NamedNode(n) => format!("N|{}", n.0),
        Term::BlankNode(b) => format!("B|{}", b),
        // 批 Q1：triple term 递归归一（T|s|p|o——嵌套层同法）；
        // 批 Q1b：p 员补 N| 前缀与 srj/srx 期望侧（json_term_field/parse_srx_value
        // 的 uri 臂）同口径——批 Q1 裸 `tt.p.0` 致 results-* 族 16v16 假不匹配
        Term::Triple(tt) => format!("T|{}|N|{}|{}", norm_t(tt.s()), tt.p.0, norm_t(tt.o())),
    }
}

/// 字面量三元组（词法/datatype/lang）规范化——exec 侧（norm_t）与结果文件侧
/// （parse_srx_value/parse_srjson）共用，保证两侧数值值比较口径一致。
fn norm_literal_parts(lexical: &str, dt: &str, lang: &str, dir: &str) -> String {
    // 批 P（v2-H）：dir 非空 → datatype 语义为 rdf:dirLangString（RDF 1.2 概念层
    // 归一——期望侧 srj/srx 的 its:dir 与 exec 侧 Literal.dir 同维度比较）
    let dt = if !dir.is_empty() {
        "http://www.w3.org/1999/02/22-rdf-syntax-ns#dirLangString"
    } else {
        dt
    };
    let value_key = match dt {
        "http://www.w3.org/2001/XMLSchema#integer" => lexical
            .trim()
            .parse::<i64>()
            .map(|n| n.to_string())
            .unwrap_or_else(|_| lexical.to_string()),
        // decimal/double/float：f64 值 12 位有效数字规范化（吸收浮点求和误差，
        // 如 1.1+2.2+7.8 = 11.100000000000001 ≡ 11.1；DAWG 结果为数值值比较）
        "http://www.w3.org/2001/XMLSchema#decimal"
        | "http://www.w3.org/2001/XMLSchema#double"
        | "http://www.w3.org/2001/XMLSchema#float" => lexical
            .trim()
            .parse::<f64>()
            .map(|v| format!("{v:.12e}"))
            .unwrap_or_else(|_| lexical.to_string()),
        _ => lexical.to_string(),
    };
    format!("L|{}|{}|{}", value_key, dt, lang.to_lowercase())
}

fn backtrack(
    a: &[Quad],
    b: &[Quad],
    va: &[String],
    vb: &[String],
    i: usize,
    map: &mut HashMap<String, String>,
    used: &mut HashSet<String>,
) -> bool {
    if i == va.len() {
        let mut ra: Vec<String> = a.iter().map(|q| rename(q, map)).collect();
        let mut rb: Vec<String> = b.iter().map(|q| rename(q, &HashMap::new())).collect();
        ra.sort();
        rb.sort();
        return ra == rb;
    }
    for cand in vb {
        if used.contains(cand) {
            continue;
        }
        map.insert(va[i].clone(), cand.clone());
        used.insert(cand.clone());
        if backtrack(a, b, va, vb, i + 1, map, used) {
            return true;
        }
        map.remove(&va[i]);
        used.remove(cand);
    }
    false
}

// ---------------------------------------------------------------------------
// SPARQL Results 解析（.srx 手写最小 XML 抽取 / .srj serde_json）
// ---------------------------------------------------------------------------

/// 期望结果：SELECT 绑定行（变量→规范化项串）、CSV 绑定行或 ASK 布尔
#[derive(Debug, PartialEq)]
pub enum ExpectedResult {
    Rows(Vec<HashMap<String, String>>),
    Boolean(bool),
    Csv {
        vars: Vec<String>,
        rows: Vec<HashMap<String, String>>,
    },
}

/// 加载期望结果文件（按扩展名分派 .srx/.srj/.tsv/.csv）
pub fn load_expected(path: &str) -> Result<ExpectedResult, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {path}: {e}"))?;
    if path.ends_with(".srj") {
        parse_srjson(&bytes)
    } else if path.ends_with(".tsv") {
        parse_tsv(&bytes)
    } else if path.ends_with(".csv") {
        parse_csv(&bytes)
    } else {
        parse_srx(&bytes)
    }
}

/// 最小 SRX（SPARQL Results XML）解析：仅识别 boolean/result/binding/uri/bnode/literal/unbound。
/// 手滚标签扫描（不引 XML 依赖）；套件结果文件均为规整输出，不做完整 XML 校验。
fn parse_srx(bytes: &[u8]) -> Result<ExpectedResult, String> {
    let src = String::from_utf8_lossy(bytes).into_owned();
    if let Some(b) = extract_tag_body(&src, "boolean") {
        return Ok(ExpectedResult::Boolean(b.trim() == "true"));
    }
    let mut rows = Vec::new();
    let mut rest = src.as_str();
    while let Some((body, tail)) = take_tag_block(rest, "result") {
        let mut row = HashMap::new();
        let mut r = body;
        while let Some((attrs, bbody, btail)) = take_tag_block_attrs(r, "binding") {
            let name = extract_attr(&attrs, "name").unwrap_or_default();
            if let Some(v) = parse_srx_value(bbody) {
                row.insert(name, v);
            }
            r = btail;
        }
        rows.push(row);
        rest = tail;
    }
    Ok(ExpectedResult::Rows(rows))
}

/// binding 体内取第一个值标签（uri/bnode/literal/unbound），规范化为 norm_t 口径字符串
fn parse_srx_value(body: &str) -> Option<String> {
    // 批 Q1：SPARQL 1.2 srx triple 元素（<triple><subject>…递归）——子块级解析；
    // 批 Q1b：同名标签嵌套感知取块（results-tripleterms-1x 锚——朴素首闭合扫描把
    // 外层 </triple> 错配到内层闭合，object 截断退化成首个 uri）
    if let Some(tbody) = take_tag_block_balanced(body, "triple") {
        let sub = parse_srx_value_inner_tag(tbody.0, "subject");
        let prd = parse_srx_value_inner_tag(tbody.0, "predicate");
        let obj = parse_srx_value_inner_tag(tbody.0, "object");
        return Some(format!("T|{sub}|{prd}|{obj}"));
    }
    if let Some(u) = extract_tag_body(body, "uri") {
        return Some(format!("N|{}", xml_unescape(u.trim())));
    }
    if let Some(b) = extract_tag_body(body, "bnode") {
        return Some(format!("B|{}", b.trim()));
    }
    if let Some((attrs, lit, _)) = take_tag_block_attrs(body, "literal") {
        let dt = extract_attr(&attrs, "datatype")
            .unwrap_or_else(|| "http://www.w3.org/2001/XMLSchema#string".into());
        let lang = extract_attr(&attrs, "xml:lang")
            .or_else(|| extract_attr(&attrs, "lang"))
            .unwrap_or_default();
        // 批 P（v2-H）：SPARQL 1.2 Results XML 的 its:dir 属性
        let dir = extract_attr(&attrs, "its:dir").unwrap_or_default();
        return Some(norm_literal_parts(&xml_unescape(lit), &dt, &lang, &dir));
    }
    None // unbound 或空 binding
}

/// 最小 SRJ（SPARQL Results JSON）解析
fn parse_srjson(bytes: &[u8]) -> Result<ExpectedResult, String> {
    let v: serde_json::Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if let Some(b) = v.get("boolean").and_then(|b| b.as_bool()) {
        return Ok(ExpectedResult::Boolean(b));
    }
    let mut rows = Vec::new();
    if let Some(bindings) = v
        .get("results")
        .and_then(|r| r.get("bindings"))
        .and_then(|b| b.as_array())
    {
        for row in bindings {
            let mut out = HashMap::new();
            if let Some(obj) = row.as_object() {
                for (var, val) in obj {
                    let ty = val.get("type").and_then(|t| t.as_str()).unwrap_or("");
                    let value = val.get("value").and_then(|t| t.as_str()).unwrap_or("");
                    let canon = match ty {
                        "uri" => format!("N|{value}"),
                        "bnode" => format!("B|{value}"),
                        // 批 Q1：SPARQL 1.2 srj triple 值（递归子项）
                        "triple" => {
                            let tv = val.get("value").cloned().unwrap_or(serde_json::Value::Null);
                            let sub = json_term_field(&tv, "subject");
                            let prd = json_term_field(&tv, "predicate");
                            let obj = json_term_field(&tv, "object");
                            format!("T|{sub}|{prd}|{obj}")
                        }
                        "literal" | "typed-literal" => {
                            let dt = val
                                .get("datatype")
                                .and_then(|t| t.as_str())
                                .unwrap_or("http://www.w3.org/2001/XMLSchema#string");
                            let lang = val.get("xml:lang").and_then(|t| t.as_str()).unwrap_or("");
                            // 批 P（v2-H）：SPARQL 1.2 Results JSON 的 its:dir 键
                            let dir = val.get("its:dir").and_then(|t| t.as_str()).unwrap_or("");
                            norm_literal_parts(value, dt, lang, dir)
                        }
                        _ => continue,
                    };
                    out.insert(var.clone(), canon);
                }
            }
            rows.push(out);
        }
    }
    Ok(ExpectedResult::Rows(rows))
}

/// srx triple 子标签解析（批 Q1）：取 <subject>/<predicate>/<object> 块再走
/// parse_srx_value 归一（uri/bnode/literal 同法）；
/// 批 Q1b：triple 深度感知取块（results-tripleterms-1x 锚——包装内容的嵌套
/// <triple> 子树内含同名闭合标签，朴素首闭合会提前截断）
fn parse_srx_value_inner_tag(body: &str, tag: &str) -> String {
    take_wrapper_block(body, tag)
        .and_then(|(inner, _)| parse_srx_value(inner))
        .unwrap_or_default()
}

/// 包装标签（subject/predicate/object）深度感知取块：扫描中维护 <triple> 嵌套
/// 深度，只认深度 0 处的开/闭标签；包装标签不经 triple 不自嵌套，故开标签唯一。
fn take_wrapper_block<'a>(src: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    const T_OPEN: &str = "<triple";
    const T_CLOSE: &str = "</triple>";
    let mut depth = 0usize;
    let mut pos = 0usize;
    let mut content_start: Option<usize> = None;
    loop {
        // 下一事件 = 四种针的最早命中（`</triple>`/`<triple` 互不互含，闭标签针
        // 不会被开标签针误中——`</x>` 的 '<' 后随 '/'）
        let mut best: Option<(usize, u8)> = None;
        for (ev, kind) in [
            (src[pos..].find(T_OPEN).map(|x| x + pos), 0u8),
            (src[pos..].find(T_CLOSE).map(|x| x + pos), 1),
            (src[pos..].find(&open).map(|x| x + pos), 2),
            (src[pos..].find(&close).map(|x| x + pos), 3),
        ] {
            if let Some(p) = ev {
                if best.is_none_or(|(bp, _)| p < bp) {
                    best = Some((p, kind));
                }
            }
        }
        let (p, kind) = best?;
        match kind {
            0 => {
                depth += 1;
                pos = p + T_OPEN.len();
            }
            1 => {
                depth = depth.saturating_sub(1);
                pos = p + T_CLOSE.len();
            }
            2 => {
                let after = &src[p + open.len()..];
                let bounded = after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/');
                if bounded && depth == 0 && content_start.is_none() {
                    let gt = src[p..].find('>')? + p;
                    content_start = Some(gt + 1);
                    pos = gt + 1;
                } else {
                    pos = p + open.len();
                }
            }
            _ => {
                if depth == 0 {
                    if let Some(cs) = content_start {
                        return Some((&src[cs..p], &src[p + close.len()..]));
                    }
                }
                pos = p + close.len();
            }
        }
    }
}

/// 同名标签嵌套感知取块（批 Q1b：srx triple 元素可自嵌套——results-tripleterms-1x
/// 锚；subject/predicate/object 不会自嵌套，仍走朴素 take_tag_block）。
/// 开标签边界规约同 take_tag_block_attrs（空白/`>`/`/` 收尾）；嵌套计数只认
/// `<tag`/`</tag>` 原始针（`</tag>` 不含 `<tag` 子串，无自干扰）。
fn take_tag_block_balanced<'a>(src: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut from = 0usize;
    let (body_start, mut pos) = loop {
        let start = src[from..].find(&open)? + from;
        let after = &src[start + open.len()..];
        let bounded = after
            .chars()
            .next()
            .is_some_and(|c| c.is_whitespace() || c == '>' || c == '/');
        if bounded {
            let open_end = src[start..].find('>')? + start;
            break (open_end + 1, open_end + 1);
        }
        from = start + open.len();
    };
    let mut depth = 1usize;
    loop {
        let next_open = src[pos..].find(&open).map(|x| x + pos);
        let next_close = src[pos..].find(&close).map(|x| x + pos);
        let c = next_close?;
        match next_open {
            Some(o) if o < c => {
                depth += 1;
                pos = o + open.len();
            }
            _ => {
                depth -= 1;
                if depth == 0 {
                    return Some((&src[body_start..c], &src[c + close.len()..]));
                }
                pos = c + close.len();
            }
        }
    }
}

/// srj triple 子项归一（批 Q1）：{"type":"uri"/"bnode"/"literal"/"triple",...}
fn json_term_field(v: &serde_json::Value, key: &str) -> String {
    let t = v.get(key).cloned().unwrap_or(serde_json::Value::Null);
    let ty = t.get("type").and_then(|x| x.as_str()).unwrap_or("");
    let value = t.get("value").and_then(|x| x.as_str()).unwrap_or("");
    match ty {
        "uri" => format!("N|{value}"),
        "bnode" => format!("B|{value}"),
        "literal" | "typed-literal" => {
            let dt = t
                .get("datatype")
                .and_then(|x| x.as_str())
                .unwrap_or("http://www.w3.org/2001/XMLSchema#string");
            let lang = t.get("xml:lang").and_then(|x| x.as_str()).unwrap_or("");
            let dir = t.get("its:dir").and_then(|x| x.as_str()).unwrap_or("");
            norm_literal_parts(value, dt, lang, dir)
        }
        "triple" => {
            // 批 Q1b：嵌套 triple 递归先下钻 "value"（顶层臂批 Q1 已正确，递归臂
            // 遗漏致 results-tripleterms-1j 嵌套层产出 `T|||` 空段）
            let tv = t.get("value").cloned().unwrap_or(serde_json::Value::Null);
            let sub = json_term_field(&tv, "subject");
            let prd = json_term_field(&tv, "predicate");
            let obj = json_term_field(&tv, "object");
            format!("T|{sub}|{prd}|{obj}")
        }
        _ => String::new(),
    }
}

/// 取首个 `<tag ...>...</tag>` 块，返回 (body, 剩余串)
fn take_tag_block<'a>(src: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    take_tag_block_attrs(src, tag).map(|(_, body, tail)| (body, tail))
}

/// 取首个 `<tag ...>...</tag>` 块，返回 (开标签属性段, body, 剩余串)。
/// 开标签须以空白/`>`/`/` 收尾（防 `<results>` 误匹配 `<result`）；不匹配则向后继续扫描。
fn take_tag_block_attrs<'a>(src: &'a str, tag: &str) -> Option<(String, &'a str, &'a str)> {
    let open = format!("<{tag}");
    let mut from = 0;
    loop {
        let start = src[from..].find(&open)? + from;
        let after = &src[start + open.len()..];
        match after.chars().next() {
            Some(c) if c.is_whitespace() || c == '>' || c == '/' => {
                let gt = after.find('>')?;
                let attrs = after[..gt].to_string();
                if attrs.trim_end().ends_with('/') {
                    // 自闭合标签 <tag/>：空 body
                    return Some((attrs, "", &after[gt + 1..]));
                }
                let body_start = &after[gt + 1..];
                let close = format!("</{tag}>");
                let end = body_start.find(&close)?;
                return Some((attrs, &body_start[..end], &body_start[end + close.len()..]));
            }
            // `<resultX`/`<results` 等前缀误匹配：从本处后继续找
            _ => from = start + open.len(),
        }
    }
}

/// 取首个 `<tag...>...</tag>` 的 body（不含属性）
fn extract_tag_body<'a>(src: &'a str, tag: &str) -> Option<&'a str> {
    take_tag_block(src, tag).map(|(body, _)| body)
}

/// 从开标签属性段抽取 `name="value"`（支持单/双引号）
fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    for quote in ['"', '\''] {
        let pat = format!("{name}={quote}");
        if let Some(idx) = attrs.find(&pat) {
            let rest = &attrs[idx + pat.len()..];
            if let Some(end) = rest.find(quote) {
                return Some(xml_unescape(&rest[..end]));
            }
        }
    }
    None
}

/// XML 预定义实体反转义（&lt; &gt; &amp; &quot; &apos;）
fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

// ---------------------------------------------------------------------------
// 单条测试执行
// ---------------------------------------------------------------------------

/// 跑单条测试：Ok(()) = 通过；Err(msg) = 失败原因。
/// Skipped 类由调用方分流，不应进本函数。
pub fn run_entry(e: &TestEntry) -> Result<(), String> {
    // Update 求值不需要 e.query（请求在 update spec 内），先行分派
    if e.kind == TestKind::UpdateEval {
        return run_update_eval(e);
    }
    if let TestKind::Skipped(_) = e.kind {
        return Err("Skipped 类不应进 run_entry".into());
    }
    let query_text =
        std::fs::read_to_string(&e.query).map_err(|err| format!("read query: {err}"))?;
    match e.kind {
        TestKind::PositiveSyntax => parse_query(&query_text)
            .map(|_| ())
            .map_err(|err| format!("正语法应解析成功: {err}")),
        TestKind::NegativeSyntax => match parse_query(&query_text) {
            Err(_) => Ok(()),
            Ok(_) => Err("负语法应解析失败却成功".into()),
        },
        TestKind::PositiveUpdateSyntax => crate::parser::parse_update(&query_text)
            .map(|_| ())
            .map_err(|err| format!("正 Update 语法应解析成功: {err}")),
        TestKind::NegativeUpdateSyntax => match crate::parser::parse_update(&query_text) {
            Err(_) => Ok(()),
            Ok(_) => Err("负 Update 语法应解析失败却成功".into()),
        },
        TestKind::NegativeEval => match eval_query(e, &query_text) {
            Err(_) => Ok(()),
            Ok(_) => Err("负求值应报错却成功".into()),
        },
        TestKind::Eval => {
            let actual = eval_query(e, &query_text)?;
            let result_path = e
                .result
                .as_ref()
                .ok_or_else(|| "Eval 缺 mf:result".to_string())?;
            // 批 Q1b（ADR-Q1b-5①）：期望图装载走 rdf12 模式分派（construct/expr 期望
            // .ttl 含 reified/triple term 形态——`bad subject: LtLt` 锚）
            compare_results(&actual, result_path, is_rdf12_entry(e))
        }
        TestKind::UpdateEval | TestKind::Skipped(_) => unreachable!("上文已分派"),
    }
}

/// 1.2 套件树判定（批 P）：entry 的查询文件路径含 w3c-sparql12 目录标记
///（vendored 结构钉版；1.1 树路径不含——装载面分流据此，零启发式猜测内容）
fn is_rdf12_entry(e: &TestEntry) -> bool {
    e.query.replace('\\', "/").contains("w3c-sparql12")
}

/// 解析 + 翻译 + 装载数据 + 执行（catch_unwind 隔离单条 panic 不炸全测，对齐批 C）
fn eval_query(e: &TestEntry, query_text: &str) -> Result<QueryResult, String> {
    // 查询文档基址注入（批 J T5 基址子项，M-4）：以查询文件所在目录为 base 前置
    // BASE 声明（SPARQL 规范：查询文档 base = 文档位置）——查询内相对 IRI 图名
    // （如 exists03 的 GRAPH <exists02.ttl> / subquery02/03 的图变量值）解析为绝对
    // 路径串，与装载侧图名（resolve_path，同源一致）匹配；查询自带 BASE 声明
    // collect_prologue「最后胜出」覆盖注入值（自声明的文档外基址优先）
    let qdir = std::path::Path::new(&e.query)
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_default();
    let base_dir = format!("{}{}", qdir.display(), std::path::MAIN_SEPARATOR);
    let full_query = format!("BASE <{base_dir}>\n{query_text}");
    let q = parse_query(&full_query).map_err(|err| err.to_string())?;
    let alg = algebra::translate(&q).map_err(|err| err.to_string())?;
    let ds = build_dataset(e, is_rdf12_entry(e))?;
    // 批 J T3：FROM/FROM NAMED 数据集子句桥接——查询内相对 IRI（如
    // constructwhere04 的 <data.ttl>）以查询文档目录为基址解析，文件装载为
    // 「查询内原样 IRI 串」命名的图，供执行器数据集 override（execute_algebra_full
    // 读 alg.dataset，ADR-J5）作为 FROM 默认图/命名图读取；无数据集子句零开销
    if !q.dataset.default.is_empty() || !q.dataset.named.is_empty() {
        let base = std::path::Path::new(&e.query)
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default();
        let mut tx = ds.begin_write().map_err(|err| err.to_string())?;
        for iri in q.dataset.default.iter().chain(q.dataset.named.iter()) {
            match resolve_path(&base, iri) {
                Ok(path) => {
                    for mut quad in load_data_file_mode(&path, is_rdf12_entry(e))? {
                        quad.g = Some(NamedNode::new(iri.clone()));
                        tx.insert(&quad).map_err(|err| err.to_string())?;
                    }
                }
                Err(err) => {
                    // 若数据集已由 qt:data (.trig/.nq) 或 qt:graphData 预装命名图，
                    // FROM / FROM NAMED 仅作图视图筛选，不必强求同名本地文件存在
                    let has_preloaded_named = ds
                        .default_graph()
                        .map(|g| g.named_graphs().next().is_some())
                        .unwrap_or(false);
                    if !has_preloaded_named {
                        return Err(err);
                    }
                }
            }
        }
        tx.commit().map_err(|err| err.to_string())?;
    }
    // 批 CE-A1（P3 #4）：qt:serviceData 非空 = SERVICE 套件条目——构造
    // loopback 自宿主 ServiceExecutor 注入（嵌套 SERVICE 经同一 hub 递归）
    if !e.service_data.is_empty() {
        let hub = W3cServiceHub::load(&e.service_data, is_rdf12_entry(e))?;
        let cfg = crate::exec::ExecConfig {
            service_executor: Some(std::sync::Arc::new(hub)),
            ..crate::exec::ExecConfig::default()
        };
        let rows = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            crate::exec::execute_algebra_with_config(&ds, &alg, &cfg)
        }))
        .map_err(|_| "执行 panic".to_string())?
        .map_err(|err: QueryError| err.to_string())?;
        // 与 execute_query 同口径：Select 形态包装（SERVICE 套件全为 SELECT）
        return Ok(QueryResult::Select(rows));
    }
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute_query(&ds, &alg)))
        .map_err(|_| "执行 panic".to_string())?
        .map_err(|err: QueryError| err.to_string())
}

/// 批 CE-A1（P3 #4 移门回拉）：W3C SERVICE 套件 loopback 端点服务——
/// endpoint IRI → 独立 MemoryDataset（qt:serviceData 声明装载）；收到的
/// 查询文本用 rena 自身求值（嵌套 SERVICE 经同一 hub 递归注入——
/// service3/service6 形态）。零网络：manifest 声明的端点表是唯一可达集
///（未注册端点 = Err，由 SILENT 语义裁决——service6/7 invalid.endpoint 锚）
struct W3cServiceHub {
    endpoints: std::collections::HashMap<String, MemoryDataset>,
}

impl W3cServiceHub {
    fn load(service_data: &[(String, String)], rdf12: bool) -> Result<Self, String> {
        let mut endpoints = std::collections::HashMap::new();
        for (ep, file) in service_data {
            let ds = MemoryDataset::new(1);
            let mut tx = ds.begin_write().map_err(|err| err.to_string())?;
            for q in load_data_file_mode(file, rdf12)? {
                tx.insert(&q).map_err(|err| err.to_string())?;
            }
            tx.commit().map_err(|err| err.to_string())?;
            endpoints.insert(ep.clone(), ds);
        }
        Ok(Self { endpoints })
    }
}

impl crate::exec::service::ServiceExecutor for W3cServiceHub {
    fn execute(
        &self,
        endpoint: &str,
        query: &str,
    ) -> Result<Vec<crate::exec::Bindings>, crate::error::ExprError> {
        let ds = self.endpoints.get(endpoint).ok_or_else(|| {
            crate::error::ExprError::Value(format!("SERVICE 端点未注册: {endpoint}"))
        })?;
        let q = parse_query(query)
            .map_err(|e| crate::error::ExprError::Value(format!("远端查询解析失败: {e}")))?;
        let alg = algebra::translate(&q)
            .map_err(|e| crate::error::ExprError::Value(format!("远端翻译失败: {e}")))?;
        let cfg = crate::exec::ExecConfig {
            service_executor: Some(std::sync::Arc::new(Self {
                endpoints: self
                    .endpoints
                    .iter()
                    .map(|(k, v)| (k.clone(), clone_dataset(v)))
                    .collect(),
            })),
            ..crate::exec::ExecConfig::default()
        };
        crate::exec::execute_algebra_with_config(ds, &alg, &cfg)
            .map_err(|e| crate::error::ExprError::Value(format!("远端执行失败: {e}")))
    }
}

/// MemoryDataset 无克隆面（主会话核验）——嵌套 SERVICE 递归注入时以
/// quad 复制重建同数据视图（套件数据规模为十条级，复制无开销）
fn clone_dataset(ds: &MemoryDataset) -> MemoryDataset {
    let out = MemoryDataset::new(1);
    if let Ok(g) = ds.default_graph() {
        let quads: Vec<Quad> = g.quads(None, None, None).collect();
        if let Ok(mut tx) = out.begin_write() {
            for q in quads {
                let _ = tx.insert(&q);
            }
            let _ = tx.commit();
        }
    }
    out
}

/// Update 求值：装载初始图状态 → parse_update/execute_update（catch_unwind 隔离 panic，
/// 对齐批 D）→ 导出全图状态（默认图 + 全部命名图）→ 与期望图状态同构比较
/// （bnode 同构比较器复用批 C 移植的 isomorphic，口径与批 C/批 D 一致）
fn run_update_eval(e: &TestEntry) -> Result<(), String> {
    let spec = e
        .update
        .as_ref()
        .ok_or_else(|| "UpdateEval 缺 update spec".to_string())?;
    let request =
        std::fs::read_to_string(&spec.request).map_err(|err| format!("read request: {err}"))?;
    let ds = MemoryDataset::new(1);
    let rdf12 = spec.request.replace('\\', "/").contains("w3c-sparql12");
    load_state_mode(&ds, &spec.data, &spec.graph_data, rdf12)?;
    let upd =
        crate::parser::parse_update(&request).map_err(|err| format!("parse update: {err}"))?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        crate::update::execute_update(&ds, &upd)
    }))
    .map_err(|_| "update 执行 panic".to_string())?
    .map_err(|err| format!("execute update: {err}"))?;
    let actual = dump_state(&ds)?;
    let mut expected = Vec::new();
    // 批 Q1b（ADR-Q1b-5①）：期望侧图状态同走 rdf12 装载模式（初始侧批 P 已螺纹，
    // 期望侧 update-1/2 期望 .trig 含 reified 形态——`bad subject: LtLt` 锚）
    for path in &spec.result_data {
        expected.extend(load_data_file_mode(path, rdf12)?);
    }
    for (name, path) in &spec.result_graph_data {
        for mut q in load_data_file_mode(path, rdf12)? {
            q.g = Some(NamedNode::new(name.clone()));
            expected.push(q);
        }
    }
    if isomorphic(&actual, &expected) {
        Ok(())
    } else {
        Err(format!(
            "图状态非同构（actual {} quads vs expected {} quads）",
            actual.len(),
            expected.len()
        ))
    }
}

/// 装载初始图状态（ut:data 默认图 + ut:graphData 命名图，图名取 rdfs:label 原始 IRI）
/// 批 P：装载面统一入 rdf12 模式臂（1.1 调用方传 false——旧 load_state 行为逐字）
fn load_state_mode(
    ds: &MemoryDataset,
    data: &[String],
    graph_data: &[(String, String)],
    rdf12: bool,
) -> Result<(), String> {
    let mut tx = ds.begin_write().map_err(|err| err.to_string())?;
    for path in data {
        for q in load_data_file_mode(path, rdf12)? {
            tx.insert(&q).map_err(|err| err.to_string())?;
        }
    }
    for (name, path) in graph_data {
        for mut q in load_data_file_mode(path, rdf12)? {
            q.g = Some(NamedNode::new(name.clone()));
            tx.insert(&q).map_err(|err| err.to_string())?;
        }
    }
    tx.commit().map_err(|err| err.to_string())
}

/// 全图状态导出（默认图 + 全部命名图，g 标注齐全）
fn dump_state(ds: &MemoryDataset) -> Result<Vec<Quad>, String> {
    let g = ds.default_graph().map_err(|err| err.to_string())?;
    let mut out: Vec<Quad> = g.quads(None, None, None).collect();
    for gn in g.named_graphs() {
        out.extend(g.quads_in_graph(&gn, None, None, None));
    }
    Ok(out)
}

/// 装载 qt:data（默认图）+ qt:graphData（命名图，图名取 manifest 原始 IRI 字符串）
fn build_dataset(e: &TestEntry, rdf12: bool) -> Result<MemoryDataset, String> {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().map_err(|err| err.to_string())?;
    for path in &e.data {
        for q in load_data_file_mode(path, rdf12)? {
            tx.insert(&q).map_err(|err| err.to_string())?;
        }
    }
    for (graph_name, path) in &e.graph_data {
        for mut q in load_data_file_mode(path, rdf12)? {
            q.g = Some(NamedNode::new(graph_name.clone()));
            tx.insert(&q).map_err(|err| err.to_string())?;
        }
    }
    tx.commit().map_err(|err| err.to_string())?;
    Ok(ds)
}

/// 数据文件按扩展名分派解析（.ttl/.nt/.trig/.rdf；catch_unwind 隔离解析 panic）。
/// 基址注入（批 J T5 M-4）：以数据文档所在路径为 base（`file://` 形式不引入——
/// 与图名侧 resolve_path 产出的路径串一致即可），文档内空/相对 IRI 解析为文档
/// 自身位置（如 exists-graph-variable.ttl 的 `:s1 :p <> .` → 图名匹配）。N-Triples
/// 语法不允许相对 IRI，无需注入。
/// 批 P（v2-A 数据面就绪）：rdf12=true 时走 RDF 1.2 解析器族（Turtle-star/NT-star
/// 1.2 通路——`{| |}`/`<<( )>>`/`@en--ltr` 数据文件装载，如 lang-basedir/data-lang.ttl）；
/// false = 1.1 解析器逐字不动（1.1 套件零退化铁线）。entry 归属 1.2 套件树由
/// run_entry 按查询路径判定（w3c-sparql12 目录标记）。批 Q1b：期望图/图状态两侧
/// 调用点已全部螺纹 rdf12，旧 false 包装退役。
fn load_data_file_mode(path: &str, rdf12: bool) -> Result<Vec<Quad>, String> {
    let bytes = std::fs::read(path).map_err(|err| format!("read {path}: {err}"))?;
    let parser: &dyn RdfParser = if path.ends_with(".nt") {
        if rdf12 {
            &rena_rdf::parser::ntriples_star::NTriplesStarParser
        } else {
            &NTriplesParser
        }
    } else if path.ends_with(".trig") {
        // 批 Q1：TriG 期望/数据文件（eval-triple-terms graphs 系 data-4.trig 等）
        if rdf12 {
            &rena_rdf::parser::trig::TriGStarParser
        } else {
            &rena_rdf::parser::trig::TriGParser
        }
    } else if path.ends_with(".rdf") {
        &RdfXmlParser
    } else if rdf12 {
        &rena_rdf::parser::turtle_star::TurtleStarParser
    } else {
        &TurtleParser
    };
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        parser
            .parse_with_base(&bytes, Some(path))
            .collect::<Result<Vec<Quad>, _>>()
    }))
    .map_err(|_| format!("parse panic: {path}"))?
    .map_err(|err| format!("parse {path}: {err}"))
}

/// 结果比较：.srx/.srj → SELECT 绑定多重集或 ASK 布尔；.ttl → 图同构。
/// SELECT 为多重集比较（v1 不校验 ORDER BY 顺序——顺序敏感比对留 v2，报告登记）；
/// DISTINCT/REDUCED 的集合语义差集由多重集比较天然覆盖（v1 从宽，报告登记）。
fn compare_results(actual: &QueryResult, result_path: &str, rdf12: bool) -> Result<(), String> {
    if result_path.ends_with(".ttl") || result_path.ends_with(".nt") {
        if result_path.ends_with(".ttl") && matches!(actual, QueryResult::Select(_)) {
            if let Some(want) = try_parse_result_set_ttl(result_path, rdf12)? {
                return compare_select_rows(actual, &want);
            }
        }
        // 批 Q1b（ADR-Q1b-5①）：rdf12 螺纹（construct/expr 期望 .ttl 含 reified/
        // triple term 形态——`bad subject: LtLt` 锚）；1.1 调用方传 false 逐字旧行为
        let expected = load_data_file_mode(result_path, rdf12)?;
        let quads = match actual {
            QueryResult::Construct(qs) | QueryResult::Describe(qs) => qs.clone(),
            _ => return Err("结果文件为图格式但查询形态非 CONSTRUCT/DESCRIBE".into()),
        };
        if isomorphic(&quads, &expected) {
            Ok(())
        } else {
            Err(format!(
                "图非同构（actual {} quads vs expected {} quads）",
                quads.len(),
                expected.len()
            ))
        }
    } else {
        match (load_expected(result_path)?, actual) {
            (ExpectedResult::Boolean(want), QueryResult::Ask(got)) => {
                if want == *got {
                    Ok(())
                } else {
                    Err(format!("ASK 布尔不符（want {want} got {got}）"))
                }
            }
            (ExpectedResult::Rows(want), QueryResult::Select(_)) => {
                compare_select_rows(actual, &want)
            }
            (
                ExpectedResult::Csv {
                    vars: want_vars,
                    rows: want,
                },
                QueryResult::Select(rows),
            ) => {
                let csv_text = crate::results::to_select_csv(&want_vars, rows);
                if !csv_text.ends_with("\r\n") {
                    return Err("CSV 输出未按 RFC 4180 以 CRLF 收尾".into());
                }
                let ExpectedResult::Csv {
                    vars: got_vars,
                    rows: got,
                } = parse_csv(csv_text.as_bytes())?
                else {
                    return Err("内部 CSV 回读解析错配".into());
                };
                if got_vars != want_vars {
                    return Err(format!(
                        "CSV 表头不符（got {got_vars:?} vs want {want_vars:?}）"
                    ));
                }
                if rows_multiset_eq(&got, &want) {
                    Ok(())
                } else {
                    Err(format!(
                        "CSV 行多重集不符（actual {} 行 vs expected {} 行）\n  actual: {}\n  expect: {}",
                        got.len(),
                        want.len(),
                        dump_rows(&got),
                        dump_rows(&want),
                    ))
                }
            }
            (want, got) => Err(format!(
                "结果形态错配（expected {} vs actual {}）",
                match want {
                    ExpectedResult::Boolean(_) => "boolean",
                    ExpectedResult::Rows(_) | ExpectedResult::Csv { .. } => "rows",
                },
                match got {
                    QueryResult::Select(_) => "select",
                    QueryResult::Ask(_) => "ask",
                    QueryResult::Construct(_) => "construct",
                    QueryResult::Describe(_) => "describe",
                }
            )),
        }
    }
}

fn compare_select_rows(
    actual: &QueryResult,
    want: &[HashMap<String, String>],
) -> Result<(), String> {
    let QueryResult::Select(rows) = actual else {
        return Err("内部错配：非 Select 结果".into());
    };
    let got: Vec<HashMap<String, String>> = rows
        .iter()
        .map(|r| r.iter().map(|(v, t)| (v.clone(), norm_t(t))).collect())
        .collect();
    if rows_multiset_eq(&got, want) {
        Ok(())
    } else {
        Err(format!(
            "绑定多重集不符（actual {} 行 vs expected {} 行）\n  actual: {}\n  expect: {}",
            got.len(),
            want.len(),
            dump_rows(&got),
            dump_rows(want),
        ))
    }
}

/// 解析 DAWG Turtle ResultSet（`rs:ResultSet`）为规范化行集（非 ResultSet 图返回 None）
fn try_parse_result_set_ttl(
    result_path: &str,
    rdf12: bool,
) -> Result<Option<Vec<HashMap<String, String>>>, String> {
    const RS: &str = "http://www.w3.org/2001/sw/DataAccess/tests/result-set#";
    let bytes = std::fs::read(result_path).map_err(|e| format!("read {result_path}: {e}"))?;
    let canon = std::path::Path::new(result_path)
        .canonicalize()
        .map_err(|e| format!("canonicalize {result_path}: {e}"))?;
    let dir = canon.parent().unwrap_or_else(|| Path::new(""));
    let base_dir = format!("{}{}", dir.display(), std::path::MAIN_SEPARATOR);
    let parser: &dyn RdfParser = if rdf12 {
        &rena_rdf::parser::turtle_star::TurtleStarParser
    } else {
        &TurtleParser
    };
    let quads: Vec<Quad> = parser
        .parse_with_base(&bytes, Some(&base_dir))
        .collect::<Result<_, _>>()
        .map_err(|e| format!("parse {result_path}: {e}"))?;
    let by_subject = group_by_subject(&quads);
    let type_iri = format!("{RDF}type");
    let rs_type = format!("{RS}ResultSet");
    let rs_root = by_subject.iter().find_map(|(s, qs)| {
        qs.iter()
            .any(|q| q.p.0 == type_iri && matches!(&q.o, Term::NamedNode(n) if n.0 == rs_type))
            .then(|| s.clone())
    });
    let Some(root) = rs_root else {
        return Ok(None);
    };
    let mut rows = Vec::new();
    for sol in props_of(&by_subject, &root, &format!("{RS}solution")) {
        let sol_key = term_string(&sol);
        let mut row = HashMap::new();
        for bnode in props_of(&by_subject, &sol_key, &format!("{RS}binding")) {
            let bkey = term_string(&bnode);
            let var = props_of(&by_subject, &bkey, &format!("{RS}variable"))
                .into_iter()
                .next()
                .map(|t| term_string(&t));
            let val = props_of(&by_subject, &bkey, &format!("{RS}value"))
                .into_iter()
                .next();
            if let (Some(v), Some(t)) = (var, val) {
                row.insert(v, norm_t(&t));
            }
        }
        rows.push(row);
    }
    Ok(Some(rows))
}

/// 最小 SPARQL Results CSV 解析（RFC 4180：引号包覆、`""` 转义、`_:b` bnode 标记）
fn parse_csv(bytes: &[u8]) -> Result<ExpectedResult, String> {
    let src = String::from_utf8_lossy(bytes);
    let records = parse_csv_records(&src)?;
    let Some((vars, body)) = records.split_first() else {
        return Err("empty CSV results".into());
    };
    let mut rows = Vec::with_capacity(body.len());
    for rec in body {
        if rec.len() != vars.len() {
            return Err(format!(
                "CSV row arity {} != header {}",
                rec.len(),
                vars.len()
            ));
        }
        let mut row = HashMap::new();
        for (var, cell) in vars.iter().zip(rec.iter()) {
            if cell.is_empty() {
                continue;
            }
            let val = if cell.starts_with("_:") {
                format!("B|{cell}")
            } else {
                format!("C|{cell}")
            };
            row.insert(var.clone(), val);
        }
        rows.push(row);
    }
    Ok(ExpectedResult::Csv {
        vars: vars.clone(),
        rows,
    })
}

fn parse_csv_records(src: &str) -> Result<Vec<Vec<String>>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut records = Vec::new();
    let mut cur_rec = Vec::new();
    let mut cur_field = String::new();
    let mut i = 0;
    let mut in_field = false;
    while i < chars.len() {
        let c = chars[i];
        if in_field {
            if c == '"' {
                if i + 1 < chars.len() && chars[i + 1] == '"' {
                    cur_field.push('"');
                    i += 2;
                } else {
                    in_field = false;
                    i += 1;
                }
            } else {
                cur_field.push(c);
                i += 1;
            }
        } else if c == '"' && cur_field.is_empty() {
            in_field = true;
            i += 1;
        } else if c == ',' {
            cur_rec.push(std::mem::take(&mut cur_field));
            i += 1;
        } else if c == '\r' || c == '\n' {
            if c == '\r' && i + 1 < chars.len() && chars[i + 1] == '\n' {
                i += 2;
            } else {
                i += 1;
            }
            cur_rec.push(std::mem::take(&mut cur_field));
            records.push(std::mem::take(&mut cur_rec));
        } else {
            cur_field.push(c);
            i += 1;
        }
    }
    if in_field {
        return Err("unterminated quoted CSV field".into());
    }
    if !cur_field.is_empty() || !cur_rec.is_empty() {
        cur_rec.push(cur_field);
        records.push(cur_rec);
    }
    Ok(records)
}

/// 最小 SPARQL Results TSV 解析（`?var` 表头 + TAB 分列 + SPARQL 项词法归一）
fn parse_tsv(bytes: &[u8]) -> Result<ExpectedResult, String> {
    let src = String::from_utf8_lossy(bytes);
    let mut lines: Vec<&str> = src
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    let Some((hdr, body)) = lines.split_first() else {
        return Err("empty TSV results".into());
    };
    let vars: Vec<String> = hdr
        .split('\t')
        .map(|h| h.trim().trim_start_matches(['?', '$']).to_string())
        .collect();
    let mut rows = Vec::with_capacity(body.len());
    for line in body {
        let cells: Vec<&str> = line.split('\t').collect();
        if cells.len() != vars.len() {
            return Err(format!(
                "TSV row arity {} != header {}",
                cells.len(),
                vars.len()
            ));
        }
        let mut row = HashMap::new();
        for (var, cell) in vars.iter().zip(cells.iter()) {
            if cell.is_empty() {
                continue;
            }
            row.insert(var.clone(), parse_tsv_term(cell)?);
        }
        rows.push(row);
    }
    Ok(ExpectedResult::Rows(rows))
}

fn parse_tsv_term(raw: &str) -> Result<String, String> {
    let cell = raw.trim();
    if cell.starts_with('<') && cell.ends_with('>') && cell.len() >= 2 {
        return Ok(format!("N|{}", &cell[1..cell.len() - 1]));
    }
    if cell.starts_with("_:") {
        return Ok(format!("B|{cell}"));
    }
    if cell.starts_with("<<(") && cell.ends_with(")>>") {
        let inner = cell[3..cell.len() - 3].trim();
        let parts = split_tsv_triple_parts(inner)?;
        let s = parse_tsv_term(parts.0)?;
        let p = parts.1.trim();
        let p_iri = if p.starts_with('<') && p.ends_with('>') && p.len() >= 2 {
            format!("N|{}", &p[1..p.len() - 1])
        } else {
            return Err(format!("invalid TSV triple predicate: {p}"));
        };
        let o = parse_tsv_term(parts.2)?;
        return Ok(format!("T|{s}|{p_iri}|{o}"));
    }
    if cell.starts_with('"') || cell.starts_with('\'') {
        let q = cell.chars().next().unwrap();
        let (lex, rest) = unescape_tsv_quoted(cell, q)?;
        let rest = rest.trim();
        if rest.is_empty() {
            return Ok(norm_literal_parts(
                &lex,
                "http://www.w3.org/2001/XMLSchema#string",
                "",
                "",
            ));
        } else if let Some(tag) = rest.strip_prefix('@') {
            let (base, dir) = rena_rdf::term::split_lang_dir(tag).map_err(|e| e.to_string())?;
            return Ok(norm_literal_parts(
                &lex,
                "",
                &base,
                dir.map(|d| d.as_str()).unwrap_or(""),
            ));
        } else if let Some(dt_part) = rest.strip_prefix("^^") {
            let dt = dt_part.trim();
            if dt.starts_with('<') && dt.ends_with('>') && dt.len() >= 2 {
                return Ok(norm_literal_parts(&lex, &dt[1..dt.len() - 1], "", ""));
            }
        }
        return Err(format!("invalid TSV literal suffix: {cell}"));
    }
    if cell == "true" || cell == "false" {
        return Ok(norm_literal_parts(
            cell,
            "http://www.w3.org/2001/XMLSchema#boolean",
            "",
            "",
        ));
    }
    let dt = if cell.contains(['e', 'E']) {
        "http://www.w3.org/2001/XMLSchema#double"
    } else if cell.contains('.') {
        "http://www.w3.org/2001/XMLSchema#decimal"
    } else {
        "http://www.w3.org/2001/XMLSchema#integer"
    };
    Ok(norm_literal_parts(cell, dt, "", ""))
}

fn unescape_tsv_quoted(s: &str, quote: char) -> Result<(String, &str), String> {
    let mut chars = s.char_indices();
    chars.next();
    let mut out = String::new();
    while let Some((idx, c)) = chars.next() {
        if c == quote {
            return Ok((out, &s[idx + c.len_utf8()..]));
        }
        if c == '\\' {
            let Some((_, esc)) = chars.next() else {
                return Err(format!("unterminated escape in TSV literal: {s}"));
            };
            match esc {
                't' => out.push('\t'),
                'b' => out.push('\u{08}'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                'f' => out.push('\u{0C}'),
                '"' => out.push('"'),
                '\'' => out.push('\''),
                '\\' => out.push('\\'),
                'u' | 'U' => {
                    let count = if esc == 'u' { 4 } else { 8 };
                    let mut hex = String::with_capacity(count);
                    for _ in 0..count {
                        let Some((_, h)) = chars.next() else {
                            return Err(format!("short unicode escape in TSV: {s}"));
                        };
                        hex.push(h);
                    }
                    let cp = u32::from_str_radix(&hex, 16)
                        .map_err(|_| format!("bad unicode escape in TSV: {s}"))?;
                    let ch = char::from_u32(cp)
                        .ok_or_else(|| format!("invalid unicode scalar in TSV: {s}"))?;
                    out.push(ch);
                }
                other => out.push(other),
            }
        } else {
            out.push(c);
        }
    }
    Err(format!("unterminated TSV string: {s}"))
}

fn split_tsv_triple_parts(inner: &str) -> Result<(&str, &str, &str), String> {
    let mut depth = 0usize;
    let mut in_iri = false;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut splits = Vec::new();
    let bytes = inner.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch = inner[i..].chars().next().unwrap();
        let len = ch.len_utf8();
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
        } else if in_iri {
            if ch == '>' {
                in_iri = false;
            }
        } else if inner[i..].starts_with("<<(") {
            depth += 1;
            i += 3;
            continue;
        } else if inner[i..].starts_with(")>>") && depth > 0 {
            depth -= 1;
            i += 3;
            continue;
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch == '<' {
            in_iri = true;
        } else if ch.is_whitespace() && depth == 0 && splits.len() < 2 {
            // 仅在空格块起止切分 s / p / o
            if splits.last().is_none_or(|&prev_end| prev_end < i) {
                splits.push(i);
            }
        }
        i += len;
    }
    // 简化重切：用词元边界扫出 s / p / o 三段
    let _ = splits;
    let mut tokens = Vec::with_capacity(3);
    let mut pos = 0;
    while pos < inner.len() && tokens.len() < 2 {
        while pos < inner.len() && inner[pos..].chars().next().unwrap().is_whitespace() {
            pos += inner[pos..].chars().next().unwrap().len_utf8();
        }
        let start = pos;
        if inner[pos..].starts_with("<<(") {
            let mut d = 0usize;
            while pos < inner.len() {
                if inner[pos..].starts_with("<<(") {
                    d += 1;
                    pos += 3;
                } else if inner[pos..].starts_with(")>>") {
                    d -= 1;
                    pos += 3;
                    if d == 0 {
                        break;
                    }
                } else {
                    pos += inner[pos..].chars().next().unwrap().len_utf8();
                }
            }
        } else if inner[pos..].starts_with('<') {
            if let Some(end) = inner[pos..].find('>') {
                pos += end + 1;
            } else {
                break;
            }
        } else if inner[pos..].starts_with('"') || inner[pos..].starts_with('\'') {
            let q = inner[pos..].chars().next().unwrap();
            let (_, rest) = unescape_tsv_quoted(&inner[pos..], q)?;
            pos = inner.len() - rest.len();
            while pos < inner.len() && !inner[pos..].chars().next().unwrap().is_whitespace() {
                pos += inner[pos..].chars().next().unwrap().len_utf8();
            }
        } else {
            while pos < inner.len() && !inner[pos..].chars().next().unwrap().is_whitespace() {
                pos += inner[pos..].chars().next().unwrap().len_utf8();
            }
        }
        tokens.push(&inner[start..pos]);
    }
    if tokens.len() < 2 {
        return Err(format!("invalid TSV triple term: {inner}"));
    }
    Ok((tokens[0], tokens[1], inner[pos..].trim()))
}

/// 失败诊断用的行集摘要（规范化串全行，runner 错误消息内嵌——批 Q1b 起不再截断
/// 前 3 行：豁免清偿轮定因依赖全行比对；仅错误路径调用，无行为影响）
fn dump_rows(rows: &[HashMap<String, String>]) -> String {
    let mut keys: Vec<String> = rows
        .iter()
        .map(|r| {
            let mut pairs: Vec<String> = r.iter().map(|(v, t)| format!("{v}={t}")).collect();
            pairs.sort();
            format!("{{{}}}", pairs.join(" "))
        })
        .collect();
    keys.sort();
    keys.join(" ")
}

/// 绑定行多重集相等：行内 (var, 规范化项) 对集合 + 行间多重集。
/// 批 Q1b（ADR-Q1b-5②）：纯串等失败且任一侧含 bnode 段时回落 bnode 同态重判
/// （SELECT 结果 exec 侧 fresh bnode 标签与期望文件标签天然不同名——
/// results-reifiedtriples-1j/1x `_:gen2` vs `bc_0_df_14_0` 锚；RDF 语义以同构为准，
/// 图侧批 C 起即 isomorphic 比较，行侧此处补齐同口径）。
/// 无 bnode 段时路径与现状字节级一致（1.1 零漂移铁线）。
fn rows_multiset_eq(a: &[HashMap<String, String>], b: &[HashMap<String, String>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let key = |r: &HashMap<String, String>| {
        let mut pairs: Vec<String> = r.iter().map(|(v, t)| format!("{v}={t}")).collect();
        pairs.sort();
        pairs.join("\u{1}")
    };
    let mut ka: Vec<String> = a.iter().map(key).collect();
    let mut kb: Vec<String> = b.iter().map(key).collect();
    ka.sort();
    kb.sort();
    if ka == kb {
        return true;
    }
    let has_bn = |rows: &[HashMap<String, String>]| {
        rows.iter()
            .any(|r| r.values().any(|v| tokenize_row_segs(v).1))
    };
    if !has_bn(a) && !has_bn(b) {
        return false;
    }
    rows_bnode_iso(a, b)
}

/// 行值段：bnode 同态比较的切分单元（Lit = 原样字节段；Bn = bnode 标签占位）
enum RowSeg {
    Lit(String),
    Bn(String),
}

/// "B|" 段扫描：label 字符集取 bnode 标签安全超集 [A-Za-z0-9._-]，止于字符集外
/// （norm_t 格式 `B|label` 的 label 不含 '|'，段界确定）。exec/data 侧标签带 `_:`
/// 前缀（Term::BlankNode 原始标签），srj/srx 期望侧不带——扫到 `B|_:` 时前缀不进
/// label（两侧归一到无前缀标签再做双射，`_:` 为恒定前缀不影响单射性）。
/// 仅在纯串等失败后启用——已知残余：IRI/词法内恰含 "B|<label 形>" 会被误切，最坏
/// 把原判负翻胜，套件内未见此形态（fail-closed 侧不受影响）。
/// 返回 (段列, 是否含 bnode 段)。
fn tokenize_row_segs(s: &str) -> (Vec<RowSeg>, bool) {
    let b = s.as_bytes();
    let mut segs = Vec::new();
    let mut cur = String::new();
    let mut found = false;
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'B' && i + 1 < b.len() && b[i + 1] == b'|' {
            let mut start = i + 2;
            if s[start..].starts_with("_:") {
                start += 2;
            }
            let mut j = start;
            while j < b.len()
                && (b[j].is_ascii_alphanumeric() || b[j] == b'_' || b[j] == b'-' || b[j] == b'.')
            {
                j += 1;
            }
            if j > start {
                if !cur.is_empty() {
                    segs.push(RowSeg::Lit(std::mem::take(&mut cur)));
                }
                segs.push(RowSeg::Bn(s[start..j].to_string()));
                found = true;
                i = j;
                continue;
            }
        }
        let ch_len = match b[i] {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            _ => 4,
        };
        cur.push_str(&s[i..i + ch_len]);
        i += ch_len;
    }
    if !cur.is_empty() {
        segs.push(RowSeg::Lit(cur));
    }
    (segs, found)
}

/// 行预处理：var 排序的 (var, 段列) 对序列（结构可比形态）
fn prep_row(r: &HashMap<String, String>) -> Vec<(String, Vec<RowSeg>)> {
    let mut v: Vec<(String, Vec<RowSeg>)> = r
        .iter()
        .map(|(k, val)| (k.clone(), tokenize_row_segs(val).0))
        .collect();
    v.sort_by(|x, y| x.0.cmp(&y.0));
    v
}

/// 行级兼容：var 集与段结构一致，bnode 对在偏映射 map 下一致且可双射扩展
/// （新增映射入 ext，由调用方应用/回溯）
fn row_compatible(
    a: &[(String, Vec<RowSeg>)],
    b: &[(String, Vec<RowSeg>)],
    map: &HashMap<String, String>,
    used: &HashSet<String>,
    ext: &mut Vec<(String, String)>,
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for ((va, sa), (vb, sb)) in a.iter().zip(b.iter()) {
        if va != vb || sa.len() != sb.len() {
            return false;
        }
        for (x, y) in sa.iter().zip(sb.iter()) {
            match (x, y) {
                (RowSeg::Lit(l1), RowSeg::Lit(l2)) => {
                    if l1 != l2 {
                        return false;
                    }
                }
                (RowSeg::Bn(l1), RowSeg::Bn(l2)) => match map.get(l1) {
                    Some(m) => {
                        if m != l2 {
                            return false;
                        }
                    }
                    None => {
                        if used.contains(l2)
                            || ext
                                .iter()
                                .any(|(al, bl)| (al == l1 && bl != l2) || (al != l1 && bl == l2))
                        {
                            return false;
                        }
                        if !ext.iter().any(|(al, _)| al == l1) {
                            ext.push((l1.clone(), l2.clone()));
                        }
                    }
                },
                _ => return false,
            }
        }
    }
    true
}

/// bnode 同态行多重集：a 行序固定，逐行在 b 剩余行中回溯找兼容匹配
/// （映射语义 = a 侧标签 → b 侧标签双射；复用图侧 isomorphic/backtrack 先例口径）
fn rows_bnode_iso(a: &[HashMap<String, String>], b: &[HashMap<String, String>]) -> bool {
    let ra: Vec<_> = a.iter().map(prep_row).collect();
    let rb: Vec<_> = b.iter().map(prep_row).collect();
    let mut used_rows = vec![false; rb.len()];
    let mut map = HashMap::new();
    let mut used = HashSet::new();
    rows_bt(&ra, &rb, 0, &mut used_rows, &mut map, &mut used)
}

fn rows_bt(
    ra: &[Vec<(String, Vec<RowSeg>)>],
    rb: &[Vec<(String, Vec<RowSeg>)>],
    i: usize,
    used_rows: &mut [bool],
    map: &mut HashMap<String, String>,
    used: &mut HashSet<String>,
) -> bool {
    if i == ra.len() {
        return true;
    }
    for j in 0..rb.len() {
        if used_rows[j] {
            continue;
        }
        let mut ext = Vec::new();
        if row_compatible(&ra[i], &rb[j], map, used, &mut ext) {
            used_rows[j] = true;
            for (al, bl) in &ext {
                map.insert(al.clone(), bl.clone());
                used.insert(bl.clone());
            }
            if rows_bt(ra, rb, i + 1, used_rows, map, used) {
                return true;
            }
            for (al, bl) in &ext {
                map.remove(al);
                used.remove(bl);
            }
            used_rows[j] = false;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// 套件 runner（按 kind 分流的通过率统计）
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct SuiteResult {
    pub total: usize,
    pub pass: usize,
    pub fail: usize,
    pub exempted: usize,
    /// 设计裁剪单类别豁免数（属 exempted 子集；不计入 OVER-EXEMPT 分子）
    pub exempted_design_cut: usize,
    /// v1 范围外跳过数（不进 total 分母），按原因聚合
    pub skipped: Vec<(&'static str, usize)>,
    pub failures: Vec<String>,
}

/// 跑整个 manifest：逐 entry 判定，豁免命中则计 exempted（豁免只对失败生效，对齐批 C）
pub fn run_manifest(m: &Manifest, exemptions: &[Exemption]) -> SuiteResult {
    let mut r = SuiteResult::default();
    let mut skipped: HashMap<&'static str, usize> = HashMap::new();
    for e in &m.entries {
        if let TestKind::Skipped(reason) = e.kind {
            *skipped.entry(reason).or_default() += 1;
            continue;
        }
        r.total += 1;
        match run_entry(e) {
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

// ---------------------------------------------------------------------------
// 门禁判定纯函数（批 J 终审深审 I-1 变异锁，2026-08-13）
// ---------------------------------------------------------------------------

/// 门禁结论（SPARQL 1.1 raw≥90% + adj≥95% + 非设计裁剪豁免 ≤5% 三条件；
/// ADR-J4 停线阈值实测后定死：当前 raw 95.8% 留 5.8 点余量）。
/// 判定顺序对齐 conf005 报告门禁行（OVER-EXEMPT 优先于 RAW 判定——
/// 阈值放宽/门禁删除变异须在边界单测下显形）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Pass,
    FailRaw,
    FailAdjusted,
    OverExempt,
}

impl Gate {
    pub fn is_pass(self) -> bool {
        self == Gate::Pass
    }
}

/// 门禁计算纯函数：conf005（CI 硬门禁）与单测共用同一判定源——
/// 深审 I-1：防「门禁判定删除/阈值放宽」变异在常规 CI（非 --ignored）存活。
/// 阈值常量：raw ≥ 90.0（ADR-J4）/ adj ≥ 95.0 / 非设计裁剪豁免 ≤ 5.0%。
pub fn compute_gate(raw_pct: f64, adj_pct: f64, non_design_cut_pct: f64) -> Gate {
    if non_design_cut_pct > 5.0 {
        return Gate::OverExempt;
    }
    if raw_pct < 90.0 {
        return Gate::FailRaw;
    }
    if adj_pct < 95.0 {
        return Gate::FailAdjusted;
    }
    Gate::Pass
}

/// SPARQL 1.2 门禁计算纯函数（批 S T6 / ADR-S6：披露制收官转停线）——
/// raw ≥ 95.0 + 豁免 == 0（零豁免硬线对齐 RDF 1.2 铁律先例；两套件实测
/// raw 100%/豁免 0，95% 留 12 条回归余量）。adj 不设独立阈（豁免为零时
/// adj≡raw 恒成立）。conf12_004（CI 硬门禁）与变异锁 conf12_006 共用同一
/// 判定源——深审 I-1 防「门禁删除/阈值放宽」变异先例。
pub fn compute_gate_12(raw_pct: f64, exempted: usize) -> Gate {
    if exempted > 0 {
        return Gate::OverExempt;
    }
    if raw_pct < 95.0 {
        return Gate::FailRaw;
    }
    Gate::Pass
}

// ---------------------------------------------------------------------------
// SPQ-139 段：批 Q1b runner 期望面白盒锁（ADR-Q1b-5）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod spq139_tests {
    use super::*;

    fn row(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    // —— SPQ-139a bnode 同态：标签不同名但结构同构 → 判等 ——
    // （results-reifiedtriples-1j/1x 锚：exec 侧 fresh `t9anon_N`/`gen2` vs
    // 期望 `_:b0`/`bc_0_df_14_0`——RDF 语义以同构为准）
    #[test]
    fn spq139a_bnode_iso_relabels_pass() {
        // exec/data 侧标签带 `_:` 前缀、期望侧不带——归一后双射成立（真实锚形态）
        let a = vec![
            row(&[("s", "B|_:gen2"), ("o", "N|http://e/x")]),
            row(&[("s", "B|_:gen2"), ("o", "T|B|_:gen2|N|http://e/p|B|_:gen7")]),
        ];
        let b = vec![
            row(&[("s", "B|b0"), ("o", "N|http://e/x")]),
            row(&[("s", "B|b0"), ("o", "T|B|b0|N|http://e/p|B|b1")]),
        ];
        assert!(rows_multiset_eq(&a, &b));
        // 行序无关（多重集语义）
        let b_rev: Vec<_> = b.into_iter().rev().collect();
        assert!(rows_multiset_eq(&a, &b_rev));
    }

    // —— SPQ-139b 同态拒绝面：结构不同/双射冲突/IRI vs bnode 形态错配 → 判负 ——
    #[test]
    fn spq139b_iso_rejects() {
        // 结构不同：bnode 共现模式不一致（a 侧两行同 bnode，b 侧两行异 bnode）
        let a = vec![row(&[("x", "B|g1")]), row(&[("x", "B|g1")])];
        let b = vec![row(&[("x", "B|b0")]), row(&[("x", "B|b1")])];
        assert!(!rows_multiset_eq(&a, &b));
        // bnode vs IRI 形态错配
        let a = vec![row(&[("x", "B|g1")])];
        let b = vec![row(&[("x", "N|http://e/g1")])];
        assert!(!rows_multiset_eq(&a, &b));
        // var 集不同
        let a = vec![row(&[("x", "B|g1")])];
        let b = vec![row(&[("y", "B|g1")])];
        assert!(!rows_multiset_eq(&a, &b));
    }

    // —— SPQ-139c 无 bnode 段路径零漂移：纯串等失败即判负（1.1 铁线）——
    // （含 "B|" 形似串但不在 label 字符集边界内被误切的防护：IRI 内 "B|" 后跟
    // 非 label 字符不切段——两侧同样不切，仍走纯串等失败判负）
    #[test]
    fn spq139c_no_bnode_fast_path() {
        let a = vec![row(&[("x", "N|http://e/a")])];
        let b = vec![row(&[("x", "N|http://e/b")])];
        assert!(!rows_multiset_eq(&a, &b));
        // 字面量词法含 "B|?"（? 非 label 字符）→ 不切段，纯串等
        let a = vec![row(&[(
            "x",
            "L|a B|? c|http://www.w3.org/2001/XMLSchema#string||",
        )])];
        let b = vec![row(&[(
            "x",
            "L|a B|? c|http://www.w3.org/2001/XMLSchema#string||",
        )])];
        assert!(rows_multiset_eq(&a, &b));
    }

    // —— SPQ-139d 切分器边界：label 字符集/多字节 UTF-8 安全 ——
    #[test]
    fn spq139d_tokenize_edges() {
        let (segs, found) = tokenize_row_segs("B|b0.x-y_z");
        assert!(found);
        assert!(matches!(&segs[0], RowSeg::Bn(l) if l == "b0.x-y_z"));
        // 多字节字符不切烂（中文原样进 Lit 段）
        let (segs, found) = tokenize_row_segs("L|中B|b1文|dt||");
        assert!(found);
        let lits: Vec<_> = segs
            .iter()
            .filter_map(|s| match s {
                RowSeg::Lit(l) => Some(l.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(lits, vec!["L|中", "文|dt||"]);
        // 无 bnode 段 → found=false（快路径判定源）
        assert!(!tokenize_row_segs("N|http://e/x").1);
        // `_:` 前缀归一：exec/data 侧原始标签形态 → label 不含前缀
        let (segs, found) = tokenize_row_segs("B|_:gen2");
        assert!(found);
        assert!(matches!(&segs[0], RowSeg::Bn(l) if l == "gen2"));
    }

    // —— SPQ-139e srx 嵌套 triple 解析：同名标签嵌套感知（results-tripleterms-1x 锚）——
    #[test]
    fn spq139e_srx_nested_triple() {
        let srx = r#"<?xml version="1.0"?>
<sparql><results><result><binding name="o">
<triple><subject><uri>http://example/s</uri></subject><predicate><uri>http://example/p</uri></predicate><object><triple><subject><uri>http://example/x2</uri></subject><predicate><uri>http://example/y3</uri></predicate><object><literal datatype="http://www.w3.org/2001/XMLSchema#integer">123</literal></object></triple></object></triple>
</binding></result></results></sparql>"#;
        let ExpectedResult::Rows(rows) = parse_srx(srx.as_bytes()).unwrap() else {
            panic!("须为 Rows")
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].get("o").map(String::as_str),
            Some("T|N|http://example/s|N|http://example/p|T|N|http://example/x2|N|http://example/y3|L|123|http://www.w3.org/2001/XMLSchema#integer|")
        );
    }

    // —— SPQ-139f srj 嵌套 triple 递归下钻 value（results-tripleterms-1j 锚）——
    #[test]
    fn spq139f_srjson_nested_triple() {
        let srj = r#"{"results":{"bindings":[{"o":{"type":"triple","value":{"subject":{"type":"uri","value":"http://example/s"},"predicate":{"type":"uri","value":"http://example/p"},"object":{"type":"triple","value":{"subject":{"type":"uri","value":"http://example/x2"},"predicate":{"type":"uri","value":"http://example/y3"},"object":{"type":"literal","datatype":"http://www.w3.org/2001/XMLSchema#integer","value":"123"}}}}}}]}}"#;
        let ExpectedResult::Rows(rows) = parse_srjson(srj.as_bytes()).unwrap() else {
            panic!("须为 Rows")
        };
        assert_eq!(
            rows[0].get("o").map(String::as_str),
            Some("T|N|http://example/s|N|http://example/p|T|N|http://example/x2|N|http://example/y3|L|123|http://www.w3.org/2001/XMLSchema#integer|")
        );
    }
}
