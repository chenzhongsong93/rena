//! v2 批 Q1b T3 红锁：triple term 求值深水（SPQ-140~143）
//!
//! 覆盖（ADR-Q1b-2/3/4 + 探针实证锚）：
//! - SPQ-140 VALUES triple term 成员落地（translate_term_opt TripleTerm 臂）+
//!   TRIPLE() 构造校验（s/p 位 triple → 错误 unbound；o 位 triple 收——
//!   expression#triple-on-triple-terms / expr-02 / basic-8 锚）；数据位 tt 变量员
//!   与 VALUES 位 reified 拒（fail-closed 收紧）；
//! - SPQ-141 SELECT * 不泄 `__rena_*` 脱糖变量（basic-4/5、pattern-1/2/5/6/7/9、
//!   graphs-1/2 共 13 条锚——批 J M-1 `__` 保留命名空间投影过滤）；
//! - SPQ-142 `=`/`!=` triple 成员递归值等（数值跨 datatype：123 ≡ 123.0 ≡ 123e0；
//!   sameTerm 保持成员递归项等——op-2 三行锚）+ 显式 reifier trail 单约束
//!   （pattern-08 过产 5v1 锚——`<< m ~ r >>` 不再附加 fresh 存在性约束）；
//! - SPQ-143 ORDER BY 规范序：类秩 unbound<bnode<iri<literal<triple + 成员递归
//!   s→p→o 值序（order-1/order-2 锚——派生 Ord 的 iri<bnode 违规范）。

use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::Term;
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

fn is_triple(t: Option<&Term>) -> bool {
    matches!(t, Some(Term::Triple(_)))
}

// —— SPQ-140 VALUES triple term 落地 + TRIPLE() 构造校验 ——

#[test]
fn spq140_values_triple_term_binds() {
    let ds = MemoryDataset::new(0);
    // VALUES tt 成员绑定（expr-02 形态）：tt 值绑入变量，取件函数可用
    let r = rows(
        &ds,
        r#"PREFIX : <http://e/>
SELECT ?t WHERE {
  VALUES ?t { <<(:s :p :o )>> :x <<(:s :p :o1 )>> }
  FILTER(isTriple(?t))
  FILTER(SUBJECT(?t) = :s)
  FILTER(PREDICATE(?t) = :p)
  FILTER(OBJECT(?t) = :o)
}"#,
    );
    assert_eq!(r.len(), 1, "VALUES tt 须绑定为 triple 值（expr-02 锚）");
    assert!(is_triple(r[0].get("t")));

    // basic-8 形态：VALUES tt 参与 join（收敛不笛卡儿）
    let ds2 = ds_with(
        "PREFIX : <http://e/>\n:s1 :p <<(:s :p \"o\")>> .\n:s2 :p <<(:s :p 1)>> .\n:s3 :p <<(:s :p true)>> .\n:s4 :p <<(:s :p <<(:st :pt :ot)>>)>> .\n:s5 :p :other .\n",
    );
    let r2 = rows(
        &ds2,
        r#"PREFIX : <http://e/>
SELECT ?s WHERE {
  VALUES ?o { <<( :s :p "o" )>> <<( :s :p 1 )>> <<( :s :p true )>> <<( :s :p <<( :st :pt :ot )>> )>> }
  ?s :p ?o .
}"#,
    );
    assert_eq!(
        r2.len(),
        4,
        "VALUES tt join 收敛 4 行（basic-8 锚，非 4×5 笛卡儿）"
    );
}

#[test]
fn spq140_triple_fn_validation() {
    let ds = MemoryDataset::new(0);
    // TRIPLE() 校验（triple-on-triple-terms 锚）：s/p 位 triple → 错误 unbound；
    // o 位 triple → 构造成功（嵌套）
    let r = rows(
        &ds,
        r#"PREFIX : <http://e/>
SELECT ?subject ?predicate ?object ?triple {
  VALUES (?subject ?predicate ?object) {
    (:a :b :c)
    (<<(:x :y :z)>> :b :c)
    (:a <<(:x :y :z)>> :c)
    (:a :b <<(:x :y :z)>>)
  }
  BIND(TRIPLE(?subject, ?predicate, ?object) AS ?triple)
}"#,
    );
    assert_eq!(r.len(), 4);
    // 行 1：s/p/o 全 IRI → 构造成功
    let r1 = r
        .iter()
        .find(|row| matches!(row.get("subject"), Some(Term::NamedNode(n)) if n.0 == "http://e/a"))
        .unwrap();
    assert!(is_triple(r1.get("triple")), "全 IRI 三员须构造出 triple");
    // 行 2/3：s 或 p 为 triple → triple 不绑定
    for row in &r[1..3] {
        assert!(
            row.get("triple").is_none(),
            "s/p 位 triple → TRIPLE() 错误不绑定: {row:?}"
        );
    }
    // 行 4：o 位 triple → 构造成功且嵌套
    let r4 = &r[3];
    match r4.get("triple") {
        Some(Term::Triple(tt)) => assert!(matches!(tt.o().clone(), Term::Triple(_))),
        t => panic!("o 位 triple 须构造出嵌套 triple: {t:?}"),
    }
    // VALUES tt 内 `a` 关键字成员（rdf:type——triple-on-triple-terms 成员形态锚）
    let r2 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?s WHERE { VALUES ?s { <<(:x a :z)>> } }",
    );
    assert_eq!(r2.len(), 1);
    match r2[0].get("s") {
        Some(Term::Triple(tt)) => assert_eq!(
            tt.p.0, "http://www.w3.org/1999/02/22-rdf-syntax-ns#type",
            "`a` 成员须展开为 rdf:type"
        ),
        t => panic!("VALUES `a` 成员 tt 须绑定: {t:?}"),
    }
}

#[test]
fn spq140_values_tt_ground_tighten() {
    // fail-closed 收紧：数据位 tt 变量员拒（DataBlockValue tt = ground 文法）
    assert!(
        parse_query("PREFIX : <http://e/>\nSELECT * { VALUES ?t { <<( :a :b ?x )>> } }").is_err()
    );
    // VALUES 位 reified 拒（DataBlockValue 文法无 reified 形态）
    assert!(parse_query("PREFIX : <http://e/>\nSELECT * { VALUES ?t { <<:a :b :c>> } }").is_err());
}

// —— SPQ-141 SELECT * 不泄内部脱糖变量 ——

#[test]
fn spq141_select_star_no_internal_leak() {
    let ds = ds_with(
        "PREFIX : <http://e/>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n:r rdf:reifies <<(:a :b :c)>> .\n:r :q :z .\n",
    );
    // basic-4 形态：reified 主语语句 + SELECT *
    let r = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT * { <<:a ?p :c>> ?q :z . }",
    );
    assert_eq!(r.len(), 1);
    assert!(
        r[0].keys().all(|k| !k.starts_with("__")),
        "SELECT * 不得泄 `__` 内部变量: {:?}",
        r[0].keys().collect::<Vec<_>>()
    );
    assert!(r[0].contains_key("p") && r[0].contains_key("q"));
    // 项位 Reified 脱糖变量同样不泄（basic-2 形态）
    let r2 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT * { ?s :p2 <<:a :b :c>> . }",
    );
    assert!(r2.is_empty(), "无 :p2 数据须空（防误锚）");
    let ds2 = ds_with(
        "PREFIX : <http://e/>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n:w :p2 :r .\n:r rdf:reifies <<(:a :b :c)>> .\n",
    );
    let r3 = rows(
        &ds2,
        "PREFIX : <http://e/>\nSELECT * { ?s :p2 <<:a :b :c>> . }",
    );
    assert_eq!(r3.len(), 1);
    assert!(
        r3[0].keys().all(|k| !k.starts_with("__")),
        "项位脱糖变量同样不泄: {:?}",
        r3[0].keys().collect::<Vec<_>>()
    );
}

// —— SPQ-142 `=`/`!=` triple 值语义 + 显式 reifier 单约束 ——

#[test]
fn spq142_triple_value_eq() {
    // op-2 x1 形态：成员数值跨 datatype 值等（integer 123 ≡ decimal 123.0）
    let ds = ds_with(
        "PREFIX : <http://e/>\nPREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n:x :left <<(:a :b 123)>> .\n:x :right <<(:a :b 123.0)>> .\n",
    );
    let r = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER( !sameTerm(?l, ?r) ) FILTER(?l = ?r) }",
    );
    assert_eq!(r.len(), 1, "123 ≡ 123.0 成员值等（op-2 x1 锚）");
    // 嵌套递归（op-2 x3 形态：object 员为 triple，内层 123 ≡ 123.0）
    let ds2 = ds_with(
        "PREFIX : <http://e/>\n:x :left <<(:a :q <<(:a :b 123)>>)>> .\n:x :right <<(:a :q <<(:a :b 123.0e0)>>)>> .\n",
    );
    let r2 = rows(
        &ds2,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER(?l = ?r) }",
    );
    assert_eq!(r2.len(), 1, "嵌套成员值等递归（op-2 x3 锚——123 ≡ 123.0e0）");
    // 成员真异 → `=` false（既有锚保持：:o vs :o2）
    let ds3 =
        ds_with("PREFIX : <http://e/>\n:x :left <<(:s :p :o)>> .\n:x :right <<(:s :p :o2)>> .\n");
    let r3 = rows(
        &ds3,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER(?l = ?r) }",
    );
    assert!(r3.is_empty(), "成员 IRI 真异 → = false（SPQ-132 锚保持）");
    // `!=` 镜像：值等 → != false；值异 → != true
    let r4 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER(?l != ?r) }",
    );
    assert!(r4.is_empty(), "值等 → != false");
    let r5 = rows(
        &ds3,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER(?l != ?r) }",
    );
    assert_eq!(r5.len(), 1, "值异 → != true");
    // sameTerm 保持项等（datatype 敏感）：123 vs 123.0 → false
    let r6 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?x WHERE { ?x :left ?l . ?x :right ?r . FILTER(sameTerm(?l, ?r)) }",
    );
    assert!(r6.is_empty(), "sameTerm datatype 敏感保持项等");
}

#[test]
fn spq142_explicit_reifier_single_constraint() {
    // pattern-08 锚：`<< ?s ?p ?o ~ ?t >>` = 单约束 `?t reifies <<(?s ?p ?o)>>`——
    // 不附加 fresh 存在性约束（过产 5v1 修复锚）
    let ds = ds_with(
        "PREFIX : <http://e/>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n:reifier2 rdf:reifies <<(:s :p2 :o)>> .\n:reifier2 :p4 :z .\n_:bx rdf:reifies <<(:reifier2 :p4 :z)>> .\n_:bx :q :o .\n:other rdf:reifies <<(:s :p1 :o)>> .\n:other2 rdf:reifies <<(:s :p2 :o)>> .\n",
    );
    let r = rows(
        &ds,
        r#"PREFIX : <http://e/>
SELECT ?s ?p ?o ?t {
  ?t :p4 :z .
  << ?t  :p4 :z >> :q :o .
  << ?s ?p ?o ~ ?t >> .
}"#,
    );
    assert_eq!(r.len(), 1, "显式 reifier 单约束不过产（pattern-08 锚）");
    assert!(matches!(
        r[0].get("t"),
        Some(Term::NamedNode(n)) if n.0 == "http://e/reifier2"
    ));
    assert!(matches!(
        r[0].get("p"),
        Some(Term::NamedNode(n)) if n.0 == "http://e/p2"
    ));
    // 项位显式 reifier：项值 = 显式 reifier 本身（?r 可见绑定，非 fresh）
    let r2 = rows(
        &ds,
        "PREFIX : <http://e/>\nSELECT ?w WHERE { :s2 :p2 << :s :p2 :o ~ :reifier2 >> . BIND(4 AS ?w) }",
    );
    // 数据无 :s2 :p2 边——换正向锚：项位值绑为显式 reifier
    assert!(r2.is_empty());
    let ds3 = ds_with(
        "PREFIX : <http://e/>\nPREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n:w :p2 :reifier2 .\n:reifier2 rdf:reifies <<(:s :p2 :o)>> .\n",
    );
    let r3 = rows(
        &ds3,
        "PREFIX : <http://e/>\nSELECT * { :w :p2 << :s :p2 :o ~ :reifier2 >> . }",
    );
    assert_eq!(r3.len(), 1, "项位显式 reifier 值 = reifier 自身");
}

// —— SPQ-143 ORDER BY 规范序 ——

#[test]
fn spq143_order_by_kind_rank_and_members() {
    // order-1 形态：类秩 unbound < bnode < iri < literal < triple
    let ds = ds_with(
        "PREFIX : <http://e/>\n:item :p :x .\n:item :p <<( :s :p :o )>> .\n:item :p \"abc\" .\n:item :p _:b .\n",
    );
    let q = "PREFIX : <http://e/>\nSELECT ?v { ?s ?p ?v } ORDER BY ?v";
    let r = rows(&ds, q);
    assert_eq!(r.len(), 4);
    let rank = |t: &Term| match t {
        Term::BlankNode(_) => 0,
        Term::NamedNode(_) => 1,
        Term::Literal(_) => 2,
        Term::Triple(_) => 3,
    };
    let got: Vec<u8> = r.iter().map(|row| rank(row.get("v").unwrap())).collect();
    assert_eq!(
        got,
        vec![0, 1, 2, 3],
        "类秩 bnode<iri<literal<triple（order-1 锚）"
    );

    // order-2 形态：triple 内成员递归 s→p→o 值序
    let ds2 = ds_with(
        "PREFIX : <http://e/>\n:s-01 :p <<(:s :p 123)>> .\n:s-02 :p <<(:s :p -456)>> .\n:s-03 :p _:bn .\n:s-04 :p <<(:s2 :p 900)>> .\n:s-05 :p <<(:s1 :p 999)>> .\n:s-06 :p <<(:s1 :a 999)>> .\n:s-07 :p \"string\" .\n:s-08 :p <<(:s :p <<(:x :y :z)>>)>> .\n:s-09 :p <http://host/entity> .\n",
    );
    let r2 = rows(&ds2, q);
    assert_eq!(r2.len(), 9);
    // 逐项锚：位置 0=bnode、1=iri、2=literal、3..8=triples 成员序
    // （order-2 期望序：bn → entity → string → (s,p,-456) → (s,p,123) →
    // (s,p,(x,y,z)) → (s1,a,999) → (s1,p,999) → (s2,p,900)）
    assert!(matches!(r2[0].get("v"), Some(Term::BlankNode(_))));
    assert!(matches!(r2[1].get("v"), Some(Term::NamedNode(_))));
    assert!(matches!(r2[2].get("v"), Some(Term::Literal(_))));
    let triple_at = |i: usize| match r2[i].get("v") {
        Some(Term::Triple(tt)) => tt.clone(),
        t => panic!("位置 {i} 须 triple: {t:?}"),
    };
    let t3 = triple_at(3);
    assert!(
        matches!(t3.o().clone(), Term::Literal(l) if l.lexical == "-456"),
        "数值值序 -456<123"
    );
    let t4 = triple_at(4);
    assert!(matches!(t4.o().clone(), Term::Literal(l) if l.lexical == "123"));
    let t5 = triple_at(5);
    assert!(
        matches!(t5.o().clone(), Term::Triple(_)),
        "literal 员 < triple 员（类秩递归）"
    );
    let t6 = triple_at(6);
    assert_eq!(t6.p.0, "http://e/a", "s1 同主语 :a<:p（IRI 字符串序）");
    let t7 = triple_at(7);
    assert_eq!(t7.p.0, "http://e/p");
    let t8 = triple_at(8);
    assert!(
        matches!(t8.s().clone(), Term::NamedNode(n) if n.0 == "http://e/s2"),
        "s1<s2 主语序"
    );
}

// —— SPQ-144 模板位 annotation（ADR-Q1b-6②——construct-4 / update-2 / annotation-reifier-08 锚） ——

fn construct_quads(ds: &MemoryDataset, q: &str) -> Vec<rena_rdf::term::Quad> {
    let q = parse_query(q).unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(ds, &alg).unwrap() {
        QueryResult::Construct(qs) => qs,
        _ => panic!("须 CONSTRUCT"),
    }
}

fn reifies_subject(q: &rena_rdf::term::Quad) -> &Term {
    assert!(q.p.0.ends_with("reifies"), "须 reifies quad: {q:?}");
    &q.s
}

#[test]
fn spq144_construct_template_annotation_fresh_reifier() {
    // construct-4 形态：模板 `:a :b ?c {| :source :ABC |}` = 语句 + 每解 fresh
    // reifier（解析期 bnode 占位、eval 行级重命名）+ reifies 约束 + 注解内容
    let ds = ds_with("PREFIX : <http://e/>\n:a :b :c .\n");
    let quads = construct_quads(
        &ds,
        "PREFIX : <http://e/>\nCONSTRUCT { :a :b ?c {| :source :ABC |} } WHERE { :a :b ?c }",
    );
    assert_eq!(quads.len(), 3, "语句+reifies+注解 3 quad: {quads:?}");
    let rf = quads
        .iter()
        .find(|q| q.p.0.ends_with("reifies"))
        .expect("须含 reifies quad");
    assert!(
        matches!(&rf.o, Term::Triple(_)),
        "reifies 宾语须 triple term"
    );
    let src = quads
        .iter()
        .find(|q| q.p.0 == "http://e/source")
        .expect("须含 :source 注解 quad");
    assert_eq!(
        &src.s,
        reifies_subject(rf),
        "注解与 reifies 同 reifier（单块单 reifier）"
    );
    assert!(
        matches!(&rf.s, Term::BlankNode(_)),
        "隐式 reifier 须 fresh bnode"
    );
}

#[test]
fn spq144b_multi_pair_block_shares_one_reifier() {
    // 多谓宾对 block `{| :s1 :o1; :s2 :o2 |}`：同块全部内容三元组共享同一 fresh
    // reifier（数据面 turtle `{| |}` 单 bnode 语义同构——逐对独立 fresh 是过产）
    let ds = ds_with("PREFIX : <http://e/>\n:a :b :c .\n");
    let quads = construct_quads(
        &ds,
        "PREFIX : <http://e/>\nCONSTRUCT { :a :b ?c {| :s1 :o1; :s2 :o2 |} } WHERE { :a :b ?c }",
    );
    assert_eq!(quads.len(), 4, "语句+reifies+双内容 4 quad: {quads:?}");
    let rf = quads.iter().find(|q| q.p.0.ends_with("reifies")).unwrap();
    for p in ["http://e/s1", "http://e/s2"] {
        let c = quads.iter().find(|q| q.p.0 == p).expect("内容 quad 须在");
        assert_eq!(&c.s, reifies_subject(rf), "{p} 内容三元组须共享同 reifier");
    }
}

#[test]
fn spq144c_template_explicit_reifier_trail() {
    // annotation-reifier-08 形态：模板位 `~ :iri` 显式 reifier + 挂块——
    // reifies 约束与块内容直挂具名 reifier（不产 fresh）
    let ds = ds_with("PREFIX : <http://e/>\n:a :b :c .\n");
    let quads = construct_quads(
        &ds,
        "PREFIX : <http://e/>\nCONSTRUCT { :a :b ?c ~ :iri {| :source :ABC |} } WHERE { :a :b ?c }",
    );
    assert_eq!(quads.len(), 3, "语句+显式 reifies+注解 3 quad: {quads:?}");
    let rf = quads.iter().find(|q| q.p.0.ends_with("reifies")).unwrap();
    assert!(
        matches!(&rf.s, Term::NamedNode(n) if n.0 == "http://e/iri"),
        "显式 reifier 直挂"
    );
    let src = quads.iter().find(|q| q.p.0 == "http://e/source").unwrap();
    assert!(matches!(&src.s, Term::NamedNode(n) if n.0 == "http://e/iri"));
}

#[test]
fn spq144d_update_insert_template_annotation_per_row_fresh() {
    // update-2 形态：INSERT 模板 annotation 每行 fresh reifier（双行双 reifier——
    // 同行共享/跨行区分，冲突并器是一 reifier 挂双 reifies 的错形）
    let ds = MemoryDataset::new(0);
    let upd = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nINSERT { ?s :p ?o {| :source ?g |} } WHERE { GRAPH ?g { ?s :p ?o } }",
    )
    .unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        for (g, s, o) in [
            ("http://e/g1", "http://e/s1", "http://e/o1"),
            ("http://e/g2", "http://e/s2", "http://e/o2"),
        ] {
            tx.insert(&rena_rdf::term::Quad {
                g: Some(rena_rdf::term::NamedNode::new(g)),
                s: rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(s)),
                p: rena_rdf::term::NamedNode::new("http://e/p"),
                o: rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(o)),
            })
            .unwrap();
        }
        tx.commit().unwrap();
    }
    rena_sparql::update::execute_update(&ds, &upd).unwrap();
    let g = ds.default_graph().unwrap();
    let out: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(out.len(), 6, "双语句+双 reifies+双注解 6 quad: {out:?}");
    let rf_subjects: Vec<_> = out
        .iter()
        .filter(|q| q.p.0.ends_with("reifies"))
        .map(|q| q.s.clone())
        .collect();
    assert_eq!(rf_subjects.len(), 2);
    assert_ne!(rf_subjects[0], rf_subjects[1], "跨行 reifier 须各自 fresh");
    for (g_iri, _) in [("http://e/g1", 0), ("http://e/g2", 1)] {
        let src = out
            .iter()
            .find(|q| {
                q.p.0 == "http://e/source" && matches!(&q.o, Term::NamedNode(n) if n.0 == g_iri)
            })
            .unwrap_or_else(|| panic!("{g_iri} 注解须在"));
        assert!(
            rf_subjects.iter().any(|r| r == &src.s),
            "{g_iri} 注解 reifier 须与同行 reifies 共享"
        );
    }
}

#[test]
fn spq144e_template_reified_subject_annotation_fail_closed() {
    // Reified 主语语句带模板 annotation：eval 每解独立 fresh 无法共享 reifier
    // 身份 → 解析期诚实拒绝（套件无用例——优于半吊子展开，ADR-Q1b-6 注记）
    let r = parse_query(
        "PREFIX : <http://e/>\nCONSTRUCT { <<:a :b :c>> :p2 ?o {| :q :z |} } WHERE { ?s :p ?o }",
    );
    assert!(r.is_err(), "Reified 主语 + 模板 annotation 须拒: {r:?}");
}

// —— SPQ-145 DATA 位 annotation + CONSTRUCT WHERE 简写 fresh 化（ADR-Q1b-6①，update-3 / construct-5 锚） ——

#[test]
fn spq145_insert_data_annotation_ground_fresh_bnode() {
    // update-3 形态：INSERT DATA `:s :p :o {| :source :faraway |}` → 语句 +
    // ground fresh bnode reifier 双 quad；续 DELETE DATA 删语句后注解双 quad 存
    let ds = MemoryDataset::new(0);
    let upd = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nINSERT DATA { :s :p :o {| :source :faraway |} } ; DELETE DATA { :s :p :o }",
    )
    .unwrap();
    rena_sparql::update::execute_update(&ds, &upd).unwrap();
    let g = ds.default_graph().unwrap();
    let out: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(out.len(), 2, "语句被删余注解双 quad: {out:?}");
    let rf = out
        .iter()
        .find(|q| q.p.0.ends_with("reifies"))
        .expect("reifies 存");
    let src = out
        .iter()
        .find(|q| q.p.0 == "http://e/source")
        .expect("注解存");
    assert!(
        matches!(&rf.s, Term::BlankNode(_)),
        "DATA 位隐式 reifier = ground fresh bnode"
    );
    assert_eq!(&src.s, &rf.s, "同块共享同 bnode reifier");
    assert!(matches!(&rf.o, Term::Triple(_)));
}

#[test]
fn spq145b_delete_data_annotation_reject_kept() {
    // DELETE DATA 侧 annotation 拒收保持（bnode 拒收既有口径延伸，ADR-Q1b-6①）
    let r = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nDELETE DATA { :s :p :o {| :source :x |} }",
    );
    assert!(r.is_err(), "DELETE DATA annotation 须拒: {r:?}");
    // DATA 位 `~ ?v` 变量 reifier 亦拒（ground 校验天然兜底）
    let r2 = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nINSERT DATA { :s :p :o ~ ?r {| :source :x |} }",
    );
    assert!(r2.is_err(), "DATA 位变量 reifier 须拒: {r2:?}");
}

// 覆盖:测试设计§2.2 SPQ-145 补面：SPARQL 1.2 INSERT DATA ground 域 `<< :a :b :c >>`
// 展开为 `rdf:reifies` + ground triple term，共享 fresh reifier blank node；
// 含未绑定变量 `<< ?x :b :c >>` 时仍静态拒绝（QueryError::Unsupported，零残留）。
#[test]
fn spq145d_ground_reified_insert_data_unsupported_variant() {
    let ds = MemoryDataset::new(0);
    let upd = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nINSERT DATA { << :a :b :c >> :r \"m\" . }",
    )
    .unwrap();
    rena_sparql::update::execute_update(&ds, &upd).unwrap();
    let g = ds.default_graph().unwrap();
    let out: Vec<_> = g.quads(None, None, None).collect();
    assert_eq!(
        out.len(),
        2,
        "ground reified INSERT DATA 应展开为 2 quad: {out:?}"
    );
    let rf = out
        .iter()
        .find(|q| q.p.0 == "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies")
        .expect("reifies quad 应存在");
    let r_stmt = out
        .iter()
        .find(|q| q.p.0 == "http://e/r")
        .expect(":r 语句 quad 应存在");
    assert_eq!(rf.s, r_stmt.s, "reifies 与内容三元组须共享同一 reifier");
    assert!(matches!(rf.s, rena_rdf::term::Term::BlankNode(_)));
    assert!(matches!(rf.o, rena_rdf::term::Term::Triple(_)));

    // 含未绑定变量的 non-ground reified INSERT DATA 继续静态 Unsupported 拒绝且零残留
    let ds2 = MemoryDataset::new(0);
    let upd2 = rena_sparql::parser::parse_update(
        "PREFIX : <http://e/>\nINSERT DATA { << ?x :b :c >> :r \"m\" . }",
    )
    .unwrap();
    let err = rena_sparql::update::execute_update(&ds2, &upd2).unwrap_err();
    assert!(
        matches!(err, rena_sparql::error::QueryError::Unsupported(_)),
        "non-ground reified DATA 拒绝须 Unsupported 变体（HTTP 400 族）: {err:?}"
    );
    let g2 = ds2.default_graph().unwrap();
    assert_eq!(g2.quads(None, None, None).count(), 0, "fail-closed 零残留");
}

#[test]
fn spq145c_construct_where_annotation_content_freshened() {
    // construct-5 形态：CONSTRUCT WHERE 简写下隐式 annotation——reifies 约束
    // 三元组原样提升（数据 reifier 带入输出），**内容三元组** fresh 化（新 reifier
    // + 补 reifies）——「为每条匹配断言生成新 reifier」的构造语义
    let ds = ds_with("PREFIX : <http://e/>\n:a :b :c .\n<< :a :b :c >> :q :z .\n");
    let quads = construct_quads(
        &ds,
        "PREFIX : <http://e/>\nCONSTRUCT WHERE { :a :b ?c {| ?q ?z |} }",
    );
    assert_eq!(
        quads.len(),
        4,
        "语句+约束 reifies+fresh reifies+fresh 内容 4 quad: {quads:?}"
    );
    let rfs: Vec<_> = quads
        .iter()
        .filter(|q| q.p.0.ends_with("reifies"))
        .collect();
    assert_eq!(rfs.len(), 2, "双 reifier 各一 reifies: {quads:?}");
    assert_ne!(rfs[0].s, rfs[1].s);
    let content = quads
        .iter()
        .find(|q| q.p.0 == "http://e/q")
        .expect("fresh 内容 quad 须在");
    let carried = rfs
        .iter()
        .find(|q| q.s != content.s)
        .expect("约束 reifies 与内容异 reifier");
    // 带入的数据 reifier 在输出中仅挂 reifies；fresh reifier 挂 reifies+内容
    assert!(
        quads
            .iter()
            .all(|q| q.s != carried.s || q.p.0.ends_with("reifies")),
        "数据 reifier 带入输出仅约束 quad"
    );
    assert!(
        rfs.iter().any(|q| q.s == content.s),
        "内容 quad 须与一条 reifies 同 fresh reifier"
    );
}
// —— SPQ-146 tt/reified 谓语位 bnode 拒（bnode-predicate-anonreifier/reifier/tripleterm 负例锚） ——

#[test]
fn spq146_bnode_predicate_rejected() {
    // anon `[]` 经 anon_as_var 脱糖为 fresh var 逃逸事后位约束——谓语位词法窄解析拒收
    for q in [
        "SELECT * WHERE { <<?s [] ?o>> ?p2 ?o2 . }",
        "SELECT * WHERE { <<?s [] ?o ~ :iri>> ?p2 ?o2 . }",
        "SELECT * WHERE { <<(?s [] ?o)>> ?p2 ?o2 . }",
        "SELECT * WHERE { <<?s _:b1 ?o>> ?p2 ?o2 . }",
        "SELECT * WHERE { <<( ?s \"lit\" ?o )>> }",
    ] {
        assert!(parse_query(q).is_err(), "谓语位 bnode/字面量须拒: {q}");
    }
    // 合法面对照：iri / 前缀名 / var / `a` 关键字谓语收
    for q in [
        "PREFIX : <http://e/>\nSELECT * WHERE { <<?s :p ?o>> ?p2 ?o2 . }",
        "PREFIX : <http://e/>\nSELECT * WHERE { <<?s ?p ?o>> ?p2 ?o2 . }",
        "PREFIX : <http://e/>\nSELECT * WHERE { <<(:x a :z)>> ?p2 ?o2 . }",
        "PREFIX : <http://e/>\nSELECT * WHERE { <<?s <http://e/p> ?o>> ?p2 ?o2 . }",
    ] {
        assert!(parse_query(q).is_ok(), "谓语位 iri/var/a 须收: {q}");
    }
}

#[test]
fn spq146b_internal_bnode_label_namespace_closed() {
    // T6 深审闭环：用户文本 `_:__*` bnode 标签拒（`__rena_cw_` 模板占位键控
    // 通道撞面——M-1 变量面 `__` 保留命名空间的 bnode 面延伸）
    for q in [
        "SELECT * WHERE { ?s ?p _:__x . }",
        "PREFIX : <http://e/>\nCONSTRUCT { :a :b ?c {| :source _:__rena_cw_x |} } WHERE { :a :b ?c }",
    ] {
        assert!(parse_query(q).is_err(), "_:__* 标签须拒: {q}");
    }
    let r = rena_sparql::parser::parse_update("INSERT DATA { <http://e/s> <http://e/p> _:__x }");
    assert!(r.is_err(), "DATA 位 _:__* 标签须拒: {r:?}");
    // 合法面对照：普通 bnode 标签收
    assert!(parse_query("SELECT * WHERE { ?s ?p _:b1 . }").is_ok());
}

#[test]
fn spq147_w3c_blank_node_label_allows_hyphen_and_inner_dot() {
    for valid in [
        "INSERT DATA { <urn:s> <urn:p> _:b1-gen1 . }",
        "INSERT DATA { <urn:s> <urn:p> _:bupd_0_0_0_b1-gen1 . }",
        "INSERT DATA { <urn:s> <urn:p> _:a.b-c. }",
        "INSERT DATA { <urn:s> <urn:p> _:0-9.a . }",
        "SELECT * WHERE { ?s ?p _:b1-gen1. }",
    ] {
        assert!(
            parse_query(valid).is_ok() || rena_sparql::parser::parse_update(valid).is_ok(),
            "W3C BLANK_NODE_LABEL 须接收含 '-' 与非末尾 '.' 的标签: {valid}"
        );
    }
    for invalid in [
        "SELECT * WHERE { ?s ?p _:-bad . }",
        "SELECT * WHERE { ?s ?p _:.bad . }",
        "INSERT DATA { <urn:s> <urn:p> _:__upd_0_0_0 . }",
    ] {
        assert!(
            parse_query(invalid).is_err() && rena_sparql::parser::parse_update(invalid).is_err(),
            "非法 BLANK_NODE_LABEL 须继续拒绝: {invalid}"
        );
    }
}
