//! v2 批 Q1 T3 红锁：triple term 求值真值（SPQ-129~132）
//!
//! 覆盖（ADR-Q2/Q3）：
//! - SPQ-129 BGP TripleTerm 结构匹配（嵌套 + 变量三员 join）；
//! - SPQ-130 Reified 脱糖求值（`<<s p o>> ?q ?z` = reifier join——pattern-01 锚）；
//! - SPQ-131 TRIPLE()/isTriple/SUBJECT/PREDICATE/OBJECT 构造取件族；
//! - SPQ-132 sameTerm/`=` triple 语义 + STR(triple) 规范词法（op-1/2 锚）。

use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, Bindings, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};

fn ds_with(ttl: &str) -> MemoryDataset {
    let ds = MemoryDataset::new(0);
    let quads: Vec<_> = TurtleStarParser
        .parse(ttl.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    let mut tx = ds.begin_write().unwrap();
    for q in quads {
        tx.insert(&q).unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn rows(ds: &MemoryDataset, q: &str) -> Vec<Bindings> {
    let q = parse_query(q).unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(ds, &alg).unwrap() {
        QueryResult::Select(r) => r,
        _ => panic!("须 SELECT"),
    }
}

// —— SPQ-129 BGP TripleTerm 结构匹配 ——

#[test]
fn spq129_bgp_triple_term_match() {
    let ds = ds_with(
        "PREFIX : <http://e/>\n:a :q <<(:a :b :c)>> .\n:f :g <<( :s :p <<(:x2 :y3 123 )>> )>> .\n",
    );
    // 三员部分变量（object 位模式）
    let r = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?c { :a :q <<(:a :b ?c)>> }",
    );
    assert_eq!(r.len(), 1);
    assert!(matches!(
        r[0].get("c"),
        Some(rena_rdf::term::Term::NamedNode(n)) if n.0 == "http://e/c"
    ));
    // 嵌套结构匹配（内层字面量 123）
    let r2 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?o { :f :g <<( :s :p <<(:x2 :y3 123 )>> )>> }",
    );
    assert_eq!(r2.len(), 1, "嵌套 triple term 全结构匹配须命中");
    // 不匹配形态（内层 o 异）
    let r3 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?o { :f :g <<( :s :p <<(:x2 :y3 456 )>> )>> }",
    );
    assert_eq!(r3.len(), 0);
    // 嵌套内变量（tt-01 数据形态 join）
    let r4 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?num { :f :g <<( :s :p <<(:x2 :y3 ?num )>> )>> }",
    );
    assert_eq!(r4.len(), 1);
    assert!(
        matches!(r4[0].get("num"), Some(rena_rdf::term::Term::Literal(l)) if l.lexical == "123")
    );
}

// —— SPQ-130 Reified 脱糖求值（pattern-01 锚） ——

#[test]
fn spq130_reified_desugar_join() {
    let ds = ds_with("PREFIX : <http://e/>\n<<:a :b :c>> :q :z .\n:a :q <<:a :b :c>> .\n");
    // `<<:a :b :c>> ?q ?z`：subject 位 reified → 脱糖 `?__r reifies TT . ?__r ?q ?z`。
    // 数据两 reifier（_:r1/:r2 各 reify 同 TT）均匹配首约束；?q ?z 未约束时
    // reifies 边亦是解 → 3 行 = _:r1(:q :z) + 两 reifier 各 (reifies TT)——
    // pattern-01.srj 首绑 q=rdf:reifies 正是该形态（?q 全自由语义）
    let r = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?q ?z { <<:a :b :c>> ?q ?z }",
    );
    assert_eq!(
        r.len(),
        3,
        "reified 主语 = reifier join（:q 行 + reifies 边x2）"
    );
    let q_rows = r
        .iter()
        .filter(|row| matches!(row.get("q"), Some(rena_rdf::term::Term::NamedNode(n)) if n.0 == "http://e/q"))
        .count();
    assert_eq!(q_rows, 1, ":q 目标行恰 1");
    // 谓语钉 :q 后唯一
    let r1 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?z { <<:a :b :c>> :q ?z }",
    );
    assert_eq!(r1.len(), 1);
    // object 位 reified（pattern-09 右臂形态）：脱糖 = `?s :q ?__r . ?__r reifies TT`
    // → ?s=:a 一行（_:r1 无 :q 入边）
    let r2 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?s { ?s :q <<:a :b :c>> }",
    );
    assert_eq!(r2.len(), 1, "object 位 reified → reifier 匹配（:a 一行）");
    // 裸语句形态（reifies 约束）：`<<:a :b ?o>> .` → 两 reifier 各一行
    let r3 = rows(&ds, "PREFIX : <http://e/>\nSELECT ?o { <<:a :b ?o>> . }");
    assert_eq!(r3.len(), 2, "裸语句 = reifies 约束匹配（同 TT 双 reifier）");
}

// —— SPQ-131 TRIPLE()/isTriple/SUBJECT/PREDICATE/OBJECT ——

#[test]
fn spq131_triple_function_family() {
    let ds = MemoryDataset::new(0);
    // 构造 + 判定 + 取件（expression/triple-on-literals 族形态）
    let r = rows(
        &ds,
        r#"PREFIX : <http://e/>
SELECT ?t ?s2 ?p2 ?o2 WHERE {
  VALUES ?x { :a }
  BIND(TRIPLE(?x, :p, "o") AS ?t)
  FILTER(isTriple(?t))
  BIND(SUBJECT(?t) AS ?s2)
  BIND(PREDICATE(?t) AS ?p2)
  BIND(OBJECT(?t) AS ?o2)
}"#,
    );
    assert_eq!(r.len(), 1);
    assert!(matches!(
        &r[0].get("t"),
        Some(rena_rdf::term::Term::Triple(_))
    ));
    assert!(
        matches!(r[0].get("s2"), Some(rena_rdf::term::Term::NamedNode(n)) if n.0 == "http://e/a")
    );
    assert!(
        matches!(r[0].get("p2"), Some(rena_rdf::term::Term::NamedNode(n)) if n.0 == "http://e/p")
    );
    assert!(matches!(r[0].get("o2"), Some(rena_rdf::term::Term::Literal(l)) if l.lexical == "o"));
    // isTriple 非 triple → false
    let r2 = rows(
        &ds,
        r#"PREFIX : <http://e/>
SELECT ?b WHERE { VALUES ?x { :a "s" 1 } BIND(isTriple(?x) AS ?b) }"#,
    );
    assert_eq!(r2.len(), 3);
    assert!(r2.iter().all(
        |row| matches!(row.get("b"), Some(rena_rdf::term::Term::Literal(l)) if l.lexical == "false")
    ));
    // BIND 位 <<( )>> 糖（expr-01 形态）
    let r3 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?t WHERE { VALUES ?x { :a } BIND(<<( ?x :p :o )>> AS ?t) }",
    );
    assert!(matches!(
        &r3[0].get("t"),
        Some(rena_rdf::term::Term::Triple(_))
    ));
}

// —— SPQ-132 sameTerm/=/STR（op-1/op-2 锚） ——

#[test]
fn spq132_same_term_and_str() {
    let ds =
        ds_with("PREFIX : <http://e/>\n:x :left <<(:s :p :o)>> .\n:x :right <<(:s :p :o)>> .\n");
    // op-1：sameTerm(同构 triple) = true
    let r = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?left . ?x :right ?right . FILTER(sameTerm(?left, ?right)) }",
    );
    assert_eq!(r.len(), 1, "同构 triple sameTerm=true（op-1 锚）");
    // op-2：!sameTerm 异构 + `=` 值比较
    let ds2 =
        ds_with("PREFIX : <http://e/>\n:x :left <<(:s :p :o)>> .\n:x :right <<(:s :p :o2)>> .\n");
    let r2 = rows(
        &ds2,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?left . ?x :right ?right . FILTER(!sameTerm(?left, ?right)) FILTER(?left = ?right) }",
    );
    assert_eq!(
        r2.len(),
        0,
        "异构 triple：!sameTerm=true 但 = 须 false（op-2 反向锚——词法不等即不等）"
    );
    // 同构异词法（123 vs "123"^^xsd:integer）——sameTerm=false、= false（triple 成员类型敏）
    // STR(triple)：规范词法 <<(...)>>
    let r3 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?str WHERE { :x :left ?t . BIND(STR(?t) AS ?str) }",
    );
    assert_eq!(r3.len(), 1);
    assert!(
        matches!(r3[0].get("str"), Some(rena_rdf::term::Term::Literal(l)) if l.lexical.contains("<<(") && l.lexical.ends_with(")>>")),
        "STR(triple) 须为 bracket 词法: {:?}",
        r3[0].get("str")
    );
}

// —— SPQ-133 CONSTRUCT 模板 fresh reifier（ADR-Q3） ——

#[test]
fn spq133_construct_fresh_reifier() {
    let ds = ds_with(
        "PREFIX : <http://e/>
:s1 :p1 :o1 .
",
    );
    let q = parse_query(
        "PREFIX : <http://e/>
CONSTRUCT { << ?s ?p ?o >> :source :g } WHERE { ?s ?p ?o }",
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    let quads = match execute_query(&ds, &alg).unwrap() {
        QueryResult::Construct(qs) => qs,
        _ => panic!("须 CONSTRUCT"),
    };
    // 每解 fresh reifier：2 quad = fresh_r :source :g + fresh_r reifies <<(:s1 :p1 :o1)>>
    assert_eq!(quads.len(), 2, "fresh reifier 双 quad 展开: {quads:?}");
    let reifies = quads
        .iter()
        .find(|x| x.p.0.ends_with("reifies"))
        .expect("须含 reifies quad");
    let r = &reifies.s;
    assert!(
        matches!(r, rena_rdf::term::Term::BlankNode(_)),
        "reifier 为 fresh bnode"
    );
    assert!(matches!(
        &reifies.o,
        rena_rdf::term::Term::Triple(t) if t.s() == &rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new("http://e/s1"))
    ));
    assert!(quads
        .iter()
        .any(|x| x.s == *r && x.p.0 == "http://e/source"));
}

// —— SPQ-134 update INSERT 模板 fresh reifier（update-1 精简锚） ——

#[test]
fn spq134_update_insert_reified() {
    use rena_sparql::update::execute_update;
    // TriG 数据（图块）——TriGStarParser 装载
    let ds = MemoryDataset::new(0);
    {
        use rena_rdf::parser::RdfParser as _;
        let quads: Vec<_> = rena_rdf::parser::trig::TriGStarParser
            .parse(
                b"PREFIX : <http://e/>
GRAPH :g1 { :s1 :p1 :o1 }
",
            )
            .collect::<Result<_, _>>()
            .unwrap();
        let mut tx = ds.begin_write().unwrap();
        for q in quads {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let u = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>
INSERT { << ?s ?p ?o >> :source ?g } WHERE { GRAPH ?g { ?s ?p ?o } }",
    )
    .unwrap();
    execute_update(&ds, &u).unwrap();
    // 默认图：fresh_r :source :g1 + fresh_r reifies <<(:s1 :p1 :o1)>>
    let g = ds.default_graph().unwrap();
    let all: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(all.len(), 2, "INSERT reified 双 quad: {all:?}");
    assert!(all.iter().any(|x| x.p.0.ends_with("reifies")));
    assert!(all.iter().any(|x| x.p.0 == "http://e/source"));
}
