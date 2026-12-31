//! 批 CE-A1（P2 #17 移门回拉）：WCOJ 完整闭环测试（SPQ-276~290，测试设计
//! §2.2 批 CE-A1 补充段）。
//!
//! 面：环形识别（变量共现图 + GYO 消元残余环 = 三角形以上）/ AGM 界估计
//! （√(∏|R_i|) vs 二元 join 链估计，4× 严格阈值路由）/ 真 LFTJ 执行器
//! （逐变量 leapfrog 交）/ **结果集与二元 join 路径逐字对拍**（三角/四角/
//! 含常量/含字面量/GRAPH 混形）/ 非环 BGP 零路由变化回归锚。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName, TriplePattern, Variable};
use rena_sparql::ast::{PredicatePat, TermPat};
use rena_sparql::error::QueryError;
use rena_sparql::exec::{execute_algebra_with_config, explain_plan, Bindings, ExecConfig};
use rena_sparql::optimize::ring::{detect_ring, should_route};
use rena_sparql::optimize::{BindingContext, CardinalityEstimator, Estimate, StatisticsProvider};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::sync::Arc;
use std::time::Instant;

// ---------------------------------------------------------------------------
// 测试夹具
// ---------------------------------------------------------------------------

fn tp(t: &str) -> TermPat {
    if let Some(v) = t.strip_prefix('?') {
        TermPat::Var(v.to_string())
    } else if t.starts_with('"') {
        TermPat::Literal(t.trim_matches('"').to_string(), None, None, None)
    } else {
        TermPat::Iri(format!("http://e/{t}"))
    }
}

/// 模式构造：s/o 用 `?v`（变量）/裸名（IRI http://e/名）/"…"（字面量）；
/// p 用裸名（IRI）或 `?p`（变量谓语——parser 占位编码同形）
fn pat(s: &str, p: &str, o: &str) -> TriplePattern {
    TriplePattern {
        s: tp(s),
        p: if let Some(v) = p.strip_prefix('?') {
            PredicatePat::Path(rena_sparql::ast::PathExpr::Iri(format!("?{v}")))
        } else {
            PredicatePat::Iri(format!("http://e/{p}"))
        },
        o: tp(o),
    }
}

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("http://e/{s}")))
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: None,
        s: nn(s),
        p: NamedNode::new(format!("http://e/{p}")),
        o: nn(o),
    }
}

fn named_quad(g: &str, s: &str, p: &str, o: &str) -> Quad {
    Quad {
        g: Some(NamedNode::new(format!("http://e/{g}"))),
        s: nn(s),
        p: NamedNode::new(format!("http://e/{p}")),
        o: nn(o),
    }
}

fn ds_of(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in quads {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

fn norm_rows(rows: &[Bindings]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            let mut pairs: Vec<String> = r.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            pairs.sort();
            format!("{{{}}}", pairs.join(" "))
        })
        .collect();
    out.sort();
    out
}

/// 统计桩：任意谓语 total=1000 / distinct s/o=2 / pair 无——真实估计器链下
/// 三角环二元 join 估计（≈10⁸ 量级）远超 AGM×4（≈1.3×10⁵），触发路由
struct StatsStub;

impl StatisticsProvider for StatsStub {
    fn predicate_total(&self, _p: &NamedNode) -> Option<u64> {
        Some(1000)
    }
    fn predicate_distinct_subject(&self, _p: &NamedNode) -> Option<u64> {
        Some(2)
    }
    fn predicate_distinct_object(&self, _p: &NamedNode) -> Option<u64> {
        Some(2)
    }
    fn pair_count(&self, _p1: &NamedNode, _p2: &NamedNode) -> Option<u64> {
        None
    }
    fn epoch(&self) -> u64 {
        0
    }
}

fn run_cfg(ds: &MemoryDataset, query: &str, cfg: &ExecConfig) -> Result<Vec<Bindings>, QueryError> {
    let q = parse_query(query).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    execute_algebra_with_config(ds, &alg, cfg)
}

fn routed_cfg() -> ExecConfig {
    ExecConfig {
        stats: Some(Arc::new(StatsStub)),
        ..ExecConfig::default()
    }
}

fn binary_cfg() -> ExecConfig {
    ExecConfig {
        stats: Some(Arc::new(StatsStub)),
        disable_wcoj: true,
        ..ExecConfig::default()
    }
}

/// 对拍：同查询同数据，WCOJ 路由计划 vs 二元 join 计划，结果多重集逐字一致
fn assert_parity(ds: &MemoryDataset, query: &str) -> (usize, usize) {
    let routed = run_cfg(ds, query, &routed_cfg()).expect("routed exec");
    let binary = run_cfg(ds, query, &binary_cfg()).expect("binary exec");
    assert_eq!(
        norm_rows(&routed),
        norm_rows(&binary),
        "LFTJ 与二元 join 结果集必须逐字一致: {query}"
    );
    assert!(
        explain_plan(
            ds,
            &algebra::translate(&parse_query(query).expect("p")).expect("t"),
            &routed_cfg()
        )
        .expect("explain")
        .contains("\"op\":\"Leapfrog\""),
        "路由臂计划必须含 Leapfrog 算子: {query}"
    );
    (routed.len(), binary.len())
}

/// 定值估计器：按谓语查表定基数；join 估计 = 笛卡尔（shrink=false）或
/// 萎缩（shrink=true, l·r/1000 下界 0.5）——路由判定面测试用
struct FixedEst {
    cards: Vec<(&'static str, f64)>,
    shrink: bool,
}

impl CardinalityEstimator for FixedEst {
    fn estimate_pattern(
        &self,
        pat: &TriplePattern,
        _bound: &BindingContext,
        _graph: &GraphName,
    ) -> Estimate {
        let card = match &pat.p {
            PredicatePat::Iri(p) => self
                .cards
                .iter()
                .find(|(k, _)| k == p)
                .map(|(_, c)| *c)
                .unwrap_or(100.0),
            _ => 100.0,
        };
        Estimate {
            cardinality: card,
            multiplicities: vec![],
            var_predicates: vec![],
            consumed_pairs: vec![],
        }
    }
    fn estimate_join(
        &self,
        left: &Estimate,
        right: &Estimate,
        _keys: &[Variable],
        _graph: &GraphName,
    ) -> Estimate {
        let c = if self.shrink {
            (left.cardinality * right.cardinality / 1000.0).max(0.5)
        } else {
            left.cardinality * right.cardinality
        };
        Estimate {
            cardinality: c,
            multiplicities: vec![],
            var_predicates: vec![],
            consumed_pairs: vec![],
        }
    }
}

// ---------------------------------------------------------------------------
// SPQ-276~280 环形识别（GYO 消元残余环）
// ---------------------------------------------------------------------------

// 覆盖:§2.2 SPQ-276
#[test]
fn spq276_ring_detect_triangle() {
    let pats = vec![
        pat("?a", "k", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?a"),
    ];
    let ring = detect_ring(&pats).expect("三角形必须识别为环");
    assert_eq!(ring.atoms.len(), 3);
    assert_eq!(ring.var_order.len(), 3, "三环变量: {:?}", ring.var_order);
    // 度全 2 → 名字典序
    let names: Vec<&str> = ring.var_order.iter().map(|v| v.0.as_str()).collect();
    assert_eq!(names, vec!["a", "b", "c"]);
}

// 覆盖:§2.2 SPQ-277
#[test]
fn spq277_ring_detect_square() {
    let pats = vec![
        pat("?a", "k", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?d"),
        pat("?d", "k", "?a"),
    ];
    let ring = detect_ring(&pats).expect("四角形必须识别为环");
    assert_eq!(ring.atoms.len(), 4);
    assert_eq!(ring.var_order.len(), 4);
}

// 覆盖:§2.2 SPQ-278
#[test]
fn spq278_no_ring_chain_and_var_predicate() {
    // 链（无环）→ GYO 消元归零
    let chain = vec![
        pat("?a", "k", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?d"),
    ];
    assert!(detect_ring(&chain).is_none(), "链不得识别为环");
    // 变量谓语原子不合格（保守排除）→ 残余两原子不成环
    let mixed = vec![
        pat("?a", "?p", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?a"),
    ];
    assert!(detect_ring(&mixed).is_none(), "变量谓语原子不参与成环");
}

// 覆盖:§2.2 SPQ-279
#[test]
fn spq279_ring_core_with_pendant() {
    // 三角 + 悬垂边：GYO 消去悬垂，残余三角环
    let pats = vec![
        pat("?x", "k", "?y"),
        pat("?y", "k", "?z"),
        pat("?z", "k", "?x"),
        pat("?x", "k", "?w"),
    ];
    let ring = detect_ring(&pats).expect("残余三角环");
    assert_eq!(ring.atoms.len(), 3, "悬垂原子须被 GYO 消去");
    assert!(
        ring.var_order.iter().all(|v| v.0 != "w"),
        "悬垂变量不在环变量序: {:?}",
        ring.var_order
    );
}

// 覆盖:§2.2 SPQ-280
#[test]
fn spq280_two_pattern_no_ring() {
    let pats = vec![pat("?a", "k", "?b"), pat("?b", "k", "?a")];
    assert!(detect_ring(&pats).is_none(), "两原子不成环（≥3 门槛）");
}

// ---------------------------------------------------------------------------
// SPQ-281~284 AGM 界 + 4× 路由 + 计划面
// ---------------------------------------------------------------------------

// 覆盖:§2.2 SPQ-281
#[test]
fn spq281_route_when_agm4x_below_binary() {
    // 全 100：AGM=√(100³)=1000，×4=4000 < 二元链 100·100·100=10⁶ → 路由
    let pats = vec![
        pat("?a", "k", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?a"),
    ];
    let ring = detect_ring(&pats).expect("ring");
    let est = FixedEst {
        cards: vec![],
        shrink: false,
    };
    assert!(should_route(&ring, &est, &GraphName::Default));
}

// 覆盖:§2.2 SPQ-282
#[test]
fn spq282_no_route_when_binary_cheaper_and_strict_boundary() {
    let pats = vec![
        pat("?a", "k", "?b"),
        pat("?b", "k", "?c"),
        pat("?c", "k", "?a"),
    ];
    let ring = detect_ring(&pats).expect("ring");
    // 二元链萎缩（≈1）→ AGM×4=4000 ≥ 1 不路由
    let shrink = FixedEst {
        cards: vec![],
        shrink: true,
    };
    assert!(!should_route(&ring, &shrink, &GraphName::Default));
    // 严格边界：AGM×4 == 二元估计 → 不路由（严格 <）
    let boundary_pats = vec![
        pat("?a", "p1", "?b"),
        pat("?b", "p2", "?c"),
        pat("?c", "p3", "?a"),
    ];
    let ring = detect_ring(&boundary_pats).expect("ring");
    let boundary = FixedEst {
        cards: vec![
            ("http://e/p1", 16.0),
            ("http://e/p2", 1.0),
            ("http://e/p3", 1.0),
        ],
        shrink: false,
    };
    // AGM=√(16·1·1)=4，×4=16；二元链=16·1·1=16 → 16 < 16 不成立
    assert!(!should_route(&ring, &boundary, &GraphName::Default));
}

// 覆盖:§2.2 SPQ-283
#[test]
fn spq283_explain_plan_contains_leapfrog_when_routed() {
    let ds = ds_of(vec![quad("n1", "k", "n2")]);
    let q = parse_query(
        "PREFIX : <http://e/> SELECT ?a ?b ?c WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }",
    )
    .expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let json = explain_plan(&ds, &alg, &routed_cfg()).expect("explain");
    assert!(
        json.contains("\"op\":\"Leapfrog\""),
        "路由后计划须含 Leapfrog: {json}"
    );
}

// 覆盖:§2.2 SPQ-284
#[test]
fn spq284_acyclic_bgp_plan_unchanged_regression_anchor() {
    let ds = ds_of(vec![quad("n1", "k", "n2")]);
    let q =
        parse_query("PREFIX : <http://e/> SELECT ?a ?d WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?d }")
            .expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let with_stats = explain_plan(&ds, &alg, &routed_cfg()).expect("explain stats");
    assert!(
        !with_stats.contains("Leapfrog"),
        "非环 BGP 零路由变化（回归锚）: {with_stats}"
    );
}

// ---------------------------------------------------------------------------
// SPQ-285~289 LFTJ ↔ 二元 join 结果集逐字对拍
// ---------------------------------------------------------------------------

// 覆盖:§2.2 SPQ-285
#[test]
fn spq285_parity_triangle() {
    // 三角：1→2→3→1、1→3→4→1 两个三角 + 噪声边
    let ds = ds_of(vec![
        quad("n1", "k", "n2"),
        quad("n2", "k", "n3"),
        quad("n3", "k", "n1"),
        quad("n1", "k", "n3"),
        quad("n3", "k", "n4"),
        quad("n4", "k", "n1"),
        quad("n4", "k", "n5"),
        quad("n5", "k", "n6"),
    ]);
    let (r, b) = assert_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?a ?b ?c WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }",
    );
    // 主会话核验修正（A1 残留未实跑）：查询是有向 3-环，每环 3 个旋
    // 转赋值 ×2 环 = 6 行（binary 路径同为 6——对拍锚正确，原断言 2 为
    // A1 残留把「环数」误当「赋值数」）
    assert_eq!(r, 6, "两有向环 × 3 旋转: routed={r} binary={b}");
}

// 覆盖:§2.2 SPQ-286
#[test]
fn spq286_parity_square() {
    // 四角：1→2→3→4→1
    let ds = ds_of(vec![
        quad("n1", "k", "n2"),
        quad("n2", "k", "n3"),
        quad("n3", "k", "n4"),
        quad("n4", "k", "n1"),
        quad("n1", "k", "n5"),
        quad("n5", "k", "n2"),
    ]);
    let (r, _) = assert_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?a ?b ?c ?d WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?d . ?d :k ?a }",
    );
    // 主会话核验修正：有向 4-环 = 4 个旋转赋值（binary 同为 4）
    assert_eq!(r, 4, "单有向四环 × 4 旋转");
}

// 覆盖:§2.2 SPQ-287
#[test]
fn spq287_parity_with_constant_atom() {
    // 含常量原子混形：第三原子 ?a :k :X 收窄——常量原子参与环（?a 度 3）
    let ds = ds_of(vec![
        quad("n1", "k", "n2"),
        quad("n2", "k", "n1"),
        quad("n1", "k", "X"),
        quad("n3", "k", "n4"),
        quad("n4", "k", "n3"),
        // n3/n4 互边但无常量边 → 不产出
    ]);
    let (r, _) = assert_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?a ?b WHERE { ?a :k ?b . ?b :k ?a . ?a :k :X }",
    );
    // 主会话核验修正：常量收窄后唯一解 (a,b)=(n1,n2)——n2 无 X 边
    assert_eq!(r, 1, "常量原子收窄唯一解: routed={r}");
}

// 覆盖:§2.2 SPQ-288
#[test]
fn spq288_parity_with_literal_atom() {
    // 含字面量宾语原子混形
    let ds = {
        let mut v = vec![
            quad("n1", "k", "n2"),
            quad("n2", "k", "n1"),
            quad("n3", "k", "n4"),
            quad("n4", "k", "n3"),
        ];
        v.push(Quad {
            g: None,
            s: nn("n1"),
            p: NamedNode::new("http://e/name"),
            o: Term::Literal(Literal {
                lexical: "Alan".to_string(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        });
        ds_of(v)
    };
    let (r, _) = assert_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?a ?b WHERE { ?a :k ?b . ?b :k ?a . ?a :name \"Alan\" }",
    );
    // 主会话核验修正：字面量收窄后唯一解 (a,b)=(n1,n2)——n2 无 name 边
    assert_eq!(r, 1, "字面量原子收窄唯一解: routed={r}");
}

// 覆盖:§2.2 SPQ-289
#[test]
fn spq289_parity_graph_named_triangle() {
    // GRAPH 命名图内三角（图上下文随 Leapfrog 算子字段贯穿）
    let ds = ds_of(vec![
        named_quad("g", "n1", "k", "n2"),
        named_quad("g", "n2", "k", "n3"),
        named_quad("g", "n3", "k", "n1"),
        // 默认图同形态不得混入
        quad("n1", "k", "n9"),
        quad("n9", "k", "n8"),
        quad("n8", "k", "n1"),
    ]);
    let (r, _) = assert_parity(
        &ds,
        "PREFIX : <http://e/> SELECT ?a ?b ?c WHERE { GRAPH <http://e/g> { ?a :k ?b . ?b :k ?c . ?c :k ?a } }",
    );
    // 主会话核验修正：有向 3-环 = 3 个旋转赋值（默认图同形态隔离不混入）
    assert_eq!(r, 3, "命名图内有向三环 × 3 旋转");
}

// 覆盖:§2.2 SPQ-290
#[test]
fn spq290_dense_ring_perf_anchor_and_correctness() {
    // 合成稠密环：N=50 全 i≠j 双向边（2450 边）——任意三点组出 2 有向
    // 环 × 3 旋转 = 6 赋值，总数 C(50,3)×6 = 117600
    //（主会话核验修正：A1 残留原单向 i<j 边是 DAG——有向 3-环恒 0，
    // 预期 19600 系把无向三角数误当有向环赋值数）
    let n = 50u32;
    let mut quads = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            quads.push(quad(&format!("n{i}"), "k", &format!("n{j}")));
            quads.push(quad(&format!("n{j}"), "k", &format!("n{i}")));
        }
    }
    let ds = ds_of(quads);
    let query = "PREFIX : <http://e/> SELECT ?a ?b ?c WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }";
    let t0 = Instant::now();
    let routed = run_cfg(&ds, query, &routed_cfg()).expect("routed");
    let t_routed = t0.elapsed();
    let t1 = Instant::now();
    let binary = run_cfg(&ds, query, &binary_cfg()).expect("binary");
    let t_binary = t1.elapsed();
    assert_eq!(routed.len(), 117600, "有向环计数正确性锚");
    assert_eq!(norm_rows(&routed), norm_rows(&binary), "稠密环逐字对拍");
    eprintln!(
        "[SPQ-290] N=50 稠密三角: LFTJ {:?} vs 二元 {:?}（行数 {}）",
        t_routed,
        t_binary,
        routed.len()
    );
}

#[test]
fn issue138_b3_tree_with_type_filters_does_not_route_leapfrog() {
    let pats = vec![
        pat("?r1", "type", "Claim"),
        pat("?r1", "sourceCharacter", "?sc"),
        pat("?r1", "targetCharacter", "?mc"),
        pat("?sc", "characterId", "?s"),
        pat("?mc", "characterId", "?mid"),
        pat("?r2", "type", "Claim"),
        pat("?r2", "sourceCharacter", "?mc"),
        pat("?r2", "targetCharacter", "?oc"),
        pat("?oc", "characterId", "?o"),
    ];
    assert!(
        detect_ring(&pats).is_none(),
        "树形二元连接叠加一元类型过滤不得误判成环"
    );

    let ds = ds_of(vec![quad("n1", "k", "n2")]);
    let q = parse_query(
        "PREFIX : <http://e/>
         SELECT ?s ?mid ?o WHERE {
           ?r1 a :Claim ; :sourceCharacter ?sc ; :targetCharacter ?mc .
           ?sc :characterId ?s .
           ?mc :characterId ?mid .
           ?r2 a :Claim ; :sourceCharacter ?mc ; :targetCharacter ?oc .
           ?oc :characterId ?o
         } LIMIT 100",
    )
    .expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let json = explain_plan(&ds, &alg, &routed_cfg()).expect("explain");
    assert!(
        !json.contains("\"op\":\"Leapfrog\""),
        "B3 形态计划不得包含 Leapfrog: {json}"
    );
}

#[test]
fn issue138_union_limit_short_circuits_without_executing_unreached_branch() {
    let mut quads = Vec::new();
    for i in 0..8 {
        quads.push(quad(&format!("e{i}"), "NEXT", &format!("m{i}")));
        quads.push(quad(&format!("m{i}"), "NEXT", &format!("t{i}")));
    }
    let ds = ds_of(quads);
    // 右支含非 SILENT SERVICE <urn:must-not-execute>（若被执行必定报错）与 Distinct（不可拉取，需走 LazyOp）
    let q = parse_query(
        "PREFIX : <http://e/>
         SELECT ?s ?mid ?o WHERE {
           { ?s :NEXT ?mid . ?mid :NEXT ?o }
           UNION
           { SELECT DISTINCT ?s ?mid ?o WHERE { SERVICE <urn:must-not-execute> { ?s :P ?mid . ?mid :Q ?o } } }
         } LIMIT 5",
    )
    .expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let t0 = Instant::now();
    let rows = run_cfg(&ds, "PREFIX : <http://e/> SELECT ?s ?mid ?o WHERE { { ?s :NEXT ?mid . ?mid :NEXT ?o } UNION { SELECT DISTINCT ?s ?mid ?o WHERE { SERVICE <urn:must-not-execute> { ?s :P ?mid . ?mid :Q ?o } } } } LIMIT 5", &ExecConfig::default())
        .expect("左支足量 5 行时不得触发右支 SERVICE");
    assert_eq!(rows.len(), 5);
    assert!(
        t0.elapsed().as_millis() < 200,
        "UNION+LIMIT 短路不应超过 200ms: {:?}",
        t0.elapsed()
    );
    let _ = alg;
}

#[test]
fn issue138_leapfrog_respects_query_guard_deadline_under_500ms() {
    let n = 60u32;
    let mut quads = Vec::new();
    for i in 0..n {
        for j in (i + 1)..n {
            quads.push(quad(&format!("n{i}"), "k", &format!("n{j}")));
            quads.push(quad(&format!("n{j}"), "k", &format!("n{i}")));
        }
    }
    let ds = ds_of(quads);
    let query = "PREFIX : <http://e/> SELECT ?a ?b ?c WHERE { ?a :k ?b . ?b :k ?c . ?c :k ?a }";
    let t0 = Instant::now();
    let _guard = rena_sparql::exec::guard::set_query_guard(rena_sparql::exec::guard::QueryGuard {
        deadline: std::time::Instant::now() + std::time::Duration::from_millis(120),
        timeout_ms: 120,
        cancel: None,
        max_records: 50_000_000,
        memory_lease: None,
    });
    let res = run_cfg(&ds, query, &routed_cfg());
    let elapsed = t0.elapsed();
    assert!(
        matches!(res, Err(QueryError::ResourceLimit(_))),
        "重度 Leapfrog 环应被 120ms QueryGuard 及时中断，实得: {res:?}"
    );
    assert!(
        elapsed.as_millis() < 500,
        "取消/超时中断延迟应 < 500ms，实测: {:?}",
        elapsed
    );
}
