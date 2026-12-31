//! 批 T（ADR-T6，Debt #68 清偿锁）：VERSION 指令值语义 fail-closed + Basic profile 强制。
//!
//! 白名单两值：`"1.2"`（全集）/ `"1.2-basic"`（RDF 1.2 Basic = 无 triple term 子集，
//! 拒 tripleTerm/reifiedTriple/annotation 构造）；白名单外一律 Parse 错误。
//! 四面同口径：Turtle/TriG（turtle.rs 状态机）+ NT/NQ（ntriples_star 行式预扫）。

use rena_rdf::parser::{
    nquads_star::NQuadsStarParser, ntriples_star::NTriplesStarParser, trig::TriGStarParser,
    turtle_star::TurtleStarParser, RdfParser,
};
use rena_rdf::term::Quad;

fn parse<P: RdfParser>(p: P, src: &str) -> Result<Vec<Quad>, String> {
    let r: Result<Vec<_>, _> = p.parse(src.as_bytes()).collect();
    r.map_err(|e| format!("{e:?}"))
}

// 覆盖:Debt #68 清偿锁①（白名单外值 MUST 报错——"1.1"/"1.3"/空串全拒）
#[test]
fn version_unknown_value_rejected() {
    for v in ["1.1", "1.3", "", "1.2-LITERAL", "basic"] {
        let src =
            format!("VERSION \"{v}\"\n<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n");
        let r = parse(NTriplesStarParser, &src);
        assert!(r.is_err(), "VERSION \"{v}\" 必须拒: {r:?}");
        let e = r.unwrap_err();
        assert!(e.contains("unrecognized VERSION value"), "{e}");
    }
    let src = "@prefix : <http://ex.org/> .\n@version \"1.1\" .\n:s :p :o .\n";
    assert!(parse(TurtleStarParser, src).is_err());
}

// 覆盖:Debt #68 清偿锁②（"1.2" 全集：tt/reified/annotation 三面放行）
#[test]
fn version_full_allows_triple_term_constructs() {
    let src = "@prefix : <http://ex.org/> .\nVERSION \"1.2\"\n:s :p <<( :a :b :c )>> .\n<<:a :b :c>> :d :e .\n:a :b :c {| :note \"n\" |} .\n";
    let q = parse(TurtleStarParser, src).expect("1.2 全集放行");
    assert!(q.len() >= 4, "{q:?}");
    let src = "VERSION \"1.2\"\n<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> .\n";
    assert_eq!(parse(NTriplesStarParser, src).expect("nt 1.2").len(), 1);
}

// 覆盖:Debt #68 清偿锁③（"1.2-basic"：Turtle 三面构造全拒——tt 宾语/reified 主语/annotation）
#[test]
fn version_basic_rejects_triple_term_constructs_turtle() {
    let head = "@prefix : <http://ex.org/> .\nVERSION \"1.2-basic\"\n";
    for (frag, what) in [
        (":s :p <<( :a :b :c )>> .\n", "tripleTerm 宾语"),
        ("<<:a :b :c>> :d :e .\n", "reifiedTriple 主语"),
        (":a :b :c {| :note \"n\" |} .\n", "annotationBlock"),
        (":a :b :c ~ :r .\n", "reifier ~"),
    ] {
        let src = format!("{head}{frag}");
        let r = parse(TurtleStarParser, &src);
        assert!(r.is_err(), "basic 必须拒 {what}: {r:?}");
        assert!(r.unwrap_err().contains("RDF 1.2 Basic"), "{what}");
    }
    // basic 下普通三元组不受影响
    let src = format!("{head}:s :p :o .\n");
    assert_eq!(parse(TurtleStarParser, &src).expect("plain ok").len(), 1);
}

// 覆盖:Debt #68 清偿锁④（NT/NQ 行式：basic 拒 `<<( )>>`，全集放行；无 VERSION 行不受限）
#[test]
fn version_basic_rejects_triple_term_line_formats() {
    let tt = "<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> .\n";
    let basic = format!("VERSION \"1.2-basic\"\n{tt}");
    let r = parse(NTriplesStarParser, &basic);
    assert!(
        r.is_err() && r.unwrap_err().contains("RDF 1.2 Basic"),
        "nt basic 拒 tt"
    );
    let r = parse(NQuadsStarParser, &basic);
    assert!(
        r.is_err() && r.unwrap_err().contains("RDF 1.2 Basic"),
        "nq basic 拒 tt"
    );
    // 无 VERSION 行：1.2 star 通路默认全集（接受面不变）
    assert_eq!(parse(NTriplesStarParser, tt).expect("no version").len(), 1);
    // NQ basic 下普通 quad 放行
    let ok = "VERSION \"1.2-basic\"\n<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> <http://ex.org/g> .\n";
    assert_eq!(parse(NQuadsStarParser, ok).expect("nq plain").len(), 1);
}

// 覆盖:Debt #68 清偿锁⑤（TriG 同口径 + 版本串转义口径：Turtle 词法层先解码
//〔"1.\u0032" → "1.2" 放行，spec 串值口径；解码后非白名单拒〕；NT 行式原词法
// 比对〔含转义永不命中白名单——安全方向〕）
#[test]
fn version_trig_and_escape_failclosed() {
    let src =
        "@prefix : <http://ex.org/> .\nVERSION \"1.2-basic\"\n:g { :s :p <<( :a :b :c )>> }\n";
    let r = parse(TriGStarParser, src);
    assert!(
        r.is_err() && r.unwrap_err().contains("RDF 1.2 Basic"),
        "trig basic 拒 tt"
    );
    // Turtle：解码后比对——"1.\u0032" 即 "1.2" 全集放行；"1.\u0033" → "1.3" 拒
    let src = "@prefix : <http://ex.org/> .\nVERSION \"1.\\u0032\"\n:s :p :o .\n";
    assert_eq!(parse(TurtleStarParser, src).expect("decoded 1.2").len(), 1);
    let src = "@prefix : <http://ex.org/> .\nVERSION \"1.\\u0033\"\n:s :p :o .\n";
    assert!(
        parse(TurtleStarParser, src).is_err(),
        "解码后非白名单 fail-closed"
    );
    // NT 行式：原词法比对，含转义永不命中白名单（安全方向注记）
    let src = "VERSION \"1.\\u0032\"\n<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n";
    assert!(
        parse(NTriplesStarParser, src).is_err(),
        "nt 原词法 fail-closed"
    );
}

// 覆盖:Debt #68 清偿锁⑥（turtle.rs @version 点尾形态 + 多 VERSION 后者覆盖〔接受面不变〕）
#[test]
fn version_at_form_and_last_wins() {
    let src = "@prefix : <http://ex.org/> .\n@version \"1.2-basic\" .\n:s :p <<( :a :b :c )>> .\n";
    assert!(
        parse(TurtleStarParser, src).is_err(),
        "@version basic 拒 tt"
    );
    // 后者覆盖前者：先 basic 后 1.2 → 全集放行（v1 多指令接受面保持）
    let src = "VERSION \"1.2-basic\"\nVERSION \"1.2\"\n<http://ex.org/s> <http://ex.org/p> <<( <http://ex.org/a> <http://ex.org/b> <http://ex.org/c> )>> .\n";
    assert_eq!(parse(NTriplesStarParser, src).expect("last wins").len(), 1);
}
