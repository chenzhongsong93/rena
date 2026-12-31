//! v2 批 P T8 红锁：SPARQL 1.2 dir 语言标签求值面（SPQ-120~124）
//!
//! 覆盖（立项书 v2-H + lang-basedir .srj 逐行实证真值表）：
//! - SPQ-120 LANG/LANGDIR/hasLANG/hasLANGDIR 四件（基语言/dir/布尔；IRI error→unbound
//!   或 false——按 .srj 实测口径）；
//! - SPQ-121 STRLANG/STRLANGDIR 构造真值表（空 lang/大写 LTR/空 dir/非字符串 → error）；
//! - SPQ-122 DATATYPE=rdf:dirLangString + CONCAT dir 规则（全同 lang+dir 保留，
//!   混合回落 plain）；
//! - SPQ-123 CONTAINS/str 函数族收 dir 字面量；
//! - SPQ-124 结果 JSON its:dir 键 + 1.1 lang 零退化锚。

use rena_sparql::algebra;
use rena_sparql::exec::execute_query;
use rena_sparql::exec::QueryResult;
use rena_sparql::parser::parse_query;
use rena_storage::MemoryDataset;

fn eval_binds(q: &str) -> Vec<rena_sparql::exec::Bindings> {
    let ds = MemoryDataset::new(0);
    let q = parse_query(q).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query(&ds, &alg).expect("exec") {
        QueryResult::Select(rows) => rows,
        _ => panic!("须为 SELECT 结果"),
    }
}

fn bind_lit(
    row: &rena_sparql::exec::Bindings,
    var: &str,
) -> Option<(String, Option<String>, Option<rena_rdf::term::BaseDir>)> {
    match row.get(var) {
        Some(rena_rdf::term::Term::Literal(l)) => Some((l.lexical.clone(), l.lang.clone(), l.dir)),
        Some(t) => panic!("?{var} 须为字面量: {t:?}"),
        None => None,
    }
}

// —— SPQ-120 LANG/LANGDIR/hasLANG/hasLANGDIR ——

#[test]
fn spq119_lang_family_dir() {
    // langdir-literal.rq 形态：VALUES 内联 dir 字面量
    let rows = eval_binds(
        "SELECT ?v (LANG(?v) AS ?lang) (LANGDIR(?v) AS ?ld) (hasLANG(?v) AS ?hl) (hasLANGDIR(?v) AS ?hld) WHERE { VALUES ?v { \"a\"@en \"l\"@en--ltr \"r\"@en--rtl } }",
    );
    assert_eq!(rows.len(), 3);
    let [r0, r1, r2] = &rows[..] else { panic!() };
    // plain lang
    assert_eq!(bind_lit(r0, "lang").unwrap().0, "en");
    assert_eq!(bind_lit(r0, "ld").unwrap().0, "");
    assert_eq!(bind_lit(r0, "hl").unwrap().0, "true");
    assert_eq!(bind_lit(r0, "hld").unwrap().0, "false");
    // ltr
    assert_eq!(bind_lit(r1, "lang").unwrap().0, "en");
    assert_eq!(bind_lit(r1, "ld").unwrap().0, "ltr");
    assert_eq!(bind_lit(r1, "hld").unwrap().0, "true");
    // rtl
    assert_eq!(bind_lit(r2, "ld").unwrap().0, "rtl");
    // IRI/typed 口径（lang.srj/langdir.srj 锚）：LANG(IRI) → unbound；hasLANG(IRI)=false
    let rows = eval_binds(
        "PREFIX : <http://example/> SELECT ?x ?lang ?hl WHERE { VALUES ?x { :i 1 } BIND(LANG(?x) AS ?lang) BIND(hasLANG(?x) AS ?hl) }",
    );
    assert!(
        !rows[0].contains_key("lang"),
        "LANG(IRI) → unbound（error 传播）"
    );
    assert_eq!(
        bind_lit(&rows[0], "hl").unwrap().0,
        "false",
        "hasLANG(IRI)=false"
    );
}

// —— SPQ-121 STRLANG/STRLANGDIR 真值表 ——

#[test]
fn spq120_strlang_dir_constructors() {
    // strlangdir.rq 形态全表
    let rows = eval_binds(
        r#"SELECT (STRLANGDIR("abc", "en", "ltr") AS ?t1) (STRLANGDIR("abc", "en", "LTR") AS ?t2)
                  (STRLANGDIR("abc", "en", "") AS ?t3) (STRLANGDIR("abc", "", "ltr") AS ?t4)
                  (STRLANGDIR(123, "en", "ltr") AS ?t5) (STRLANGDIR(<http://example/x>, "en", "ltr") AS ?t6)
           WHERE {}"#,
    );
    let r = &rows[0];
    let t1 = bind_lit(r, "t1").expect("t1 须绑定");
    assert_eq!(t1.0, "abc");
    assert_eq!(t1.1.as_deref(), Some("en"));
    assert_eq!(t1.2, Some(rena_rdf::term::BaseDir::Ltr));
    for v in ["t2", "t3", "t4", "t5", "t6"] {
        assert!(!r.contains_key(v), "{v} 须 unbound（error）");
    }
    // STRLANG 空 lang → error（strlang.srj 锚）
    let rows =
        eval_binds(r#"SELECT (STRLANG("abc", "en") AS ?t1) (STRLANG("abc", "") AS ?t2) WHERE {}"#);
    assert!(rows[0].contains_key("t1"));
    assert!(!rows[0].contains_key("t2"), "STRLANG 空 lang → unbound");
}

// —— SPQ-122 DATATYPE / CONCAT ——

#[test]
fn spq121_datatype_and_concat_dir() {
    use rena_rdf::term::Term;
    // DATATYPE("foo"@en--ltr) = rdf:dirLangString
    let rows = eval_binds(r#"SELECT (DATATYPE("foo"@en--ltr) AS ?dt) WHERE {}"#);
    match rows[0].get("dt") {
        Some(Term::NamedNode(n)) => {
            assert_eq!(n.0, rena_rdf::term::RDF_DIR_LANG_STRING)
        }
        t => panic!("?dt 须为 dirLangString IRI: {t:?}"),
    }
    // CONCAT：全同 lang+dir 保留；异 dir/lang 混合 → plain（concat.srj 锚）
    let rows = eval_binds(
        r#"SELECT (CONCAT("a"@en--ltr, "b"@en--ltr) AS ?r1) (CONCAT("a"@en--ltr, "b"@en--rtl) AS ?r2)
                  (CONCAT("a"@en--ltr, "b"@en) AS ?r3) (CONCAT("a"@en--ltr, "b"@en--ltr, "c"@en--ltr) AS ?r5)
           WHERE {}"#,
    );
    let r = &rows[0];
    let r1 = bind_lit(r, "r1").unwrap();
    assert_eq!(
        (r1.0.as_str(), r1.1.as_deref(), r1.2),
        ("ab", Some("en"), Some(rena_rdf::term::BaseDir::Ltr))
    );
    for v in ["r2", "r3"] {
        let rv = bind_lit(r, v).unwrap();
        assert_eq!(rv.0, "ab");
        assert_eq!(rv.1, None, "{v} 混合 → plain");
        assert_eq!(rv.2, None);
    }
    let r5 = bind_lit(r, "r5").unwrap();
    assert_eq!(r5.0, "abc");
    assert_eq!(r5.2, Some(rena_rdf::term::BaseDir::Ltr));
}

// —— SPQ-123 CONTAINS 收 dir 字面量 ——

#[test]
fn spq122_contains_dir() {
    let ds = MemoryDataset::new(0);
    let q = parse_query(
        r#"ASK { FILTER(CONTAINS("abc"@en--ltr, "b"@en--ltr) && CONTAINS("abc"@en--ltr, "b")) }"#,
    )
    .unwrap();
    let alg = algebra::translate(&q).unwrap();
    match execute_query(&ds, &alg).unwrap() {
        QueryResult::Ask(b) => assert!(b, "CONTAINS dir 字面量两式须 true"),
        _ => panic!(),
    }
}

// —— SPQ-124 1.1 零退化锚 ——

#[test]
fn spq123_lang11_zero_regression() {
    // 既有 lang 行为不受影响：LANG/CONCAT lang 保留/langMatches
    let rows = eval_binds(
        r#"SELECT (CONCAT("a"@en, "b"@en) AS ?r) (LANG("x"@fr) AS ?l) (DATATYPE("x"@fr) AS ?dt) WHERE {}"#,
    );
    let r = &rows[0];
    let rv = bind_lit(r, "r").unwrap();
    assert_eq!(
        (rv.0.as_str(), rv.1.as_deref(), rv.2),
        ("ab", Some("en"), None)
    );
    assert_eq!(bind_lit(r, "l").unwrap().0, "fr");
    match r.get("dt") {
        Some(rena_rdf::term::Term::NamedNode(n)) => {
            assert_eq!(n.0, rena_rdf::term::RDF_LANG_STRING)
        }
        t => panic!("?dt 须为 langString: {t:?}"),
    }
}
