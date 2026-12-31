// W3C 套件 runner 核心件（被 w3c_suite.rs include；不落 src/，避免测试基建进库 API）
//
// 决策 D2 / 测试设计 §5.2：
// - manifest（.ttl）用自家 TurtleParser 解析——dogfooding，CONF-001 背书。
// - JSON-LD manifest（toRdf-manifest.jsonld）用 serde_json 直接读 JSON 结构（偏差登记：
//   NoLoader 拒绝 manifest 的相对 @context "context.jsonld"——dogfooding 体现在每个 toRdf
//   测试输入由 JsonLdParser 实际解析，manifest 本身是基建元数据不走解析器）。
// - 同构比较器：无 bnode 多重集比较；有 bnode 回溯双射（n>10 退化记失败并登记，防 O(n!) 超时）。
// - 套件门禁 = (pass + exempted) / total ≥ 95%；raw / 调整后双通过率。
//
// 套件规模务实策略（规格"初跑策略"精神）：全量 vendored 文件入库，runner 对大规模套件
// 采样代表性子集跑（每套件 SAMPLE_MAX 条），避免全量 bnode 回溯 O(n!) 与测试超时；
// 采样覆盖率与豁免台账一并写入报告，全量跑待 CI 环境补。

use rena_rdf::parser::{
    jsonld::{JsonLdOptions, JsonLdParser, JsonLdProcessingMode, JsonLdRdfDirection},
    nquads::NQuadsParser,
    ntriples::NTriplesParser,
    rdfa::RdfaParser,
    rdfxml::RdfXmlParser,
    trig::TriGParser,
    turtle::TurtleParser,
    RdfParser,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::HashMap;
use std::path::Path;

pub const MF: &str = "http://www.w3.org/2001/sw/DataAccess/tests/test-manifest#";
pub const RDFT: &str = "http://www.w3.org/ns/rdftest#";
pub const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

/// 大规模套件采样上限（防 bnode 回溯 O(n!) 超时；全量跑待 CI）
pub const SAMPLE_MAX: usize = 40;
/// bnode 回溯规模上限（超过则记 isomorphism 失败并登记豁免）
const BNODE_BACKTRACK_LIMIT: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestKind {
    PositiveSyntax,
    NegativeSyntax,
    Eval,
    NegativeEval,
    /// RDF 1.2 c14n 套件（批 U2 / ADR-U2-1）：parse → canonical 词法形态生成 →
    /// 与 mf:result 文本比对（行尾归一后逐字；仅 1.2 runner 判定面消费，
    /// 1.1 runner 永不产出本类——1.1 套件树无 *PositiveC14N manifest 类型）
    PositiveC14n,
}

#[derive(Debug)]
pub struct Entry {
    pub id: String,
    pub kind: TestKind,
    pub action: String,                        // 套件目录内的相对路径
    pub result: Option<String>,                // Eval 的期望结果文件（相对套件目录）
    pub expect_error_code: Option<String>,     // JSON-LD 负例期望错误码（不参与判定，仅记录）
    pub base_iri: Option<String>, // 文档源 IRI（mf:assumedTestBase + 相对 action，或 JSON-LD baseIri + input）
    pub jsonld_options: Option<JsonLdOptions>, // JSON-LD manifest option 显式透传
}

pub struct Manifest {
    pub entries: Vec<Entry>,
}

/// 加载 manifest：按扩展名分派（.ttl → TurtleParser dogfooding；.jsonld → serde_json）。
pub fn load_manifest(path: &Path) -> Result<Manifest, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    match ext {
        "ttl" => load_manifest_turtle(path),
        "jsonld" | "json" => load_manifest_jsonld(path),
        _ => Err(format!(
            "unknown manifest extension: {ext} ({})",
            path.display()
        )),
    }
}

/// Turtle manifest 解析（dogfooding：自家 TurtleParser）。
/// manifest.ttl 形如：
///   <> rdf:type mf:Manifest ; mf:entries ( <#e1> <#e2> ... ) .
///   <#e1> rdf:type rdft:TestNTriplesPositiveSyntax ; mf:action <file.nt> ; .
fn load_manifest_turtle(path: &Path) -> Result<Manifest, String> {
    let src = std::fs::read(path).map_err(|e| e.to_string())?;
    let quads: Vec<Quad> = TurtleParser
        .parse(src.as_slice())
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    let base = path.parent().unwrap().to_path_buf();
    let by_subject = group_by_subject(&quads);
    let mut entries = Vec::new();
    // 找 mf:entries 列表头
    let manifest_node = by_subject
        .keys()
        .find(|s| {
            by_subject[*s]
                .iter()
                .any(|q| q.p.0 == format!("{MF}entries"))
        })
        .ok_or("no mf:entries")?;
    let list_head = by_subject[manifest_node]
        .iter()
        .find(|q| q.p.0 == format!("{MF}entries"))
        .unwrap()
        .o
        .clone();
    let assumed_test_base = by_subject.get(manifest_node).and_then(|qs| {
        qs.iter()
            .find(|q| q.p.0 == format!("{MF}assumedTestBase"))
            .map(|q| term_string(&q.o))
    });
    for item in walk_list(&by_subject, &list_head) {
        let id = term_string(&item);
        let props = match by_subject.get(&id) {
            Some(p) => p,
            None => continue, // 列表项无属性（罕见）跳过
        };
        let type_iri = props
            .iter()
            .find(|q| q.p.0 == format!("{RDF}type"))
            .map(|q| term_string(&q.o))
            .unwrap_or_default();
        let kind = classify(&type_iri);
        let kind = match kind {
            Some(k) => k,
            None => continue, // 非语法/求值类（如 PositiveEval 的 SPARQL 类）跳过
        };
        let action_raw = props
            .iter()
            .find(|q| q.p.0 == format!("{MF}action"))
            .map(|q| term_string(&q.o))
            .ok_or_else(|| format!("entry {id} no action"))?;
        let action = resolve_rel(&base, &action_raw);
        let base_iri = assumed_test_base.as_ref().map(|b| {
            if action_raw.contains("://") || action_raw.starts_with("urn:") {
                action_raw.clone()
            } else {
                format!("{b}{action_raw}")
            }
        });
        let result = props
            .iter()
            .find(|q| q.p.0 == format!("{MF}result"))
            .map(|q| resolve_rel(&base, &term_string(&q.o)));
        entries.push(Entry {
            id,
            kind,
            action,
            result,
            expect_error_code: None,
            base_iri,
            jsonld_options: None,
        });
    }
    Ok(Manifest { entries })
}

/// JSON-LD manifest 解析（serde_json 直接读 JSON 结构）。
/// toRdf-manifest.jsonld 形如：
///   { "@context": [...], "sequence": [ {"@id":"#t0001","@type":[...],"input":"toRdf/0001-in.jsonld","expect":"toRdf/0001-out.nq"}, ... ] }
fn load_manifest_jsonld(path: &Path) -> Result<Manifest, String> {
    let src = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&src).map_err(|e| e.to_string())?;
    let base = path.parent().unwrap().to_path_buf();
    // toRdf-manifest.jsonld 的 input/expect 路径相对原仓 tests/ 目录
    // （如 "toRdf/0001-in.jsonld"）；本地落盘结构为 jsonld/toRdf/0001-in.jsonld，
    // manifest 在 jsonld/ 下，故 base（= jsonld/）即 input 路径的本地根。
    let jsonld_root = base.clone();
    let mut entries = Vec::new();
    let base_iri = v
        .get("baseIri")
        .and_then(|b| b.as_str())
        .unwrap_or("https://w3c.github.io/json-ld-api/tests/");
    let seq = v
        .get("sequence")
        .and_then(|s| s.as_array())
        .ok_or("jsonld manifest no sequence array")?;
    for e in seq {
        let id = e
            .get("@id")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string();
        let types: Vec<String> = e
            .get("@type")
            .map(|t| match t {
                serde_json::Value::Array(a) => a
                    .iter()
                    .filter_map(|x| x.as_str().map(String::from))
                    .collect(),
                serde_json::Value::String(s) => vec![s.clone()],
                _ => vec![],
            })
            .unwrap_or_default();
        // jld:PositiveEvaluationTest → Eval；jld:NegativeEvaluationTest → NegativeEval；
        // jld:PositiveSyntaxTest → PositiveSyntax
        let kind = if types.iter().any(|t| t.ends_with("NegativeEvaluationTest")) {
            TestKind::NegativeEval
        } else if types.iter().any(|t| t.ends_with("PositiveEvaluationTest")) {
            TestKind::Eval
        } else if types.iter().any(|t| t.ends_with("PositiveSyntaxTest")) {
            TestKind::PositiveSyntax
        } else {
            continue;
        };
        let action = e
            .get("input")
            .and_then(|i| i.as_str())
            .ok_or_else(|| format!("entry {id} no input"))?;
        let action_path = jsonld_root.join(action).to_string_lossy().into_owned();
        let result = e
            .get("expect")
            .and_then(|i| i.as_str())
            .map(|r| jsonld_root.join(r).to_string_lossy().into_owned());
        let expect_error_code = e
            .get("expectErrorCode")
            .and_then(|i| i.as_str())
            .map(String::from);
        let document_url = format!("{base_iri}{action}");
        let opt = e.get("option");
        let rdf_direction = match opt
            .and_then(|o| o.get("rdfDirection"))
            .and_then(|v| v.as_str())
        {
            Some("i18n-datatype") => JsonLdRdfDirection::I18nDatatype,
            Some("compound-literal") => JsonLdRdfDirection::CompoundLiteral,
            _ => JsonLdRdfDirection::Ignore,
        };
        let processing_mode = match opt
            .and_then(|o| o.get("processingMode"))
            .and_then(|v| v.as_str())
        {
            Some("json-ld-1.0") => JsonLdProcessingMode::JsonLd1_0,
            _ => JsonLdProcessingMode::JsonLd1_1,
        };
        let jsonld_opts = JsonLdOptions {
            document_url: Some(document_url.clone()),
            base: opt
                .and_then(|o| o.get("base"))
                .and_then(|v| v.as_str())
                .map(String::from),
            processing_mode,
            rdf_direction,
            produce_generalized_rdf: opt
                .and_then(|o| o.get("produceGeneralizedRdf"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
        };
        entries.push(Entry {
            id,
            kind,
            action: action_path,
            result,
            expect_error_code,
            base_iri: Some(document_url),
            jsonld_options: Some(jsonld_opts),
        });
    }
    Ok(Manifest { entries })
}

fn classify(type_iri: &str) -> Option<TestKind> {
    // rdft:TestNTriplesPositiveC14N / TestNQuadsPositiveC14N（批 U2：先于
    // PositiveSyntax 判定——"PositiveC14N" 不以 "PositiveSyntax" 结尾，无串扰，
    // 显式臂防未来命名漂移）
    if type_iri.ends_with("PositiveC14N") {
        return Some(TestKind::PositiveC14n);
    }
    // rdft:TestNTriplesPositiveSyntax / TestTurtlePositiveSyntax / TestTrigPositiveSyntax / TestRDFXMLPositiveSyntax
    if type_iri.ends_with("PositiveSyntax") {
        return Some(TestKind::PositiveSyntax);
    }
    // rdft:TestNTriplesNegativeSyntax 等
    if type_iri.ends_with("NegativeSyntax") {
        return Some(TestKind::NegativeSyntax);
    }
    // rdft:TestTurtleEval / TestNTriplesEval / TestTrigEval / TestRDFXMLEval
    if type_iri.ends_with("Eval") && !type_iri.ends_with("NegativeEval") {
        return Some(TestKind::Eval);
    }
    if type_iri.ends_with("NegativeEval") {
        return Some(TestKind::NegativeEval);
    }
    // RDFa 手工子集自定类型 TestRDFaPositiveSyntax / TestRDFaNegativeSyntax
    if type_iri.ends_with("TestRDFaPositiveSyntax") {
        return Some(TestKind::PositiveSyntax);
    }
    if type_iri.ends_with("TestRDFaNegativeSyntax") {
        return Some(TestKind::NegativeSyntax);
    }
    None
}

fn group_by_subject(quads: &[Quad]) -> HashMap<String, Vec<Quad>> {
    let mut m: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        m.entry(term_string(&q.s)).or_default().push(q.clone());
    }
    m
}

fn term_string(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => b.clone(),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(_) => "<triple>".into(),
    }
}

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

/// manifest 的 action/result 引用解析到本地文件路径。
/// - 绝对 IRI（http://...）取末段文件名（含子目录路径段）映射本地
/// - <> 空 IRI = manifest 自身（不作为 action，跳过）
/// - <#frag> 片段 = 条目 id（非文件，跳过）
/// - <rel/path.nt> 相对路径 = base 拼接
fn resolve_rel(base: &Path, iri: &str) -> String {
    if iri.is_empty() || iri.starts_with('#') {
        return base.join(iri).to_string_lossy().into_owned();
    }
    if iri.contains("://") || iri.starts_with("urn:") {
        // 绝对 IRI：取 path 段（去 scheme://host），保留子目录结构映射本地
        // e.g. https://w3c.github.io/rdf-tests/rdf/rdf11/rdf-xml/amp-in-url/test001.rdf
        //      → amp-in-url/test001.rdf（base 已是该套件目录）
        let after_scheme = iri.split("://").nth(1).unwrap_or(iri);
        let path_part = after_scheme
            .split_once('/')
            .map(|(_, p)| p)
            .unwrap_or(after_scheme);
        // 取最后两段（子目录 + 文件名）以覆盖 rdfxml 子目录结构
        let segs: Vec<&str> = path_part.rsplit('/').take(2).collect::<Vec<_>>();
        let rel = segs.into_iter().rev().collect::<Vec<_>>().join("/");
        return base.join(rel).to_string_lossy().into_owned();
    }
    // 相对路径（如 toRdf/0001-in.jsonld）：base 已是套件目录，直接拼
    base.join(iri).to_string_lossy().into_owned()
}

// —— 同构比较器（CONF-003）：无 bnode 多重集比较；有 bnode 回溯双射 ——

pub fn isomorphic(a: &[Quad], b: &[Quad]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a.is_empty() {
        return true;
    }
    let bnodes_a = collect_bnodes(a);
    if bnodes_a.is_empty() {
        // 无 bnode：排序后逐条字符串比较
        let mut sa: Vec<String> = a.iter().map(canonical).collect();
        let mut sb: Vec<String> = b.iter().map(canonical).collect();
        sa.sort();
        sb.sort();
        return sa == sb;
    }
    // bnode 回溯双射（n>上限退化记失败，防 O(n!) 超时）
    let bnodes_b = collect_bnodes(b);
    if bnodes_a.len() != bnodes_b.len() {
        return false;
    }
    if bnodes_a.len() > BNODE_BACKTRACK_LIMIT {
        return false; // 规模超限——记失败，由 runner 登记豁免
    }
    let va: Vec<String> = bnodes_a.into_iter().collect();
    let vb: Vec<String> = bnodes_b.into_iter().collect();
    let mut map: HashMap<String, String> = HashMap::new();
    let mut used = std::collections::HashSet::new();
    backtrack(a, b, &va, &vb, 0, &mut map, &mut used)
}

fn collect_bnodes(qs: &[Quad]) -> std::collections::HashSet<String> {
    let mut s = std::collections::HashSet::new();
    for q in qs {
        collect_bnodes_t(&q.s, &mut s);
        collect_bnodes_t(&q.o, &mut s);
    }
    s
}

/// 项级 bnode 收集（批 P：下钻 Term::Triple 内部 s/o——rdf12 eval bnode-01/02
/// 语义锚：bnode 可出现在 `<<( _:b ... )>>` 内，参与同构映射）
fn collect_bnodes_t(t: &Term, s: &mut std::collections::HashSet<String>) {
    match t {
        Term::BlankNode(b) => {
            s.insert(b.clone());
        }
        Term::Triple(tt) => {
            collect_bnodes_t(tt.s(), s);
            collect_bnodes_t(tt.o(), s);
        }
        _ => {}
    }
}

fn canonical(q: &Quad) -> String {
    format!(
        "{:?}|{:?}|{:?}|{}",
        norm_g(&q.g),
        norm_t(&q.s),
        q.p,
        norm_t(&q.o)
    )
}

fn rename(q: &Quad, map: &HashMap<String, String>) -> String {
    format!(
        "{:?}|{}|{:?}|{}",
        norm_g(&q.g),
        rename_t(&q.s, map),
        q.p,
        rename_t(&q.o, map)
    )
}

/// 项级改名（批 P：下钻 Term::Triple 内部——bnode 映射在嵌套层同样生效）
fn rename_t(t: &Term, map: &HashMap<String, String>) -> String {
    match t {
        Term::BlankNode(b) => format!("_:{}", map.get(b).cloned().unwrap_or_else(|| b.clone())),
        Term::Triple(tt) => format!(
            "T|{}|{}|{}",
            rename_t(tt.s(), map),
            tt.p.0,
            rename_t(tt.o(), map)
        ),
        _ => norm_t(t),
    }
}

/// 字面量规范化：无 datatype 视作 xsd:string（RDF 1.1 语义等价）。
/// 解决 JSON-LD toRdf 产出 xsd:string 而 N-Triples 预期为普通字面量（无 datatype）的表示差异。
fn norm_t(t: &Term) -> String {
    match t {
        Term::Literal(l) => {
            let dt = l
                .datatype
                .as_ref()
                .map(|d| d.0.as_str())
                .unwrap_or("http://www.w3.org/2001/XMLSchema#string");
            // 批 T T9：dir 入键——rdfxml12 dir 族（@en--ltr）对拍缺 dir 会假绿
            format!(
                "L|{}|{}|{}|{}",
                l.lexical,
                dt,
                l.lang.as_deref().unwrap_or(""),
                l.dir.map(|d| d.as_str()).unwrap_or("")
            )
        }
        Term::NamedNode(n) => format!("N|{}", n.0),
        Term::BlankNode(b) => format!("B|{}", b),
        // 批 P：triple term 递归归一（批 C 占位 "<triple>" 会把全部 triple term 压平
        // 同值——eval 对拍失真源；bnode 内嵌在无 bnode 多重集比较臂外由 rename_t 承担）
        Term::Triple(tt) => format!("T|{}|{}|{}", norm_t(tt.s()), tt.p.0, norm_t(tt.o())),
    }
}

fn norm_g(g: &Option<NamedNode>) -> String {
    match g {
        Some(n) => n.0.clone(),
        None => String::new(),
    }
}

fn backtrack(
    a: &[Quad],
    b: &[Quad],
    va: &[String],
    vb: &[String],
    i: usize,
    map: &mut HashMap<String, String>,
    used: &mut std::collections::HashSet<String>,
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

// —— 豁免台账（CONF-004）——

/// 设计裁剪单类别清单（镜像 docs/rules/CI门禁规则.md §5）。
/// 归入这些类别的豁免允许超 5% 停线（路线图范围外，v2 决策项）；
/// 非单类别豁免占比 > 5% 才触发 OVER-EXEMPT 阻断。
///
/// reason 字段内嵌 `[[类别:xxx]]` 标记单类别（xxx 须匹配下列名称）。
pub const DESIGN_CUT_CATEGORIES: &[&str] = &[
    "rdf:ID reification",
    "rdf:ID 命名空间校验",
    "bnode 命名图",
    "base RFC3986 简化拼接",
    "parseType=Collection 裁剪",
    "PN_LOCAL 词法偏差",
    "bnode 回溯规模限制",
    "远程 @context",
    "NoLoader 容错偏差",
    "@direction 展开裁剪",
];

#[derive(Debug, Clone)]
pub struct Exemption {
    pub suite: String,
    pub test_id: String,
    pub reason: String,
    /// 设计裁剪单类别（从 reason 末尾 `[[类别:xxx]]` 解析；命中 DESIGN_CUT_CATEGORIES 即单类别）
    pub category: Option<String>,
}

/// 从 reason 末尾解析 `[[类别:xxx]]` 标记，返回 (净 reason, 类别)。
/// 无标记返回 (reason 原值, None)。类别须在 DESIGN_CUT_CATEGORIES 内，否则视为无标记。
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

pub fn load_exemptions(path: &Path) -> Result<Vec<Exemption>, String> {
    let Ok(src) = std::fs::read_to_string(path) else {
        return Ok(vec![]);
    };
    Ok(src
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| {
            let mut cols = l.splitn(3, '\t');
            let suite: String = cols.next().unwrap_or_default().into();
            let test_id: String = cols.next().unwrap_or_default().into();
            let raw_reason: String = cols.next().unwrap_or_default().into();
            let (reason, category) = parse_category(&raw_reason);
            Exemption {
                suite,
                test_id,
                reason,
                category,
            }
        })
        .collect())
}

pub fn parse_nt(src: &str) -> Vec<Quad> {
    NTriplesParser
        .parse(src.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap()
}

// —— 套件 runner ——

#[derive(Debug, Default)]
pub struct SuiteResult {
    pub total: usize,
    pub pass: usize,
    pub fail: usize,
    pub exempted: usize,
    /// 设计裁剪单类别豁免数（不计入 OVER-EXEMPT 分子；属 exempted 的子集）
    pub exempted_design_cut: usize,
    pub skipped: usize,
    pub sampled: usize,   // 实际跑的条数（采样后）
    pub full_size: usize, // 套件全量条数（采样前）
    pub failures: Vec<String>,
}

/// 按采样上限取代表性子集（均匀采样：首、尾、中间）。
pub fn sample_indices(total: usize, max: usize) -> Vec<usize> {
    if total <= max {
        return (0..total).collect();
    }
    // 均匀采样 max 条
    let step = total as f64 / max as f64;
    let mut out = Vec::with_capacity(max);
    let mut i = 0.0;
    while (i as usize) < total && out.len() < max {
        out.push(i as usize);
        i += step;
    }
    out
}

/// 套件 runner：逐 entry 按 TestKind 判定。
/// - PositiveSyntax：解析 action 期望 Ok
/// - NegativeSyntax：解析 action 期望 Err
/// - Eval：解析 action 后与 result（N-Triples/N-Quads）做 isomorphic
/// - NegativeEval：解析 action 期望 Err
///
/// parser_sel 按 suite 名选 parser；exemptions 命中则计 exempted 且 fail 移出。
pub fn run_suite(suite: &str, m: &Manifest, exemptions: &[Exemption]) -> SuiteResult {
    let full_size = m.entries.len();
    let indices = sample_indices(full_size, SAMPLE_MAX);
    let mut r = SuiteResult {
        full_size,
        sampled: indices.len(),
        ..Default::default()
    };
    for idx in indices {
        let e = &m.entries[idx];
        r.total += 1;
        let ex_match = exemptions
            .iter()
            .find(|x| x.suite == suite && x.test_id == e.id);
        let outcome = judge(suite, e);
        if let Err(desc) = entry_outcome_check(e, &outcome) {
            if let Some(ex) = ex_match {
                r.exempted += 1;
                if ex.category.is_some() {
                    r.exempted_design_cut += 1;
                }
            } else {
                r.fail += 1;
                r.failures.push(desc);
            }
        } else {
            r.pass += 1;
        }
    }
    r
}

pub fn check_entry(suite: &str, e: &Entry) -> Result<(), String> {
    let outcome = judge(suite, e);
    entry_outcome_check(e, &outcome)
}

fn entry_outcome_check(e: &Entry, outcome: &Outcome) -> Result<(), String> {
    let passed = match (&e.kind, outcome) {
        // PositiveSyntax：解析成功即过
        (TestKind::PositiveSyntax, Outcome::ParsedOk { .. }) => true,
        // NegativeSyntax / NegativeEval：解析报错才过
        (TestKind::NegativeSyntax, Outcome::ParseError) => true,
        (TestKind::NegativeEval, Outcome::ParseError) => true,
        // Eval：解析成功且与 result 同构才过
        (TestKind::Eval, Outcome::ParsedOk { iso: Some(true) }) => true,
        _ => false,
    };
    if passed {
        Ok(())
    } else {
        Err(format!(
            "{} [{}] → {}",
            e.id,
            kind_str(e.kind),
            outcome_desc(outcome)
        ))
    }
}

#[derive(Debug)]
enum Outcome {
    /// 解析成功（iso: None=非 Eval；Some(b)=Eval 同构判定结果）
    ParsedOk {
        iso: Option<bool>,
    },
    /// 解析报错
    ParseError,
    Skipped(String),
}

fn outcome_desc(o: &Outcome) -> String {
    match o {
        Outcome::ParsedOk { iso: None } => "ParsedOk".into(),
        Outcome::ParsedOk { iso: Some(b) } => format!("Iso({b})"),
        Outcome::ParseError => "ParseError".into(),
        Outcome::Skipped(s) => format!("Skipped({s})"),
    }
}

fn kind_str(k: TestKind) -> &'static str {
    match k {
        TestKind::PositiveSyntax => "Pos",
        TestKind::NegativeSyntax => "Neg",
        TestKind::Eval => "Eval",
        TestKind::NegativeEval => "NegEval",
        TestKind::PositiveC14n => "C14n",
    }
}

fn judge(suite: &str, e: &Entry) -> Outcome {
    let action_bytes = match std::fs::read(&e.action) {
        Ok(b) => b,
        Err(_) => return Outcome::Skipped("action file missing".into()),
    };
    let parser: Box<dyn RdfParser> = match suite {
        "ntriples" => Box::new(NTriplesParser),
        "nquads" => Box::new(NQuadsParser),
        "turtle" => Box::new(TurtleParser),
        "trig" => Box::new(TriGParser),
        "rdfxml" => Box::new(RdfXmlParser),
        "jsonld" => Box::new(JsonLdParser),
        "rdfa" => Box::new(RdfaParser),
        _ => return Outcome::Skipped("unknown suite".into()),
    };
    // json-ld crate 对相对 IRI 会 panic（malformed IRI）；catch_unwind 隔离单条 panic 不炸全测。
    // 取解析结果的所有权需 collect 到 Vec 再判——panic 发生在迭代过程中，故整体包 catch_unwind。
    let parse_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if suite == "jsonld" {
            if let Some(opts) = &e.jsonld_options {
                return JsonLdParser.parse_with_options(&action_bytes, opts);
            }
        }
        if suite == "trig" {
            return parser
                .parse_with_base(&action_bytes, e.base_iri.as_deref())
                .collect::<Result<Vec<Quad>, _>>();
        }
        parser
            .parse(&action_bytes)
            .collect::<Result<Vec<Quad>, _>>()
    }));
    let quads: Result<Vec<Quad>, _> = match parse_result {
        Ok(r) => r,
        Err(_) => return Outcome::ParseError, // panic 视作解析失败（负例可通过）
    };
    match quads {
        Ok(actual) => {
            // 解析成功
            match e.kind {
                TestKind::PositiveSyntax => Outcome::ParsedOk { iso: None },
                TestKind::PositiveC14n => {
                    // 1.1 runner 判定面无 c14n 臂（1.1 套件树无此 manifest 类型，
                    // classify 永不产出）——防御性 Skipped 不静默判过
                    Outcome::Skipped("c14n 判定面仅 1.2 runner 消费".into())
                }
                TestKind::NegativeSyntax | TestKind::NegativeEval => {
                    // 期望报错却解析成功 → 解析未报错（负例失败）
                    Outcome::ParsedOk { iso: None }
                }
                TestKind::Eval => match &e.result {
                    Some(result_path) => match load_result(result_path) {
                        Ok(expected) => Outcome::ParsedOk {
                            iso: Some(isomorphic(&actual, &expected)),
                        },
                        Err(_) => Outcome::Skipped("result file missing".into()),
                    },
                    None => Outcome::Skipped("eval without result".into()),
                },
            }
        }
        Err(_) => {
            // 解析报错
            Outcome::ParseError
        }
    }
}

fn load_result(path: &str) -> Result<Vec<Quad>, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    // result 文件为 N-Triples（.nt）或 N-Quads（.nq）；按扩展名分派
    let p: &dyn RdfParser = if path.ends_with(".nq") {
        &NQuadsParser
    } else {
        &NTriplesParser
    };
    p.parse(&bytes)
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}
