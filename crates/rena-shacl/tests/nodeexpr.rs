//! SHACL 1.2 node expressions 求值器（批 R T3，ADR-R2 / v2-B 主体）：shnex 25 函数族
//! 逐族语义锚（红绿先行）。套件锚 = tests/conformance/w3c-shacl12/tests/node-expr/shnex/。

mod common;

use common::parse_quads_star;
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_shacl::nodeexpr::{eval_node_expr, Scope};
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const EX: &str = "http://ex.org/";
const PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix shnex: <http://www.w3.org/ns/shacl-node-expr#> .\n@prefix sparql: <http://www.w3.org/ns/sparql#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n";

fn nn(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}
fn lit_int(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}
fn lit_dec(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#decimal")),
        lang: None,
        dir: None,
    })
}
fn lit_bool(b: bool) -> Term {
    Term::Literal(Literal {
        lexical: if b { "true".into() } else { "false".into() },
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    })
}
fn lit_str(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}
/// lang+dir 字面量（RDF 1.2 dir 族锚——langdir/strlangdir 期望面）
fn lit_lang_dir(s: &str, lang: &str, dir: rena_rdf::term::BaseDir) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: Some(lang.into()),
        dir: Some(dir),
    })
}

/// 求值夹具：ttl 内含 `:E :expr <表达式>` + 数据三元组（数据图=形状图=同图，
/// 套件 EvalNodeExpr 条目同构）；Ok=求值节点列表，Err=fail-closed 面
fn run_expr_outcome(
    ttl: &str,
    focus: Option<Term>,
    vars: &[(&str, Term)],
) -> Result<Vec<Term>, rena_shacl::error::ShaclError> {
    let full = format!("@prefix : <{EX}> .\n{PRE}\n{ttl}");
    let quads = parse_quads_star(&full);
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &quads {
            tx.insert(q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&quads).expect("shapes 解析");
    let g = ds.default_graph().expect("default_graph");
    let expr = quads
        .iter()
        .find(|q| q.s == nn("E") && q.p.0 == format!("{EX}expr"))
        .map(|q| q.o.clone())
        .expect(":E :expr 表达式项");
    let scope = Scope {
        focus,
        vars: vars
            .iter()
            .map(|(k, v)| (k.to_string(), vec![v.clone()]))
            .collect(),
    };
    eval_node_expr(&expr, &g, &sg, &quads, &scope, None)
}

fn run_expr(ttl: &str, focus: Option<Term>, vars: &[(&str, Term)]) -> Vec<Term> {
    run_expr_outcome(ttl, focus, vars).expect("表达式求值")
}

/// SPARQL 委托桥变体（批 R T4 shnex-sparql 面；ShaclSparqlBridge = dev-dep
/// rena-sparql 承载，生产同构——common 夹具批 N 通路复用）
fn run_expr_outcome_sparql(
    ttl: &str,
    focus: Option<Term>,
    vars: &[(&str, Term)],
) -> Result<Vec<Term>, rena_shacl::error::ShaclError> {
    let full = format!("@prefix : <{EX}> .\n{PRE}\n{ttl}");
    let quads = parse_quads_star(&full);
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &quads {
            tx.insert(q).expect("insert");
        }
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(&quads).expect("shapes 解析");
    let g = ds.default_graph().expect("default_graph");
    let expr = quads
        .iter()
        .find(|q| q.s == nn("E") && q.p.0 == format!("{EX}expr"))
        .map(|q| q.o.clone())
        .expect(":E :expr 表达式项");
    let scope = Scope {
        focus,
        vars: vars
            .iter()
            .map(|(k, v)| (k.to_string(), vec![v.clone()]))
            .collect(),
    };
    eval_node_expr(
        &expr,
        &g,
        &sg,
        &quads,
        &scope,
        Some(&common::ShaclSparqlBridge),
    )
}

fn run_expr_sparql(ttl: &str, focus: Option<Term>, vars: &[(&str, Term)]) -> Vec<Term> {
    run_expr_outcome_sparql(ttl, focus, vars).expect("sparql: 表达式求值")
}

// 覆盖:测试设计§2.3 SHC-081（constant 三形：IRI/字面量/triple term 直返——
// constant-iri/literal/tt 锚）
#[test]
fn shc081_constant_three_forms() {
    let r = run_expr(":E :expr :Something .", None, &[]);
    assert_eq!(r, vec![nn("Something")]);
    let r2 = run_expr(":E :expr 42 .", None, &[]);
    assert_eq!(r2, vec![lit_int(42)]);
    let r3 = run_expr(":E :expr <<( :s :p :o )>> .", None, &[]);
    assert_eq!(
        r3,
        vec![Term::Triple(std::sync::Arc::new(
            rena_rdf::triple_term::TripleTerm::new(
                nn("s"),
                NamedNode::new(format!("{EX}p")),
                nn("o"),
            )
        ))]
    );
}

// 覆盖:测试设计§2.3 SHC-082（list 表达式：成员逐求值拼接 + 空表 () = rdf:nil 常量——
// list-empty/list-literals/concat-nested 锚）
#[test]
fn shc082_list_members_concat_and_empty_is_nil() {
    let r = run_expr(":E :expr ( 1 2 3 ) .", None, &[]);
    assert_eq!(r, vec![lit_int(1), lit_int(2), lit_int(3)]);
    // 空表 = 常量 rdf:nil（单元素），非空结果列表——list-empty 锚
    let r2 = run_expr(":E :expr () .", None, &[]);
    assert_eq!(
        r2,
        vec![Term::NamedNode(NamedNode::new(
            "http://www.w3.org/1999/02/22-rdf-syntax-ns#nil"
        ))]
    );
    // 成员本身是表达式（嵌套求值拼接）
    let r3 = run_expr(":E :expr ( [ shnex:count ( 1 2 ) ] 9 ) .", None, &[]);
    assert_eq!(r3, vec![lit_int(2), lit_int(9)]);
}

// 覆盖:测试设计§2.3 SHC-083（empty 表达式 [] = 无三元组 bnode → 空结果——empty 锚）
#[test]
fn shc083_empty_blank_node_yields_empty() {
    let r = run_expr(":E :expr [] .", None, &[]);
    assert!(r.is_empty());
}

// 覆盖:测试设计§2.3 SHC-084（var 三面：focusNode/作用域绑定/未绑定→空——
// var-focusNode/bound/unbound 锚）
#[test]
fn shc084_var_scope_reads() {
    let r = run_expr(
        ":E :expr [ shnex:var \"focusNode\" ] .",
        Some(nn("Aldi")),
        &[],
    );
    assert_eq!(r, vec![nn("Aldi")]);
    let r2 = run_expr(
        ":E :expr [ shnex:var \"bound\" ] .",
        None,
        &[("bound", lit_dec("4.2"))],
    );
    assert_eq!(r2, vec![lit_dec("4.2")]);
    let r3 = run_expr(":E :expr [ shnex:var \"unbound\" ] .", None, &[]);
    assert!(r3.is_empty());
    // focusNode 未绑定 → 空
    let r4 = run_expr(":E :expr [ shnex:var \"focusNode\" ] .", None, &[]);
    assert!(r4.is_empty());
}

// 覆盖:测试设计§2.3 SHC-085（exists：非空→true/空→false——exists-constant/empty 锚）
#[test]
fn shc085_exists_boolean() {
    let r = run_expr(":E :expr [ shnex:exists :SomeNode ] .", None, &[]);
    assert_eq!(r, vec![lit_bool(true)]);
    let r2 = run_expr(":E :expr [ shnex:exists [] ] .", None, &[]);
    assert_eq!(r2, vec![lit_bool(false)]);
}

// 覆盖:测试设计§2.3 SHC-086（count：空→0/三员→3——count-empty/list-3 锚）
#[test]
fn shc086_count_lengths() {
    let r = run_expr(":E :expr [ shnex:count [] ] .", None, &[]);
    assert_eq!(r, vec![lit_int(0)]);
    let r2 = run_expr(":E :expr [ shnex:count ( 4 3 3 ) ] .", None, &[]);
    assert_eq!(r2, vec![lit_int(3)]);
}

// 覆盖:测试设计§2.3 SHC-087（sum：空→xsd:integer 0；整数族精确；integer+decimal 混合
// → decimal 词法保尾零位——sum-empty/list-3-integers/list-3-mixed 锚）
#[test]
fn shc087_sum_numeric_tower() {
    let r = run_expr(":E :expr [ shnex:sum [] ] .", None, &[]);
    assert_eq!(r, vec![lit_int(0)]);
    let r2 = run_expr(":E :expr [ shnex:sum ( 4 5 3 ) ] .", None, &[]);
    assert_eq!(r2, vec![lit_int(12)]);
    // 混合 integer/decimal → decimal，词法 12.1（非 12.10/12）
    let r3 = run_expr(":E :expr [ shnex:sum ( 4 5.1 3 ) ] .", None, &[]);
    assert_eq!(r3, vec![lit_dec("12.1")]);
    // decimal 尾零位保持：4.2+37.8=42.0（sum-totalRevenue 数值面锚）
    let r4 = run_expr(":E :expr [ shnex:sum ( 4.2 37.8 ) ] .", None, &[]);
    assert_eq!(r4, vec![lit_dec("42.0")]);
}

// 覆盖:测试设计§2.3 SHC-088（max/min：空→() + integer 极值 + 混合数值族值比较——
// max/min 四锚 + orderBy-height 同面）
#[test]
fn shc088_max_min() {
    assert!(run_expr(":E :expr [ shnex:max [] ] .", None, &[]).is_empty());
    assert!(run_expr(":E :expr [ shnex:min [] ] .", None, &[]).is_empty());
    assert_eq!(
        run_expr(":E :expr [ shnex:max ( 4 5 3 ) ] .", None, &[]),
        vec![lit_int(5)]
    );
    assert_eq!(
        run_expr(":E :expr [ shnex:min ( 4 5 3 ) ] .", None, &[]),
        vec![lit_int(3)]
    );
    // 混合数值族（decimal/integer）值比较
    assert_eq!(
        run_expr(":E :expr [ shnex:max ( 180.0 169 ) ] .", None, &[]),
        vec![lit_dec("180.0")]
    );
}

// 覆盖:测试设计§2.3 SHC-089（distinct：term 等值去重保首现序——"04"^^xsd:integer ≠ 4
// 词法不同即不同 term，distinct-list/termEquality 锚）
#[test]
fn shc089_distinct_term_equality() {
    let r = run_expr(":E :expr [ shnex:distinct ( 4 2 4 ) ] .", None, &[]);
    assert_eq!(r, vec![lit_int(4), lit_int(2)]);
    // term 等值非值等值："04"^^xsd:integer 与 4 值等词法异 → 保留
    let r2 = run_expr(
        ":E :expr [ shnex:distinct ( 4 2 \"04\"^^xsd:integer ) ] .",
        None,
        &[],
    );
    assert_eq!(r2.len(), 3);
}

// 覆盖:测试设计§2.3 SHC-090（concat：参数列表各员逐求值拼接不去重——
// concat-two-lists/three-constants 锚）
#[test]
fn shc090_concat() {
    let r = run_expr(
        ":E :expr [ shnex:concat ( ( 5 4 3 ) ( 2 1 ) ) ] .",
        None,
        &[],
    );
    assert_eq!(
        r,
        vec![lit_int(5), lit_int(4), lit_int(3), lit_int(2), lit_int(1)]
    );
    // 不去重（4 3 2 3 保留重复）
    let r2 = run_expr(":E :expr [ shnex:concat ( 4 3 2 3 ) ] .", None, &[]);
    assert_eq!(r2, vec![lit_int(4), lit_int(3), lit_int(2), lit_int(3)]);
}

// 覆盖:测试设计§2.3 SHC-091（intersection：n 元交集 + 去重——three-lists 注释
// 「duplicates are removed」锚）
#[test]
fn shc091_intersection() {
    let r = run_expr(
        ":E :expr [ shnex:intersection ( ( 4 3 2 2 1 ) ( 3 2 2 ) ( 2 2 1 ) ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(2)]);
    assert!(run_expr(":E :expr [ shnex:intersection ( [] [] ) ] .", None, &[]).is_empty());
}

// 覆盖:测试设计§2.3 SHC-092（remove：term 等值差集——"01"^^xsd:integer 不移除 1，
// remove-list-from-list/nested 锚）
#[test]
fn shc092_remove_term_equality() {
    let r = run_expr(
        ":E :expr [ shnex:remove ( 3 2 \"01\"^^xsd:integer ) ; shnex:nodes ( 1 2 3 4 ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(1), lit_int(4)]);
    // 嵌套表达式两侧
    let r2 = run_expr(
        ":E :expr [ shnex:remove [ shnex:exists 42 ] ; shnex:nodes [ shnex:concat ( 4 true 2 ) ] ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_int(4), lit_int(2)]);
}

// 覆盖:测试设计§2.3 SHC-093（if：then/else/假无 else→()——if 四锚）
#[test]
fn shc093_if_then_else() {
    let r = run_expr(":E :expr [ shnex:if true ; shnex:then 42 ] .", None, &[]);
    assert_eq!(r, vec![lit_int(42)]);
    let r2 = run_expr(
        ":E :expr [ shnex:if false ; shnex:then \"yes\" ; shnex:else \"no\" ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_str("no")]);
    let r3 = run_expr(
        ":E :expr [ shnex:if false ; shnex:then \"yes\" ] .",
        None,
        &[],
    );
    assert!(r3.is_empty());
    // 条件为表达式（exists 产布尔字面量）
    let r4 = run_expr(
        ":E :expr [ shnex:if [ shnex:exists 42 ] ; shnex:then 1 ; shnex:else 2 ] .",
        None,
        &[],
    );
    assert_eq!(r4, vec![lit_int(1)]);
}

// 覆盖:测试设计§2.3 SHC-094（filterShape：逐节点 conforms 过滤保序——
// filterShape-integers/unconstrained 锚）
#[test]
fn shc094_filter_shape() {
    let ttl = ":E :expr [ shnex:filterShape :IntegerShape ; shnex:nodes ( 3 2.2 1 ) ] .\n:IntegerShape a sh:NodeShape ; sh:datatype xsd:integer .";
    let r = run_expr(ttl, None, &[]);
    assert_eq!(r, vec![lit_int(3), lit_int(1)]);
    // 零约束形状不过滤
    let ttl2 = ":E :expr [ shnex:filterShape :EmptyShape ; shnex:nodes ( 3 2 1 ) ] .\n:EmptyShape a sh:NodeShape .";
    let r2 = run_expr(ttl2, None, &[]);
    assert_eq!(r2, vec![lit_int(3), lit_int(2), lit_int(1)]);
}

// 覆盖:测试设计§2.3 SHC-095（matchAll：空输入→true + 内联 bnode shape——
// matchAll-empty/minInclusive-3-false/true 锚）
#[test]
fn shc095_match_all() {
    let r = run_expr(
        ":E :expr [ shnex:matchAll [] ; shnex:nodes [] ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_bool(true)]);
    let r2 = run_expr(
        ":E :expr [ shnex:matchAll [ sh:minInclusive 3 ] ; shnex:nodes ( 4 3 1 5 ) ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_bool(false)]);
    let r3 = run_expr(
        ":E :expr [ shnex:matchAll [ sh:minInclusive 3 ] ; shnex:nodes ( 4 3 5 ) ] .",
        None,
        &[],
    );
    assert_eq!(r3, vec![lit_bool(true)]);
}

// 覆盖:测试设计§2.3 SHC-096（conformsToShape：二元列表参数；节点参数空→()——
// conformsToShape 三锚含 T1 复钉上游修正）
#[test]
fn shc096_conforms_to_shape() {
    let base = ":Shape a sh:NodeShape ; sh:property [ sh:path rdfs:label ; sh:minCount 1 ] .\n:Invalid :p 1 .\n:Valid rdfs:label \"x\" .\n";
    let r = run_expr(
        &format!("{base}:E :expr [ shnex:conformsToShape ( :Invalid :Shape ) ] ."),
        None,
        &[],
    );
    assert_eq!(r, vec![lit_bool(false)]);
    let r2 = run_expr(
        &format!("{base}:E :expr [ shnex:conformsToShape ( :Valid :Shape ) ] ."),
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_bool(true)]);
    // 节点参数表达式求值空 → 整体空结果（复钉 upstream 修正锚）
    let r3 = run_expr(
        &format!("{base}:E :expr [ shnex:conformsToShape ( [ shnex:var \"unbound\" ] :Shape ) ] ."),
        None,
        &[],
    );
    assert!(r3.is_empty());
}

// 覆盖:测试设计§2.3 SHC-097（findFirst：首个 conform；空输入→()——findFirst 两锚）
#[test]
fn shc097_find_first() {
    assert!(run_expr(
        ":E :expr [ shnex:findFirst [] ; shnex:nodes [] ] .",
        None,
        &[]
    )
    .is_empty());
    let r = run_expr(
        ":E :expr [ shnex:findFirst [ sh:minInclusive 3 ] ; shnex:nodes ( 2 1 4 3 5 ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(4)]);
}

// 覆盖:测试设计§2.3 SHC-098（flatMap：逐元素 focus 覆写求内层拼接，保重复——
// flatMap-list/allSkills 锚）
#[test]
fn shc098_flat_map() {
    let r = run_expr(
        ":E :expr [ shnex:nodes ( 1 2 3 ) ; shnex:flatMap [ shnex:var \"focusNode\" ] ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(1), lit_int(2), lit_int(3)]);
    // 保重复（allSkills 语义面：4 元素含重复 Python 不去重）
    let ttl = ":E :expr [ shnex:nodes [ shnex:pathValues :employee ; shnex:focusNode :C ] ; shnex:flatMap [ shnex:pathValues :skill ] ] .\n:C :employee :E1 ; :employee :E2 .\n:E1 :skill \"Java\" ; :skill \"Python\" .\n:E2 :skill \"Python\" ; :skill \"Go\" .";
    let r2 = run_expr(ttl, None, &[]);
    assert_eq!(r2.len(), 4, "逐 employee 拼接保重复: {r2:?}");
}

// 覆盖:测试设计§2.3 SHC-099（instancesOf：rdfs:subClassOf 闭包实例枚举——
// instancesOf-base/sub-class 锚）
#[test]
fn shc099_instances_of() {
    let ttl = ":E :expr [ shnex:instancesOf :Organization ] .\n:Company rdfs:subClassOf :Organization .\n:Org1 a :Organization .\n:C1 a :Company .\n:C2 a :Company .\n:C3 a :Country .";
    let r = run_expr(ttl, None, &[]);
    assert_eq!(r.len(), 3);
    for m in [nn("Org1"), nn("C1"), nn("C2")] {
        assert!(r.contains(&m));
    }
    let ttl2 = ":E :expr [ shnex:instancesOf :Company ] .\n:Company rdfs:subClassOf :Organization .\n:Org1 a :Organization .\n:C1 a :Company .\n:C2 a :Company .";
    let r2 = run_expr(ttl2, None, &[]);
    assert_eq!(r2.len(), 2);
}

// 覆盖:测试设计§2.3 SHC-100（nodesMatching：全图枚举 + 内联 bnode shape 过滤——
// nodesMatching-base/sub-class 锚）
#[test]
fn shc100_nodes_matching() {
    let ttl = ":E :expr [ shnex:nodesMatching [ sh:class :Organization ] ] .\n:Company rdfs:subClassOf :Organization .\n:Org1 a :Organization .\n:C1 a :Company .\n:C2 a :Company .\n:C3 a :Country .";
    let r = run_expr(ttl, None, &[]);
    assert_eq!(r.len(), 3, "全图找 Organization 实例（含子类）: {r:?}");
    for m in [nn("Org1"), nn("C1"), nn("C2")] {
        assert!(r.contains(&m));
    }
}

// 覆盖:测试设计§2.3 SHC-101（pathValues：谓语直挂/inversePath bnode/focusNode
// 常量与表达式覆写/无值→空——pathValues 五锚）
#[test]
fn shc101_path_values() {
    let ttl = ":E :expr [ shnex:pathValues rdfs:label ] .\n:T rdfs:label \"test node\" .";
    let r = run_expr(ttl, Some(nn("T")), &[]);
    assert_eq!(r, vec![lit_str("test node")]);
    // inversePath bnode
    let ttl2 = ":E :expr [ shnex:pathValues [ sh:inversePath :link ] ] .\n:T rdfs:label \"x\" .\n:O :link :T .";
    let r2 = run_expr(ttl2, Some(nn("T")), &[]);
    assert_eq!(r2, vec![nn("O")]);
    // focusNode 常量覆写（无外层焦点也可用）
    let ttl3 =
        ":E :expr [ shnex:pathValues rdfs:label ; shnex:focusNode :T ] .\n:T rdfs:label \"test node\" .";
    let r3 = run_expr(ttl3, None, &[]);
    assert_eq!(r3, vec![lit_str("test node")]);
    // focusNode 表达式覆写（链式）
    let ttl4 = ":E :expr [ shnex:pathValues rdfs:label ; shnex:focusNode [ shnex:pathValues :link ] ] .\n:T rdfs:label \"test node\" .\n:O :link :T .";
    let r4 = run_expr(ttl4, Some(nn("O")), &[]);
    assert_eq!(r4, vec![lit_str("test node")]);
    // 无值 → 空
    let ttl5 = ":E :expr [ shnex:pathValues :unbound ] .\n:T rdfs:label \"x\" .";
    assert!(run_expr(ttl5, Some(nn("T")), &[]).is_empty());
}

// 覆盖:测试设计§2.3 SHC-102（orderBy：integer 升降序 + date 键值序 + 缺值排最前——
// orderBy 四锚）
#[test]
fn shc102_order_by() {
    let r = run_expr(
        ":E :expr [ shnex:nodes ( 8 2 3 ) ; shnex:orderBy [ shnex:var \"focusNode\" ] ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(2), lit_int(3), lit_int(8)]);
    let r2 = run_expr(
        ":E :expr [ shnex:desc true ; shnex:nodes ( 8 2 3 ) ; shnex:orderBy [ shnex:var \"focusNode\" ] ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_int(8), lit_int(3), lit_int(2)]);
    // xsd:date 键（无 tz 词法序=时间序——orderBy 语义面，range C2 口径不动）
    let ttl = ":E :expr [ shnex:nodes [ shnex:instancesOf :Person ] ; shnex:orderBy [ shnex:pathValues :birthDay ] ] .\n:P1 a :Person ; :birthDay \"1971-07-07\"^^xsd:date .\n:P2 a :Person ; :birthDay \"2007-07-11\"^^xsd:date .\n:P3 a :Person ; :birthDay \"2004-08-07\"^^xsd:date .";
    let r3 = run_expr(ttl, None, &[]);
    assert_eq!(r3, vec![nn("P1"), nn("P3"), nn("P2")]);
    // 缺值排最前（asc）
    let ttl4 = ":E :expr [ shnex:nodes [ shnex:instancesOf :Person ] ; shnex:orderBy [ shnex:pathValues :height ] ] .\n:P1 a :Person ; :height 180.0 .\n:P2 a :Person ; :height 169 .\n:P3 a :Person .";
    let r4 = run_expr(ttl4, None, &[]);
    assert_eq!(r4, vec![nn("P3"), nn("P2"), nn("P1")]);
}

// 覆盖:测试设计§2.3 SHC-103（limit/offset：截断/跳过/嵌套组合/同层先 offset 后
// limit——limit/offset 五锚 + SPARQL 语义序锚）
#[test]
fn shc103_limit_offset() {
    assert!(run_expr(":E :expr [ shnex:nodes [] ; shnex:limit 1 ] .", None, &[]).is_empty());
    let r = run_expr(
        ":E :expr [ shnex:nodes ( 1 2 3 4 ) ; shnex:limit 2 ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_int(1), lit_int(2)]);
    let r2 = run_expr(
        ":E :expr [ shnex:nodes ( 1 2 3 4 ) ; shnex:offset 2 ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_int(3), lit_int(4)]);
    // 嵌套：内层 limit 2 → (5 6)；外层 offset 1 → (6)
    let r3 = run_expr(
        ":E :expr [ shnex:nodes [ shnex:nodes ( 5 6 7 8 ) ; shnex:limit 2 ] ; shnex:offset 1 ] .",
        None,
        &[],
    );
    assert_eq!(r3, vec![lit_int(6)]);
    // 同层组合：先 offset 后 limit（SPARQL 语义序）
    let r4 = run_expr(
        ":E :expr [ shnex:nodes ( 1 2 3 4 ) ; shnex:offset 1 ; shnex:limit 2 ] .",
        None,
        &[],
    );
    assert_eq!(r4, vec![lit_int(2), lit_int(3)]);
}

// 覆盖:测试设计§2.3 SHC-104（fail-closed：未知 shnex: 谓语 → Err 不静默空结果；
// ADR-R2 红线）
#[test]
fn shc104_unknown_shnex_predicate_fail_closed() {
    let outcome = run_expr_outcome(":E :expr [ shnex:noSuchFunction 42 ] .", None, &[]);
    assert!(
        outcome.is_err(),
        "未知 shnex 谓语须 fail-closed: {outcome:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-105（sum 非数值成员 fail-closed Err；数值塔纪律——
// 不静默跳过不 f64 硬转）
#[test]
fn shc105_sum_non_numeric_fail_closed() {
    let outcome = run_expr_outcome(":E :expr [ shnex:sum ( 1 \"x\" ) ] .", None, &[]);
    assert!(outcome.is_err(), "sum 非数值成员须 Err: {outcome:?}");
}

// ==================== 批 R T4：shnex-sparql SPARQL 函数委托（ADR-R3 修订） ====================
// 套件锚 = tests/conformance/w3c-shacl12/tests/node-expr/shnex-sparql/（76 条）。

// 覆盖:测试设计§2.3 SHC-106（直名函数委托：abs 常量参数——abs.ttl 锚；
// iri/strdt/datatype 同面抽验）
#[test]
fn shc106_sparql_fn_basic() {
    let r = run_expr_sparql(":E :expr [ sparql:abs ( -42 ) ] .", None, &[]);
    assert_eq!(r, vec![lit_int(42)]);
    // iri("...") → NamedNode（iri/uri 双臂）
    let r2 = run_expr_sparql(
        ":E :expr [ sparql:iri ( \"http://ex.org/thing\" ) ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![nn("thing")]);
    // strdt + datatype 往返
    let r3 = run_expr_sparql(
        ":E :expr [ sparql:strdt ( \"42\" xsd:integer ) ] .",
        None,
        &[],
    );
    assert_eq!(r3, vec![lit_int(42)]);
}

// 覆盖:测试设计§2.3 SHC-107（嵌套委托 + 非确定性函数类型断言：isURI(uuid())/
// isLiteral(struuid())/isBlank(bnode())——uuid/struuid/bnode.ttl 锚）
#[test]
fn shc107_sparql_fn_nested_nondeterministic() {
    let r = run_expr_sparql(
        ":E :expr [ sparql:isURI ( [ sparql:uuid () ] ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_bool(true)]);
    let r2 = run_expr_sparql(
        ":E :expr [ sparql:isLiteral ( [ sparql:struuid () ] ) ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_bool(true)]);
    // bnode() 产新鲜空节点——委托链承载 BlankNode 项（不可经查询文本序列化面，
    // ADR-R3 修订为常量项表达式通路的关键实证）
    let r3 = run_expr_sparql(
        ":E :expr [ sparql:isBlank ( [ sparql:bnode () ] ) ] .",
        None,
        &[],
    );
    assert_eq!(r3, vec![lit_bool(true)]);
    let r4 = run_expr_sparql(":E :expr [ sparql:isBlank ( 42 ) ] .", None, &[]);
    assert_eq!(r4, vec![lit_bool(false)]);
}

// 覆盖:测试设计§2.3 SHC-108（bound：unbound 承载——var 空结果 → None → false；
// 绑定变量 → true——bound.ttl 锚 + 绑定臂反向锚）
#[test]
fn shc108_sparql_bound_unbound_carrier() {
    let r = run_expr_sparql(
        ":E :expr [ sparql:bound ( [ shnex:var \"unbound\" ] ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_bool(false)]);
    let r2 = run_expr_sparql(
        ":E :expr [ sparql:bound ( [ shnex:var \"v\" ] ) ] .",
        None,
        &[("v", lit_int(7))],
    );
    assert_eq!(r2, vec![lit_bool(true)]);
}

// 覆盖:测试设计§2.3 SHC-109（coalesce：跳过 unbound 取首定值；全 unbound → 空结果
// ——coalesce.ttl 锚 + 首员定值/全空两边缘）
#[test]
fn shc109_sparql_coalesce() {
    let r = run_expr_sparql(
        ":E :expr [ sparql:coalesce ( [ shnex:var \"unbound\" ] \"default\" ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_str("default")]);
    let r2 = run_expr_sparql(
        ":E :expr [ sparql:coalesce ( 3 \"default\" ) ] .",
        None,
        &[],
    );
    assert_eq!(r2, vec![lit_int(3)]);
    // 全 unbound → SHACL 1.2 语义 Err（error-handling.ttl <coalesce-all-unbound>）
    let r3 = run_expr_outcome_sparql(
        ":E :expr [ sparql:coalesce ( [ shnex:var \"a\" ] [ shnex:var \"b\" ] ) ] .",
        None,
        &[],
    );
    assert!(r3.is_err(), "coalesce 全未绑定须失败: {r3:?}");
}

// 覆盖:测试设计§2.3 SHC-110（运算符族 kebab 映射：plus/subtract/multiply/divide/
// 比较/逻辑/一元——plus/divide/greater-than/logical-*/unary-*.ttl 锚；
// divide 整数相除产 decimal 42.0 = op:numeric-divide 运算符映射锚）
#[test]
fn shc110_sparql_operator_family() {
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:plus ( 40 2 ) ] .", None, &[]),
        vec![lit_int(42)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:subtract ( 44 2 ) ] .", None, &[]),
        vec![lit_int(42)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:multiply ( 21 2 ) ] .", None, &[]),
        vec![lit_int(42)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:divide ( 84 2 ) ] .", None, &[]),
        vec![lit_dec("42.0")]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:unary-minus ( 42 ) ] .", None, &[]),
        vec![lit_int(-42)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:unary-plus ( 42 ) ] .", None, &[]),
        vec![lit_int(42)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:greater-than ( 10 5 ) ] .", None, &[]),
        vec![lit_bool(true)]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:logical-and ( true false ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(false)]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:logical-not ( true ) ] .", None, &[]),
        vec![lit_bool(false)]
    );
    // if 三参（条件为嵌套委托表达式——if.ttl 锚）
    let r = run_expr_sparql(
        ":E :expr [ sparql:if ( [ sparql:greater-than ( 10 5 ) ] \"big\" \"small\" ) ] .",
        None,
        &[],
    );
    assert_eq!(r, vec![lit_str("big")]);
}

// 覆盖:测试设计§2.3 SHC-111（triple term 函数族五件：triple 构造/subject/predicate/
// object/isTriple——triple.ttl/subject/predicate/object/isTriple.ttl 锚；
// `<<( )>>` 常量项入参面）
#[test]
fn shc111_sparql_triple_family() {
    let tt = Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
        nn("s"),
        NamedNode::new(format!("{EX}p")),
        nn("o"),
    )));
    let r = run_expr_sparql(":E :expr [ sparql:triple ( :s :p :o ) ] .", None, &[]);
    assert_eq!(r, vec![tt.clone()]);
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:subject ( <<( :s :p :o )>> ) ] .",
            None,
            &[]
        ),
        vec![nn("s")]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:predicate ( <<( :s :p :o )>> ) ] .",
            None,
            &[]
        ),
        vec![Term::NamedNode(NamedNode::new(format!("{EX}p")))]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:object ( <<( :s :p :o )>> ) ] .",
            None,
            &[]
        ),
        vec![nn("o")]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:isTriple ( <<( :s :p :o )>> ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(true)]
    );
}

// 覆盖:测试设计§2.3 SHC-112（sameValue 值等 vs sameTerm 项等：42 ≡ "42"^^xsd:integer
// 值等 true；"04"^^xsd:integer vs 4 值等 true 项等 false——sameValue/sameTerm.ttl 锚）
#[test]
fn shc112_sparql_same_value_vs_same_term() {
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:sameValue ( 42 \"42\"^^xsd:integer ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(true)]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:sameValue ( \"04\"^^xsd:integer 4 ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(true)]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:sameTerm ( \"hello\" \"hello\" ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(true)]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:sameTerm ( \"04\"^^xsd:integer 4 ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(false)]
    );
}

// 覆盖:测试设计§2.3 SHC-113（dir 语言标签族经委托：langdir/strlangdir/hasLang——
// langdir/strlangdir/hasLang.ttl 锚；批 P 函数面经 shnex 通路复用实证）
#[test]
fn shc113_sparql_dir_lang_family() {
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:langdir ( \"hello\"@en--ltr ) ] .",
            None,
            &[]
        ),
        vec![lit_str("ltr")]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:strlangdir ( \"hello\" \"en\" \"ltr\" ) ] .",
            None,
            &[]
        ),
        vec![lit_lang_dir("hello", "en", rena_rdf::term::BaseDir::Ltr)]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:hasLang ( \"hello\"@en \"en\" ) ] .",
            None,
            &[]
        ),
        vec![lit_bool(true)]
    );
}

// 覆盖:测试设计§2.3 SHC-114（unbound 参数 → SPARQL 求值错误 → shnex 空结果语义
// ——strlen(unbound) 空；ADR-R3 Ok(None) 口径锁）
#[test]
fn shc114_sparql_unbound_arg_empty_result() {
    let r = run_expr_sparql(
        ":E :expr [ sparql:strlen ( [ shnex:var \"unbound\" ] ) ] .",
        None,
        &[],
    );
    assert!(r.is_empty());
}

// 覆盖:测试设计§2.3 SHC-115（fail-closed：未知 sparql: 函数名 → Err 不静默空结果；
// ADR-R3 红线——UnknownFunction 静态错误穿透）
#[test]
fn shc115_sparql_unknown_fn_fail_closed() {
    let outcome = run_expr_outcome_sparql(":E :expr [ sparql:noSuchFn ( 1 ) ] .", None, &[]);
    assert!(
        outcome.is_err(),
        "未知 sparql: 函数须 fail-closed: {outcome:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-116（无桥装配 → Err fail-closed：SparqlEvaluator 缺省时
// sparql: 谓语不静默空结果——批 N ADR-N4 装配面反向锚）
#[test]
fn shc116_sparql_no_bridge_fail_closed() {
    let outcome = run_expr_outcome(":E :expr [ sparql:abs ( -42 ) ] .", None, &[]);
    assert!(outcome.is_err(), "无委托桥须 fail-closed: {outcome:?}");
}

// 覆盖:测试设计§2.3 SHC-117（SPARQL 值类型错误 → 求值失败：abs("x") 非数值
// 参数——W3C SHACL 1.2 error-handling.ttl <error-type-error> 实证）
#[test]
fn shc117_sparql_value_error_empty_result() {
    let outcome = run_expr_outcome_sparql(":E :expr [ sparql:abs ( \"x\" ) ] .", None, &[]);
    assert!(
        outcome.is_err(),
        "abs(\"x\") 类型错误须 fail-closed: {outcome:?}"
    );
}

// 覆盖:测试设计§2.3 SHC-118（多成员参数表达式 → 形态越界 fail-closed Err——
// sparql:FN 参数须单值/空，列表代数多值不隐式取首）
#[test]
fn shc118_sparql_multi_member_arg_fail_closed() {
    let outcome = run_expr_outcome_sparql(
        ":E :expr [ sparql:abs ( [ shnex:concat ( 1 2 ) ] ) ] .",
        None,
        &[],
    );
    assert!(outcome.is_err(), "多成员参数须 fail-closed: {outcome:?}");
}

// 覆盖:测试设计§2.3 SHC-119（harness 词法对齐：ceil/floor/round 整值 decimal 带
// 一位小数（"4.0" 非 "4"——Jena 词法惯例 + XPath F&O fn:ceiling(10.5)=11.0 示例）+
// seconds 整值分量两位零填（"00"）——ceil/floor/round/seconds.ttl 四锚；
// 委托边界对齐，SPARQL 核心函数词法面零扰动）
#[test]
fn shc119_sparql_harness_decimal_lexical() {
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:ceil ( 3.2 ) ] .", None, &[]),
        vec![lit_dec("4.0")]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:floor ( 3.8 ) ] .", None, &[]),
        vec![lit_dec("3.0")]
    );
    assert_eq!(
        run_expr_sparql(":E :expr [ sparql:round ( 3.7 ) ] .", None, &[]),
        vec![lit_dec("4.0")]
    );
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:seconds ( \"2023-12-25T10:30:00\"^^xsd:dateTime ) ] .",
            None,
            &[]
        ),
        vec![lit_dec("00")]
    );
    // 反向锚：非整值 decimal（小数秒）不经两位零填臂
    assert_eq!(
        run_expr_sparql(
            ":E :expr [ sparql:seconds ( \"2023-12-25T10:30:05.5\"^^xsd:dateTime ) ] .",
            None,
            &[]
        ),
        vec![lit_dec("5.5")]
    );
}
