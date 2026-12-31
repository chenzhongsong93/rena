//! 批 BA（ADR-BA1）：oag 库级 personalized_pagerank 谓语白名单参数与引擎
//! 算子白名单路径同分对拍——算法单源零漂移锁。SPQ-221。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "https://ex.dev/ns#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn edge(p: &str, a: &str, b: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{EX}{a}"))),
        nn(&format!("{EX}{p}")),
        Term::NamedNode(nn(&format!("{EX}{b}"))),
    )
}

fn lit_edge(p: &str, a: &str, lit: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{EX}{a}"))),
        nn(&format!("{EX}{p}")),
        Term::Literal(rena_rdf::term::Literal {
            lexical: lit.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )
}

// 覆盖:测试设计批 BA 段 SPQ-221（库级白名单与引擎算子同分——单源零漂移）
#[test]
fn spq221_oag_ppr_whitelist_matches_operator() {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in [
        edge("knows", "a", "b"),
        edge("knows", "b", "c"),
        lit_edge("name", "a", "Alice"),
    ] {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");

    // 库级直调：白名单 knows（字面量排除）
    let lib_wl = rena_oag::ppr::personalized_pagerank(
        &ds,
        &[&format!("{EX}a")],
        0.5,
        Some(&[&format!("{EX}knows")]),
    )
    .expect("ppr whitelist");
    // 库级直调：全谓词（None——含字面量）
    let lib_all = rena_oag::ppr::personalized_pagerank(&ds, &[&format!("{EX}a")], 0.5, None)
        .expect("ppr all");

    // 引擎算子白名单路径（execute_ppr_scan → ppr_over_graph_content 同一单源）
    let g = ds.default_graph().expect("g");
    let op_wl = rena_sparql::exec::ppr::ppr_over_graph_content(
        &g,
        &rena_sparql::algebra::GraphName::Default,
        &[format!("{EX}a")],
        0.5,
        Some(&[format!("{EX}knows")]),
    );

    // 同分对拍（逐字节）
    assert_eq!(lib_wl, op_wl, "库级白名单与引擎算子白名单同分（零漂移）");
    // 白名单排除字面量节点；全谓词含
    assert!(
        lib_wl.iter().all(|(t, _)| matches!(t, Term::NamedNode(_))),
        "白名单形态全 IRI：{lib_wl:?}"
    );
    assert!(
        lib_all.iter().any(|(t, _)| matches!(t, Term::Literal(_))),
        "全谓词形态含字面量（F1 对照）：{lib_all:?}"
    );
    // 白名单与全谓词结果集不同（白名单确实收窄）
    assert_ne!(lib_wl, lib_all, "白名单收窄生效");
}
