//! 批 T T2 行为锁：Debt #16 dt-* 四项清偿（ADR-T2）
//! ——dt-eq/dt-diff 值空间精确比较（value_cmp 四层+有理塔）/ dateTime 词法+时刻值序
//! （datetime 单源）/ lang 字面量进值比较 / Table 8 全集 33 型。
//! 测试设计 §2.4 OWL-053~061。

use rena_owl::engine::{compute_closure, MaterializeLimits};
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::rule::{vocab, RlConfig};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};

const EX: &str = "http://ex.org/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const OWLNS: &str = "http://www.w3.org/2002/07/owl#";
const RDFNS: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}

/// `{EX}{s} {EX}{p} <lit>` 形态基图 quad（字面量宾语）
fn tl(s: &str, p: &str, o: Term) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), o)
}

fn lit_dt(lex: &str, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

fn lit_lang(lex: &str, lang: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: None,
        lang: Some(lang.to_string()),
        dir: None,
    })
}

fn closure(base: &[Quad]) -> Vec<Quad> {
    compute_closure(
        base,
        owl_rl_rules(&RlConfig::default()),
        &MaterializeLimits::default(),
    )
    .expect("物化")
    .derived
}

fn has(derived: &[Quad], s: Term, p: &str, o: Term) -> bool {
    derived
        .iter()
        .any(|q| q.g.is_none() && q.s == s && q.p == NamedNode::new(p) && q.o == o)
}

/// 覆盖:OWL-053（dt-eq 数值跨亚族精确：decimal 42.0 ≡ integer 42）
#[test]
fn owl053_dt_eq_cross_numeric_exact() {
    let d42 = lit_dt("42.0", &format!("{XSD}decimal"));
    let i42 = lit_dt("42", &format!("{XSD}integer"));
    let d = closure(&[tl("s1", "p1", d42.clone()), tl("s2", "p2", i42.clone())]);
    assert!(
        has(&d, d42, vocab::OWL_SAMEAS, i42),
        "decimal 42.0 与 integer 42 同数据值 → dt-eq 派生 sameAs"
    );
}

/// 覆盖:OWL-054（dt-eq 亚 f64 精度 decimal 精确——f64 回落面关闭锚：
/// 1.0000000000000000001 ≠ 1.0，旧 f64 通路判等）
#[test]
fn owl054_dt_eq_sub_f64_precision() {
    let a = lit_dt("1.0000000000000000001", &format!("{XSD}decimal"));
    let b = lit_dt("1.0", &format!("{XSD}decimal"));
    let d = closure(&[tl("s1", "p1", a.clone()), tl("s2", "p2", b.clone())]);
    assert!(
        !has(&d, a.clone(), vocab::OWL_SAMEAS, b.clone()),
        "亚 f64 精度差异必须可辨（旧回落判等面关闭）"
    );
    assert!(
        has(&d, a, vocab::OWL_DIFFERENTFROM, b),
        "数据值不同 → dt-diff 派生 differentFrom"
    );
}

/// 覆盖:OWL-055（dt-eq >i128 BigInt 精确——2^127 同值派生；异值不误派生）
#[test]
fn owl055_dt_eq_bigint_beyond_i128() {
    let big = "170141183460469231731687303715884105728"; // 2^127
    let a = lit_dt(big, &format!("{XSD}integer"));
    let b = lit_dt(big, &format!("{XSD}integer"));
    let c = lit_dt(
        "170141183460469231731687303715884105729",
        &format!("{XSD}integer"),
    );
    let d = closure(&[
        tl("s1", "p1", a.clone()),
        tl("s2", "p2", b.clone()),
        tl("s3", "p3", c.clone()),
    ]);
    assert!(
        has(&d, a.clone(), vocab::OWL_SAMEAS, b),
        "2^127 同值 → sameAs"
    );
    assert!(
        !has(&d, a, vocab::OWL_SAMEAS, c),
        "2^127 与 2^127+1 不得判等（BigInt 精确，旧 f64 饱和面关闭）"
    );
}

/// 覆盖:OWL-056（dt-eq dateTime 时刻值序：同一时刻跨时区词法判等——②清偿）
#[test]
fn owl056_datetime_same_instant() {
    let a = lit_dt("2024-01-01T01:00:00+01:00", &format!("{XSD}dateTime"));
    let b = lit_dt("2024-01-01T00:00:00Z", &format!("{XSD}dateTime"));
    let d = closure(&[tl("s1", "p1", a.clone()), tl("s2", "p2", b.clone())]);
    assert!(
        has(&d, a, vocab::OWL_SAMEAS, b),
        "同一时刻（01:00+01:00 = 00:00Z）→ dt-eq 派生"
    );
}

/// 覆盖:OWL-057（dt-not-type dateTime 词法非法 → ill-typed 冲突——②清偿；
/// dateTimeStamp 缺时区同面）
#[test]
fn owl057_datetime_ill_typed_conflict() {
    let bad = lit_dt("2024-13-45T99:99:99", &format!("{XSD}dateTime"));
    let no_tz = lit_dt("2024-01-01T00:00:00", &format!("{XSD}dateTimeStamp"));
    let d = closure(&[tl("s1", "p1", bad.clone()), tl("s2", "p2", no_tz.clone())]);
    let nothing = Term::NamedNode(NamedNode::new(vocab::OWL_NOTHING));
    assert!(
        has(&d, bad, vocab::RDF_TYPE, nothing.clone()),
        "词法非法 dateTime → dt-not-type 冲突派生 owl:Nothing"
    );
    assert!(
        has(&d, no_tz, vocab::RDF_TYPE, nothing),
        "dateTimeStamp 缺必带时区 → ill-typed"
    );
}

/// 覆盖:OWL-058（lang 字面量进 dt 值比较——③清偿：标签大小写不敏感判等、
/// 异标签 differentFrom）
#[test]
fn owl058_lang_literal_value_compare() {
    let en = lit_lang("chat", "en");
    let en_up = lit_lang("chat", "EN");
    let fr = lit_lang("chat", "fr");
    let d = closure(&[
        tl("s1", "p1", en.clone()),
        tl("s2", "p2", en_up.clone()),
        tl("s3", "p3", fr.clone()),
    ]);
    assert!(
        has(&d, en.clone(), vocab::OWL_SAMEAS, en_up),
        "chat@en ≡ chat@EN（标签大小写不敏感）"
    );
    assert!(
        has(&d, en, vocab::OWL_DIFFERENTFROM, fr),
        "chat@en ≢ chat@fr → dt-diff 派生"
    );
}

/// 覆盖:OWL-059（Table 8 全集 33 型——④清偿：dt-type1 空体规则逐型派生
/// rdfs:Datatype，含 owl:real/owl:rational/rdf:PlainLiteral/rdf:langString/
/// 字符串面族/hexBinary/base64Binary/anyURI/dateTimeStamp）
#[test]
fn owl059_table8_full_set_derived() {
    let d = closure(&[]);
    let dt_ty = Term::NamedNode(NamedNode::new(vocab::RDFS_DATATYPE));
    let n = d
        .iter()
        .filter(|q| q.p == NamedNode::new(vocab::RDF_TYPE) && q.o == dt_ty)
        .count();
    assert_eq!(n, 33, "dt-type1 逐型派生数 = Table 8 全集 33");
    for iri in [
        format!("{OWLNS}real"),
        format!("{OWLNS}rational"),
        format!("{RDFNS}PlainLiteral"),
        format!("{RDFNS}langString"),
        format!("{XSD}dateTimeStamp"),
        format!("{XSD}hexBinary"),
        format!("{XSD}base64Binary"),
        format!("{XSD}anyURI"),
        format!("{XSD}normalizedString"),
        format!("{XSD}token"),
        format!("{XSD}language"),
        format!("{XSD}Name"),
        format!("{XSD}NCName"),
        format!("{XSD}NMTOKEN"),
    ] {
        assert!(
            has(
                &d,
                Term::NamedNode(NamedNode::new(&iri)),
                vocab::RDF_TYPE,
                dt_ty.clone()
            ),
            "{iri} 须在 dt-type1 派生面"
        );
    }
}

/// 覆盖:OWL-060（owl:rational 精确比——①清偿 Rat 臂：1/2 ≡ 0.5；1/3 ≢
/// 0.333333333333333333〔亚 f64/decimal 精度面，旧回落判等〕）
#[test]
fn owl060_rational_exact_compare() {
    let half = lit_dt("1/2", &format!("{OWLNS}rational"));
    let half_dec = lit_dt("0.5", &format!("{XSD}decimal"));
    let third = lit_dt("1/3", &format!("{OWLNS}rational"));
    let third_dec = lit_dt("0.333333333333333333", &format!("{XSD}decimal"));
    let d = closure(&[
        tl("s1", "p1", half.clone()),
        tl("s2", "p2", half_dec.clone()),
        tl("s3", "p3", third.clone()),
        tl("s4", "p4", third_dec.clone()),
    ]);
    assert!(
        has(&d, half, vocab::OWL_SAMEAS, half_dec),
        "1/2 ≡ 0.5（有理 × 定点精确）"
    );
    assert!(
        has(&d, third, vocab::OWL_DIFFERENTFROM, third_dec),
        "1/3 ≢ 0.333333333333333333（十进截断 ≠ 有理——精确判定）"
    );
}

/// 覆盖:OWL-061（字符串面族 facet 良型 + dt-type2 分型——④清偿：
/// 病型三例（normalizedString 带 TAB / token 连空格 / hexBinary 奇长）冲突；
/// 良型四例（base64Binary/anyURI/language/plain）dt-type2 派生 rdf:type）
#[test]
fn owl061_string_family_facets() {
    let bad_norm = lit_dt("a\tb", &format!("{XSD}normalizedString"));
    let bad_token = lit_dt("a  b", &format!("{XSD}token"));
    let bad_hex = lit_dt("abc", &format!("{XSD}hexBinary"));
    let ok_b64 = lit_dt("TWFu", &format!("{XSD}base64Binary"));
    let ok_uri = lit_dt("http://ex.org/x y", &format!("{XSD}anyURI"));
    let ok_lang_tag = lit_dt("en-US", &format!("{XSD}language"));
    let d = closure(&[
        tl("s1", "p1", bad_norm.clone()),
        tl("s2", "p2", bad_token.clone()),
        tl("s3", "p3", bad_hex.clone()),
        tl("s4", "p4", ok_b64.clone()),
        tl("s5", "p5", ok_uri.clone()),
        tl("s6", "p6", ok_lang_tag.clone()),
    ]);
    let nothing = Term::NamedNode(NamedNode::new(vocab::OWL_NOTHING));
    for bad in [bad_norm, bad_token, bad_hex] {
        assert!(
            has(&d, bad, vocab::RDF_TYPE, nothing.clone()),
            "facet 病型 → dt-not-type 冲突"
        );
    }
    for (ok, dt) in [
        (ok_b64, format!("{XSD}base64Binary")),
        (ok_uri, format!("{XSD}anyURI")),
        (ok_lang_tag, format!("{XSD}language")),
    ] {
        assert!(
            has(
                &d,
                ok,
                vocab::RDF_TYPE,
                Term::NamedNode(NamedNode::new(&dt))
            ),
            "良型 → dt-type2 分型 {dt}"
        );
    }
}
