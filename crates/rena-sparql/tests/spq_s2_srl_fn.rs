//! SPQ-182~185（批 S2 T1，ADR-S2-2）：SRL 表达式函数求值入口 `eval_srl_fn` 锁
//!
//! 覆盖:§2.2 SPQ-182~185——三臂分派（运算符本地名族 / SPARQL 内建大写名 / xsd cast
//! IRI）+ fail-closed（未知名 UnknownFunction、IF/NOW 控制形式排除、None 参 → None、
//! 静态错穿透）。词法口径锚：**不挂** shacl harness 词法对齐（srt: 项等比对）。

use rena_rdf::term::{Literal, NamedNode, Term};
use rena_sparql::error::ExprError;
use rena_sparql::exec::eval_srl_fn;
use rena_storage::{Dataset, MemoryDataset};

fn g() -> rena_storage::memory::MemoryGraph {
    MemoryDataset::new(1)
        .default_graph()
        .expect("default_graph")
}

fn iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn int(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn dec(lex: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#decimal")),
        lang: None,
        dir: None,
    })
}

fn plain(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn bool_lit(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: if v { "true" } else { "false" }.to_string(),
        datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean")),
        lang: None,
        dir: None,
    })
}

/// 覆盖:§2.2 SPQ-182——运算符本地名臂（批 R 74 表同名单源复用）
#[test]
fn spq182_operator_locals_arm() {
    let ds = g();
    // plus / subtract / multiply / divide（四层数值塔精确通路）
    assert_eq!(
        eval_srl_fn(&ds, "plus", vec![Some(int(1)), Some(int(2))]).unwrap(),
        Some(int(3))
    );
    assert_eq!(
        eval_srl_fn(&ds, "multiply", vec![Some(int(10)), Some(dec("1.60934"))]).unwrap(),
        Some(dec("16.0934"))
    );
    // divide 1/2 = 0.5 精确 Dec（srt: eval-assign-error-1 词法锚——项等比对）
    assert_eq!(
        eval_srl_fn(&ds, "divide", vec![Some(int(1)), Some(int(2))]).unwrap(),
        Some(dec("0.5"))
    );
    // 一元 minus/plus
    assert_eq!(
        eval_srl_fn(&ds, "unary-minus", vec![Some(int(3))]).unwrap(),
        Some(int(-3))
    );
    // 比较族（值空间：1 = 1.0 值等）
    assert_eq!(
        eval_srl_fn(&ds, "less-than", vec![Some(int(1)), Some(dec("2.0"))]).unwrap(),
        Some(bool_lit(true))
    );
    assert_eq!(
        eval_srl_fn(
            &ds,
            "greater-than-or-equal",
            vec![Some(dec("9.1")), Some(dec("9.0"))]
        )
        .unwrap(),
        Some(bool_lit(true))
    );
    // equals = SPARQL = 值等（数值跨表示）；not-equals 对偶
    assert_eq!(
        eval_srl_fn(&ds, "equals", vec![Some(int(1)), Some(dec("1.0"))]).unwrap(),
        Some(bool_lit(true))
    );
    assert_eq!(
        eval_srl_fn(&ds, "not-equals", vec![Some(int(1)), Some(dec("1.0"))]).unwrap(),
        Some(bool_lit(false))
    );
    // 值错误 → Ok(None)（SRL 解剔除语义位）：integer 除零 = XPath FOAR0001 错误
    assert_eq!(
        eval_srl_fn(&ds, "divide", vec![Some(int(1)), Some(int(0))]).unwrap(),
        None
    );
}

/// 覆盖:§2.2 SPQ-183——SPARQL 内建大写名臂（is_known_builtin 全表直挂）
#[test]
fn spq183_builtin_uppercase_arm() {
    let ds = g();
    // STR / ABS / CONCAT / STRLEN / UCASE / ENCODE_FOR_URI
    assert_eq!(
        eval_srl_fn(&ds, "STR", vec![Some(iri("http://example/x"))]).unwrap(),
        Some(plain("http://example/x"))
    );
    assert_eq!(
        eval_srl_fn(&ds, "ABS", vec![Some(int(-3))]).unwrap(),
        Some(int(3))
    );
    assert_eq!(
        eval_srl_fn(&ds, "CONCAT", vec![Some(plain("a")), Some(plain("b"))]).unwrap(),
        Some(plain("ab"))
    );
    assert_eq!(
        eval_srl_fn(&ds, "STRLEN", vec![Some(plain("abcd"))]).unwrap(),
        Some(int(4))
    );
    assert_eq!(
        eval_srl_fn(&ds, "UCASE", vec![Some(plain("ab"))]).unwrap(),
        Some(plain("AB"))
    );
    assert_eq!(
        eval_srl_fn(&ds, "ENCODE_FOR_URI", vec![Some(plain("a b"))]).unwrap(),
        Some(plain("a%20b"))
    );
    // TRIPLE 构造器 + 成员访问（SRL ExprTripleTerm 调度位）
    let tt = eval_srl_fn(
        &ds,
        "TRIPLE",
        vec![
            Some(iri("http://example/s")),
            Some(iri("http://example/p")),
            Some(iri("http://example/o")),
        ],
    )
    .unwrap()
    .expect("TRIPLE 构造产出");
    assert!(matches!(tt, Term::Triple(_)));
    assert_eq!(
        eval_srl_fn(&ds, "SUBJECT", vec![Some(tt.clone())]).unwrap(),
        Some(iri("http://example/s"))
    );
    assert_eq!(
        eval_srl_fn(&ds, "ISTRIPLE", vec![Some(tt)]).unwrap(),
        Some(bool_lit(true))
    );
}

/// 覆盖:§2.2 SPQ-184——xsd cast IRI 臂（cast 6 占名同表；srt: dft-value 词法锚）
#[test]
fn spq184_xsd_cast_iri_arm() {
    let ds = g();
    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    // xsd:integer(16.09340) → 16 向零截断（srt: eval-dft-value-neg-01 锚：词法 "16"）
    assert_eq!(
        eval_srl_fn(&ds, &format!("{XSD}integer"), vec![Some(dec("16.09340"))]).unwrap(),
        Some(int(16))
    );
    // xsd:decimal / xsd:double / xsd:boolean / xsd:string / xsd:float
    assert_eq!(
        eval_srl_fn(&ds, &format!("{XSD}decimal"), vec![Some(plain("1.5"))]).unwrap(),
        Some(dec("1.5"))
    );
    assert_eq!(
        eval_srl_fn(&ds, &format!("{XSD}boolean"), vec![Some(plain("true"))]).unwrap(),
        Some(bool_lit(true))
    );
    let d = eval_srl_fn(&ds, &format!("{XSD}double"), vec![Some(int(2))])
        .unwrap()
        .expect("double cast");
    match d {
        Term::Literal(l) => {
            assert_eq!(l.datatype.unwrap().0, format!("{XSD}double"));
            assert_eq!(l.lexical, "2");
        }
        _ => panic!("double cast 须产字面量"),
    }
    // cast 值错误（"abc"→integer）→ Ok(None)
    assert_eq!(
        eval_srl_fn(&ds, &format!("{XSD}integer"), vec![Some(plain("abc"))]).unwrap(),
        None
    );
}

/// 覆盖:§2.2 SPQ-185——fail-closed 面：未知名 / IF·NOW 排除 / None 参 / 静态错形态
#[test]
fn spq185_fail_closed_faces() {
    let ds = g();
    // 未知名（含小写内建名——SRL 调度面仅大写/运算符本地名/xsd IRI 三臂）
    match eval_srl_fn(&ds, "no-such-fn", vec![]) {
        Err(ExprError::UnknownFunction(m)) => assert!(m.contains("no-such-fn")),
        other => panic!("未知名须 UnknownFunction，实 {other:?}"),
    }
    // 小写 "str" 非 SRL 调度名（防 shnex 直名臂串味）
    match eval_srl_fn(&ds, "str", vec![Some(int(1))]) {
        Err(ExprError::UnknownFunction(_)) => {}
        other => panic!("小写直名须拒，实 {other:?}"),
    }
    // IF/NOW 控制形式排除（rena-owl 原生承担——惰性分支/求值期钉值）
    for name in ["IF", "NOW"] {
        match eval_srl_fn(&ds, name, vec![]) {
            Err(ExprError::UnknownFunction(m)) => assert!(m.contains("控制形式")),
            other => panic!("{name} 须排除臂 Err，实 {other:?}"),
        }
    }
    // None 参承载 → Ok(None)（值错误解剔除语义位）
    assert_eq!(eval_srl_fn(&ds, "ABS", vec![None]).unwrap(), None);
    assert_eq!(
        eval_srl_fn(&ds, "plus", vec![Some(int(1)), None]).unwrap(),
        None
    );
    // 未知自由函数 IRI（非 xsd cast 六件）→ UnknownFunction
    match eval_srl_fn(&ds, "http://example/fn", vec![]) {
        Err(ExprError::UnknownFunction(_)) => {}
        other => panic!("自由函数未知 IRI 须拒，实 {other:?}"),
    }
}
