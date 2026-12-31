//! SRL-071~080（批 S2 T4，ADR-S2-5）：SRL IMPORTS 安全策略锁
//!
//! 覆盖:§2.2 SRL-071~080 行——默认拒绝 + resolver 沙箱 + 递归合并（环安全/
//! 仅一次）+ 解析失败穿透 + 限量护栏（件数/字节）+ 前缀隔离。

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use rena_owl::engine::MaterializeLimits;
use rena_owl::error::ReasonerError;
use rena_owl::srl::{
    check_wellformed, eval_ruleset, parse_ruleset, resolve_imports, stratify_ruleset,
    SrlFnEvaluator, SrlGraph, SrlImportLimits, SrlImportResolver, SrlTriple,
};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_storage::{Dataset, MemoryDataset};

/// 测试桥（同 srl_eval.rs——eval_srl_fn 单源直达）
struct SparqlBridge(rena_storage::memory::MemoryGraph);

impl SparqlBridge {
    fn new() -> Self {
        Self(
            MemoryDataset::new(1)
                .default_graph()
                .expect("default_graph"),
        )
    }
}

impl SrlFnEvaluator for SparqlBridge {
    fn eval_fn(&self, name: &str, args: Vec<Option<Term>>) -> Result<Option<Term>, ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args)
            .map_err(|e| ReasonerError::Unsupported(format!("委托层静态错穿透：{e}")))
    }
}

/// map 白名单 resolver（调用计数观测——「仅一次」锚）
struct MapResolver {
    map: HashMap<String, String>,
    calls: AtomicUsize,
}

impl MapResolver {
    fn new(entries: &[(&str, &str)]) -> Self {
        Self {
            map: entries
                .iter()
                .map(|(k, v)| (k.to_string(), (*v).to_string()))
                .collect(),
            calls: AtomicUsize::new(0),
        }
    }
}

impl SrlImportResolver for MapResolver {
    fn resolve(&self, iri: &str) -> Result<Option<String>, ReasonerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.map.get(iri).cloned())
    }
}

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn int(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn graph_of(ttl: &str) -> SrlGraph {
    let it = TurtleStarParser.parse(ttl.as_bytes());
    let mut g = SrlGraph::default();
    for q in it {
        let q = q.expect("夹具 Turtle 解析");
        assert!(q.g.is_none());
        g.insert((q.s, q.p, q.o));
    }
    g
}

/// 全链：resolve_imports → 良构 → 分层 → 求值
fn run_imported(
    srl: &str,
    resolver: &dyn SrlImportResolver,
    base: &SrlGraph,
) -> Result<SrlGraph, ReasonerError> {
    let rs = parse_ruleset(srl)?;
    let combined = resolve_imports(&rs, resolver, &SrlImportLimits::default())?;
    check_wellformed(&combined)?;
    let strata = stratify_ruleset(&combined)?;
    eval_ruleset(
        &combined,
        &strata,
        base,
        &SparqlBridge::new(),
        &MaterializeLimits::default(),
    )
}

const EX: &str = "http://example/";
fn ex(l: &str) -> String {
    format!("{EX}{l}")
}

const PFX: &str = "PREFIX : <http://example/>\n";

/// 覆盖:§2.2 SRL-071——空 imports 恒等直通（零 resolver 调用）
#[test]
fn srl071_empty_imports_identity() {
    let rs =
        parse_ruleset(&format!("{PFX}RULE {{ :x :q ?o }} WHERE {{ :s :p ?o }}")).expect("解析");
    struct Probe;
    impl SrlImportResolver for Probe {
        fn resolve(&self, _iri: &str) -> Result<Option<String>, ReasonerError> {
            panic!("空 imports 不得触 resolver")
        }
    }
    let out = resolve_imports(&rs, &Probe, &SrlImportLimits::default()).expect("直通");
    assert!(out.imports.is_empty());
    assert_eq!(out.blocks.len(), rs.blocks.len());
}

/// 覆盖:§2.2 SRL-072——map 白名单两级递归合并求值正确（B 被 A 导入、A 被
/// 本集导入；两集规则同生效）
#[test]
fn srl072_map_whitelist_recursive_merge() {
    let lib_b = format!("{PFX}RULE {{ :b :fired 1 }} WHERE {{ :s :p ?o }}");
    let lib_a =
        format!("{PFX}IMPORTS <http://example/b.srl>\nRULE {{ :a :fired 1 }} WHERE {{ :s :p ?o }}");
    let resolver = MapResolver::new(&[
        ("http://example/a.srl", &lib_a),
        ("http://example/b.srl", &lib_b),
    ]);
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let gi = run_imported(
        &format!(
            "{PFX}IMPORTS <http://example/a.srl>\nRULE {{ :m :fired 1 }} WHERE {{ :s :p ?o }}"
        ),
        &resolver,
        &base,
    )
    .expect("求值");
    let expected: Vec<SrlTriple> = ["m", "a", "b"]
        .iter()
        .map(|l| (iri(&ex(l)), nn(&ex("fired")), int(1)))
        .collect();
    for t in &expected {
        assert!(gi.contains(t), "GI 缺 {t:?}");
    }
    assert_eq!(gi.len(), 3);
    // b.srl 恰取一次（visited 锚）
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 2);
}

/// 覆盖:§2.2 SRL-073——不在白名单 = 默认拒绝（规范 MUST signal error）
#[test]
fn srl073_not_in_whitelist_deny() {
    let resolver = MapResolver::new(&[]);
    let rs = parse_ruleset(&format!("{PFX}IMPORTS <http://example/unknown.srl>")).expect("解析");
    match resolve_imports(&rs, &resolver, &SrlImportLimits::default()) {
        Err(ReasonerError::Unsupported(m)) => assert!(m.contains("白名单")),
        other => panic!("须默认拒绝，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-074——环 import 不挂死 + 每件仅取一次（规范「cycles do not
/// lead to infinite loops」锚）
#[test]
fn srl074_cycle_safe_once() {
    let lib_a =
        format!("{PFX}IMPORTS <http://example/b.srl>\nRULE {{ :a :f 1 }} WHERE {{ :s :p ?o }}");
    let lib_b =
        format!("{PFX}IMPORTS <http://example/a.srl>\nRULE {{ :b :f 1 }} WHERE {{ :s :p ?o }}");
    let resolver = MapResolver::new(&[
        ("http://example/a.srl", &lib_a),
        ("http://example/b.srl", &lib_b),
    ]);
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let gi = run_imported(
        &format!("{PFX}IMPORTS <http://example/a.srl>"),
        &resolver,
        &base,
    )
    .expect("环安全求值");
    assert!(gi.contains(&(iri(&ex("a")), nn(&ex("f")), int(1))));
    assert!(gi.contains(&(iri(&ex("b")), nn(&ex("f")), int(1))));
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 2, "A/B 各取一次");
}

/// 覆盖:§2.2 SRL-075——导入文本解析失败穿透（SrlParse，不静默降级）
#[test]
fn srl075_parse_failure_passthrough() {
    let resolver = MapResolver::new(&[("http://example/bad.srl", "RULE {{ 这不是SRL")]);
    let rs = parse_ruleset(&format!("{PFX}IMPORTS <http://example/bad.srl>")).expect("解析");
    match resolve_imports(&rs, &resolver, &SrlImportLimits::default()) {
        Err(ReasonerError::SrlParse(_)) => {}
        other => panic!("须 SrlParse 穿透，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-076——件数护栏（max_imports=1 导入两件 → QuotaExceeded）
#[test]
fn srl076_limits_count() {
    let lib = format!("{PFX}RULE {{ :a :f 1 }} WHERE {{ :s :p ?o }}");
    let resolver = MapResolver::new(&[
        ("http://example/1.srl", &lib),
        ("http://example/2.srl", &lib),
    ]);
    let rs = parse_ruleset(&format!(
        "{PFX}IMPORTS <http://example/1.srl>\nIMPORTS <http://example/2.srl>"
    ))
    .expect("解析");
    match resolve_imports(
        &rs,
        &resolver,
        &SrlImportLimits {
            max_imports: 1,
            max_import_bytes: 8 << 20,
        },
    ) {
        Err(ReasonerError::QuotaExceeded { what, .. }) => assert_eq!(what, "SRL IMPORTS 件数"),
        other => panic!("须件数 QuotaExceeded，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-077——字节护栏（max_import_bytes 小于导入文本 → QuotaExceeded）
#[test]
fn srl077_limits_bytes() {
    let lib = format!("{PFX}RULE {{ :a :f 1 }} WHERE {{ :s :p ?o }}");
    let resolver = MapResolver::new(&[("http://example/big.srl", &lib)]);
    let rs = parse_ruleset(&format!("{PFX}IMPORTS <http://example/big.srl>")).expect("解析");
    match resolve_imports(
        &rs,
        &resolver,
        &SrlImportLimits {
            max_imports: 64,
            max_import_bytes: 8,
        },
    ) {
        Err(ReasonerError::QuotaExceeded { what, .. }) => assert_eq!(what, "SRL IMPORTS 字节"),
        other => panic!("须字节 QuotaExceeded，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-078——resolver 故障 Err 穿透（不静默转默认拒绝/降级）
#[test]
fn srl078_resolver_error_propagates() {
    struct Fail;
    impl SrlImportResolver for Fail {
        fn resolve(&self, iri: &str) -> Result<Option<String>, ReasonerError> {
            Err(ReasonerError::Storage(format!("后端故障 {iri}")))
        }
    }
    let rs = parse_ruleset(&format!("{PFX}IMPORTS <http://example/x.srl>")).expect("解析");
    match resolve_imports(&rs, &Fail, &SrlImportLimits::default()) {
        Err(ReasonerError::Storage(m)) => assert!(m.contains("后端故障")),
        other => panic!("须 Err 穿透，实 {other:?}"),
    }
}

/// 覆盖:§2.2 SRL-079——同 iri 重复导入仅取一次（本集两条 IMPORTS 同址）
#[test]
fn srl079_duplicate_import_once() {
    let lib = format!("{PFX}RULE {{ :a :f 1 }} WHERE {{ :s :p ?o }}");
    let resolver = MapResolver::new(&[("http://example/dup.srl", &lib)]);
    let base = graph_of("PREFIX : <http://example/> :s :p :o .");
    let gi = run_imported(
        &format!("{PFX}IMPORTS <http://example/dup.srl>\nIMPORTS <http://example/dup.srl>"),
        &resolver,
        &base,
    )
    .expect("求值");
    assert!(gi.contains(&(iri(&ex("a")), nn(&ex("f")), int(1))));
    assert_eq!(resolver.calls.load(Ordering::SeqCst), 1);
}

/// 覆盖:§2.2 SRL-080——前缀隔离（导入集与本集同名前缀异 IRI——各自解析期
/// 展开绝对 IRI，合并零串味）
#[test]
fn srl080_prefix_isolation() {
    // 导入集的 `:` = http://lib/，本集的 `:` = http://example/ —— 同名不同域
    let lib = "PREFIX : <http://lib/>\nRULE { :x :f 1 } WHERE { :s :p ?o }";
    let resolver = MapResolver::new(&[("http://example/lib.srl", lib)]);
    let base =
        graph_of("PREFIX : <http://example/> :s :p :o . PREFIX l: <http://lib/> l:s l:p l:o .");
    let gi = run_imported(
        &format!("{PFX}IMPORTS <http://example/lib.srl>"),
        &resolver,
        &base,
    )
    .expect("求值");
    // 导入规则体匹 http://lib/ 域数据 → 产 http://lib/x；不误匹 example 域
    assert!(gi.contains(&(iri("http://lib/x"), nn("http://lib/f"), int(1))));
    assert_eq!(gi.len(), 1, "example 域 :s :p :o 不得触发导入规则");
}
