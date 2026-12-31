//! v2 批 Q1 T2 红锁：SPARQL 1.2 triple term 求值语法面（SPQ-125~128）
//!
//! 覆盖（ADR-Q2：`<< >>` = reified〔项位匹配 reifier/模板位构造 fresh reifier〕、
//! `<<( )>>` = triple term 项）：
//! - SPQ-125 TripleTerm 模式项语法：BGP object/subject 位 `<<( ?s ?p ?o )>>`
//!   （三员变量/IRI/字面量/嵌套）+ VALUES 数据项 + BIND 构造；
//! - SPQ-126 reified 完整面：项位/语句主语位 `<< s p o >>`（三员变量/嵌套 reified）
//!   ——求值语义 T3（本锁先钉 parse 接受 + AST 形态）；
//! - SPQ-127 TRIPLE()/SUBJECT/PREDICATE/OBJECT/isTriple 函数表达式（parse 面）；
//! - SPQ-128 负例保持：查询位 `~` reifier / `{| |}` annotation 仍拒（v2-J 残余）。

use rena_sparql::ast::{GroupGraphPattern, PredicatePat, TermPat, TriplePat};
use rena_sparql::parser::parse_query;

fn ok(q: &str) -> rena_sparql::ast::Query {
    parse_query(q).unwrap_or_else(|e| panic!("应解析成功: {q:?} → {e}"))
}

fn err(q: &str) {
    assert!(parse_query(q).is_err(), "应解析失败: {q:?}");
}

// —— SPQ-125 TripleTerm 模式项 ——

#[test]
fn spq125_triple_term_pattern_items() {
    // object 位（pattern-11 形态：三员变量/字面量/嵌套）
    ok("PREFIX : <http://example/>\nSELECT ?s WHERE { ?s :p <<( ?st ?pt \"o\" )>> }");
    ok("PREFIX : <http://example/>\nSELECT ?s WHERE { ?s :p <<( ?st ?pt <<( ?st2 ?pt2 ?ot2 )>> )>> }");
    // subject 位 triple term（subject-tripleterm.rq：<<( ?s ?p ?o )>> ?q ?z）
    ok("PREFIX : <http://example/>\nSELECT * { <<( ?s ?p ?o )>> ?q ?z }");
    // IRI 三员 ground 形态
    ok("PREFIX : <http://example/>\nSELECT * { :s :p <<( :a :b :c )>> }");
    // VALUES 数据项（expr-02 形态）
    ok("PREFIX : <http://example/>\nSELECT * { VALUES ?t { <<(:s :p :o )>> :x <<(:s :p :o1 )>> } }");
    // BIND 构造（expr-01 形态：<<( ... )>> = TRIPLE() 糖）
    ok("PREFIX : <http://example/>\nSELECT ?t WHERE { ?s ?p ?o . BIND(<<( ?s ?p ?o )>> AS ?t) }");
}

// —— SPQ-126 reified 完整面（语法接受 + AST 脱糖占位） ——

#[test]
fn spq126_reified_pattern_full() {
    // 语句主语位三员变量（pattern-05）
    ok("PREFIX : <http://example/>\nSELECT * { <<?s ?p ?o>> ?Q <<?s ?p ?o>> }");
    // 嵌套 reified（pattern-06/07）
    ok("PREFIX : <http://example/>\nSELECT * { << <<:s :p2 :o>> :p3 :z>> :q ?q }");
    ok("PREFIX : <http://example/>\nSELECT * { << <<?s :p2 :o>> :p3 ?x>> :q ?q }");
    // object 位 reified（pattern-09 右 UNION 臂）
    ok("PREFIX : <http://example/>\nSELECT * { ?z ?p <<?s ?p :o>> }");
    // 嵌套 triple term 入 reified（pattern-10 末臂）
    ok("PREFIX : <http://example/>\nSELECT DISTINCT ?s WHERE { <<?s ?p <<( ?st ?pt ?ot )>> >> ?p2 ?z }");
    // VALUES 内 reified（version-01 体 + basic-reifier 族形态）
    ok("VERSION \"1.2\"\nPREFIX : <http://example/>\nSELECT * { << ?s ?p ?o >> . }");
}

// —— SPQ-127 TRIPLE 函数族（表达式 parse 面） ——

#[test]
fn spq127_triple_function_exprs() {
    ok("PREFIX : <http://example/>\nSELECT ?t WHERE { VALUES ?x { :a } BIND(TRIPLE(?x, :p, :o) AS ?t) }");
    ok("PREFIX : <http://example/>\nSELECT * { VALUES ?t { <<(:s :p :o )>> } FILTER(isTriple(?t)) FILTER(SUBJECT(?t) = :s) FILTER(PREDICATE(?t) = :p) FILTER(OBJECT(?t) = :o) }");
    // UPDATE 模板位 reified（update-1 形态）
    rena_sparql::parser::parse_update(
        "PREFIX : <http://example/>\nINSERT { << ?s ?p ?o >> :source ?g } WHERE { GRAPH ?g { ?s ?p ?o } }",
    )
    .unwrap_or_else(|e| panic!("update INSERT reified 模板须接受: {e}"));
}

// —— SPQ-128 负例保持 ——

#[test]
fn spq128_negative_forms_kept() {
    // 批 Q1-T5c 翻转注记：`~ reifier` 尾挂与 `{| |}` annotation 尾挂均已为合法
    // 语法（trail/普通三元组 annotation——annotation-reifier 套件族锚）；
    // 批 Q1b 翻转注记（ADR-Q1b-1）：语句位 `s p <<( )>> ~ r` 亦合法——`~` 按
    // annotation 文法挂**语句**（展开 `r rdf:reifies <<( s p <<( )>> )>>`，嵌套 tt
    // 入 reified object 位合法；positive 套件 compound-all 内 `<<( )>> ~ _:b >>`
    // 同形态锚）；tt 自身无 trail 产式，`~` 不可能挂 tt 项——无反向开口。
    ok("PREFIX : <http://example/>
SELECT * { ?s :p <<( ?s ?p ?o )>> ~ :r }");
    // 负例保持面 = triple term 内员 reifier（文法 tt 三员无 reified 形态）
    err("PREFIX : <http://example/>
SELECT * { ?s :p <<( ?o ~ ?r )>> }");
}

// —— AST 形态锚：TripleTerm 项与 Reified 项 ——

#[test]
fn spq_ast_shapes() {
    let q = ok("PREFIX : <http://e/>\nSELECT * { :s :p <<( :a :b ?c )>> }");
    let GroupGraphPattern::Bgp(pats) = &q.pattern else {
        panic!("须为 BGP: {:?}", q.pattern)
    };
    match &pats[0].o {
        TermPat::TripleTerm(tt) => {
            assert!(matches!(&tt.s, TermPat::Iri(i) if i == "http://e/a"));
            assert!(matches!(&tt.o, TermPat::Var(v) if v == "c"));
        }
        t => panic!("object 须为 TripleTerm: {t:?}"),
    }
    // 批 Q1b T3 翻转注记：reified 主语语句**解析期**改写（ADR-Q1b-1——annotation
    // 需要 reifier 身份在 parse 期确定；Q1 旧锚「AST 携带 Reified 归 translate
    // 脱糖」退役——旧实现 `pats.last_mut()` 误取约束项致改写落空，实为双展开）。
    // 新形态钉版：语句主语 = parser fresh var（`__rena_preif_N`——parser 侧命名
    // 空间，与 translate 侧 `__rena_reif_N` 分离防撞），另产 reifies 约束项
    //（成员内嵌 Reified 由 translate 递归脱糖）。
    let q2 = ok("PREFIX : <http://e/>\nSELECT * { <<:s :p ?o>> ?q ?z }");
    let GroupGraphPattern::Bgp(pats2) = &q2.pattern else {
        panic!("语句主语 reified 须脱糖入 BGP: {:?}", q2.pattern)
    };
    assert_eq!(pats2.len(), 2, "语句 + reifies 约束两项: {pats2:?}");
    let reif_var = match &pats2[0].s {
        TermPat::Var(v) if v.starts_with("__rena_preif_") => v.clone(),
        t => panic!("语句主语须为 parser fresh var: {t:?}"),
    };
    match &pats2[1] {
        TriplePat {
            s: TermPat::Var(v),
            p: PredicatePat::Iri(p),
            o: TermPat::TripleTerm(tt),
        } => {
            assert_eq!(*v, reif_var, "约束项主语 = 语句主语 reifier");
            assert_eq!(p, "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
            assert!(matches!(&tt.s, TermPat::Iri(i) if i == "http://e/s"));
            assert!(matches!(&tt.o, TermPat::Var(v) if v == "o"));
        }
        t => panic!("约束项须为 reifies TripleTerm: {t:?}"),
    }
}
