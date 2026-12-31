//! 批 N T1：ExecConfig.prebound 种子连接语义锁（SPQ-112，Debt #14 委托通路奠基，
//! ADR-N2）
//!
//! SHACL-SPARQL pre-binding（§6.4.1）机制：ExecConfig.prebound = 初始绑定行，
//! 执行时经**代数级变量替换**注入（substitute_prebound：种子变量全模式——含
//! FILTER/BIND/子查询内层——替换为常量 Term + Extend 常量回填结果行）——
//! **零执行器改动**；语义 = 概念代入（种子变量在模式中 → 等值过滤；不在模式中
//! → 逐行携带；冲突 → 零行）。
//! （机制改道注记：子计划独立评审 C-1——初版 Join(Values 种子, plan) 顶层外裹
//! 与 §6.4.1 不等价（FILTER/BIND/子查询内引用不见种子），改道替换机制。）
//!
//! 红绿证据：红步（2026-08-14，base 9de5d2a）——ExecConfig.prebound 类型面先行
//! （字段 + 默认 None），机制未落（execute_algebra_full 未消费）→ ①②③ FAIL
//! （种子被忽略：全行返回/无携带/无过滤）；④⑤ 红步即过锚（None/空种子形态）。
//! 改道后增补（评审要求对抗形态）：FILTER-only/UNION/BIND/子查询四形态——
//! 均为 Join 机制下必挂、替换机制下方可过的形态（机制鉴别力锁）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。
//!
//! 覆盖:测试设计§2.2 SPQ-112（prebound 种子连接语义：过滤/携带/冲突/None/空）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s.to_string()))
}

fn seed_ds() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for (s, o) in [
        ("http://e/a", "http://e/o1"),
        ("http://e/a", "http://e/o2"),
        ("http://e/b", "http://e/o3"),
    ] {
        tx.insert(&Quad::triple(nn(s), NamedNode::new("http://e/p"), nn(o)))
            .unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn run_with_seed(ds: &MemoryDataset, query: &str, seed: Option<Bindings>) -> Vec<Bindings> {
    let q = parse_query(query).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let cfg = ExecConfig {
        union_default: false,
        prebound: seed,
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    };
    execute_algebra_with_config(ds, &alg, &cfg).unwrap()
}

fn s_vals(rows: &[Bindings]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("s"))
        .filter_map(|t| match t {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    out.sort();
    out
}

// 覆盖:测试设计§2.2 SPQ-112（① 种子变量在模式中 → 等值过滤）
#[test]
fn spq_n_prebound_filters_pattern() {
    let ds = seed_ds();
    let mut seed = Bindings::new();
    seed.insert("s".to_string(), nn("http://e/a"));
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?o }",
        Some(seed),
    );
    assert_eq!(rows.len(), 2, "种子 ?s=:a → 仅 :a 两行");
    assert_eq!(s_vals(&rows), ["http://e/a", "http://e/a"]);
}

// 覆盖:测试设计§2.2 SPQ-112（② 种子变量不在模式中 → 逐行携带）
#[test]
fn spq_n_prebound_carries_extra_var() {
    let ds = seed_ds();
    let mut seed = Bindings::new();
    seed.insert("marker".to_string(), nn("http://e/x"));
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o }",
        Some(seed),
    );
    assert_eq!(rows.len(), 3, "种子不影响模式匹配");
    assert!(
        rows.iter()
            .all(|r| r.get("marker") == Some(&nn("http://e/x"))),
        "种子外变量逐行携带"
    );
}

// 覆盖:测试设计§2.2 SPQ-112（③ 种子与模式冲突 → 零行）
#[test]
fn spq_n_prebound_conflict_zero_rows() {
    let ds = seed_ds();
    let mut seed = Bindings::new();
    seed.insert("s".to_string(), nn("http://e/a"));
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p <http://e/o3> }",
        Some(seed),
    );
    assert_eq!(rows.len(), 0, "种子 ?s=:a 与模式 s=:b 行冲突 → 零行");
}

// 覆盖:测试设计§2.2 SPQ-112（④ None/⑤ 空种子 → 现状保持红步即过锚）
#[test]
fn spq_n_prebound_none_and_empty_anchors() {
    let ds = seed_ds();
    let q = "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?o }";
    assert_eq!(run_with_seed(&ds, q, None).len(), 3, "None 种子 = 现状");
    assert_eq!(
        run_with_seed(&ds, q, Some(Bindings::new())).len(),
        3,
        "空种子 = 现状"
    );
}

// 覆盖:测试设计§2.2 SPQ-112（对抗四形态：prebound 变量不经 BGP 绑定、仅在
// FILTER/BIND/子查询内消费——Join 外裹机制必挂、替换机制方可过的鉴别形态，
// 子计划独立评审 C-1 + T1 双审 B I-1 驱动）
#[test]
fn spq_n_prebound_adversarial_forms() {
    let ds = seed_ds();
    // ① FILTER-only：`FILTER(?this = :a)`（无 BGP 绑定面）——替换后 FILTER(:a=:a)
    let mut seed = Bindings::new();
    seed.insert("this".to_string(), nn("http://e/a"));
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?this WHERE { FILTER(?this = :a) }",
        Some(seed.clone()),
    );
    assert_eq!(rows.len(), 1, "FILTER-only 形态：种子代入后恒真 → 单行");
    assert_eq!(
        rows[0].get("this"),
        Some(&nn("http://e/a")),
        "Extend 回填携带"
    );

    // ② UNION 双臂 FILTER（pre-binding-002 同构）
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?this WHERE { { FILTER(?this = :a) } UNION { FILTER(?this = :b) } }",
        Some(seed.clone()),
    );
    assert_eq!(rows.len(), 1, "UNION 形态：仅 :a 臂命中");

    // ③ BIND 消费（pre-binding-004 同构）：BIND(?this AS ?that) → ?that 携带
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?that WHERE { BIND(?this AS ?that) }",
        Some(seed.clone()),
    );
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].get("that"),
        Some(&nn("http://e/a")),
        "BIND 消费种子代入"
    );

    // ④ 子查询内引用（pre-binding-007 同构）：内层 SELECT ?this + FILTER
    // 批 T T10 翻转回穿透（ADR-T7 收窄修订）：SHACL prebound 种子**穿透**子查询——
    // W3C pre-binding-007 硬证据（嵌套 SELECT 内 FILTER($this=…) 须命中，期望
    // conforms=false）；EXISTS 侧独立作用域（Debt #50，Jena 实证）不动，两语义面
    // 分叉各自套件锚定（SPQ-186/187 = EXISTS 侧锁）。
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?this WHERE { { SELECT ?this WHERE { FILTER(?this = :a) } } }",
        Some(seed),
    );
    assert_eq!(rows.len(), 1, "子查询内层代入（替换机制穿透子查询代数）");
}

// 覆盖:测试设计§2.2 SPQ-112（双审 A I-1：lint 表达式面下沉——EXISTS 内嵌
// MINUS 经 FILTER 后门绕过形态必杀；A-M-2：BOUND 共享代入面行为变化锚）
#[test]
fn spq_n_prebound_lint_exists_descent() {
    use rena_sparql::exec::prebound::lint_prebound_query;
    use std::collections::HashSet;
    // I-1：FILTER(EXISTS { ... MINUS ... }) 形态 lint 必拒
    let q = parse_query(
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER(EXISTS { ?s :p ?o2 MINUS { ?s :p :o1 } }) }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let mut pb = HashSet::new();
    pb.insert("this".to_string());
    let err = lint_prebound_query(&alg.pattern, &pb).expect_err("EXISTS 内嵌 MINUS 应拒");
    assert!(err.contains("MINUS"), "下沉捕获 MINUS：{err}");
    // 不下沉则放行的反证锚（同形态无 MINUS → 放行）
    let q = parse_query(
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER(EXISTS { ?s :p ?o2 }) }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    assert!(
        lint_prebound_query(&alg.pattern, &pb).is_ok(),
        "合法 EXISTS 形态不误伤"
    );
}

// 覆盖:测试设计§2.2 SPQ-112（双审 A M-2：BOUND(代入变量) → 常量 true 的通用
// EXISTS 面行为变化锚——批 N T4 前：BOUND(常量) 值类型错误 → FILTER 静默 false；
// T4 起：与 SPARQL 1.2/SEP-0007 substitute 语义对齐（外层绑定变量 BOUND 恒真））
#[test]
fn spq_n_bound_substituted_semantics_anchor() {
    let ds = seed_ds();
    // FILTER EXISTS { FILTER(BOUND(?s)) }：?s 外层绑定 → EXISTS 代入后 BOUND 恒真
    let rows = run_with_seed(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER(EXISTS { FILTER(BOUND(?s)) }) }",
        None,
    );
    assert_eq!(rows.len(), 3, "代入后 BOUND 恒真 → 行全留（新语义锚）");
}

// 覆盖:测试设计§2.2 SPQ-179（批 R T6：变量谓语 Path(Iri("?v")) 编码的预绑代入——
// SHC-152 暴露批 N 以来 $PATH 静默未代入；1.1 套件子集比对面遮蔽未触发 FAIL。
// 双锚：代数面代入为常量谓语 + 端到端仅 :p 值命中）
#[test]
fn spq_179_predicate_position_prebound_substitution() {
    use rena_sparql::ast::{PathExpr, PredicatePat};
    use rena_sparql::exec::physical::substitute_prebound;

    // 代数面：代入后 BGP 谓语位 = 常量 IRI
    let q = parse_query("SELECT $this ?value WHERE { $this $PATH ?value }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let mut seed = Bindings::new();
    seed.insert("this".to_string(), nn("http://e/a"));
    seed.insert("PATH".to_string(), nn("http://e/p"));
    let sub = substitute_prebound(&alg.pattern, &seed);
    let haystack = format!("{sub:?}");
    assert!(
        haystack.contains(r#"Iri("http://e/p")"#),
        "谓语位应代入为常量 IRI: {haystack}"
    );
    // 解析产物锚：变量谓语确为 Path(Iri("?PATH")) 编码（防 parser 编码漂移
    // 使本锁空转——若 parser 改编码，此断言先红提示复审代入双臂覆盖）
    let g = format!("{:?}", alg.pattern);
    assert!(
        g.contains(r#"Path(Iri("?PATH"))"#),
        "parser 变量谓语编码漂移: {g}"
    );
    let _ = (
        PathExpr::Iri("x".to_string()),
        PredicatePat::Iri("x".to_string()),
    );

    // 端到端：:a 有 :p/:q 两谓语——代入后仅 :p 值命中
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            nn("http://e/a"),
            NamedNode::new("http://e/p".to_string()),
            nn("http://e/o1"),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            nn("http://e/a"),
            NamedNode::new("http://e/q".to_string()),
            nn("http://e/o2"),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let rows = run_with_seed(
        &ds,
        "SELECT $this ?value WHERE { $this $PATH ?value }",
        Some(seed),
    );
    let vals: Vec<String> = rows
        .iter()
        .filter_map(|r| r.get("value"))
        .map(|t| format!("{t:?}"))
        .collect();
    assert_eq!(vals.len(), 1, "谓语代入后仅 :p 命中: {vals:?}");
    assert!(vals[0].contains("http://e/o1"), "{vals:?}");
}
