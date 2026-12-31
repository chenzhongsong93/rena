//! Bindings 类型升级（HashMap<String, Term>）+ 宾语变量下推 + results 精确类型映射测试
//!（批 D T3；清偿 P0 简化点①：Bindings 携带 Term 类型）

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::exec::execute_select;
use rena_sparql::parser::parse_select;
use rena_sparql::results::to_json;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s)
}

fn term(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

/// 夹具：两条同谓语 quad——一条带 lang 字面量、一条带 datatype 字面量
fn setup() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            s: term("http://e/s"),
            p: nn("http://e/p"),
            o: Term::Literal(Literal {
                lexical: "裴澈".into(),
                datatype: None,
                lang: Some("zh".into()),

                dir: None,
            }),
            g: None,
        })
        .unwrap();
        tx.insert(&Quad {
            s: term("http://e/s2"),
            p: nn("http://e/p"),
            o: Term::Literal(Literal {
                lexical: "18".into(),
                datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,

                dir: None,
            }),
            g: None,
        })
        .unwrap();
        tx.commit().unwrap();
    }
    ds
}

// 覆盖:测试设计§2.2 SPQ-061~070 前置（Bindings 携带 Term 类型，lang/datatype 精确，清偿简化点①）
#[test]
fn spq061_bindings_carry_term_type() {
    let ds = setup();
    let q = parse_select("SELECT ?s ?o WHERE { ?s <http://e/p> ?o }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    assert_eq!(rows.len(), 2);
    let row_with_lang = rows
        .iter()
        .find(|r| {
            r.get("o")
                .is_some_and(|t| matches!(t, Term::Literal(l) if l.lang.is_some()))
        })
        .unwrap();
    if let Term::Literal(l) = row_with_lang.get("o").unwrap() {
        assert_eq!(l.lang.as_deref(), Some("zh"));
        assert_eq!(l.lexical, "裴澈");
    } else {
        panic!("expected literal with lang");
    }
}

// 覆盖:简化点①清偿（宾语变量下推：自连接判别性断言，下推坏了返回空/错项会被抓住）
#[test]
fn spq062_object_var_pushdown_with_term() {
    // 判别性夹具：两条同谓语、同宾语（带 lang 字面量）的 quad——共享 ?o 的自连接
    // 在共享宾语下才产出 2×2=4 行（若宾语各异，共享 ?o 会把右支收敛到同一行，只有 2 行）
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        for s in ["http://e/s1", "http://e/s2"] {
            tx.insert(&Quad {
                s: term(s),
                p: nn("http://e/p"),
                o: Term::Literal(Literal {
                    lexical: "裴澈".into(),
                    datatype: None,
                    lang: Some("zh".into()),

                    dir: None,
                }),
                g: None,
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    // 自连接：?a <p> ?o . ?b <p> ?o——?o 经绑定-再下推后 datatype/lang 完整保留
    let q =
        parse_select("SELECT ?a ?b ?o WHERE { ?a <http://e/p> ?o . ?b <http://e/p> ?o }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    // 左支 2 行，?o 绑定后右支各匹配 2 行 → 2×2=4 行；下推若丢 lang/datatype，
    // 推送的 Term 与存储字面量不相等 → 0 行，被本断言抓住
    assert_eq!(rows.len(), 4, "自连接 2×2=4 行（下推正确性判别）");
    // ?o 经绑定-再下推后 datatype/lang 完整保留
    let lang_rows = rows
        .iter()
        .filter(|r| {
            r.get("o")
                .is_some_and(|t| matches!(t, Term::Literal(l) if l.lang.is_some()))
        })
        .count();
    assert!(lang_rows > 0, "下推后 lang 字面量完整保留");
}

// 覆盖:results.rs 精确类型映射（Term 直读 lang/datatype，消除 P0 词法猜类型）
#[test]
fn spq063_results_json_exact_type() {
    let ds = setup();
    let q = parse_select("SELECT ?s ?o WHERE { ?s <http://e/p> ?o }").unwrap();
    let rows = execute_select(&ds, &q).unwrap();
    let json = to_json(&q, &rows);
    let bindings = json["results"]["bindings"].as_array().unwrap();
    let lang_row = bindings
        .iter()
        .find(|b| b["o"].get("xml:lang").is_some())
        .unwrap();
    assert_eq!(lang_row["o"]["xml:lang"], "zh");
    assert_eq!(lang_row["o"]["type"], "literal");
    let int_row = bindings
        .iter()
        .find(|b| b["o"].get("datatype").is_some())
        .unwrap();
    assert_eq!(
        int_row["o"]["datatype"],
        "http://www.w3.org/2001/XMLSchema#integer"
    );
    assert_eq!(int_row["o"]["type"], "literal");
    // 主语 NamedNode → uri 精确映射（非词法猜测）
    assert_eq!(lang_row["s"]["type"], "uri");
}
