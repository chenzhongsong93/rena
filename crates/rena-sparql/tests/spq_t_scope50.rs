//! 批 T（ADR-T7，Debt #50 清偿锁）：EXISTS/prebound 代入遇子查询边界——
//! 子查询 = 独立作用域，外层绑定**不代入**（Jena 对齐；§18.6 字面递归读法翻转，
//! 债务授权）。substitute_pat_leaf Subquery 臂改 `p.clone()` 单点收口
//!（EXISTS substitute_pattern 与 SHACL substitute_prebound 同径）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s.to_string()))
}

fn ds_with(triples: &[(&str, &str, &str)]) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("tx");
        for (s, p, o) in triples {
            tx.insert(&Quad {
                g: None,
                s: nn(&format!("http://e/{}", s.trim_start_matches(':'))),
                p: NamedNode::new(format!("http://e/{}", p.trim_start_matches(':'))),
                o: nn(&format!("http://e/{}", o.trim_start_matches(':'))),
            })
            .expect("insert");
        }
        tx.commit().expect("commit");
    }
    ds
}

fn run_select(ds: &MemoryDataset, sparql: &str) -> Vec<Bindings> {
    let q = parse_query(sparql).expect("parse");
    let alg = algebra::translate(&q).expect("algebra");
    execute_algebra_with_config(ds, &alg, &ExecConfig::default()).expect("exec")
}

// 覆盖:SPQ-186（EXISTS 内子查询独立作用域——外层 ?o 不代入内层：
// 内层 ?y :q ?o 独立求值非空 → EXISTS true；旧递归代入口径下 ?o:=:o1 → 空 → false）
#[test]
fn spq186_exists_subquery_independent_scope() {
    let ds = ds_with(&[("s", "p", "o1"), ("x", "q", "o2")]);
    let rows = run_select(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER EXISTS { SELECT ?y WHERE { ?y :q ?o } } }",
    );
    assert_eq!(
        rows.len(),
        1,
        "子查询独立作用域：内层 ?o 未被外层 :o1 代入 → 非空 → EXISTS true"
    );
    assert_eq!(rows[0].get("s"), Some(&nn("http://e/s")));
}

// 覆盖:SPQ-187（NOT EXISTS 镜像 + 反证锚：独立作用域不等于恒 true——
// 内层模式无数据 → EXISTS false，求值真实发生）
#[test]
fn spq187_exists_subquery_scope_negative_control() {
    // 反证对照：内层 ?y :q ?o 恰有 ?o=:o1（若旧递归代入会巧合命中）
    let ds = ds_with(&[("s", "p", "o1"), ("x", "q", "o1")]);
    // NOT EXISTS 形态：独立作用域下内层恒非空 → NOT EXISTS false → 0 行
    let rows = run_select(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER NOT EXISTS { SELECT ?y WHERE { ?y :q ?o } } }",
    );
    assert_eq!(rows.len(), 0, "NOT EXISTS 镜像：独立作用域内层非空 → 0 行");
    // 负对照：内层谓语无数据 → EXISTS false（独立作用域非恒真，求值真实发生）
    let rows = run_select(
        &ds,
        "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER EXISTS { SELECT ?y WHERE { ?y :q2 ?o } } }",
    );
    assert_eq!(rows.len(), 0, "内层无数据 → EXISTS false（求值真实发生）");
}
