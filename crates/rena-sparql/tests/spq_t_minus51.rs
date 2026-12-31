//! 批 T（ADR-T7，Debt #51 清偿锁）：MINUS 图变量同名病态形态——Jena 6.1.0
//! 实证对照三形态全对齐（探针留档 `docs/ledger/batchT-eval-window.md` §#51）。
//!
//! 根治口径：图变量双侧均以**数据变量**身份出现时按普通变量参与 §18.5 共享判定
//!（phys_op_has_data_var 双侧判定），否则维持批 J 图级绑定排除规则（W3C
//! graph-minus 锚零退化）。债务原文「过度排除」经实证修正为「排除不足」方向
//!（批 J 排除规则在双侧数据变量化形态下误生效）——探针五形态 F0/F0b/F1/F2/F3
//! 双侧比对，裁决落修。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s.to_string()))
}

fn probe_ds() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("tx");
        // g1: ?g :q :o 缺席（:q 宾语为 :o2）；g2: ?g :q :o 在场
        for (g, s, p, o) in [
            ("g1", "g1", "p", "o"),
            ("g1", "g1", "q", "o2"),
            ("g2", "g2", "p", "o"),
            ("g2", "g2", "q", "o"),
        ] {
            tx.insert(&Quad {
                g: Some(NamedNode::new(format!("http://e/{g}"))),
                s: nn(&format!("http://e/{s}")),
                p: NamedNode::new(format!("http://e/{p}")),
                o: nn(&format!("http://e/{o}")),
            })
            .expect("insert");
        }
        tx.commit().expect("commit");
    }
    ds
}

fn run(ds: &MemoryDataset, sparql: &str) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let alg = algebra::translate(&q).expect("algebra");
    execute_algebra_with_config(ds, &alg, &ExecConfig::default()).expect("exec")
}

fn g_vals(rows: &[Bindings]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| match r.get("g").or_else(|| r.get("s")).expect("g/s") {
            Term::NamedNode(n) => n.0.trim_start_matches("http://e/").to_string(),
            t => panic!("named node expected: {t:?}"),
        })
        .collect();
    out.sort();
    out
}

// 覆盖:SPQ-188（F1 双侧数据变量化：`GRAPH ?g { ?g :p :o MINUS { ?g :q :o } }`——
// ?g 双侧均为三元组主语 → 按普通变量参与共享判定 → g2 被排除；Jena={g1} 对齐）
#[test]
fn spq188_minus_graph_var_data_both_sides() {
    let ds = probe_ds();
    let rows = run(
        &ds,
        "PREFIX : <http://e/> SELECT ?g WHERE { GRAPH ?g { ?g :p :o MINUS { ?g :q :o } } }",
    );
    assert_eq!(
        g_vals(&rows),
        vec!["g1"],
        "Jena 对齐：g2 排除（双侧数据变量化）"
    );
}

// 覆盖:SPQ-189（F2 纯图变量形态：批 J W3C graph-minus 锚零退化——
// 图变量仅图级绑定 → 排除规则保持；Jena={g1} 对齐）
#[test]
fn spq189_minus_graph_var_pure_graph_level() {
    let ds = probe_ds();
    let rows = run(
        &ds,
        "PREFIX : <http://e/> SELECT ?g WHERE { GRAPH ?g { ?g :p :o } MINUS { GRAPH ?g { ?g :q :o } } }",
    );
    assert_eq!(
        g_vals(&rows),
        vec!["g1"],
        "批 J 锚零退化：图级绑定不误排 g1"
    );
}

// 覆盖:SPQ-190（F3 单侧数据变量化：`GRAPH ?g { ?s :p :o MINUS { ?g :q :o } }`——
// 左支 ?g 仅图级 → 不构成共享变量 → 双侧保留；Jena={g1,g2} 对齐）
#[test]
fn spq190_minus_graph_var_data_one_side() {
    let ds = probe_ds();
    let rows = run(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { GRAPH ?g { ?s :p :o MINUS { ?g :q :o } } }",
    );
    assert_eq!(
        g_vals(&rows),
        vec!["g1", "g2"],
        "Jena 对齐：单侧数据变量化不共享 → 全保留"
    );
}
