//! v2 批 P T7 红锁：SPARQL 1.2 语法面（SPQ-113~119）
//!
//! 覆盖面（立项书 v2-F/v2-H + 批 P 子计划 §4 T7）：
//! - SPQ-113 VERSION 子句（prologue 任意位/多次/大小写/单双引号短串；长串/数字拒）；
//! - SPQ-114 `<< ?s ?p ?o >>` 语句级最小解析接受（ADR-P5：parse OK +
//!   exec/translate fail-closed Unsupported——求值语义批次 Q）；
//! - SPQ-115 IRIREF `\uXXXX/\UXXXXXXXX` 展开（codepoint-esc-05 锚）+ 孤代理/超范围拒；
//! - SPQ-116 PNAME 内 `\u` 拒收（codepoint-esc-02/03-bad 锚；PN_LOCAL_ESC 单字符集
//!   不变——syn-pname-05/06 零退化锚）；
//! - SPQ-117 VALUES 子句变量重复拒（syntax#duplicated-values-variable 锚）；
//! - SPQ-118 `@en--ltr/--rtl` dir 字面量（lang+dir 拆分归一）+ `@en--foo` 精确拒
//!   （langdir-literal-invalid 锚）；
//! - SPQ-119 1.1 零退化锚（既有形态不受影响）。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）。

use rena_sparql::ast::TermPat;
use rena_sparql::parser::parse_query;

fn parse_ok(q: &str) {
    parse_query(q).unwrap_or_else(|e| panic!("应解析成功: {q:?} → {e}"));
}

fn parse_err(q: &str) {
    assert!(parse_query(q).is_err(), "应解析失败: {q:?}");
}

// —— SPQ-113 VERSION 子句 ——

#[test]
fn spq112_version_directive() {
    // 正：prologue 起首/中间位/单引号/多次/1.1 值/"1.2-basic"
    parse_ok("VERSION \"1.2\"\nPREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o . }");
    parse_ok("PREFIX : <http://example/>\nVERSION \"1.2\"\nSELECT * { ?s ?p ?o . }");
    parse_ok("PREFIX : <http://example/>\nVERSION \"1.2-basic\"\nSELECT * { ?s ?p ?o . }");
    parse_ok("PREFIX : <http://example/>\nVERSION \"1.1\"\nSELECT * { ?s ?p ?o . }");
    parse_ok("PREFIX : <http://example/>\nVERSION '1.2'\nSELECT * { ?s ?p ?o . }");
    parse_ok("VERSION \"1.2\"\nPREFIX : <http://example/>\nVERSION \"1.2-basic\"\nVERSION \"1.2\"\nSELECT * { ?s ?p ?o . }");
    // version-01/02/05 同形态（查询体含 << >> ——SPQ-114 联合覆盖）
    parse_ok(
        "VERSION \"1.2\"\nPREFIX : <http://example.com/ns#>\n\nSELECT * {\n  << ?s ?p ?o >> .\n}",
    );
    parse_ok("PREFIX : <http://example/>\nVERSION \"1.2\"\n\nSELECT * {\n  << ?s ?p ?o >> .\n}");
    parse_ok("PREFIX : <http://example/>\nVERSION '1.2'\n\nSELECT * {\n  << ?s ?p ?o >> .\n}");
    // 负：长串/数字
    parse_err(
        "VERSION \"\"\"1.2\"\"\"\nPREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o . }",
    );
    parse_err("VERSION '''1.2'''\nPREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o . }");
    parse_err("VERSION 1.2\nPREFIX : <http://example.com/ns#>\nSELECT * { ?s ?p ?o . }");
    // 负：未闭合/裸词残留
    parse_err("VERSION \"1.2\nSELECT * { ?s ?p ?o . }");
}

// —— SPQ-114 << ?s ?p ?o >> 语句级接受（批 Q1 语义翻转：脱糖入 BGP——
//    批 P 时代 fail-closed Unsupported 占位退役，求值语义 = reifies 约束匹配） ——

#[test]
fn spq113_reified_pattern_minimal_accept() {
    // 语句级 reified pattern（version-01/02/05 语法锚）——脱糖为
    // `<<m>> rdf:reifies <<( m )>>` BGP 约束项（translate 成功）
    let q = parse_query("SELECT * { << ?s ?p ?o >> . }").expect("须解析接受");
    rena_sparql::algebra::translate(&q).expect("批 Q1：脱糖后 translate 须成功");
    // 变量非三员/谓语变量面同收（语法面最小形态：三 TermPat）
    parse_ok("SELECT * { << :s ?p ?o >> . }");
    // 批 Q1-T5c 翻转：reified 尾挂 ~ reifier 已为合法语法（trail——annotation-
    // reifier 套件族锚；求值 = 显式 reifier 的 reifies 约束）
    parse_ok("SELECT * { << ?s ?p ?o ~ ?r >> . }");
    // triple term 裸语句（无谓宾）仍拒——`<<( )>>` 项位后无 verb 时非法
    parse_err("SELECT * { <<( ?s ?p ?o )>> . }");
}

// —— SPQ-115 IRIREF \u 展开 ——

#[test]
fn spq114_iriref_uchar_expansion() {
    // codepoint-esc-05 形态：VALUES 内 IRI 转义展开（\u0061=a \U00000062=b \U0001F47E=👾）
    let q = parse_query(
        "SELECT ?v { VALUES ?v { <http://example/\\u0061\\U00000062\\u0063\\U0001F47E> } }",
    )
    .expect("须解析接受");
    assert!(matches!(q.form, rena_sparql::ast::QueryForm::Select { .. }));
    let rena_sparql::ast::GroupGraphPattern::Values { rows, .. } = &q.pattern else {
        panic!("须为尾挂/组内 VALUES: {:?}", q.pattern)
    };
    let Some(TermPat::Iri(iri)) = &rows[0][0] else {
        panic!("须为 Iri 项: {:?}", rows[0][0])
    };
    assert_eq!(iri, "http://example/abc👾", "IRIREF 内 \\u/\\U 须展开");
    // 孤代理对/超范围拒收（surrogate-esc 族同族口径）
    parse_err("SELECT * { <http://example/\\uD83C> ?p ?o . }");
    parse_err("SELECT * { <http://example/\\U00110000> ?p ?o . }");
}

// —— SPQ-116 PNAME 内 \u 拒收 ——

#[test]
fn spq115_pname_uchar_rejected() {
    // codepoint-esc-02-bad：PNAME_NS 前缀段 \u
    parse_err("SELECT * { ?x n\\0073:abc ?o }");
    // codepoint-esc-03-bad：PN_LOCAL 本地段 \u
    parse_err("PREFIX ns: <http://example/ns#>\nSELECT * { ?x ns:a\\u0062c ?o }");
    // 零退化锚（SPQ-119 同族）：PN_LOCAL_ESC 单字符转义不受影响
    parse_ok("PREFIX ns: <http://example/ns#>\nSELECT * { ?x ns:a\\?b ?o . }");
    parse_ok("PREFIX : <http://example/>\nSELECT * { :a\\~b :p :o . }");
}

// —— SPQ-117 VALUES 变量重复拒 ——

#[test]
fn spq116_values_duplicated_variable() {
    // syntax#duplicated-values-variable 原形态
    parse_err("SELECT * WHERE { VALUES (?a ?a) { (1 1) } }");
    // 组内/尾挂同构
    parse_err("SELECT * WHERE { ?s ?p ?o . VALUES (?x ?y ?x) { (1 2 3) } }");
    parse_err("SELECT * WHERE { ?s ?p ?o . } VALUES (?a ?a) { (1 1) }");
    // 零退化：无重复照常
    parse_ok("SELECT * WHERE { VALUES (?a ?b) { (1 2) } }");
}

// —— SPQ-118 dir 字面量 ——

#[test]
fn spq117_dir_literal_syntax() {
    use rena_rdf::term::BaseDir;
    // `"l"@en--ltr` → lang=en + dir=Ltr（RDF 1.2 归一）
    let q = parse_query("SELECT ?v WHERE { VALUES ?v { \"l\"@en--ltr } }").expect("须解析接受");
    let rena_sparql::ast::GroupGraphPattern::Values { rows, .. } = &q.pattern else {
        panic!("须为 VALUES: {:?}", q.pattern)
    };
    let Some(TermPat::Literal(lex, dt, lang, dir)) = &rows[0][0] else {
        panic!("须为 Literal 项: {:?}", rows[0][0])
    };
    assert_eq!(lex, "l");
    assert_eq!(dt, &None);
    assert_eq!(lang.as_deref(), Some("en"));
    assert_eq!(dir, &Some(BaseDir::Ltr));
    // rtl 同构
    let q2 = parse_query("SELECT ?v WHERE { VALUES ?v { \"r\"@ar--rtl } }").unwrap();
    let rena_sparql::ast::GroupGraphPattern::Values { rows: r2, .. } = &q2.pattern else {
        panic!()
    };
    assert!(matches!(
        &r2[0][0],
        Some(TermPat::Literal(_, _, Some(l), Some(BaseDir::Rtl))) if l == "ar"
    ));
    // 非法方向精确拒（langdir-literal-invalid 锚：`@en--foo`）
    parse_err("SELECT (\"foo\"@en--foo AS ?v) WHERE {}");
    parse_err("SELECT * { ?s ?p \"foo\"@en--LTR . }");
    // 1.1 形态零退化
    parse_ok("SELECT ?v WHERE { VALUES ?v { \"a\"@en \"b\"@zh-Hans } }");
}

// —— SPQ-119 1.1 零退化锚 ——

#[test]
fn spq118_sparql11_zero_regression() {
    // 既有形态不受影响（prologue/VALUES/字符串/IRI/pname）
    parse_ok(
        "PREFIX : <http://example/>\nBASE <http://base/>\nSELECT ?s WHERE { ?s :p \"x\"@en . }",
    );
    parse_ok("SELECT * WHERE { VALUES ?v { 1 2 3 } }");
    parse_ok("SELECT * { ?s <http://example/p> 'o' . }");
}
