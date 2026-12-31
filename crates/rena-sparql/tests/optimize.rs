//! 优化器 v1 启发式管线测试（批 D T5，ADR-D5/D6）
//!
//! 覆盖：normalize 空 BGP 消除、reorder rdf:type 特案权重、FILTER 下推、
//! StatisticsProvider None 退化启发式、优化等价性、v1 不路由 WCOJ（ADR-D7 守卫）。

use rena_sparql::algebra::{self, GraphPattern};
use rena_sparql::optimize::{HeuristicEstimator, Optimizer};
use rena_sparql::parser::parse_query;

// 覆盖:测试设计§2.2 SPQ-046~060（normalize：空 BGP 消除）
#[test]
fn spq046_normalize_empty_bgp() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :p ?o . {} }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let optimized = opt.optimize(alg.pattern);
    fn no_empty(p: &GraphPattern) -> bool {
        match p {
            GraphPattern::Bgp(v) => !v.is_empty(),
            _ => true,
        }
    }
    fn walk(p: &GraphPattern) -> bool {
        no_empty(p)
            && match p {
                GraphPattern::Filter { inner, .. } => walk(inner),
                GraphPattern::Project { inner, .. } => walk(inner),
                // 递归下钻 Join/LeftJoin/Union：Sequence 折叠的 Join(Bgp, Empty)
                // 须能检出右支 Empty 子树（修复前落 `_ => true` 空转）
                GraphPattern::Join(l, r) => walk(l) && walk(r),
                GraphPattern::LeftJoin { left, right, .. } => walk(left) && walk(right),
                GraphPattern::Union(l, r) => walk(l) && walk(r),
                _ => true,
            }
    }
    assert!(walk(&optimized), "空 BGP 应消除: {optimized:?}");
}

// 覆盖:测试设计§2.2 SPQ-046（normalize 直测：手工构造 Bgp([]) → Empty；
// 解析管线在 translate 阶段已把 `{}` 翻成 GraphPattern::Empty，不产出 Bgp([])，
// 故 normalize 的空 BGP 消除分支只能手工构造直测）
#[test]
fn spq046b_normalize_empty_bgp_direct() {
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let optimized = opt.optimize(GraphPattern::Bgp(vec![]));
    assert!(
        matches!(optimized, GraphPattern::Empty),
        "Bgp([]) 应 normalize 为 Empty: {optimized:?}"
    );
}

// 覆盖:测试设计§2.2 SPQ-046~060（reorder：rdf:type 特案权重，(?x rdf:type TERM) 排前）
#[test]
fn spq047_reorder_rdf_type_special() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :name ?n . ?x a :Character }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let optimized = opt.optimize(alg.pattern);
    // rdf:type 特案：(?x a :Character) 权重 5 < (?x :name ?n) 权重 30——应排为 BGP 首模式
    fn find_bgp(p: &GraphPattern) -> Option<&GraphPattern> {
        match p {
            GraphPattern::Bgp(_) => Some(p),
            GraphPattern::Project { inner, .. } => find_bgp(inner),
            GraphPattern::Filter { inner, .. } => find_bgp(inner),
            _ => None,
        }
    }
    let GraphPattern::Bgp(pats) = find_bgp(&optimized).expect("应含 BGP") else {
        panic!("优化后应含 BGP");
    };
    let first_p = match &pats[0].p {
        rena_sparql::ast::PredicatePat::Iri(s) => s.as_str(),
        _ => "",
    };
    assert_eq!(
        first_p, "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
        "rdf:type 特案模式应排首"
    );
}

// 冒烟:测试设计§2.2 SPQ-048（push_filters 不 panic 回归；语义等价由 spq049 的执行等价断言覆盖）
#[test]
fn spq048_push_filters_down() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :age ?a . FILTER(?a > 18) }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let _ = opt.optimize(alg.pattern);
}

// 冒烟:测试设计§2.2 SPQ-093（StatisticsProvider None 退化启发式不 panic 回归）
#[test]
fn spq093_stats_none_fallback_heuristic() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s ?p ?o }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let _ = opt.optimize(alg.pattern); // 无统计不应 panic
}

// 覆盖:测试设计§2.2 SPQ-049（优化等价性：同一 Dataset 上优化前后执行结果多重集相等）
#[test]
fn spq049_optimize_equivalence() {
    use rena_rdf::term::{NamedNode, Quad, Term};
    use rena_sparql::exec::{execute_algebra, physical};
    use rena_storage::{Dataset, MemoryDataset, WriteTx};

    fn term(s: &str) -> Term {
        Term::NamedNode(NamedNode::new(s))
    }
    // 星型夹具：c1/c2 各挂 name/age 两条（c2 无 age 时 join 应剔除——优化前后须一致）
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for (s, p, o) in [
            ("http://e/c1", "http://e/name", "http://e/裴澈"),
            ("http://e/c1", "http://e/age", "http://e/25"),
            ("http://e/c2", "http://e/name", "http://e/林溪"),
        ] {
            tx.insert(&Quad {
                s: term(s),
                p: NamedNode::new(p),
                o: term(o),
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s ?n WHERE { ?s :name ?n . ?s :age ?a }")
        .unwrap();
    let alg = algebra::translate(&q).unwrap();
    // 优化前执行：直接 plan 未优化的 pattern + 物理执行（绕过 execute_algebra 内部的 optimize）
    let g = ds.default_graph().unwrap();
    // 批 K T2：EXISTS 求值计数字段（Debt #57 护栏），本用例不涉 EXISTS，置默认预算
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen_cell = std::cell::Cell::new(0u64);
    let ctx = physical::ExecCtx {
        graph: &g,
        named_graphs: &[],
        service_executor: None,
        // 批 I T2：ExecCtx 新增 union_default 字段——本用例钉优化前后一致性，
        // 与 union 视图无关，置默认关（标准语义）
        union_default: false,
        // 批 J T1 评审修复（B-M-2）：NOW 缓存字段，本用例不涉 NOW，置空
        now_lexical: String::new(),
        // 批 J T2：活动图字段，本用例不涉 EXISTS/GRAPH 上下文，置默认图
        active_graph: rena_sparql::algebra::GraphName::Default,
        active_default_graph: None,
        // 批 J T3：数据集 override 字段，本用例无 FROM/FROM NAMED，置空
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: physical::MAX_EXISTS_EVALS,
        // 批 L T3：墙钟 deadline 字段，本用例不涉超限面，置默认预算
        rows_seen: &rows_seen_cell,
        exec_deadline: std::time::Instant::now() + physical::MAX_EXEC_WALLCLOCK,
        // 批 Q2 T6：union 视图缓存字段，本用例不涉 union_default 开态
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        // 批 R T6-A3：自定义函数钩字段，本用例不涉，置 None
        custom_fn: None,
        // 批 AK（ADR-AK3）：HNSW 注入钩字段，本用例不涉 knn_ann，置 None
        embedding_index: None,
        score_registry: None,
        // 批 BB（ADR-BB3）：统计槽字段，本用例不涉，置 None
        score_stats: None,
    };
    // 批 J T1：physical::execute Result 化（ADR-J1）——测试侧直接调用点补 unwrap；
    // 批 J 终审深审 C-1：plan 亦 Result 化（链长护栏）——测试侧补 unwrap
    let rows_before = physical::execute(&physical::plan(&alg.pattern).unwrap(), &ctx).unwrap();
    // 优化后执行：execute_algebra 内部过 Optimizer 三 pass 管线
    let rows_after = execute_algebra(&ds, &alg).unwrap();
    // 结果多重集相等（Bindings 为 HashMap 无序：以按键排序的 (变量, Term) 序列为行键，
    // 行键序列再排序后比较——避免 HashMap Debug 迭代序非确定导致伪失败）
    fn row_key(r: &rena_sparql::exec::Bindings) -> Vec<(String, Term)> {
        let mut v: Vec<(String, Term)> = r.iter().map(|(k, t)| (k.clone(), t.clone())).collect();
        v.sort();
        v
    }
    let mut before: Vec<_> = rows_before.iter().map(row_key).collect();
    let mut after: Vec<_> = rows_after.iter().map(row_key).collect();
    before.sort();
    after.sort();
    assert_eq!(before, after, "优化前后执行结果多重集相等");
}

// 覆盖:ADR-D7 守卫——v1 计划不含 LeapfrogTriejoin
#[test]
fn spq094_v1_plan_no_wcoj() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s ?p ?o WHERE { ?s ?p ?o }").unwrap();
    let alg = algebra::translate(&q).unwrap();
    let opt = Optimizer {
        estimator: Some(Box::new(HeuristicEstimator { stats: None })),
    };
    let optimized = opt.optimize(alg.pattern);
    // v1 优化器不路由 WCOJ：BGP 重排后仍为 Bgp（计划恒 IndexNestedLoop）
    fn contains_join_rewrite(p: &GraphPattern) -> bool {
        match p {
            // v1 优化器不把 BGP 改写为其他 join 形态（WCOJ 路由是 v3，ADR-D7）
            GraphPattern::Join(..) => true,
            GraphPattern::Project { inner, .. } => contains_join_rewrite(inner),
            GraphPattern::Filter { inner, .. } => contains_join_rewrite(inner),
            _ => false,
        }
    }
    assert!(!contains_join_rewrite(&optimized), "v1 计划不含 WCOJ 路由");
}
