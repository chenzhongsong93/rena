//! 批 BA（ADR-BA1：ppr 谓语白名单——批 AW F1 字面量稀释缓解）行为锁：
//! SPQ-219~220。
//!
//! 形态扩展：`?node rena:ppr "seeds|damping|pred1,pred2"`——第三段谓语白名单
//! 可缺省（None = 全谓语，批 AO 现状逐字不变）；Some 时邻接物化只吃谓语 ∈
//! 白名单的边（结构性排除属性字面量边——字面量节点不入排名节点集）。
//! ADR-BA2/BA3 的库面（MemStatsProvider / explain_plan）单测在
//! optimize/estimate 与 exec 模块内联。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const FN: &str = "https://rena.dev/fn#";
const EX: &str = "https://ex.dev/ns#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn edge(a: &str, b: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{EX}{a}"))),
        nn(&format!("{EX}knows")),
        Term::NamedNode(nn(&format!("{EX}{b}"))),
    )
}

/// 属性字面量边（F1 形态：name 谓语挂字面量宾语——全谓语下字面量入排名）
fn name_edge(a: &str, lit: &str) -> Quad {
    Quad::triple(
        Term::NamedNode(nn(&format!("{EX}{a}"))),
        nn(&format!("{EX}name")),
        Term::Literal(rena_rdf::term::Literal {
            lexical: lit.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    )
}

/// F1 复刻图：结构边 knows（a-b/b-c）+ 属性边 name（a/b 挂字面量）
fn f1_graph() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in [
        edge("a", "b"),
        edge("b", "c"),
        name_edge("a", "Alice"),
        name_edge("b", "Bob"),
    ] {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

fn run(ds: &MemoryDataset, q: &str) -> Vec<(String, String)> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                let node = b
                    .get("node")
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
                        Term::Literal(l) => format!("LIT:{}", l.lexical),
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

// 覆盖:测试设计批 BA 段 SPQ-219（白名单基本语义：字面量节点零排名 +
// 缺省第三段全谓语现状）
#[test]
fn spq219_ppr_whitelist_excludes_literals() {
    let ds = f1_graph();
    // 白名单 knows（全 IRI 形态——字面量内容不做 PName 展开，seeds 同口径）：
    // 节点集 = {a,b,c}（name 边被结构性排除——字面量不入集）
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> \
             SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5|{EX}knows\" }}"
        ),
    );
    assert!(!rows.is_empty(), "白名单 knows 非空解");
    assert!(
        rows.iter().all(|(n, _)| n.starts_with(EX)),
        "白名单形态节点全为结构 IRI（无字面量）：{rows:?}"
    );
    // 种子 a 在白名单子图中存在 → 非零分
    assert!(rows.iter().any(|(n, _)| n == &format!("{EX}a")));

    // 对照——缺省第三段（全谓语）：字面量入排名（F1 真实形态复刻）
    let all = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5\" }}"
        ),
    );
    assert!(
        all.iter().any(|(n, _)| n.starts_with("LIT:")),
        "全谓语形态字面量入排名（F1 病态对照）：{all:?}"
    );

    // 空白名单段（尾竖线后空）= 全谓语缺省口径（宽容——与 damping 段
    // 「缺省」语义对齐；damping 空串才是词法错 fail-closed）
    let empty_seg = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5|\" }}"
        ),
    );
    assert_eq!(empty_seg, all, "空白名单段 = 全谓语（缺省口径）");
}

// 覆盖:测试设计批 BA 段 SPQ-220（白名单边界：空项词法 fail-closed +
// 全不含谓词空解 + 多谓词白名单）
#[test]
fn spq220_ppr_whitelist_boundaries() {
    let ds = f1_graph();
    // 空项（"knows,,"，全 IRI 前缀下）→ 词法坏 fail-closed 零行
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> \
             SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5|{EX}knows,,\" }}"
        ),
    );
    assert!(rows.is_empty(), "空项词法坏 → 零行 fail-closed");

    // 白名单全不含图中谓语（urn:x 谓词）→ 种子不存在 → 空解非 error
    let none = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5|urn:x:p\" }}"
        ),
    );
    assert!(none.is_empty(), "全不含谓词 → 种子不存在 → 空解");

    // 多谓词白名单（knows + name，尖括号全 IRI 形态）：字面量回排名
    //（白名单含 name 即纳入——精确控制语义）
    let multi = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ \
             ?node rena:ppr \"{EX}a|0.5|{EX}knows,{EX}name\" }}"
        ),
    );
    assert!(
        multi.iter().any(|(n, _)| n.starts_with("LIT:")),
        "白名单含 name → 字面量回排名（语义精确控制）：{multi:?}"
    );
    assert!(multi.iter().any(|(n, _)| n.starts_with(EX)));

    // 超三段拒绝（第四段）→ 零行
    let four = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:ppr \"{EX}a|0.5|{EX}knows|x\" }}"
        ),
    );
    assert!(four.is_empty(), "超三段 → 零行 fail-closed");
}
