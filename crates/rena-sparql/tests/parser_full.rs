//! SPARQL 1.1 全语法解析器测试（批 D T2；测试设计 §2.2 SPQ-001~020 全形态正反例）

use rena_sparql::ast::*;
use rena_sparql::parser::parse_query;
use rena_sparql::QueryError;

// 覆盖:测试设计§2.2 SPQ-001（SELECT + BGP + `a` 关键字 → rdf:type）
#[test]
fn spq001_select_bgp_a_keyword() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s a :Character }").unwrap();
    assert!(matches!(q.form, QueryForm::Select { .. }));
}

// 覆盖:测试设计§2.2 SPQ-002（FILTER 比较表达式）
#[test]
fn spq002_filter() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :age ?a . FILTER(?a > 18) }")
        .unwrap();
    assert!(matches!(
        q.pattern,
        GroupGraphPattern::Filter { .. } | GroupGraphPattern::Sequence(_)
    ));
}

// 覆盖:测试设计§2.2 SPQ-003（OPTIONAL）
#[test]
fn spq003_optional() {
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s ?n WHERE { ?s a :Character OPTIONAL { ?s :name ?n } }",
    )
    .unwrap();
    assert!(matches!(
        q.pattern,
        GroupGraphPattern::Optional { .. } | GroupGraphPattern::Sequence(_)
    ));
}

// 覆盖:测试设计§2.2 SPQ-004（UNION 二元折叠）
#[test]
fn spq004_union() {
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE { { ?s a :Character } UNION { ?s a :Object } }",
    )
    .unwrap();
    assert!(matches!(q.pattern, GroupGraphPattern::Union { .. }));
}

// 覆盖:测试设计§2.2 SPQ-005（属性路径：序列 /）
#[test]
fn spq005_property_path_sequence() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :p/:q ?o }").unwrap();
    if let GroupGraphPattern::Bgp(pats) = &q.pattern {
        assert!(
            matches!(pats[0].p, PredicatePat::Path(_)),
            "序列路径应解析为 Path"
        );
    }
}

// 覆盖:测试设计§2.2 SPQ-006（属性路径：逆 ^ 与零次以上 *）
#[test]
fn spq006_property_path_inverse_star() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s ^:p* ?o }").unwrap();
    if let GroupGraphPattern::Bgp(pats) = &q.pattern {
        assert!(matches!(pats[0].p, PredicatePat::Path(_)));
    }
}

// 覆盖:测试设计§2.2 SPQ-007（GROUP BY + 聚合 COUNT）
#[test]
fn spq007_group_by_agg() {
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?t (COUNT(?s) AS ?c) WHERE { ?s a ?t } GROUP BY ?t",
    )
    .unwrap();
    let _ = q;
}

// 覆盖:测试设计§2.2 SPQ-008（子查询）
#[test]
fn spq008_subquery() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?t ?c WHERE { { SELECT ?t (COUNT(?s) AS ?c) WHERE { ?s a ?t } GROUP BY ?t } }").unwrap();
    let _ = q;
}

// 覆盖:测试设计§2.2 SPQ-009（SERVICE 远程查询）
#[test]
fn spq009_service() {
    let q = parse_query(
        "SELECT ?s WHERE { SERVICE <http://remote/sparql> { ?s a <http://e/Character> } }",
    )
    .unwrap();
    assert!(matches!(q.pattern, GroupGraphPattern::Service { .. }));
}

// 覆盖:测试设计§2.2 SPQ-010（GRAPH 变量图）
#[test]
fn spq010_graph_var() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { GRAPH ?g { ?s a :Character } }")
        .unwrap();
    assert!(matches!(q.pattern, GroupGraphPattern::Graph { .. }));
}

// 覆盖:测试设计§2.2 SPQ-011（CONSTRUCT 形态）
#[test]
fn spq011_construct() {
    let q = parse_query(
        "PREFIX : <http://e/>\nCONSTRUCT { ?s a :Character } WHERE { ?s a :Character }",
    )
    .unwrap();
    assert!(matches!(q.form, QueryForm::Construct { .. }));
}

// 覆盖:测试设计§2.2 SPQ-012（ASK 形态）
#[test]
fn spq012_ask() {
    let q = parse_query("PREFIX : <http://e/>\nASK WHERE { ?s a :Character }").unwrap();
    assert!(matches!(q.form, QueryForm::Ask));
}

// 覆盖:测试设计§2.2 SPQ-013（DESCRIBE 形态）
#[test]
fn spq013_describe() {
    let q = parse_query("PREFIX : <http://e/>\nDESCRIBE ?s WHERE { ?s a :Character }").unwrap();
    assert!(matches!(q.form, QueryForm::Describe { .. }));
}

// 覆盖:测试设计§2.2 SPQ-014（DISTINCT 标志位）
#[test]
fn spq014_distinct_reduced() {
    let q = parse_query("SELECT DISTINCT ?s WHERE { ?s ?p ?o }").unwrap();
    if let QueryForm::Select { distinct, .. } = q.form {
        assert!(distinct);
    }
}

// 覆盖:测试设计§2.2 SPQ-015（VALUES 内联数据）
#[test]
fn spq015_values() {
    let q =
        parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { VALUES ?s { :a :b :c } ?s ?p ?o }")
            .unwrap();
    let _ = q;
}

// 覆盖:测试设计§2.2 SPQ-016（BIND 表达式绑定）
#[test]
fn spq016_bind() {
    let q =
        parse_query("PREFIX : <http://e/>\nSELECT ?s ?x WHERE { ?s ?p ?o . BIND(?o + 1 AS ?x) }")
            .unwrap();
    let _ = q;
}

// 覆盖:测试设计§2.2 SPQ-017（MINUS）
#[test]
fn spq017_minus() {
    let q = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE { ?s a :Character MINUS { ?s a :Deleted } }",
    )
    .unwrap();
    assert!(matches!(
        q.pattern,
        GroupGraphPattern::Minus { .. } | GroupGraphPattern::Sequence(_)
    ));
}

// 覆盖:测试设计§2.2 SPQ-018 负例（语法错误返回 Parse，非 panic；不变量 8）
#[test]
fn spq018_syntax_error_no_panic() {
    assert!(parse_query("SELECT ?s WHERE { ?s ?p ?o").is_err());
    assert!(parse_query("GARBAGE").is_err());
}

// 覆盖:测试设计§2.2 SPQ-019（ORDER BY / LIMIT / OFFSET 解决方案修饰器）
#[test]
fn spq019_limit_offset_order() {
    let q = parse_query("SELECT ?s WHERE { ?s ?p ?o } ORDER BY ?s LIMIT 10 OFFSET 5").unwrap();
    assert_eq!(q.limit, Some(10));
    assert_eq!(q.offset, Some(5));
    assert_eq!(q.order_by.len(), 1);
}

// 覆盖:测试设计§2.2 SPQ-020（P0 兼容：SELECT + BGP 基本形态）
#[test]
fn spq020_p0_compat_select_bgp() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s ?o WHERE { ?s :p ?o }").unwrap();
    let _ = q;
}

// 覆盖:测试设计§2.2 SPQ-005（Property Path ZeroOrOne：前缀名路径 ? 后缀可达）
#[test]
fn spq005b_property_path_zero_or_one_prefixed() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :p? ?o }").unwrap();
    if let GroupGraphPattern::Bgp(pats) = &q.pattern {
        assert!(
            matches!(pats[0].p, PredicatePat::Path(PathExpr::ZeroOrOne(_))),
            ":p? 应解析为 ZeroOrOne 路径，实际: {:?}",
            pats[0].p
        );
    } else {
        panic!("应为 Bgp");
    }
}

// 覆盖:测试设计§2.2 SPQ-006（Property Path ZeroOrMore/OneOrMore 前缀名：* + 后缀可达）
#[test]
fn spq006b_property_path_star_plus_prefixed() {
    let q = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :p* ?o }").unwrap();
    if let GroupGraphPattern::Bgp(pats) = &q.pattern {
        assert!(
            matches!(pats[0].p, PredicatePat::Path(PathExpr::ZeroOrMore(_))),
            ":p* 应为 ZeroOrMore"
        );
    }
    let q2 = parse_query("PREFIX : <http://e/>\nSELECT ?s WHERE { ?s :p+ ?o }").unwrap();
    if let GroupGraphPattern::Bgp(pats) = &q2.pattern {
        assert!(
            matches!(pats[0].p, PredicatePat::Path(PathExpr::OneOrMore(_))),
            ":p+ 应为 OneOrMore"
        );
    }
}

// 覆盖:测试设计§2.2 SPQ-001（注释支持：行首/行中/行尾 # 注释）
#[test]
fn spq001b_comment_support() {
    let q = parse_query(
        "# 行首注释\nPREFIX : <http://e/>\nSELECT ?s WHERE { ?s a :Character } # 行尾注释",
    )
    .unwrap();
    assert!(matches!(q.form, QueryForm::Select { .. }));
    let q2 = parse_query(
        "PREFIX : <http://e/>\nSELECT ?s WHERE {\n  ?s a :Character . # 行中注释\n  ?s :name ?n\n}",
    )
    .unwrap();
    let _ = q2;
}

// 覆盖:测试设计§2.2 SPQ-001（PREFIX 无空格：报 Parse 不静默）
#[test]
fn spq001c_prefix_no_space_error() {
    // PREFIX ex:<iri> 无空格 → Parse 错误（不静默展开为字面 ex:foo）
    assert!(parse_query("PREFIX ex:<http://e/>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err());
}

// 覆盖:测试设计§2.2 SPQ-001（小写 prefix 支持）
#[test]
fn spq001d_lowercase_prefix() {
    let q = parse_query("prefix : <http://e/>\nSELECT ?s WHERE { ?s a :Character }").unwrap();
    assert!(matches!(q.form, QueryForm::Select { .. }));
}

// ============================================================================
// #债37（P1-I T3 补丁轮）：PREFIX/BASE 声明与查询体同行（典型客户端实际
// 线格式 `{PREFIX} SELECT ...`，lib.rs L1275 等；E2E-011 零改动前置）。
// 修复前病灶：collect_prologue 逐行 `split_once(whitespace)` 的 IRI 段吞下整行
// 尾部 → IRI 污染 + SELECT 体丢失 → 400。
// ============================================================================

// 覆盖:#债37 同行 `PREFIX ... SELECT` 解析成功且前缀展开正确
#[test]
fn spq001e_same_line_prefix_select() {
    let q = parse_query("PREFIX ex: <http://e/> SELECT ?s WHERE { ?s ex:foo ?o }")
        .expect("同行 PREFIX + SELECT 应解析成功");
    let GroupGraphPattern::Bgp(pats) = &q.pattern else {
        panic!("应为 BGP")
    };
    assert!(
        matches!(&pats[0].p, PredicatePat::Iri(i) if i == "http://e/foo"),
        "ex: 前缀应展开为 http://e/"
    );
}

// 覆盖:#债37 多 PREFIX 同行连写（循环消费声明直至非声明开头）
#[test]
fn spq001e2_multi_prefix_same_line() {
    let q =
        parse_query("PREFIX a: <http://a/> PREFIX b: <http://b/> SELECT ?s WHERE { ?s a:p b:o }")
            .expect("多 PREFIX 同行应解析成功");
    let GroupGraphPattern::Bgp(pats) = &q.pattern else {
        panic!("应为 BGP")
    };
    assert!(matches!(&pats[0].p, PredicatePat::Iri(i) if i == "http://a/p"));
    assert!(matches!(&pats[0].o, TermPat::Iri(i) if i == "http://b/o"));
}

// 覆盖:#债37 同行形态与存量宽松行为兼容——小写 prefix、CRLF、行首注释、
// 序言夹在中间（逐行 anywhere 收集口径不变）
#[test]
fn spq001e3_same_line_compat_variants() {
    // 小写 prefix 同行
    let q = parse_query("prefix ex: <http://e/> SELECT ?s WHERE { ?s ex:foo ?o }").unwrap();
    assert!(matches!(q.form, QueryForm::Select { .. }));
    // CRLF 换行 + 同行 PREFIX
    let q2 = parse_query("PREFIX ex: <http://e/>\r\nSELECT ?s WHERE { ?s ex:foo ?o }").unwrap();
    assert!(matches!(q2.form, QueryForm::Select { .. }));
    // 行首注释 + 空行 + 同行 PREFIX
    let q3 =
        parse_query("# 注释行\n\nPREFIX ex: <http://e/> SELECT ?s WHERE { ?s ex:foo ?o }").unwrap();
    assert!(matches!(q3.form, QueryForm::Select { .. }));
    // 序言夹在中间（存量宽松行为，syntax-update-37 同款文法背书）
    let q4 = parse_query("SELECT ?s WHERE { ?s ex:foo ?o }\nPREFIX ex: <http://e/>").unwrap();
    assert!(matches!(q4.form, QueryForm::Select { .. }));
}

// 覆盖:#债37 防回归——`PREFIX ex:<iri>` 无空白分隔同行形态仍 Parse 错误
#[test]
fn spq001e4_same_line_prefix_no_space_still_error() {
    assert!(parse_query("PREFIX ex:<http://e/> SELECT ?s WHERE { ?s ex:foo ?o }").is_err());
}

// 覆盖:#债37 防回归——存量校验不变：坏 PREFIX 标签（无尾冒号/数字起首）、
// BASE 单 IRI 校验（缺尖括号仍 Parse）
#[test]
fn spq001e5_prologue_validation_unchanged() {
    assert!(parse_query("PREFIX ex <http://e/>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err());
    assert!(parse_query("PREFIX 9x: <http://e/>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err());
    assert!(parse_query("BASE http://e/\nSELECT ?s WHERE { ?s <a> ?o }").is_err());
}

// ============================================================================
// 评审 B M-4（P1-I T3 评审修复）：prologue 路径 IRIREF 词法校验——SPARQL 1.1
// 语法 IRIREF ::= '<' ([^<>"{}|^`\\]-[#x00-#x20])* '>'，禁 ASCII 空白与控制字符
// （Jena 同款拒绝）。校验只加在 take_bracketed_iri（PREFIX/BASE 声明路径），
// 不扩大到 expand()（存量宽松行为不动，避免不可控回归）。
// ============================================================================

// 覆盖:评审 B M-4——PREFIX/BASE IRI 含空白/控制字符 → Parse 错误
#[test]
fn spq001h_prologue_iri_rejects_whitespace_control() {
    // 空格
    assert!(
        parse_query("PREFIX ex: <http://x y>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err(),
        "IRI 含空格应 Parse 错误"
    );
    // 制表符
    assert!(
        parse_query("PREFIX ex: <http://x\ty>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err(),
        "IRI 含制表符应 Parse 错误"
    );
    // 控制字符（0x01）
    assert!(
        parse_query("PREFIX ex: <http://x\u{1}y>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err(),
        "IRI 含控制字符应 Parse 错误"
    );
    // DEL（0x7F）
    assert!(
        parse_query("PREFIX ex: <http://x\u{7f}y>\nSELECT ?s WHERE { ?s ex:foo ?o }").is_err(),
        "IRI 含 DEL 应 Parse 错误"
    );
    // BASE 同款
    assert!(
        parse_query("BASE <http://x y>\nSELECT ?s WHERE { ?s <a> ?o }").is_err(),
        "BASE IRI 含空格应 Parse 错误"
    );
}

// 覆盖:评审 B M-4 防误伤——非 ASCII 合法字符（中文 IRI）放行
#[test]
fn spq001h2_prologue_iri_non_ascii_allowed() {
    let q = parse_query("PREFIX ex: <http://e/中文>\nSELECT ?s WHERE { ?s ex:角色 ?o }")
        .expect("中文 IRI 应解析成功（不误伤非 ASCII 合法字符）");
    let GroupGraphPattern::Bgp(pats) = &q.pattern else {
        panic!("应为 BGP")
    };
    assert!(
        matches!(&pats[0].p, PredicatePat::Iri(i) if i == "http://e/中文角色"),
        "ex: 前缀应展开为含中文的 http://e/中文"
    );
}

// ============================================================================
// #债36（P1-I T3 补丁轮）：RDF 1.1 §3.3 plain literal ≡ xsd:string——查询侧
// 字面量 pattern/表达式与摄入侧同一 canonical（datatype None = simple literal）。
// ============================================================================

// 覆盖:#债36 查询侧归一——BGP 字面量 pattern `"foo"^^xsd:string` 与 `"foo"` 同 canonical
#[test]
fn spq001f_xsd_string_pattern_canonical() {
    let typed = parse_query(
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\nSELECT * WHERE { ?s ?p \"foo\"^^xsd:string }",
    )
    .unwrap();
    let plain = parse_query("SELECT * WHERE { ?s ?p \"foo\" }").unwrap();
    let GroupGraphPattern::Bgp(tp) = &typed.pattern else {
        panic!("应为 BGP")
    };
    let GroupGraphPattern::Bgp(pp) = &plain.pattern else {
        panic!("应为 BGP")
    };
    assert!(
        matches!(&tp[0].o, TermPat::Literal(lex, dt, lang, None) if lex == "foo" && dt.is_none() && lang.is_none()),
        "xsd:string pattern 应归一为 datatype None（#债36）"
    );
    assert_eq!(tp[0].o, pp[0].o, "typed/plain pattern 应同一 canonical");
}

// 覆盖:#债36 查询侧归一——FILTER 表达式字面量同款（FILTER(?x = "foo"^^xsd:string)）
#[test]
fn spq001g_xsd_string_filter_literal_canonical() {
    let q = parse_query(
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\nSELECT * WHERE { ?s ?p ?x . FILTER(?x = \"foo\"^^xsd:string) }",
    )
    .unwrap();
    // 沿 pattern 树找 Eq 表达式，断言右操作数字面量 datatype 已归一 None
    fn find_eq(g: &GroupGraphPattern) -> Option<&Expr> {
        match g {
            GroupGraphPattern::Filter { expr, .. } => Some(expr),
            GroupGraphPattern::Sequence(parts) => parts.iter().find_map(find_eq),
            _ => None,
        }
    }
    let Some(Expr::Eq(_, rhs)) = find_eq(&q.pattern) else {
        panic!("应含 Eq FILTER")
    };
    let Expr::Term(rena_rdf::term::Term::Literal(l)) = rhs.as_ref() else {
        panic!("Eq 右操作数应为字面量")
    };
    assert_eq!(l.lexical, "foo");
    assert!(
        l.datatype.is_none(),
        "FILTER 字面量应归一为 datatype None（#债36）"
    );
}

// 覆盖:批 J T5 评审 M-2（SPARQL 1.1 文法 DataBlockValue ::= iri | RDFLiteral |
// NumericLiteral | BooleanLiteral）——VALUES 布尔字面量解析正例：true/false →
// "true"/"false"^^xsd:boolean typed literal（修复前落 parse_term 前缀名展开报
// "cannot expand: true"；红绿证据：not-not.rq 1.2 锚 expression#not-not 转绿，
// 见 w3c_sparql12_suite conf12_004 披露报告）
#[test]
fn spq_j_values_boolean_literal() {
    let q = parse_query("SELECT ?v WHERE { VALUES ?v { true false } }").unwrap();
    match q.pattern {
        GroupGraphPattern::Values { vars, rows } => {
            assert_eq!(vars, vec!["v".to_string()]);
            let want = [
                (
                    "true",
                    Some("http://www.w3.org/2001/XMLSchema#boolean".to_string()),
                ),
                (
                    "false",
                    Some("http://www.w3.org/2001/XMLSchema#boolean".to_string()),
                ),
            ];
            for (row, (lex, dt)) in rows.iter().zip(want.iter()) {
                assert_eq!(row.len(), 1, "单变量 VALUES 每行一项");
                match &row[0] {
                    Some(TermPat::Literal(l, d, lang, _dir)) => {
                        assert_eq!(l, lex, "布尔词法");
                        assert_eq!(d.as_ref().map(|n| n.0.clone()), *dt, "xsd:boolean datatype");
                        assert!(lang.is_none(), "无 lang 标签");
                    }
                    other => panic!("期望布尔 typed literal，实际 {other:?}"),
                }
            }
        }
        other => panic!("期望 Values 组模式，实际 {other:?}"),
    }
    // 多变量行形态 + 大写关键字 + UNDEF 混排
    let q2 =
        parse_query("SELECT ?a ?b WHERE { VALUES (?a ?b) { (TRUE false) (UNDEF TRUE) } }").unwrap();
    match q2.pattern {
        GroupGraphPattern::Values { vars, rows } => {
            assert_eq!(vars, vec!["a".to_string(), "b".to_string()]);
            assert_eq!(rows.len(), 2);
        }
        other => panic!("期望 Values 组模式，实际 {other:?}"),
    }
}

// 覆盖:批 J T5 评审 M-2 非法形态——VALUES 行项必须为 DataBlockValue：
// 变量（非 UNDEF）与不可展开裸词均 Parse 拒绝（不 panic）
#[test]
fn spq_j_values_boolean_invalid_forms() {
    for src in [
        // 变量不是 DataBlockValue（SPARQL 1.1 文法硬约束）
        "SELECT ?v WHERE { VALUES ?v { ?x } }",
        // 裸词非关键字非前缀名 → 不可展开（cannot expand）
        "SELECT ?v WHERE { VALUES ?v { tru } }",
        // 布尔关键字拼接词素非关键字（词边界）：true1 属 PN_LOCAL 需前缀展开 → 拒绝
        "SELECT ?v WHERE { VALUES ?v { true1 } }",
    ] {
        let err = parse_query(src).unwrap_err();
        assert!(
            matches!(err, QueryError::Parse(_)),
            "期望 Parse 拒绝 {src}，实际 {err:?}"
        );
    }
}

// 覆盖:批 J T5 评审 M-2 NumericLiteral 核查——`1e3`（DOUBLE 指数形态）与 `.5`
//（DECIMAL 点起首形态）此前止于数字段/落前缀名展开报错，修复后按正确 datatype
// 解析；`-0.5` 为既有覆盖回归锁
#[test]
fn spq_j_values_numeric_literal_forms() {
    let q = parse_query("SELECT ?v WHERE { VALUES ?v { 1e3 .5 -0.5 1.5E-2 } }").unwrap();
    match q.pattern {
        GroupGraphPattern::Values { rows, .. } => {
            let want = [
                ("1e3", "http://www.w3.org/2001/XMLSchema#double"),
                (".5", "http://www.w3.org/2001/XMLSchema#decimal"),
                ("-0.5", "http://www.w3.org/2001/XMLSchema#decimal"),
                ("1.5E-2", "http://www.w3.org/2001/XMLSchema#double"),
            ];
            assert_eq!(rows.len(), want.len(), "四行解析齐备");
            for (row, (lex, dt)) in rows.iter().zip(want.iter()) {
                match &row[0] {
                    Some(TermPat::Literal(l, d, _, _)) => {
                        assert_eq!(l, lex, "数值词法");
                        assert_eq!(
                            d.as_ref().map(|n| n.0.as_str()),
                            Some(*dt),
                            "{lex} 的 datatype"
                        );
                    }
                    other => panic!("期望数值 typed literal，实际 {other:?}"),
                }
            }
        }
        other => panic!("期望 Values 组模式，实际 {other:?}"),
    }
}
