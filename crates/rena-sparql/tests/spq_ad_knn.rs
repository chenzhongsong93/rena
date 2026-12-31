//! 批 AD（向量·其一：精确 kNN 属性函数，ADR-AD1）行为锁。
//!
//! 形态：`?node rena:knn "v1,v2,...|k"`（宾语字面量参数自含）——暴力扫描
//! rena:embedding 存量向量（"f1,f2,..." simple literal）欧氏距离 top-k，
//! 输出 ?node + ?rena_score（约定变量）。SPQ-191 起。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const NS: &str = "https://rena.dev/ns#";
const FN: &str = "https://rena.dev/fn#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn emb(node: &str, vec: &str) -> Quad {
    // (node, rena:embedding, "f1,f2,...") —— simple literal 向量承载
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

// 覆盖：测试设计批 AD 段 SPQ-191（精确 top-k + 距离升序 + score 输出）
#[test]
fn spq191_knn_exact_topk_ordering() {
    let ds = ds_with(vec![
        emb("a", "0.0,0.0"),   // dist 0.0（最近）
        emb("b", "3.0,4.0"),   // dist 5.0
        emb("c", "1.0,0.0"),   // dist 1.0
        emb("d", "10.0,10.0"), // dist ~14.14
    ]);
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn \"0,0|2\" }}"
        ),
    );
    assert_eq!(
        rows,
        vec![
            (format!("{NS}a"), "0.000000".to_string()),
            (format!("{NS}c"), "1.000000".to_string()),
        ],
        "top-2 升序：a(0.0) → c(1.0)；?rena_score 输出"
    );
}

// 覆盖：测试设计批 AD 段 SPQ-192（k 截断边界：k 超存量 = 全量）
#[test]
fn spq192_knn_k_boundary() {
    let ds = ds_with(vec![emb("a", "1.0"), emb("b", "0.5"), emb("c", "2.0")]);
    let q = |k: usize| {
        run(
            &ds,
            &format!("PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn \"0.0|{k}\" }}"),
        )
    };
    assert_eq!(q(1), vec![(format!("{NS}b"), "0.500000".to_string())]);
    assert_eq!(q(3).len(), 3, "k = 存量 = 全量");
    assert_eq!(q(10).len(), 3, "k 超存量 = 全量（截断不报错）");
}

// 覆盖：测试设计批 AD 段 SPQ-193（维度不齐跳过 + 非 embedding 三元组忽略）
#[test]
fn spq193_knn_dim_mismatch_and_unrelated_facts() {
    let ds = ds_with(vec![
        emb("ok", "1.0,1.0"),
        emb("dim3", "1.0,1.0,1.0"), // 维度不齐 → 跳过
        // 无关事实（同主语不同谓语 + 非字面量宾语）
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}ok"))),
            nn(&format!("{NS}name")),
            Term::Literal(rena_rdf::term::Literal {
                lexical: "x".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ),
    ]);
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn \"0,0|5\" }}"
        ),
    );
    assert_eq!(rows.len(), 1, "仅维度齐的 ok 命中");
    assert_eq!(rows[0].0, format!("{NS}ok"));
}

// 覆盖：测试设计批 AD 段 SPQ-194（参数形态错误 → 空结果 fail-closed 不 panic）
#[test]
fn spq194_knn_bad_arg_shapes() {
    let ds = ds_with(vec![emb("a", "1.0")]);
    let q = |arg: &str| {
        run(
            &ds,
            &format!(
                "PREFIX rena: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node rena:knn \"{arg}\" }}"
            ),
        )
    };
    assert!(q("no-pipe").is_empty(), "缺 | 分隔");
    assert!(q("1.0|0").is_empty(), "k=0 非法");
    assert!(q("1.0|0").is_empty(), "k=0 非法");
    assert!(q("abc|1").is_empty(), "向量词法非法");
    assert!(q("|3").is_empty(), "空向量");
    // 变量宾语（BIND 形态）= 其二范围 → 空结果（plan 路由 Empty）
    let ast = parse_query(&format!(
        "PREFIX rena: <{FN}> SELECT ?node WHERE {{ ?node rena:knn ?arg }}"
    ))
    .expect("parse");
    let alg = algebra::translate(&ast).expect("translate");
    match execute_query(&ds, &alg).expect("exec") {
        QueryResult::Select(rows) => assert!(rows.is_empty(), "Var 宾语 fail-closed"),
        _ => panic!(),
    }
}

// 覆盖：测试设计批 AD 段 SPQ-195（与常规模式 join：knn 结果作为后续 BGP 输入）
#[test]
fn spq195_knn_join_with_bgp() {
    let ds = ds_with(vec![
        emb("a", "0.0"),
        emb("b", "5.0"),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}a"))),
            nn(&format!("{NS}kind")),
            Term::NamedNode(nn(&format!("{NS}hero"))),
        ),
        Quad::triple(
            Term::NamedNode(nn(&format!("{NS}b"))),
            nn(&format!("{NS}kind")),
            Term::NamedNode(nn(&format!("{NS}villain"))),
        ),
    ]);
    // top-1 = a；join kind=hero → 命中；join kind=villain → 空（a 非 villain）
    let q = |kind: &str| {
        run(
            &ds,
            &format!(
                "PREFIX rena: <{NS}> PREFIX fn: <{FN}>                  SELECT ?node WHERE {{ ?node fn:knn \"0.0|1\" . ?node rena:kind rena:{kind} }}"
            ),
        )
    };
    assert_eq!(q("hero").len(), 1, "knn(a) join kind=hero 命中");
    assert_eq!(q("hero")[0].0, format!("{NS}a"));
    assert!(q("villain").is_empty(), "a 非 villain——join 语义正确");
}
