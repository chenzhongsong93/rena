//! 批 CE Wave 2b（P3 #14 复合向量键）：rena:knn/knn_ann 字段参数测试
//!（SPQ-291~298，测试设计 §2.2 批 CE-A1 补充段末行）。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_algebra, Bindings};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EMB: &str = "https://rena.dev/ns#embedding";
const IMG: &str = "http://e/imgEmbedding";

fn lit_vec(v: &[f64]) -> Term {
    Term::Literal(Literal {
        lexical: v
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(","),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn quad(s: &str, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new(format!("http://e/{s}"))),
        p: NamedNode::new(p.to_string()),
        o,
    }
}

fn ds_with(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for q in quads {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn run(ds: &MemoryDataset, q: &str) -> Vec<Bindings> {
    let qy = parse_query(q).expect("parse");
    let alg = algebra::translate(&qy).expect("translate");
    execute_algebra(ds, &alg).expect("exec")
}

/// 双字段语料：n1/n2 同节点双字段（text=[1,0] img=[0,1]），n3 仅 text
fn dual_field_ds() -> MemoryDataset {
    ds_with(vec![
        quad("n1", EMB, lit_vec(&[1.0, 0.0])),
        quad("n1", IMG, lit_vec(&[0.0, 1.0])),
        quad("n2", EMB, lit_vec(&[0.9, 0.1])),
        quad("n2", IMG, lit_vec(&[0.1, 0.9])),
        quad("n3", EMB, lit_vec(&[0.0, 1.0])),
    ])
}

// 覆盖:§2.2 SPQ-291
#[test]
fn spq291_knn_default_field_zero_regression() {
    // 缺省字段 = rena:embedding——单字段形态与批 AD 语义逐字一致
    let ds = dual_field_ds();
    let rows = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n <{EMB}> ?v . ?n rena:knn \"1,0|1\" }}"),
    );
    assert_eq!(rows.len(), 1);
}

// 覆盖:§2.2 SPQ-292
#[test]
fn spq292_knn_field_param_isolation() {
    // 字段段指定图像场：text 场数据不串味——查询 [1,0] 在 text 场近 n1、
    // 在 img 场近 n1（img n1=[0,1]…用 [0,1] 查询两字段对拍最近邻不同）
    let ds = dual_field_ds();
    let text_hits = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n ?rena_score WHERE {{ ?n rena:knn \"1,0|2|{EMB}\" }}"),
    );
    let img_hits = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n ?rena_score WHERE {{ ?n rena:knn \"1,0|2|{IMG}\" }}"),
    );
    assert_eq!(text_hits.len(), 2, "text 场三节点两命中");
    assert_eq!(img_hits.len(), 2, "img 场两节点");
    // text 场 top1 = n1（[1,0] 距离 0）；img 场 top1 = n2（[0.1,0.9] 距 [1,0] 更近于 n1 [0,1]）
    let top_text = &text_hits[0];
    let top_img = &img_hits[0];
    assert_ne!(
        top_text.get("n"),
        top_img.get("n"),
        "同查询向量两字段 top1 分离（字段隔离实证）"
    );
}

// 覆盖:§2.2 SPQ-293
#[test]
fn spq293_knn_field_dimension_filter() {
    // 字段内维度不齐的向量不可比跳过（既有语义在字段面保持）
    let ds = ds_with(vec![
        quad("n1", IMG, lit_vec(&[1.0, 0.0])),
        quad("n2", IMG, lit_vec(&[1.0, 0.0, 0.0])), // 3 维
    ]);
    let rows = run(
        &ds,
        &format!(
            "PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn \"1,0|5|{IMG}\" }}"
        ),
    );
    assert_eq!(rows.len(), 1, "维度不符成员跳过");
}

// 覆盖:§2.2 SPQ-294
#[test]
fn spq294_knn_field_unknown_field_empty_not_error() {
    // 未声明/无数据字段 = 零行（fail-closed 不 panic——knn 表值语义同批 AD）
    let ds = dual_field_ds();
    let rows = run(
        &ds,
        "PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE { ?n rena:knn \"1,0|2|http://e/noSuchField\" }",
    );
    assert!(rows.is_empty());
}

// 覆盖:§2.2 SPQ-295
#[test]
fn spq295_knn_ann_field_param() {
    let ds = dual_field_ds();
    let rows = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn_ann \"1,0|1|300|{IMG}\" }}"),
    );
    assert_eq!(rows.len(), 1, "ann 四段字段形态");
}

// 覆盖:§2.2 SPQ-296
#[test]
fn spq296_knn_over_segments_rejected() {
    // 超段拒绝（fail-closed 词法守卫）
    let ds = dual_field_ds();
    let rows = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn \"1,0|2|{EMB}|extra\" }}"),
    );
    assert!(rows.is_empty(), "超段形态 = 零行");
    let rows = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn_ann \"1,0|2|300|{EMB}|extra\" }}"),
    );
    assert!(rows.is_empty());
}

// 覆盖:§2.2 SPQ-297
#[test]
fn spq297_field_same_node_dual_recall() {
    // 同节点在两字段各自可召回（复合键 (NodeId, FieldId) 面）
    let ds = dual_field_ds();
    let text = run(
        &ds,
        &format!(
            "PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn \"1,0|1|{EMB}\" }}"
        ),
    );
    let img = run(
        &ds,
        &format!(
            "PREFIX rena: <https://rena.dev/fn#> SELECT ?n WHERE {{ ?n rena:knn \"0,1|1|{IMG}\" }}"
        ),
    );
    let tn = text[0].get("n").unwrap().clone();
    let inn = img[0].get("n").unwrap().clone();
    assert_eq!(
        format!("{tn:?}"),
        format!("{:?}", Term::NamedNode(NamedNode::new("http://e/n1")))
    );
    assert_eq!(
        format!("{inn:?}"),
        format!("{:?}", Term::NamedNode(NamedNode::new("http://e/n1")))
    );
}

// 覆盖:§2.2 SPQ-298
#[test]
fn spq298_knn_score_output_shape_unchanged() {
    // 输出形态零退化：?n + ?rena_score 绑定（批 AD 约定输出名）
    let ds = dual_field_ds();
    let rows = run(
        &ds,
        &format!("PREFIX rena: <https://rena.dev/fn#> SELECT ?n ?rena_score WHERE {{ ?n rena:knn \"1,0|1|{EMB}\" }}"),
    );
    assert!(rows[0].contains_key("rena_score"), "score 约定输出位保持");
}
