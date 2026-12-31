//! 批 AK（向量·其三：rena:knn_ann 注入缓存面，ADR-AK3）行为锁。
//!
//! 覆盖面：
//! - **SPQ-200**：注入缓存路径与算子内建路径结果一致 + 跨查询复用
//!   （memo 化解析器计数：两次独立查询 builds=1）；
//! - **SPQ-201**：解析 None / 无注入回退路径零退化（注入优先代码路径下
//!   的批 AH 行为不变面）；
//! - **SPQ-202**：注入适用面门控——显式数据集（FROM）/union 视图下解析器
//!   **不被咨询**（计数=0）且结果与无注入路径逐字一致（共享索引内容 ≠
//!   查询视图的正确性门控）。
//!
//! 既有 SPQ-196~199（批 AH 算子内建路径）+ SPQ-191~195（批 AD 精确路径）
//! 零退化为硬前提（原文件不动）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName};
use rena_sparql::exec::physical::{build_hnsw_over_graph_content, HnswIndexProvider};
use rena_sparql::exec::{execute_query_with_config, explain_plan, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::hnsw::{HnswIndex, SplitMix64};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

const NS: &str = "https://rena.dev/ns#";
const FN: &str = "https://rena.dev/fn#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

/// (node, rena:embedding, "f1,f2,...") —— simple literal 向量承载
fn emb(node: &str, vec: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{NS}{node}"))),
        nn(&format!("{NS}embedding")),
        Term::Literal(rena_rdf::term::Literal {
            lexical: vec.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )
}

fn ds_with(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in &quads {
        tx.insert(q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

fn run_with(ds: &MemoryDataset, q: &str, cfg: &ExecConfig) -> Vec<(String, String)> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query_with_config(ds, &alg, cfg).expect("exec") {
        QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                let node = b
                    .get("node")
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                let score = b
                    .get("rena_score")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                (node, score)
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    }
}

fn run_plain(ds: &MemoryDataset, q: &str) -> Vec<(String, String)> {
    run_with(ds, q, &ExecConfig::default())
}

/// memo 化计数解析器（模拟 fuseki AppState 缓存行为：世代对齐 + 复用）——
/// 图内容级建库单源 + rena:embedding 计数世代
fn counting_resolver(
    ds: &MemoryDataset,
    calls: &Arc<AtomicUsize>,
    builds: &Arc<AtomicUsize>,
) -> Arc<HnswIndexProvider> {
    let g = ds.default_graph().expect("graph");
    let calls = Arc::clone(calls);
    let builds = Arc::clone(builds);
    let memo: Arc<Mutex<HashMap<usize, Arc<HnswIndex<Term>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    Arc::new(move |graph: &GraphName, field: &str, dim: usize| {
        calls.fetch_add(1, Ordering::Relaxed);
        // 批 CE Wave 2b：字段键——本测试桩按 field 谓语计数世代
        let emb = nn(field);
        let gen = match graph {
            GraphName::Default => g.quads(None, Some(&emb), None).count() as u64,
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                g.quads_in_graph(gn, None, Some(&emb), None).count() as u64
            }
            _ => return None,
        };
        let mut m = memo.lock().expect("memo");
        if let Some(idx) = m.get(&dim) {
            if idx.generation() == gen {
                return Some(Arc::clone(idx));
            }
        }
        builds.fetch_add(1, Ordering::Relaxed);
        let mut idx = build_hnsw_over_graph_content(&g, graph, dim, field);
        idx.set_generation(gen);
        let a = Arc::new(idx);
        m.insert(dim, Arc::clone(&a));
        Some(a)
    })
}

fn cfg_with(resolver: Arc<HnswIndexProvider>) -> ExecConfig {
    ExecConfig {
        embedding_index: Some(resolver),
        ..Default::default()
    }
}

fn fixed_dataset() -> MemoryDataset {
    // 固定种子 60 点 dim=4（同批 AH SPQ-197 数据形态）
    let mut rng = SplitMix64::new(0x0200);
    let mut quads = Vec::new();
    for i in 0..60 {
        let v: Vec<String> = (0..4)
            .map(|_| {
                let f = rng.next_u64() as f64 / u64::MAX as f64 * 2.0 - 1.0;
                format!("{f:?}")
            })
            .collect();
        quads.push(emb(&format!("n{i}"), &v.join(",")));
    }
    ds_with(quads)
}

// 覆盖:测试设计批 AK 段 SPQ-200（注入缓存路径与算子内建路径结果一致 +
// 跨查询复用：两次独立查询 builds=1——查询级算子缓存退化正确）
#[test]
fn spq200_injected_cache_parity_and_reuse() {
    let ds = fixed_dataset();
    let q = "PREFIX fn: <https://rena.dev/fn#> SELECT ?node ?rena_score \
             WHERE { ?node fn:knn_ann \"0.25,-0.25,0.5,-0.5|5|100\" }";
    // 基准：无注入（算子内建路径）
    let plain = run_plain(&ds, q);
    assert_eq!(plain.len(), 5);
    // 注入路径：两次独立查询（各自新 plan/新算子槽）——结果与内建路径
    // 逐字一致（图内容级建库单源 ⇒ 同迭代序 ⇒ 索引逐字段相等）
    let calls = Arc::new(AtomicUsize::new(0));
    let builds = Arc::new(AtomicUsize::new(0));
    let cfg = cfg_with(counting_resolver(&ds, &calls, &builds));
    let first = run_with(&ds, q, &cfg);
    let second = run_with(&ds, q, &cfg);
    assert_eq!(first, plain, "注入路径一次查询 = 内建路径逐字一致");
    assert_eq!(second, plain, "注入路径二次查询（缓存命中）同结果");
    // 跨查询复用：两次独立查询只建一次图
    assert_eq!(builds.load(Ordering::Relaxed), 1, "两次查询共享一份索引");
    assert_eq!(calls.load(Ordering::Relaxed), 2, "每查询一次解析调用");
    // join 右支逐左行重入：算子级缓存槽内复用（每查询仍只解析一次）
    let calls2 = Arc::new(AtomicUsize::new(0));
    let builds2 = Arc::new(AtomicUsize::new(0));
    let cfg2 = cfg_with(counting_resolver(&ds, &calls2, &builds2));
    let qj = "PREFIX fn: <https://rena.dev/fn#> SELECT ?node WHERE { \
              ?node fn:knn_ann \"0.25,-0.25,0.5,-0.5|5|100\" . \
              ?node fn:knn_ann \"0.25,-0.25,0.5,-0.5|5|100\" }";
    // 同模式双写 = optimizer 可能合并/两个算子各一槽——不锁解析次数精确值，
    // 只锁结果与复用不爆炸（builds ≤ 2）且结果 = 内建路径
    let joined = run_with(&ds, qj, &cfg2);
    let joined_plain = run_plain(&ds, qj);
    assert_eq!(joined, joined_plain, "join 重入路径结果一致");
    assert!(
        builds2.load(Ordering::Relaxed) <= 2,
        "join 重入不重复建图失控"
    );
}

// 覆盖:测试设计批 AK 段 SPQ-201（回退路径零退化：解析 None / 无注入 =
// 算子内建路径行为逐字保留——注入优先代码面下的批 AH 行为不变锚）
#[test]
fn spq201_fallback_paths_unchanged() {
    let ds = ds_with(vec![
        emb("a", "0.0,0.0"),
        emb("b", "3.0,4.0"),
        emb("c", "1.0,0.0"),
        emb("dim3", "1.0,1.0,1.0"), // 维度不齐跳过
    ]);
    let q_top = |arg: &str| {
        format!("PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:knn_ann \"{arg}\" }}")
    };
    let expect = vec![
        (format!("{NS}a"), "0.000000".to_string()),
        (format!("{NS}c"), "1.000000".to_string()),
    ];
    // 解析恒 None 的注入（模拟「缓存不可供」）→ 回退内建路径，结果一致
    let none_cfg = cfg_with(Arc::new(|_g: &GraphName, _f: &str, _d: usize| None));
    assert_eq!(
        run_with(&ds, &q_top("0,0|2|50"), &none_cfg),
        expect,
        "解析 None → 内建回退，结果逐字一致"
    );
    // 无注入缺省路径（ExecConfig::default）
    assert_eq!(run_plain(&ds, &q_top("0,0|2|50")), expect);
    // 形态错误 fail-closed 面回退路径不破
    for bad in [
        "no-pipe",
        "1.0|0",
        "abc|1",
        "1.0|1|0",
        "1.0|1|x",
        "1.0|1|50|extra",
        "|3",
    ] {
        assert!(
            run_with(&ds, &q_top(bad), &none_cfg).is_empty(),
            "回退路径 bad arg {bad:?} 零行"
        );
    }
    // 精确路径（批 AD rena:knn）不受注入配置影响——行为逐字不变
    let exact = run_with(
        &ds,
        &format!("PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:knn \"0,0|1\" }}"),
        &none_cfg,
    );
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].0, format!("{NS}a"));
}

// 覆盖:测试设计批 AK 段 SPQ-202（注入适用面门控：显式数据集 FROM / union
// 视图下解析器不被咨询〔calls=0〕+ 结果与无注入路径一致——正确性门控）
#[test]
fn spq202_injection_gating_from_and_union() {
    // 默认图 {a: (0,0), b: (5,5)}；命名图 urn:ak:g {g1: (1,0), g2: (6,6)}
    let qd_g = |node: &str, vec: &str, g: Option<&str>| Quad {
        g: g.map(nn),
        s: Term::NamedNode(nn(&format!("{NS}{node}"))),
        p: nn(&format!("{NS}embedding")),
        o: Term::Literal(rena_rdf::term::Literal {
            lexical: vec.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    };
    let ds = ds_with(vec![
        qd_g("a", "0.0,0.0", None),
        qd_g("b", "5.0,5.0", None),
        qd_g("g1", "1.0,0.0", Some("urn:ak:g")),
        qd_g("g2", "6.0,6.0", Some("urn:ak:g")),
    ]);

    // ① FROM <urn:ak:g>：默认图读视图重定向——解析器不被咨询
    let q_from = format!(
        "PREFIX fn: <{FN}> SELECT ?node FROM <urn:ak:g> \
         WHERE {{ ?node fn:knn_ann \"0,0|2|50\" }}"
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let builds = Arc::new(AtomicUsize::new(0));
    let cfg_from = cfg_with(counting_resolver(&ds, &calls, &builds));
    let got = run_with(&ds, &q_from, &cfg_from);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "FROM 视图下默认图 knn_ann 不咨询注入解析器"
    );
    // 期望序：g1 (d=1) < g2 (d≈8.49)——FROM 视图 = 命名图内容替换默认图
    //（默认图的 b 不在视图内）
    assert_eq!(got[0].0, format!("{NS}g1"), "FROM 视图 top-1 = g1");
    assert_eq!(got[1].0, format!("{NS}g2"), "FROM 视图 top-2 = g2");
    assert_eq!(
        got,
        run_plain(&ds, &q_from),
        "FROM 视图结果与无注入路径一致"
    );

    // ② union 开态：默认图读视图 = 并集——解析器不被咨询
    let q_union =
        format!("PREFIX fn: <{FN}> SELECT ?node WHERE {{ ?node fn:knn_ann \"0,0|2|50\" }}");
    let calls2 = Arc::new(AtomicUsize::new(0));
    let builds2 = Arc::new(AtomicUsize::new(0));
    let cfg_union = ExecConfig {
        union_default: true,
        embedding_index: Some(counting_resolver(&ds, &calls2, &builds2)),
        ..Default::default()
    };
    let got2 = run_with(&ds, &q_union, &cfg_union);
    assert_eq!(
        calls2.load(Ordering::Relaxed),
        0,
        "union 视图下不咨询注入解析器"
    );
    // 并集 top-2 升序：a (0) < g1 (1)
    assert_eq!(got2[0].0, format!("{NS}a"));
    assert_eq!(got2[1].0, format!("{NS}g1"));
    assert_eq!(
        got2,
        run_with(
            &ds,
            &q_union,
            &ExecConfig {
                union_default: true,
                ..Default::default()
            }
        ),
        "union 视图结果与无注入路径一致"
    );

    // ③ GRAPH 命名图上下文：注入适用（图内容与视图无关）且结果一致
    let q_graph = format!(
        "PREFIX fn: <{FN}> SELECT ?node WHERE {{ GRAPH <urn:ak:g> {{ ?node fn:knn_ann \"0,0|2|50\" }} }}"
    );
    let calls3 = Arc::new(AtomicUsize::new(0));
    let builds3 = Arc::new(AtomicUsize::new(0));
    let cfg_graph = cfg_with(counting_resolver(&ds, &calls3, &builds3));
    let got3 = run_with(&ds, &q_graph, &cfg_graph);
    assert_eq!(
        calls3.load(Ordering::Relaxed),
        1,
        "GRAPH 命名图上下文咨询注入解析器"
    );
    assert_eq!(got3[0].0, format!("{NS}g1"));
    assert_eq!(got3.len(), 2);
    assert_eq!(got3, run_plain(&ds, &q_graph), "命名图注入结果一致");

    // ④ FROM NAMED 排除面：GRAPH <urn:other> 在显式数据集外 → 空结果
    //（内建路径空库语义——注入解析器不可放行；本数据集无 urn:other 图，
    // 空结果双路径一致）
    let q_excl = format!(
        "PREFIX fn: <{FN}> SELECT ?node FROM <urn:ak:g> \
         WHERE {{ GRAPH <urn:ak:g2> {{ ?node fn:knn_ann \"0,0|2|50\" }} }}"
    );
    assert!(
        run_with(&ds, &q_excl, &cfg_from).is_empty(),
        "FROM NAMED 排除面空结果"
    );
}

#[test]
fn spq_ppr_pipe_chains_knn_ann_and_downstream_join_identically_to_two_step() {
    let label_pred = nn(&format!("{NS}label"));
    let link_pred = nn(&format!("{NS}linksTo"));
    let mut quads = vec![
        emb("n0", "1.0,0.0"),
        emb("n1", "0.95,0.05"),
        emb("n2", "-1.0,0.0"),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}n0"))),
            link_pred.clone(),
            Term::NamedNode(nn(&format!("{NS}n_hop1"))),
        ),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}n1"))),
            link_pred,
            Term::NamedNode(nn(&format!("{NS}n_hop1"))),
        ),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}n_hop1"))),
            label_pred.clone(),
            Term::Literal(rena_rdf::term::Literal {
                lexical: "Target Hop".to_string(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ),
    ];
    // Include one extra distinct label on n0 so downstream join is non-trivial.
    quads.push(Quad::triple(
        Term::NamedNode(nn(&format!("{NS}n0"))),
        label_pred,
        Term::Literal(rena_rdf::term::Literal {
            lexical: "Seed Zero".to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    ));
    let ds = ds_with(quads);
    let cfg = ExecConfig::default();

    // Two-step manual reference: knn_ann top-2 -> pass literal IRIs into ppr + join label.
    let q_knn =
        format!("PREFIX fn: <{FN}> SELECT ?node WHERE {{ ?node fn:knn_ann \"1.0,0.0|2|50\" }}");
    let knn_nodes: Vec<String> = run_with(&ds, &q_knn, &cfg)
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(knn_nodes.len(), 2);

    let q_two_step = format!(
        "PREFIX fn: <{FN}> PREFIX ns: <{NS}> \
         SELECT ?node ?label ?rena_score WHERE {{ \
           ?node fn:ppr \"{}|0.5\" . \
           ?node ns:label ?label . \
         }}",
        knn_nodes.join(",")
    );
    let ast_two = parse_query(&q_two_step).expect("parse two step");
    let alg_two = algebra::translate(&ast_two).expect("translate two step");
    let QueryResult::Select(rows_two) =
        execute_query_with_config(&ds, &alg_two, &cfg).expect("exec two step")
    else {
        panic!("expected Select");
    };

    // Single-request PprPipe in both declaration orders.
    for q_pipe in [
        format!(
            "PREFIX fn: <{FN}> PREFIX ns: <{NS}> \
             SELECT ?node ?label ?rena_score WHERE {{ \
               ?seed fn:knn_ann \"1.0,0.0|2|50\" . \
               ?node fn:ppr \"?seed|0.5\" . \
               ?node ns:label ?label . \
             }}"
        ),
        format!(
            "PREFIX fn: <{FN}> PREFIX ns: <{NS}> \
             SELECT ?node ?label ?rena_score WHERE {{ \
               ?node fn:ppr \"?seed|0.5\" . \
               ?node ns:label ?label . \
               ?seed fn:knn_ann \"1.0,0.0|2|50\" . \
             }}"
        ),
    ] {
        let ast_pipe = parse_query(&q_pipe).expect("parse pipe");
        let alg_pipe = algebra::translate(&ast_pipe).expect("translate pipe");
        let plan_json = explain_plan(&ds, &alg_pipe, &cfg).expect("explain pipe");
        assert!(
            plan_json.contains("\"op\":\"PprPipe\""),
            "expected PprPipe in physical plan, got: {plan_json}"
        );
        let QueryResult::Select(rows_pipe) =
            execute_query_with_config(&ds, &alg_pipe, &cfg).expect("exec pipe")
        else {
            panic!("expected Select");
        };
        assert_eq!(rows_pipe.len(), rows_two.len());
        let to_set = |rows: &[HashMap<String, Term>]| {
            let mut v: Vec<(String, String, String)> = rows
                .iter()
                .map(|r| {
                    (
                        format!("{:?}", r.get("node")),
                        format!("{:?}", r.get("label")),
                        format!("{:?}", r.get("rena_score")),
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(to_set(&rows_pipe), to_set(&rows_two));
    }
}
