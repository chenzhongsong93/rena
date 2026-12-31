//! SPQ-254——ISSUE-RENA-001 回归锁：`DELETE WHERE` 简写形态 GRAPH 块
//! 内 UNION 拒绝（与 Jena 6.1.0 同口径——**规范边界非实现缺陷**）；MODIFY 完整
//! 形态 WHERE 侧 GROUP/UNION 子模式正常。
//!
//! 规范锚（SPARQL 1.1 Update 文法）：
//! - [42] `DeleteWhere ::= 'DELETE WHERE' QuadPattern`
//! - [55] `QuadsNotTriples ::= 'GRAPH' VarOrIri '{' TriplesTemplate '}'`
//!   ——QuadPattern 的 GRAPH 块内仅三元组模板，GROUP/UNION 子模式非法
//! - [39] `Modify ::= ... 'WHERE' GroupGraphPattern`——完整形态 WHERE 段为
//!   组模式（GRAPH 块内嵌完整 GroupGraphPattern，UNION/OPTIONAL 等合法）
//!
//! Jena 6.1.0 实证对照（2026-09-05 一次性容器判别，用后删——三臂与本锁
//! 同构）：A 形态 → 400 Parse error（"Encountered \"{\" ..."）；B/C 形态 → 204。
//!
//! 本锁的守护方向：**防「修复」**——未来若有人依消费方直觉把 DELETE WHERE
//! 的 GRAPH 块放宽为 GroupGraphPattern，将同时偏离规范与 Jena 兼容线，本锁
//! 即红。消费方正解 = MODIFY 完整形态（254c）或拆多条独立 DELETE WHERE。

use rena_sparql::ast::UpdateOperation;
use rena_sparql::parse_update;

#[test]
fn spq_254a_delete_where_graph_union_rejected() {
    // ISSUE-RENA-001 触发形态：DELETE WHERE 的 GRAPH 块内嵌 { A } UNION { B }
    let src = "DELETE WHERE { GRAPH <urn:probe:g> { { <urn:x> ?p ?o } UNION { ?s ?p2 <urn:x> } } }";
    let err = parse_update(src).expect_err("QuadPattern GRAPH 块内 UNION 必须拒绝（规范 [55]）");
    let msg = err.to_string();
    assert!(
        msg.contains("expected"),
        "拒绝形态 = Parse 错（got: {msg}）"
    );
}

#[test]
fn spq_254b_delete_where_graph_plain_accepted() {
    // 规范合法对照：GRAPH 块内纯三元组模板
    let src = "DELETE WHERE { GRAPH <urn:probe:g> { <urn:x> ?p ?o } }";
    let op = parse_update(src).expect("TriplesTemplate 形态须接受");
    assert!(
        matches!(
            op.operations.first(),
            Some(UpdateOperation::DeleteWhere { .. })
        ),
        "须解析为 DeleteWhere 臂"
    );
}

#[test]
fn spq_254c_modify_where_graph_union_accepted() {
    // 消费方正解：MODIFY 完整形态——WHERE 段 = GroupGraphPattern（规范 [39]），
    // GRAPH 块内 UNION 合法
    let src = "DELETE { GRAPH <urn:probe:g> { ?s ?p ?o } } \
               WHERE { GRAPH <urn:probe:g> { { <urn:x> ?p ?o } UNION { ?s ?p2 <urn:x> } } }";
    let op = parse_update(src).expect("MODIFY WHERE 侧组模式须接受 GRAPH 内 UNION");
    assert!(
        matches!(op.operations.first(), Some(UpdateOperation::Modify { .. })),
        "须解析为 Modify 臂"
    );
}
