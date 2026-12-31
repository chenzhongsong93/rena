//! 批 BL·其三（嵌套 OPTIONAL 穿透）行为锁：SPQ-239~242。
//!
//! 批 BL·其二（ADR-BL2）的 FILTER IN → BGP 常量注入只穿一层 LeftJoin——
//! 4 层嵌套 OPTIONAL 链（基准 F1 全形态 12 常量）的 Bgp 在深处不命中。
//! 本批改写：沿 left 链循环下降到最深处 Bgp，注入后从内向外逐层重建
//! LeftJoin 链。语义依据：LeftJoin 对左操作数分配（LeftJoin(∪Aᵢ, R) ≡
//! ∪LeftJoin(Aᵢ, R)）——左支是 OPTIONAL 保留侧，注入只改左支行集的
//! 过滤路径。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphPattern};
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.dev/ns#";

fn nn(suffix: &str) -> NamedNode {
    NamedNode(format!("{EX}{suffix}"))
}

fn lit(value: &str) -> Term {
    Term::Literal(Literal {
        lexical: value.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn triple(s: &str, p: &str, o: Term) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), o)
}

/// F1 全形态复刻图：3 实体 ×（主链 6 谓语 + 4 OPTIONAL 谓语部分命中）
/// —— e1 全命中、e2 OPTIONAL 缺席一支、e3 不入 IN 集合
fn f1_dataset() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    let rdf_type = NamedNode("http://www.w3.org/1999/02/22-rdf-syntax-ns#type".to_string());
    let entities = [("e1", "id-1"), ("e2", "id-2"), ("e3", "id-3")];
    for (e, id) in entities {
        tx.insert(&Quad::triple(
            Term::NamedNode(nn(e)),
            rdf_type.clone(),
            Term::NamedNode(nn("Character")),
        ))
        .unwrap();
        tx.insert(&triple(e, "characterId", lit(id))).unwrap();
        tx.insert(&triple(e, "name", lit(&format!("name-{e}"))))
            .unwrap();
        tx.insert(&triple(e, "surname", lit(&format!("sn-{e}"))))
            .unwrap();
        tx.insert(&triple(e, "tier", lit("T1"))).unwrap();
        tx.insert(&triple(e, "role", lit("R1"))).unwrap();
    }
    // OPTIONAL 支：e1 全命中、e2 缺 motivation（unbound 面）、e3 不入集不做
    tx.insert(&triple("e1", "motivation", lit("m-1"))).unwrap();
    tx.insert(&triple("e2", "motivation", lit("m-2"))).unwrap();
    tx.insert(&triple("e1", "arc", lit("arc-1"))).unwrap();
    tx.insert(&triple("e2", "arc", lit("arc-2"))).unwrap();
    tx.insert(&triple("e1", "goal", lit("g-1"))).unwrap();
    tx.insert(&triple("e2", "goal", lit("g-2"))).unwrap();
    tx.insert(&triple("e1", "trait", lit("t-1"))).unwrap();
    tx.insert(&triple("e2", "trait", lit("t-2"))).unwrap();
    tx.commit().expect("commit");
    ds
}

/// F1 全形态：主链 6 模式 + 4 层嵌套 OPTIONAL + IN 过滤
fn f1_query(in_list: &str) -> String {
    format!(
        "PREFIX : <{EX}> SELECT ?id ?name ?m WHERE {{ \
           ?c a :Character ; :characterId ?id ; :name ?name ; :surname ?sn ; \
              :tier ?t ; :role ?r . \
           OPTIONAL {{ ?c :motivation ?m }} \
           OPTIONAL {{ ?c :arc ?a }} \
           OPTIONAL {{ ?c :goal ?g }} \
           OPTIONAL {{ ?c :trait ?tt }} \
           FILTER(?id IN ({in_list})) }}"
    )
}

fn rows(ds: &MemoryDataset, q: &str) -> Vec<(String, String, bool)> {
    let ast = parse_query(q).expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(ds, &alg).expect("exec") {
        QueryResult::Select(bindings) => bindings
            .iter()
            .map(|b| {
                let id = b
                    .get("id")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        other => format!("{other:?}"),
                    })
                    .unwrap_or_default();
                let name = b
                    .get("name")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        other => format!("{other:?}"),
                    })
                    .unwrap_or_default();
                (id, name, b.get("m").is_some())
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    }
}

/// 计数优化后树中 LeftJoin 层数与是否残留 IN Filter
struct Scan {
    left_joins: usize,
    in_filter: bool,
    union_branches: usize,
}

fn scan(p: &GraphPattern, s: &mut Scan) {
    match p {
        GraphPattern::Filter { expr, inner } => {
            if format!("{expr:?}").contains("IN") {
                s.in_filter = true;
            }
            scan(inner, s);
        }
        GraphPattern::LeftJoin { left, right, .. } => {
            s.left_joins += 1;
            scan(left, s);
            scan(right, s);
        }
        GraphPattern::Union(l, r) => {
            // 只数最左脊柱的分支数（左折叠形态：分支 = 深度 + 1）
            let mut depth = 0;
            let mut cur = p;
            while let GraphPattern::Union(l2, _) = cur {
                depth += 1;
                cur = l2;
            }
            s.union_branches = depth + 1;
            scan(l, s);
            scan(r, s);
        }
        GraphPattern::Project { inner, .. } => scan(inner, s),
        GraphPattern::Join(l, r) => {
            scan(l, s);
            scan(r, s);
        }
        GraphPattern::Graph { inner, .. } => scan(inner, s),
        _ => {}
    }
}

// 覆盖:测试设计批 BL·其三 SPQ-239（4 层嵌套 OPTIONAL 链穿透——Filter(IN)
// 消失、LeftJoin 4 层保持、最深处 Bgp 换成 n 分支 Union）
#[test]
fn spq239_nested_optional_chain_injection() {
    let q = f1_query("\"id-1\",\"id-2\"");
    let ast = parse_query(&q).unwrap();
    let alg = algebra::translate(&ast).unwrap();
    // 直接跑 in_constants pass（注入独立于 reorder 顺序——形态判定不受
    // 后续 pass 影响；execute 管线含全 pass，此处单 pass 锁形态）
    let injected = rena_sparql::optimize::in_constants::run(alg.pattern);
    let mut s = Scan {
        left_joins: 0,
        in_filter: false,
        union_branches: 0,
    };
    scan(&injected, &mut s);
    assert!(
        !s.in_filter,
        "FILTER(?id IN ...) 应被注入消除: {injected:?}"
    );
    assert_eq!(
        s.left_joins, 4,
        "4 层 OPTIONAL 应保持 4 层 LeftJoin: {injected:?}"
    );
    assert_eq!(
        s.union_branches, 2,
        "2 常量应产生 2 分支 Union: {injected:?}"
    );
}

// 覆盖:测试设计批 BL·其三 SPQ-240（语义等价——注入查询 = 手写 UNION 展开
// 形态，行集逐字相等；含 OPTIONAL 缺席 unbound 面）
#[test]
fn spq240_nested_injection_semantics() {
    let ds = f1_dataset();
    let injected = rows(&ds, &f1_query("\"id-1\",\"id-2\""));
    let manual = rows(
        &ds,
        &format!(
            "PREFIX : <{EX}> SELECT ?id ?name ?m WHERE {{ \
               {{ ?c a :Character ; :characterId \"id-1\" ; :name ?name ; :surname ?sn ; \
                     :tier ?t ; :role ?r . BIND(\"id-1\" AS ?id) \
                  OPTIONAL {{ ?c :motivation ?m }} \
                  OPTIONAL {{ ?c :arc ?a }} \
                  OPTIONAL {{ ?c :goal ?g }} \
                  OPTIONAL {{ ?c :trait ?tt }} }} \
               UNION \
               {{ ?c a :Character ; :characterId \"id-2\" ; :name ?name ; :surname ?sn ; \
                     :tier ?t ; :role ?r . BIND(\"id-2\" AS ?id) \
                  OPTIONAL {{ ?c :motivation ?m }} \
                  OPTIONAL {{ ?c :arc ?a }} \
                  OPTIONAL {{ ?c :goal ?g }} \
                  OPTIONAL {{ ?c :trait ?tt }} }} }}"
        ),
    );
    let mut a = injected.clone();
    let mut b = manual.clone();
    a.sort();
    b.sort();
    assert_eq!(a, b, "注入形态与手写 UNION 行集应逐字相等");
    // 数据面自检：e1 命中（motivation 绑定）、e2 命中（motivation 缺席）、
    // e3 不入 IN 集被过滤
    assert_eq!(a.len(), 2, "2 实体入 IN 集: {a:?}");
    assert!(a.contains(&("id-1".to_string(), "name-e1".to_string(), true)));
    assert!(a.contains(&("id-2".to_string(), "name-e2".to_string(), true)));
}

// 覆盖:测试设计批 BL·其三 SPQ-241（保守面——链中混入非 Bgp 叶不穿透，
// FILTER 逐字保留）
#[test]
fn spq241_non_bgp_leaf_no_injection() {
    let q = format!(
        "PREFIX : <{EX}> SELECT ?id WHERE {{ \
           {{ ?c :p ?id }} UNION {{ ?c :q ?id }} \
           OPTIONAL {{ ?c :m ?m }} \
           FILTER(?id IN (\"a\",\"b\")) }}"
    );
    let ast = parse_query(&q).unwrap();
    let alg = algebra::translate(&ast).unwrap();
    let injected = rena_sparql::optimize::in_constants::run(alg.pattern);
    let mut s = Scan {
        left_joins: 0,
        in_filter: false,
        union_branches: 0,
    };
    scan(&injected, &mut s);
    assert!(
        s.in_filter,
        "LeftJoin 左支为 Union（非 Bgp 叶）不应穿透——Filter 逐字保留: {injected:?}"
    );
    assert_eq!(s.union_branches, 2, "原查询 Union 保持");
    assert_eq!(s.left_joins, 1, "原查询 1 层 LeftJoin 保持");
}

// 覆盖:测试设计批 BL·其三 SPQ-242（F1 全形态端到端——12 常量 + 4 层嵌套
// OPTIONAL 经 execute 全管线，行集正确性）
#[test]
fn spq242_f1_full_shape_end_to_end() {
    let ds = f1_dataset();
    // 12 常量（10 个不存在 + id-1/id-2）——基准 F1 真实形态规模
    let consts: Vec<String> = (3..=12)
        .map(|i| format!("\"missing-{i}\""))
        .chain(["\"id-1\"".to_string(), "\"id-2\"".to_string()])
        .collect();
    let list = consts.join(",");
    let got = rows(&ds, &f1_query(&list));
    let mut got = got;
    got.sort();
    assert_eq!(
        got,
        vec![
            ("id-1".to_string(), "name-e1".to_string(), true),
            ("id-2".to_string(), "name-e2".to_string(), true),
        ],
        "12 常量中 2 命中 + OPTIONAL 绑定正确"
    );
}
