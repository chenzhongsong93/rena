//! 覆盖:测试设计§3.3 INT-104（批 S2 T6，ADR-S2-1/2/5「RulesetSpec::SrlText 引擎全链
//! 接通 + rena-fuseki 生产桥」）：
//! - 端到端：注册（解析→IMPORTS 合并→良构→分层→SrlCompiled 存储）→ 物化（注入
//!   FusekiSrlBridge 求值表达式函数）→ 派生集断言（GI 差分 = ClosureResult.derived，
//!   g=None，统计面 rounds/derived_new 回填）；
//! - fail-closed 三臂：无桥物化 → Unsupported（ADR-S2-2 契约维持）；IMPORTS 无
//!   resolver 注册 → 默认拒绝（ADR-S2-5）；compose 混编 SRL 规则集 → Unsupported
//!   （防静默空并）。

use rena_fuseki::srl_bridge::FusekiSrlBridge;
use rena_owl::engine::{DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec};
use rena_owl::error::ReasonerError;
use rena_owl::srl::SrlImportResolver;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::Arc;

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

fn iri(local: &str) -> Term {
    Term::NamedNode(nn(local))
}

fn int(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn t(s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s: iri(s),
        p: nn(p),
        o,
    }
}

fn base_with(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("begin_write");
    for q in quads {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

/// map 白名单 resolver（INT-104 IMPORTS 臂夹具）
struct MapResolver(HashMap<String, String>);

impl SrlImportResolver for MapResolver {
    fn resolve(&self, iri: &str) -> Result<Option<String>, ReasonerError> {
        Ok(self.0.get(iri).cloned())
    }
}

/// 覆盖:测试设计§3.3 INT-104 主链——注册（三关+存储）→ 生产桥物化 → 派生集
#[test]
fn int104_srl_engine_end_to_end() {
    let ds = base_with(vec![t("a", "n", int(2)), t("b", "n", int(3))]);
    let g = ds.default_graph().expect("default_graph");
    let mut e = DatalogEngine::default();
    e.set_srl_fn_evaluator(Arc::new(FusekiSrlBridge(
        ds.default_graph().expect("bridge graph"),
    )));
    let id = e
        .register_ruleset(RulesetSpec::SrlText(format!(
            "PREFIX ex: <{EX}> RULE {{ ?s ex:double ?d }} WHERE {{ ?s ex:n ?n . SET( ?d := ?n * 2 ) }}"
        )))
        .expect("SRL 注册（解析→良构→分层→存储）");
    // 注册产物断言：SRL 承载臂置位 + 层序列非空（访问面空壳 = ADR-S2-1 不降 Datalog）
    let rs = e.get_ruleset(id).expect("ruleset");
    assert!(rs.srl.is_some(), "SRL 承载臂置位");
    assert!(rs.rules().is_empty(), "Datalog 访问面空壳");
    let res = e
        .materialize(&g, id, &MaterializeLimits::default())
        .expect("物化（生产桥求值）");
    assert_eq!(res.derived.len(), 2, "派生集基数: {:?}", res.derived);
    assert!(res
        .derived
        .iter()
        .any(|q| q.s == iri("a") && q.p == nn("double") && q.o == int(4)));
    assert!(res
        .derived
        .iter()
        .any(|q| q.s == iri("b") && q.p == nn("double") && q.o == int(6)));
    assert!(
        res.derived.iter().all(|q| q.g.is_none()),
        "SRL 派生恒默认图"
    );
    assert_eq!(res.stats.derived_new, 2, "统计面 derived_new");
    assert!(res.stats.rounds >= 1, "do-while 轮数回填");
}

/// 覆盖:INT-104 fail-closed 臂①——无桥物化 = Unsupported（ADR-S2-2 契约维持；
/// 注册三关不受影响）
#[test]
fn int104_no_bridge_materialize_failclosed() {
    let ds = base_with(vec![t("a", "n", int(2))]);
    let g = ds.default_graph().expect("default_graph");
    let mut e = DatalogEngine::default();
    let id = e
        .register_ruleset(RulesetSpec::SrlText(format!(
            "PREFIX ex: <{EX}> RULE {{ ?s ex:double ?d }} WHERE {{ ?s ex:n ?n . SET( ?d := ?n * 2 ) }}"
        )))
        .expect("注册三关不依赖求值器");
    let err = e
        .materialize(&g, id, &MaterializeLimits::default())
        .expect_err("无桥物化须 fail-closed");
    assert!(
        matches!(err, ReasonerError::Unsupported(ref m) if m.contains("SrlFnEvaluator")),
        "错误族+装配点指引: {err}"
    );
}

/// 覆盖:INT-104 fail-closed 臂②——IMPORTS 无 resolver 注册 = 默认拒绝（ADR-S2-5
/// 规范「MUST signal an error」逐字）；注入白名单 resolver 后全链可通
///（合并规则集派生 = 导入规则+本集规则双侧生效）
#[test]
fn int104_imports_default_deny_then_resolver() {
    let text = format!(
        "PREFIX ex: <{EX}> IMPORTS <http://lib/a> RULE {{ ?s ex:q ?o }} WHERE {{ ?s ex:p ?o }}"
    );
    let mut e = DatalogEngine::default();
    let err = e
        .register_ruleset(RulesetSpec::SrlText(text.clone()))
        .expect_err("IMPORTS 无 resolver = 默认拒绝");
    assert!(
        matches!(err, ReasonerError::Unsupported(ref m) if m.contains("SrlImportResolver")),
        "默认拒绝: {err}"
    );

    // 白名单 resolver 注入 → 注册合并 → 物化双侧派生
    let mut map = HashMap::new();
    map.insert(
        "http://lib/a".to_string(),
        format!("PREFIX ex: <{EX}> RULE {{ ?s ex:r ?o }} WHERE {{ ?s ex:p ?o }}"),
    );
    e.set_srl_import_resolver(Arc::new(MapResolver(map)));
    let ds = base_with(vec![t("w", "p", iri("v"))]);
    let g = ds.default_graph().expect("default_graph");
    e.set_srl_fn_evaluator(Arc::new(FusekiSrlBridge(
        ds.default_graph().expect("bridge graph"),
    )));
    let id = e
        .register_ruleset(RulesetSpec::SrlText(text))
        .expect("resolver 注入后注册");
    let res = e
        .materialize(&g, id, &MaterializeLimits::default())
        .expect("合并规则集物化");
    assert_eq!(
        res.derived.len(),
        2,
        "导入规则+本集规则双侧派生: {:?}",
        res.derived
    );
    assert!(res
        .derived
        .iter()
        .any(|q| q.p == nn("r") && q.s == iri("w") && q.o == iri("v")));
    assert!(res
        .derived
        .iter()
        .any(|q| q.p == nn("q") && q.s == iri("w") && q.o == iri("v")));
}

/// 覆盖:INT-104 fail-closed 臂③——compose 混编 SRL 规则集 = Unsupported
///（防静默空并：SRL 求值语义非 Datalog 规则并集，ADR-S2-1）
#[test]
fn int104_compose_srl_failclosed() {
    let mut e = DatalogEngine::default();
    let id = e
        .register_ruleset(RulesetSpec::SrlText(format!(
            "PREFIX ex: <{EX}> RULE {{ ?s ex:q ?o }} WHERE {{ ?s ex:p ?o }}"
        )))
        .expect("注册");
    let err = e
        .compose(&[id])
        .expect_err("compose 混编 SRL 须 fail-closed");
    assert!(
        matches!(err, ReasonerError::Unsupported(ref m) if m.contains("compose")),
        "compose 拒绝: {err}"
    );
}
