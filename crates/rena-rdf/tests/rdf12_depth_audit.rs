//! 批 P（T9c 深审转正常跑锁）：RDF 1.2 新递归面的预算边界对——reified/tripleTerm
//! 互嵌 8/9、annotation 嵌套 128/129、NT tripleTerm 8/9 + 1.1 解析器对 1.2 语法
//! 全拒绝（词法注入面）+ 全量成功判据（主语句 Ok 污染 any 判据的教训注记）。
//!（转正保留：边界对锁 = 防回退的常跑锁；SPARQL 畸形 VERSION 面归 spq_p_syntax SPQ-113）

use rena_rdf::parser::{
    ntriples_star::NTriplesStarParser, turtle_star::TurtleStarParser, RdfParser,
};

fn parse_turtle12(src: &str) -> bool {
    // 全量成功判据（T9c 深审修正）：any(is_ok) 会被「主语句先产出 + 后续 Err」
    // 的混合流污染（n≥129 实证 ok=1 err=1）——预算生效的拒绝必须以零 Err 判定
    TurtleStarParser.parse(src.as_bytes()).all(|r| r.is_ok())
}

#[test]
fn deep_audit_reified_depth_boundary() {
    // reifiedTriple 互嵌：8 层放行 / 9 层拒
    let mk = |n: usize| {
        let mut s = String::from("@prefix : <http://e/> .\n");
        for _ in 0..n {
            s.push_str("<< :a :b ");
        }
        s.push_str(":c ");
        for _ in 0..n {
            s.push_str(">> ");
        }
        s.push_str(".\n");
        s
    };
    assert!(parse_turtle12(&mk(8)), "8 层 reified 嵌套须放行");
    assert!(!parse_turtle12(&mk(9)), "9 层 reified 嵌套须拒绝");
}

#[test]
fn deep_audit_tripleterm_depth_boundary() {
    // tripleTerm 嵌套（object 位）：8 层放行 / 9 层拒
    let mk = |n: usize| {
        let mut s = String::from("@prefix : <http://e/> .\n:s :p ");
        for _ in 0..n {
            s.push_str("<<(:s :p ");
        }
        s.push_str(":o");
        for _ in 0..n {
            s.push_str(")>>");
        }
        s.push_str(".\n");
        s
    };
    assert!(parse_turtle12(&mk(8)), "8 层 tripleTerm 须放行");
    assert!(!parse_turtle12(&mk(9)), "9 层 tripleTerm 须拒绝");
}

#[test]
fn deep_audit_annotation_depth_boundary() {
    // annotation 块嵌套（annotation-04 合法形态：每层 block 的 object 后挂内层 block）
    let mk = |n: usize| {
        let mut s = String::from("@prefix : <http://e/> .\n:s :p :o ");
        for _ in 0..n - 1 {
            s.push_str("{| :q :z ");
        }
        s.push_str("{| :q :z |}");
        for _ in 0..n - 1 {
            s.push_str(" |}");
        }
        s.push_str(".\n");
        s
    };
    // 边界对（T9c 深审，判据修正后精确）：128 放行 / 129 拒——nest_depth 每层 +1
    // 计费精确；峰值语料嵌套 6（批 H 定标），余量 21×
    assert!(parse_turtle12(&mk(128)), "128 层 annotation 须放行");
    assert!(
        !parse_turtle12(&mk(129)),
        "129 层 annotation 须拒绝（nest_depth 预算）"
    );
}

#[test]
fn deep_audit_nt_tripleterm_depth_boundary() {
    let mk = |n: usize| {
        let mut s = String::from("<http://e/s> <http://e/p> ");
        for _ in 0..n {
            s.push_str("<<(<http://e/a> <http://e/b> ");
        }
        s.push_str("<http://e/c>");
        for _ in 0..n {
            s.push_str(")>>");
        }
        s.push_str(".\n");
        s
    };
    let ok = |src: &str| NTriplesStarParser.parse(src.as_bytes()).all(|r| r.is_ok());
    assert!(ok(&mk(8)), "NT 8 层须放行");
    assert!(!ok(&mk(9)), "NT 9 层须拒绝");
}

#[test]
fn deep_audit_lexical_injection_faces() {
    // 1.1 Turtle 遇 1.2 语法一律拒绝（不静默接受）：{| / ~ / VERSION / <<( / @en--ltr
    use rena_rdf::parser::turtle::TurtleParser;
    let rejects = [
        "@prefix : <http://e/> .\n:s :p :o {| :q :z |} .\n",
        "@prefix : <http://e/> .\n:s :p :o ~ :r .\n",
        "VERSION \"1.2\"\n@prefix : <http://e/> .\n:s :p :o .\n",
        "@prefix : <http://e/> .\n:s :p <<(:s :p :o)>> .\n",
        "@prefix : <http://e/> .\n:s :p \"x\"@en--ltr .\n",
        "@version \"1.2\" .\n",
    ];
    for src in rejects {
        assert!(
            TurtleParser.parse(src.as_bytes()).any(|r| r.is_err()),
            "1.1 Turtle 须拒绝 1.2 语法: {src:?}"
        );
    }
}
