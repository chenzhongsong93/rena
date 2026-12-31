//! 批 BB（ADR-BB2/BB3：统计注入开态 reorder + EXPLAIN ANALYZE）行为锁：
//! SPQ-222~223。
//!
//! SPQ-222：ExecConfig.stats Some 时统计驱动 reorder——低基数谓语升为
//! Join 左驱动（计划树可断言）；None 态书写序保持（零退化）。
//! SPQ-223：explain_analyze——score 查询执行收集 score_calls（模型/候选数
//! /批数），无 score 查询空数组。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::execute_query_with_config;
use rena_sparql::exec::physical::{ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use rena_sparql::exec::{explain_analyze, explain_plan, ExecConfig, QueryResult};
use rena_sparql::optimize::MemStatsProvider;
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::Arc;

const EX: &str = "https://ex.dev/";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

/// p1 高基数（10 条）+ p2 低基数（2 条），两谓语共享主语 s1/s2
fn ds_skew() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let s = |i: usize| Term::NamedNode(nn(&format!("{EX}s{i}")));
    for i in 1..=2 {
        // s1/s2 各挂 p1 × 5（总 10）+ p2 × 1（总 2）
        for j in 1..=5 {
            tx.insert(&Quad::triple(
                s(i),
                nn(&format!("{EX}p1")),
                Term::NamedNode(nn(&format!("{EX}v{i}{j}"))),
            ))
            .expect("ins");
        }
        tx.insert(&Quad::triple(
            s(i),
            nn(&format!("{EX}p2")),
            Term::NamedNode(nn(&format!("{EX}w{i}"))),
        ))
        .expect("ins");
    }
    tx.commit().expect("commit");
    ds
}

fn plan_json(ds: &MemoryDataset, q: &str, cfg: &ExecConfig) -> String {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    explain_plan(ds, &alg, cfg).expect("explain")
}

// 覆盖:测试设计批 BB 段 SPQ-222（统计注入开态：低基数谓语升 Join 左驱动；
// None 态书写序零退化）
#[test]
fn spq222_stats_driven_reorder() {
    let ds = ds_skew();
    let g = ds.default_graph().expect("g");
    let stats = Arc::new(MemStatsProvider::collect(&g));
    let q = format!("SELECT ?s ?a ?b WHERE {{ ?s <{EX}p1> ?a . ?s <{EX}p2> ?b }}");

    // 开态：p2（total=2）先于 p1（total=10）——计划 Join 左的谓语 = p2
    let cfg_on = ExecConfig {
        stats: Some(stats),
        ..Default::default()
    };
    let json_on = plan_json(&ds, &q, &cfg_on);
    let left_idx = json_on.find("\"op\":\"Join\"").expect("Join 节点");
    let seg = &json_on[left_idx..];
    // left 子树先出现——左谓语应为 p2（低基数升左）
    let p2_first = seg
        .find("\"p\":\"https://ex.dev/p2\"")
        .expect("p2 谓语出现")
        < seg
            .find("\"p\":\"https://ex.dev/p1\"")
            .expect("p1 谓语出现");
    assert!(p2_first, "统计开态低基数 p2 升左驱动：{seg}");

    // None 态：同权重书写序——p1（书写首位）保持左（零退化锚）
    let json_off = plan_json(&ds, &q, &ExecConfig::default());
    let left_idx2 = json_off.find("\"op\":\"Join\"").expect("Join");
    let seg2 = &json_off[left_idx2..];
    let p1_first = seg2.find("\"p\":\"https://ex.dev/p1\"").expect("p1")
        < seg2.find("\"p\":\"https://ex.dev/p2\"").expect("p2");
    assert!(p1_first, "None 态书写序保持（零退化）：{seg2}");

    // 两态执行结果集等价（纯优化非语义——行序无保证）
    let run = |cfg: &ExecConfig| {
        let ast = parse_query(&q).expect("parse");
        let alg = algebra::translate(&ast).expect("translate");
        match execute_query_with_config(&ds, &alg, cfg).expect("exec") {
            QueryResult::Select(rows) => rows.len(),
            _ => panic!("Select"),
        }
    };
    assert_eq!(run(&cfg_on), run(&ExecConfig::default()));
}

// 覆盖:测试设计批 BB 段 SPQ-223（explain_analyze：score_calls 运行时统计）
#[test]
fn spq223_explain_analyze_score_calls() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for i in 1..=3 {
        tx.insert(&Quad::triple(
            Term::NamedNode(nn(&format!("{EX}n{i}"))),
            nn(&format!("{EX}kind")),
            Term::NamedNode(nn(&format!("{EX}k{i}"))),
        ))
        .expect("ins");
    }
    tx.commit().expect("commit");

    let h = Arc::new(ScoreHandle {
        call: Arc::new(|nodes: &[Term]| Ok(nodes.iter().map(|_| 0.5).collect::<Vec<f64>>())),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let m: HashMap<String, Arc<ScoreHandle>> = [("m@1".to_string(), h)].into_iter().collect();
    let resolver: Arc<ScoreResolver> = Arc::new(move |name: &str| m.get(name).cloned());
    let cfg = ExecConfig {
        score_registry: Some(resolver),
        ..Default::default()
    };

    // ScorePipe join 形态：兄弟过滤 1 候选 → score_calls 恰 1 批 1 候选
    let q = format!(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE {{ \
         ?node <{EX}kind> <{EX}k2> . ?node rena:score \"m@1\" }}"
    );
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let json = explain_analyze(&ds, &alg, &cfg).expect("analyze");
    assert!(json.contains("\"plan\":"), "含计划树：{json}");
    assert!(
        json.contains("\"model\":\"m@1\""),
        "score_calls 含模型：{json}"
    );
    assert!(
        json.contains("\"candidates\":1"),
        "候选流 1 候选（批 BA ScorePipe 生效）：{json}"
    );
    assert!(json.contains("\"calls\":1"), "单批调用：{json}");

    // 无 score 查询：score_calls 空数组
    let q2 = format!("SELECT ?s WHERE {{ ?s <{EX}kind> <{EX}k1> }}");
    let ast2 = parse_query(&q2).expect("parse");
    let alg2 = algebra::translate(&ast2).expect("translate");
    let json2 = explain_analyze(&ds, &alg2, &cfg).expect("analyze plain");
    assert!(
        json2.contains("\"score_calls\":[]"),
        "无 score 查询空数组：{json2}"
    );
}

// 覆盖:测试设计批 BC 段 SPQ-225（analyze 缓存命中率字段：probe 注入时输出
// cache.hits/misses；None 省略字段）
#[test]
fn spq225_analyze_cache_field() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&Quad::triple(
        Term::NamedNode(nn(&format!("{EX}n1"))),
        nn(&format!("{EX}kind")),
        Term::NamedNode(nn(&format!("{EX}k1"))),
    ))
    .expect("ins");
    tx.commit().expect("commit");

    // probe 闭包（批 BD 按模型列表——静态计数，字段面断言不依赖真实缓存）
    let probe: std::sync::Arc<dyn Fn() -> Vec<(String, u64, u64)> + Send + Sync> =
        std::sync::Arc::new(|| vec![("m@1".to_string(), 7, 3), ("other@9".to_string(), 1, 0)]);
    // score 查询（触及 m@1——score_calls 条目级匹配断言）
    let h = Arc::new(ScoreHandle {
        call: Arc::new(|nodes: &[Term]| Ok(nodes.iter().map(|_| 0.5).collect())),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let m: HashMap<String, Arc<ScoreHandle>> = [("m@1".to_string(), h)].into_iter().collect();
    let resolver: Arc<ScoreResolver> = Arc::new(move |name: &str| m.get(name).cloned());
    let q = String::from(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { ?node rena:score \"m@1\" }",
    );
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");

    let cfg = ExecConfig {
        score_cache_probe: Some(probe),
        score_registry: Some(resolver),
        ..Default::default()
    };
    let json = explain_analyze(&ds, &alg, &cfg).expect("analyze");
    let cfg_no_probe = ExecConfig {
        score_registry: cfg.score_registry.clone(),
        ..Default::default()
    };
    // 查询触及 m@1 → 条目带其 cache 字段；other@9 未触及 → 不出现
    assert!(
        json.contains("\"model\":\"m@1\"") && json.contains("\"cache\":{\"hits\":7,\"misses\":3}"),
        "触及模型的条目带 cache 字段：{json}"
    );
    assert!(
        !json.contains("other@9"),
        "未触及模型不出现（probe 按模型细分——批 BD）：{json}"
    );

    // None 省略字段（无 probe——条目无 cache；registry 保留）
    let json2 = explain_analyze(&ds, &alg, &cfg_no_probe).expect("analyze2");
    assert!(!json2.contains("\"cache\":"), "None 省略：{json2}");
}

// 覆盖:测试设计批 BC 段 SPQ-224（ADR-BC1 命名图 estimate 通道：分桶统计
// 经 estimate_in 命中——GRAPH 内 BGP reorder 通道就绪〔代数层不递归 GRAPH
// 边，消费点归后续〕，库层映射锁先行）
#[test]
fn spq224_named_graph_estimate_channel() {
    use rena_sparql::algebra::GraphName;
    use rena_sparql::algebra::TriplePattern;
    use rena_sparql::ast::{PredicatePat, TermPat};
    use rena_sparql::optimize::{estimate_in, BindingContext, MemStatsProvider};

    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let p = nn(&format!("{EX}p"));
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    // g1 内 6 条同谓语（主语 a/b 两个——ds=2）
    let g1 = nn("urn:g1");
    for i in 0..6 {
        let subj = if i % 2 == 0 { "a" } else { "b" };
        tx.insert(&rena_rdf::term::Quad {
            g: Some(g1.clone()),
            s: node(subj),
            p: p.clone(),
            o: node(&format!("o{i}")),
        })
        .expect("ins");
    }
    tx.commit().expect("commit");
    let graph = ds.default_graph().expect("g");
    let stats = MemStatsProvider::collect(&graph);

    let pat = TriplePattern {
        s: TermPat::Var("s".to_string()),
        p: PredicatePat::Iri(format!("{EX}p")),
        o: TermPat::Var("o".to_string()),
    };
    let bound = BindingContext::default();
    // 命名图 g1 上下文：分桶值 6（默认图为空 → 若无分桶会回退默认图 total
    // 缺失 → 权重表 30——分桶命中锁）
    let e_named = estimate_in(&pat, &bound, &GraphName::Named(g1.clone()), Some(&stats));
    assert_eq!(e_named.cardinality, 6.0, "命名图分桶命中：{e_named:?}");
    // 主语常量：(S p ?o) → 6/2 = 3
    let pat_s = TriplePattern {
        s: TermPat::Iri(format!("{EX}a")),
        p: PredicatePat::Iri(format!("{EX}p")),
        o: TermPat::Var("o".to_string()),
    };
    let e_s = estimate_in(&pat_s, &bound, &GraphName::Named(g1), Some(&stats));
    assert_eq!(e_s.cardinality, 3.0);
    // 缺席图（urn:nope 无分桶）→ 回退默认图统计（默认图空 → None → 权重表）
    let absent = GraphName::Named(nn("urn:nope"));
    let e_absent = estimate_in(&pat, &bound, &absent, Some(&stats));
    assert_eq!(e_absent.cardinality, 30.0, "缺席回退权重表 ?P?=30");
}

// 覆盖:测试设计批 BD 段 SPQ-226（GRAPH 内 BGP reorder：命名图分桶统计消费
// ——GRAPH Named 内低基数谓语升左；GRAPH 变量不递归保守）
#[test]
fn spq226_graph_bgp_reorder_named_stats() {
    use rena_sparql::optimize::MemStatsProvider;

    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let g1 = nn("urn:g1");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    // g1：p_hi 高基数 10 条 + p_lo 低基数 2 条（主语共享）
    for i in 0..10 {
        tx.insert(&rena_rdf::term::Quad {
            g: Some(g1.clone()),
            s: node("a"),
            p: nn(&format!("{EX}p_hi")),
            o: node(&format!("v{i}")),
        })
        .expect("ins");
    }
    for i in 0..2 {
        tx.insert(&rena_rdf::term::Quad {
            g: Some(g1.clone()),
            s: node("a"),
            p: nn(&format!("{EX}p_lo")),
            o: node(&format!("w{i}")),
        })
        .expect("ins");
    }
    tx.commit().expect("commit");

    let g = ds.default_graph().expect("g");
    let stats = MemStatsProvider::collect(&g);
    let cfg = ExecConfig {
        stats: Some(std::sync::Arc::new(stats)),
        ..Default::default()
    };
    // GRAPH 内 BGP（p_hi 书写在前——统计驱动应把 p_lo 升左）
    let q = format!(
        "SELECT ?x ?y WHERE {{ GRAPH <urn:g1> {{ ?s <{EX}p_hi> ?x . ?s <{EX}p_lo> ?y }} }}"
    );
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let json = explain_plan(&ds, &alg, &cfg).expect("explain");
    let join_idx = json.find("\"op\":\"Join\"").expect("Join");
    let seg = &json[join_idx..];
    let lo_first = seg.find(&format!("{EX}p_lo")).expect("p_lo 出现")
        < seg.find(&format!("{EX}p_hi")).expect("p_hi 出现");
    assert!(
        lo_first,
        "GRAPH 内低基数 p_lo 升左（命名图分桶统计消费）：{seg}"
    );

    // GRAPH 变量：不递归保守（计划保持书写序——p_hi 左）
    let qv =
        format!("SELECT ?x ?y WHERE {{ GRAPH ?gg {{ ?s <{EX}p_hi> ?x . ?s <{EX}p_lo> ?y }} }}");
    let astv = parse_query(&qv).expect("parse");
    let algv = algebra::translate(&astv).expect("translate");
    let jsonv = explain_plan(&ds, &algv, &cfg).expect("explain v");
    let jv = jsonv.find("\"op\":\"Join\"").expect("Join v");
    let segv = &jsonv[jv..];
    let hi_first = segv.find(&format!("{EX}p_hi")).expect("p_hi v")
        < segv.find(&format!("{EX}p_lo")).expect("p_lo v");
    assert!(hi_first, "GRAPH 变量不递归保守（书写序保持）：{segv}");
}

// 覆盖:测试设计批 BD 段 SPQ-227（pair_count 共现：收集正确性 + join 估计
// 真实值收紧——单键两侧谓语归属 → min(pair_count, 乘积)）
#[test]
fn spq227_pair_count_join_refinement() {
    use rena_sparql::algebra::Variable as AlgVar;
    use rena_sparql::optimize::{CardinalityEstimator, HeuristicEstimator, MemStatsProvider};

    // 图：a 同时有 p1/p2（共现 1）+ b 只有 p1——pair(p1,p2) = 1
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    for (s, p) in [("a", "p1"), ("a", "p2"), ("b", "p1")] {
        tx.insert(&Quad::triple(node(s), nn(&format!("{EX}{p}")), node("o")))
            .expect("ins");
    }
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("g");
    let stats = std::sync::Arc::new(MemStatsProvider::collect(&g));
    // 收集正确性（批 BE ADR-BE3 后）：pair(p1,p2) = 2——主语 a 共现 1
    //（a p1 o + a p2 o）+ 宾语 o 共现 1（同宾语两谓语）——同实体共现合并计数
    let p1 = nn(&format!("{EX}p1"));
    let p2 = nn(&format!("{EX}p2"));
    use rena_sparql::optimize::StatisticsProvider;
    assert_eq!(stats.pair_count(&p1, &p2), Some(2), "主语+宾语共现合并");
    assert_eq!(stats.pair_count(&p2, &p1), Some(2), "对称双计");
    assert_eq!(stats.pair_count(&p1, &p1), None, "对内不产对");

    // join 估计收紧（显著形态）：手工 Estimate（l=100, r=50, dv 均 1 → 乘积
    // 5000；pair(p1,p2)=1 → min(5000, 1) = 1——真实共现收紧上界）
    let est = HeuristicEstimator { stats: Some(stats) };
    let mk = |c: f64, m: Vec<(&str, f64)>, vp: Vec<(&str, &str)>| rena_sparql::optimize::Estimate {
        cardinality: c,
        multiplicities: m
            .into_iter()
            .map(|(v, d)| (AlgVar(v.to_string()), d))
            .collect(),
        var_predicates: vp
            .into_iter()
            .map(|(v, p)| (AlgVar(v.to_string()), nn(&format!("{EX}{p}"))))
            .collect(),
        consumed_pairs: vec![],
    };
    let joined = est.estimate_join(
        &mk(100.0, vec![("k", 1.0)], vec![("k", "p1")]),
        &mk(50.0, vec![("k", 1.0)], vec![("k", "p2")]),
        &[AlgVar("k".to_string())],
        &rena_sparql::algebra::GraphName::Default,
    );
    // 乘积 5000 → min(5000, pair=2) = 2（宾语并入后共现 2——收紧面断言）
    assert_eq!(joined.cardinality, 2.0, "真实共现值收紧上界：{joined:?}");
}

// 覆盖:测试设计批 BD 段 SPQ-228（多模型 analyze cache 细分：两模型各计数
// ——score_calls 条目按模型带 cache 字段，未触及模型不出现）
#[test]
fn spq228_analyze_multi_model_cache() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for i in 1..=2 {
        tx.insert(&Quad::triple(
            Term::NamedNode(nn(&format!("{EX}n{i}"))),
            nn(&format!("{EX}kind")),
            Term::NamedNode(nn(&format!("{EX}k{i}"))),
        ))
        .expect("ins");
    }
    tx.commit().expect("commit");

    // 两模型各一 handle（计数经 probe 静态值模拟）
    let h = |v: f64| {
        Arc::new(ScoreHandle {
            call: Arc::new(move |nodes: &[Term]| Ok(nodes.iter().map(|_| v).collect())),
            on_failure: ScoreFailurePolicy::Error,
            timeout_ms: 0,
            max_batch: 8,
            max_candidates: 0,
        })
    };
    let mut m: HashMap<String, Arc<ScoreHandle>> = HashMap::new();
    m.insert("m1@1".to_string(), h(0.5));
    m.insert("m2@1".to_string(), h(0.7));
    let resolver: Arc<ScoreResolver> = Arc::new(move |name: &str| m.get(name).cloned());

    let probe: std::sync::Arc<dyn Fn() -> Vec<(String, u64, u64)> + Send + Sync> =
        std::sync::Arc::new(|| vec![("m1@1".to_string(), 10, 2), ("m2@1".to_string(), 4, 6)]);
    let cfg = ExecConfig {
        score_registry: Some(resolver),
        score_cache_probe: Some(probe),
        ..Default::default()
    };

    // 双模型触及（UNION 分离形态——避免 ?rena_score 等值 join 冲突）
    let q = String::from(
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?node ?rena_score WHERE { { ?node rena:score \"m1@1\" } UNION { ?node rena:score \"m2@1\" } }",
    );
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let json = explain_analyze(&ds, &alg, &cfg).expect("analyze");
    assert!(
        json.contains("\"model\":\"m1@1\"")
            && json.contains("\"cache\":{\"hits\":10,\"misses\":2}"),
        "m1 条目带自身 cache：{json}"
    );
    assert!(
        json.contains("\"model\":\"m2@1\"") && json.contains("\"cache\":{\"hits\":4,\"misses\":6}"),
        "m2 条目带自身 cache（多模型细分）：{json}"
    );
}

/// SPQ-229 播种 helper（kind 三元组）
fn ds_with_kinds() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for i in 1..=3 {
        tx.insert(&Quad::triple(
            Term::NamedNode(nn(&format!("{EX}n{i}"))),
            nn(&format!("{EX}kind")),
            Term::NamedNode(nn(&format!("{EX}k{i}"))),
        ))
        .expect("ins");
    }
    tx.commit().expect("commit");
    ds
}

// 覆盖:测试设计批 BE 段 SPQ-229（BGP 折叠 join keys 回填：计划树 Join 节点
// keys 非空〔相邻共享变量〕+ 执行行为无回归——纯优化锁）
#[test]
fn spq229_bgp_join_keys_backfilled() {
    let ds = ds_with_kinds();
    // 三模式 BGP：?s kind ?k . ?s name ?n . ?s label ?l——?s 相邻共享键
    let q =
        format!("SELECT ?s ?k WHERE {{ ?s <{EX}kind> ?k . ?s <{EX}name> ?n . ?s <{EX}label> ?l }}");
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let json = explain_plan(&ds, &alg, &ExecConfig::default()).expect("explain");
    // Join 节点 keys 含共享变量 s（批 BE 前恒空——回填生效；algorithm 字段
    // 为 Debug 格式经 JSON 转义——Variable("s") 的引号呈 \"s\" 字面）
    assert!(
        json.contains("keys: [Variable(\\\"s\\\")]"),
        "Join keys 回填共享变量：{json}"
    );
    // 执行行为无回归：kind 单模式三行
    let q2 = format!("SELECT ?s ?k WHERE {{ ?s <{EX}kind> ?k }}");
    let ast2 = parse_query(&q2).expect("parse");
    let alg2 = algebra::translate(&ast2).expect("translate");
    match execute_query_with_config(&ds, &alg2, &ExecConfig::default()).expect("exec") {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 3, "kind 三行无回归"),
        _ => panic!("Select"),
    }
}

// 覆盖:测试设计批 BE 段 SPQ-230（命名图 pair 分桶消费：GRAPH 内共现收紧
// 使低基数模式先行——计划树断言）
#[test]
fn spq230_named_pair_bucket_consumed() {
    use rena_sparql::optimize::MemStatsProvider;

    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let g1 = nn("urn:g1");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    // g1：pA ×8（主语独立）+ pB ×2 且 pA/pB 低共现（仅 s0 同有两谓语）
    for i in 0..8 {
        tx.insert(&rena_rdf::term::Quad {
            g: Some(g1.clone()),
            s: node(&format!("s{i}")),
            p: nn(&format!("{EX}pA")),
            o: node("x"),
        })
        .expect("ins");
    }
    tx.insert(&rena_rdf::term::Quad {
        g: Some(g1.clone()),
        s: node("s0"),
        p: nn(&format!("{EX}pB")),
        o: node("y"),
    })
    .expect("ins");
    tx.insert(&rena_rdf::term::Quad {
        g: Some(g1.clone()),
        s: node("s7"),
        p: nn(&format!("{EX}pB")),
        o: node("y"),
    })
    .expect("ins");
    tx.commit().expect("commit");

    let g = ds.default_graph().expect("g");
    let stats = MemStatsProvider::collect(&g);
    // 分桶收集正确性（BE2）：g1 内 pair(pA,pB) = 2（s0/s7 两主语共现——
    // s7 在 pA 循环内〔i=0..8 含 s7〕且另有 pB；宾语 x/y 不共现不并计）
    let pa = nn(&format!("{EX}pA"));
    let pb = nn(&format!("{EX}pB"));
    use rena_sparql::optimize::StatisticsProvider;
    assert_eq!(stats.predicate_pair_in(&pa, &pb, &g1), Some(2));

    // GRAPH 内 `?s pA ?x . ?s pB ?y`：共现收紧（join ≈ 1）使 pB 先行
    let cfg = ExecConfig {
        stats: Some(std::sync::Arc::new(stats)),
        ..Default::default()
    };
    let q =
        format!("SELECT ?x ?y WHERE {{ GRAPH <urn:g1> {{ ?s <{EX}pA> ?x . ?s <{EX}pB> ?y }} }}");
    let ast = parse_query(&q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    let json = explain_plan(&ds, &alg, &cfg).expect("explain");
    let join_idx = json.find("\"op\":\"Join\"").expect("Join");
    let seg = &json[join_idx..];
    let pb_first = seg.find(&format!("{EX}pB")).expect("pB 出现")
        < seg.find(&format!("{EX}pA")).expect("pA 出现");
    assert!(pb_first, "共现收紧使 pB 先行（命名图 pair 消费）：{seg}");
}

// 覆盖:测试设计批 BE 段 SPQ-231（宾语键共现：`?x p1 ?o . ?y p2 ?o` 形态
// 收集面含宾语对 + join 收紧）
#[test]
fn spq231_object_key_cooccurrence() {
    use rena_sparql::algebra::GraphName;
    use rena_sparql::algebra::TriplePattern;
    use rena_sparql::algebra::Variable as AlgVar;
    use rena_sparql::ast::{PredicatePat, TermPat};
    use rena_sparql::optimize::{
        BindingContext, CardinalityEstimator, HeuristicEstimator, MemStatsProvider,
    };

    // 宾语共现图：p1/p2 共享宾语 o（主语不同——主语侧不共现，纯宾语对）
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    tx.insert(&Quad::triple(node("a"), nn(&format!("{EX}p1")), node("o")))
        .expect("ins");
    tx.insert(&Quad::triple(node("b"), nn(&format!("{EX}p2")), node("o")))
        .expect("ins");
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("g");
    let stats = std::sync::Arc::new(MemStatsProvider::collect(&g));
    use rena_sparql::optimize::StatisticsProvider;
    let p1 = nn(&format!("{EX}p1"));
    let p2 = nn(&format!("{EX}p2"));
    // 主语不共现（a/b 不同）+ 宾语共现（同 o）→ pair = 1（纯宾语对）
    assert_eq!(stats.pair_count(&p1, &p2), Some(1), "宾语键共现计入");

    // join 收紧：?x p1 ?o ⋈ ?y p2 ?o（键 o，两侧谓语归属在手）
    let est = HeuristicEstimator { stats: Some(stats) };
    let bound = BindingContext::default();
    let e1 = est.estimate_pattern(
        &TriplePattern {
            s: TermPat::Var("x".to_string()),
            p: PredicatePat::Iri(format!("{EX}p1")),
            o: TermPat::Var("o".to_string()),
        },
        &bound,
        &GraphName::Default,
    );
    let e2 = est.estimate_pattern(
        &TriplePattern {
            s: TermPat::Var("y".to_string()),
            p: PredicatePat::Iri(format!("{EX}p2")),
            o: TermPat::Var("o".to_string()),
        },
        &bound,
        &GraphName::Default,
    );
    let joined = est.estimate_join(&e1, &e2, &[AlgVar("o".to_string())], &GraphName::Default);
    // l=1, r=1, dv(o)=1 → 乘积 1；共现 pair=1 → min(1,1)=1（收紧面生效）
    assert_eq!(joined.cardinality, 1.0, "宾语键 join 收紧：{joined:?}");
}

// 覆盖:测试设计批 BF 段 SPQ-232（ADR-BF1 pair 选择性衰减：同一 (p1,p2)
// 谓语对一次贪心链只消费一次——已消费对跳过 min 收紧；三模式 p1×2 链
// 基数单调不降）
#[test]
fn spq232_pair_consumption_decay() {
    use rena_sparql::algebra::GraphName;
    use rena_sparql::algebra::Variable as AlgVar;
    use rena_sparql::optimize::{
        CardinalityEstimator, HeuristicEstimator, MemStatsProvider, StatisticsProvider,
    };

    // 图：a 同时有 p1/p2（主语共现 1）；宾语互异（宾语对不并计）
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    tx.insert(&Quad::triple(node("a"), nn(&format!("{EX}p1")), node("x")))
        .expect("ins");
    tx.insert(&Quad::triple(node("a"), nn(&format!("{EX}p2")), node("y")))
        .expect("ins");
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("g");
    let stats = std::sync::Arc::new(MemStatsProvider::collect(&g));
    let p1 = nn(&format!("{EX}p1"));
    let p2 = nn(&format!("{EX}p2"));
    assert_eq!(stats.pair_count(&p1, &p2), Some(1));
    assert_eq!(stats.pair_count(&p2, &p1), Some(1), "对称双计");
    assert_eq!(stats.pair_count(&p1, &p1), None, "对内不产对");

    // 手工 Estimate（同 bc2/spq227 形态）模拟 `?s p1 ?x . ?s p2 ?y . ?s p1 ?z`
    // 贪心链（multiplicities 键 s 恒 dv=1 不贡献分母——乘积估计可直接手算）
    let est = HeuristicEstimator { stats: Some(stats) };
    let mk = |c: f64, vp: Vec<(&str, &str)>| rena_sparql::optimize::Estimate {
        cardinality: c,
        multiplicities: vec![(AlgVar("s".to_string()), 1.0)],
        var_predicates: vp
            .into_iter()
            .map(|(v, p)| (AlgVar(v.to_string()), nn(&format!("{EX}{p}"))))
            .collect(),
        consumed_pairs: vec![],
    };
    let key = [AlgVar("s".to_string())];
    let e_p1a = mk(100.0, vec![("s", "p1"), ("x", "p1")]);
    let e_p2 = mk(50.0, vec![("s", "p2"), ("y", "p2")]);
    let e_p1b = mk(50.0, vec![("s", "p1"), ("z", "p1")]);

    // 链 A（p1 先行）：j1 = (p1 ⋈ p2)——乘积 5000 clamp 后 pair(p1,p2)=1
    // 收紧 → 1（首消费记录在案）
    let j1 = est.estimate_join(&e_p1a, &e_p2, &key, &GraphName::Default);
    assert_eq!(j1.cardinality, 1.0, "首消费 pair 收紧：{j1:?}");
    assert_eq!(j1.consumed_pairs, vec![(p1.clone(), p2.clone())]);

    // j2 = (j1 ⋈ p1 第二次出现)：第二次 join 对 (p1,p1) 无 pair（对内不产）
    // → 不额外收紧——乘积估计 1×50/1 = 50（clamp [50,50]）；基数单调不降
    let j2 = est.estimate_join(&j1, &e_p1b, &key, &GraphName::Default);
    assert_eq!(
        j2.cardinality, 50.0,
        "第二次 join (p1,p1) 无 pair 不额外收紧：{j2:?}"
    );
    assert!(
        j2.cardinality >= j1.cardinality,
        "基数单调不降：{} → {}",
        j1.cardinality,
        j2.cardinality
    );
    assert_eq!(
        j2.consumed_pairs,
        vec![(p1.clone(), p2.clone())],
        "继承左右并集无新消费对"
    );

    // 链 B（p2 先行——衰减判别面）：同三模式，j1b 消费 (p2,p1) 后 j2b 再遇
    // 同对 → 跳过收紧（只消费一次）。无衰减时 j2b = min(50, 1) = 1 基数虚低
    //（同一共现证据重复计价）；衰减后 = 乘积估计 50
    let j1b = est.estimate_join(&e_p2, &e_p1a, &key, &GraphName::Default);
    assert_eq!(j1b.cardinality, 1.0, "对称对首次收紧：{j1b:?}");
    let j2b = est.estimate_join(&j1b, &e_p1b, &key, &GraphName::Default);
    assert_eq!(
        j2b.cardinality, 50.0,
        "重复消费对跳过收紧（选择性衰减）：{j2b:?}"
    );
    assert_eq!(
        j2b.consumed_pairs,
        vec![(p2.clone(), p1.clone())],
        "同对不重复记录"
    );
}

// 覆盖:#143 修订（替代旧 ADR-BF2 min 口径）：开放变量谓语 `?s ?p ?o` 应按全图/命名图
// 全部谓语之和保守估计，避免 `?s ?p ?o` 错估低于选择性类型谓语；`?p` 已绑定取均值；
// stats None 仍维持权重表回退 ???=100
#[test]
fn spq233_variable_predicate_min_estimate() {
    use rena_sparql::algebra::GraphName;
    use rena_sparql::algebra::TriplePattern;
    use rena_sparql::ast::{PathExpr, PredicatePat, TermPat};
    use rena_sparql::optimize::{
        estimate_in, BindingContext, MemStatsProvider, StatisticsProvider,
    };

    // 两谓语图：p1 高基数（10 条）+ p2 低基数（2 条）——主语/宾语互异；另设命名图 urn:ng 仅含 1 条 p3
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    for i in 1..=10 {
        tx.insert(&Quad::triple(
            node(&format!("s{i}")),
            nn(&format!("{EX}p1")),
            node(&format!("v{i}")),
        ))
        .expect("ins");
    }
    for i in 1..=2 {
        tx.insert(&Quad::triple(
            node(&format!("t{i}")),
            nn(&format!("{EX}p2")),
            node(&format!("w{i}")),
        ))
        .expect("ins");
    }
    let ng = nn("urn:ng");
    tx.insert(&Quad {
        g: Some(ng.clone()),
        s: node("ns1"),
        p: nn(&format!("{EX}p3")),
        o: node("no1"),
    })
    .expect("ins ng");
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("g");
    let stats = MemStatsProvider::collect(&g);

    // MemStatsProvider 兑现 all_predicates（默认图 total 键集）与 all_predicates_in（命名图键集）
    let mut preds = stats.all_predicates();
    preds.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    assert_eq!(
        preds,
        vec![nn(&format!("{EX}p1")), nn(&format!("{EX}p2"))],
        "all_predicates 返回默认图谓语键集"
    );
    assert_eq!(
        stats.all_predicates_in(&ng),
        vec![nn(&format!("{EX}p3"))],
        "all_predicates_in 返回命名图谓语键集"
    );

    // `?s ?p ?o` 开放变量谓语：保守之和 = 10 + 2 = 12（不再取 min=2）
    let pat = TriplePattern {
        s: TermPat::Var("s".to_string()),
        p: PredicatePat::Path(PathExpr::Iri("?p".to_string())),
        o: TermPat::Var("o".to_string()),
    };
    let bound = BindingContext::default();
    let e = estimate_in(&pat, &bound, &GraphName::Default, Some(&stats));
    assert_eq!(e.cardinality, 12.0, "开放变量谓语之和估计：{e:?}");
    assert!(e.var_predicates.is_empty());

    // `?s` 已绑定时 `(S ?p ?o)` = 12 / max_ds(10) = 1.2
    let s_bound_ctx = BindingContext {
        bound_vars: [rena_sparql::algebra::Variable("s".to_string())]
            .into_iter()
            .collect(),
    };
    let e_s_bound = estimate_in(&pat, &s_bound_ctx, &GraphName::Default, Some(&stats));
    assert_eq!(
        e_s_bound.cardinality, 1.2,
        "主语已绑定开放谓语估计：{e_s_bound:?}"
    );

    // `?p` 已绑定时 `(?s ?p ?o)` 按均值 (10 + 2) / 2 = 6.0
    let p_bound_ctx = BindingContext {
        bound_vars: [rena_sparql::algebra::Variable("p".to_string())]
            .into_iter()
            .collect(),
    };
    let e_p_bound = estimate_in(&pat, &p_bound_ctx, &GraphName::Default, Some(&stats));
    assert_eq!(
        e_p_bound.cardinality, 6.0,
        "谓语已绑定均值估计：{e_p_bound:?}"
    );

    // 命名图上下文优先使用 all_predicates_in(&ng) -> 1.0
    let e_ng = estimate_in(&pat, &bound, &GraphName::Named(ng), Some(&stats));
    assert_eq!(e_ng.cardinality, 1.0, "命名图变量谓语估计：{e_ng:?}");

    // stats None → 权重表回退（??? = 100，现状逐字）
    let e_none = estimate_in(&pat, &bound, &GraphName::Default, None);
    assert_eq!(e_none.cardinality, 100.0, "None 态权重表回退：{e_none:?}");
}

// 覆盖:测试设计批 BF 段 SPQ-234（ADR-BF3 IndexScan 右支带键下推的合并键
// 校验收窄：compatible_except_keys——keys 变量等值由扫描下推过滤保证、合并
// 只校验 keys 外共享变量；执行行为与批 BE 前一致〔行数/内容行为锁〕）
#[test]
fn spq234_keyed_scan_merge_except_keys() {
    // 播种（ds_with_kinds 形态 + name/label 边）：n1/n2/n3 各挂 kind 一条；
    // n1 一条 name、n2 两条 name、n3 无 name；label n1/n2 各一条
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let node = |s: &str| Term::NamedNode(nn(&format!("{EX}{s}")));
    for (s, p, o) in [
        ("n1", "kind", "k1"),
        ("n2", "kind", "k2"),
        ("n3", "kind", "k3"),
        ("n1", "name", "a"),
        ("n2", "name", "b"),
        ("n2", "name", "c"),
        ("n1", "label", "l1"),
        ("n2", "label", "l2"),
    ] {
        tx.insert(&Quad::triple(node(s), nn(&format!("{EX}{p}")), node(o)))
            .expect("ins");
    }
    tx.commit().expect("commit");

    // (s, n) 多重集提取（行序无保证——排序后比对）
    let run = |q: &str| -> Vec<(String, String)> {
        let ast = parse_query(q).expect("parse");
        let alg = algebra::translate(&ast).expect("translate");
        match execute_query_with_config(&ds, &alg, &ExecConfig::default()).expect("exec") {
            QueryResult::Select(rows) => {
                let mut pairs: Vec<(String, String)> = rows
                    .iter()
                    .map(|r| {
                        let s = match r.get("s") {
                            Some(Term::NamedNode(n)) => n.0.as_str().to_string(),
                            _ => panic!("s 绑定缺席"),
                        };
                        let n = match r.get("n") {
                            Some(Term::NamedNode(n)) => n.0.as_str().to_string(),
                            _ => panic!("n 绑定缺席"),
                        };
                        (s, n)
                    })
                    .collect();
                pairs.sort();
                pairs
            }
            _ => panic!("Select"),
        }
    };
    let expected = vec![
        (format!("{EX}n1"), format!("{EX}a")),
        (format!("{EX}n2"), format!("{EX}b")),
        (format!("{EX}n2"), format!("{EX}c")),
    ];

    // 两模式 `?s kind ?k . ?s name ?n`：n1×1 + n2×2（两条 name）+ n3×0
    //（无 name 不出内连接行）= 3 行——键 [s] 下推 + except-keys 合并行为锁
    let q2 = format!("SELECT ?s ?k ?n WHERE {{ ?s <{EX}kind> ?k . ?s <{EX}name> ?n }}");
    assert_eq!(run(&q2), expected, "带键下推合并行数/内容与批 BE 前一致");

    // 三模式链（两级带键 join 深化 + label 边）：n1 1×1×1 + n2 1×2×1 = 3 行
    let q3 = format!(
        "SELECT ?s ?k ?n WHERE {{ ?s <{EX}kind> ?k . ?s <{EX}name> ?n . ?s <{EX}label> ?l }}"
    );
    assert_eq!(run(&q3), expected, "三模式链两级带键合并无回归");
}
