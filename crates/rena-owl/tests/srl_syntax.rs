//! SRL-001~022 L1 行为锁（批 S T2，ADR-S2）——SRL 解析器逐锚锁
//!
//! 负语法锚 = 逐套件负文件命名锚定（syntax-*-bad-NN 语义点）；正形态锚 = 结构断言
//! （AST 层面钉版，非「解析不报错」级弱断言）。套件全量绿由 conf_srl12 runner 承担
//! （w3c_srl12_suite.rs），本文件锁「为什么拒/解出什么」。

use rena_owl::srl::{
    parse_ruleset, AnnPat, BodyElt, Expr, GNode, Path, Pred, ReifierId, SrlBlock, Verb,
};

fn parse(text: &str) -> rena_owl::srl::SrlRuleSet {
    parse_ruleset(text).unwrap_or_else(|e| panic!("应解析成功: {e}\n---\n{text}"))
}

fn parse_err(text: &str) -> String {
    match parse_ruleset(text) {
        Ok(_) => panic!("应拒绝却通过:\n{text}"),
        Err(e) => e.to_string(),
    }
}

/// 覆盖：SRL-001 序曲四件——BASE 覆写+相对 IRI 解析 / PREFIX 同名覆写 /
/// VERSION 记录 / IMPORTS 记录不取（ADR-S2：装载面记 IRI 不抓取）
#[test]
fn srl001_prologue_forms() {
    let rs = parse(
        r#"
BASE <http://example/base1>
PREFIX : <http://example/old/>
BASE <http://example/base2/sub/>
PREFIX : <http://example/>
VERSION "1.2"
IMPORTS <http://example/other-rules>
IMPORTS :lib
DATA { :s :p <rel/thing> }
"#,
    );
    assert_eq!(rs.base.as_deref(), Some("http://example/base2/sub/"));
    assert_eq!(
        rs.prefixes.iter().find(|(p, _)| p.is_empty()).unwrap().1,
        "http://example/",
        "同名前缀后者覆写"
    );
    assert_eq!(rs.version.as_deref(), Some("1.2"));
    assert_eq!(
        rs.imports,
        vec![
            "http://example/other-rules".to_string(),
            "http://example/lib".to_string()
        ]
    );
    // 相对 IRI 以最终 BASE 解析
    let SrlBlock::Data(rows) = &rs.blocks[0] else {
        panic!("应为 DATA 块")
    };
    let GNode::Iri(o) = &rows[0].o else {
        panic!("宾语应为 IRI")
    };
    assert_eq!(o.0, "http://example/base2/sub/rel/thing");
}

/// 覆盖：SRL-002 空规则集合法 + 空 DATA 块 + 空 RULE/IF 体（ruleset-structure-01/04 锚）
#[test]
fn srl002_empty_forms() {
    let rs = parse("");
    assert!(rs.blocks.is_empty());
    let rs = parse("DATA {}\nRULE {} WHERE {}\nIF {} THEN {}");
    assert_eq!(rs.blocks.len(), 3);
}

/// 覆盖：SRL-003 RULE/IF 对偶 + GROUND 体标志双面 + FOR 子句移除拒收
#[test]
fn srl003_rule_duality_ground_flag_and_for_removed() {
    let rs = parse(
        r#"
PREFIX : <http://example/>
RULE :r1 {} WHERE GROUND { }
IF :r2 GROUND {} THEN { ?x :derived true }
IF {} THEN {}
"#,
    );
    assert_eq!(rs.blocks.len(), 3);
    let SrlBlock::Rule(r1) = &rs.blocks[0] else {
        panic!("块0应为规则")
    };
    assert_eq!(r1.id.as_deref(), Some("http://example/r1"));
    assert!(r1.body_ground_only, "WHERE GROUND 体标志置位");
    let SrlBlock::Rule(r2) = &rs.blocks[1] else {
        panic!("块1应为规则")
    };
    assert!(r2.body_ground_only, "IF 形 GROUND 在体前同样置位");
    assert_eq!(r2.head.len(), 1);
    let SrlBlock::Rule(r3) = &rs.blocks[2] else {
        panic!("块2应为规则")
    };
    assert!(!r3.body_ground_only);

    parse_err("PREFIX : <http://example/>\nRULE :r0 {} FOR ?this IN :that WHERE { }");
    parse_err("PREFIX : <http://example/>\nIF :r0 FOR ?this IN :that { } THEN { }");
}

/// 覆盖：SRL-004 负语法·规则截断族（rule-bad-01/02/03：EOF 于 RULE/头后/WHERE 后）
/// + 未声明前缀拒（rule-bad-04）
#[test]
fn srl004_truncation_and_undeclared_prefix() {
    parse_err("PREFIX : <http://example/>\nRULE");
    parse_err("PREFIX : <http://example/>\nRULE {}");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE");
    let e = parse_err("RULE {} WHERE {:s :p :o }");
    assert!(e.contains("前缀"), "未声明前缀报错须指认: {e}");
}

/// 覆盖：SRL-005 负语法·谓语位——`[]` 谓语拒（rule-bad-05）+ 字面量谓语拒（data-bad-03）
#[test]
fn srl005_predicate_position_guards() {
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE {:s [] :o }");
    parse_err("PREFIX : <http://example/>\nDATA { :s \"literal\" :o }");
}

/// 覆盖：SRL-006 负语法·NOT 体仅 triples+FILTER——嵌套 `{ NOT ... }` 块拒（rule-bad-06）
#[test]
fn srl006_not_body_restricted() {
    parse_err(
        "PREFIX : <http://example/>\nRULE {} WHERE {?s ?p ?o NOT { ?a ?b ?c { NOT ?d ?e ?f } } }",
    );
    // 对照：NOT 内 FILTER 合法（rule-elements-filter-03）
    parse("PREFIX : <http://example/>\nRULE { } WHERE { FILTER( true ) ?s ?p ?o NOT { ?x ?y ?o FILTER ( isURI(?s) ) } }");
}

/// 覆盖：SRL-007 DATA 三上下文硬约束——'a' 主/宾位拒（data-bad-01/02）+
/// 变量三位拒（data-bad-04/05/06）+ 变量 reifier 拒（data-bad-08）
#[test]
fn srl007_data_grounding_guards() {
    parse_err("PREFIX : <http://example/>\nDATA { a :p :o }");
    parse_err("PREFIX : <http://example/>\nDATA { :s :p a }");
    parse_err("PREFIX : <http://example/>\nDATA { :s :p ?o }");
    parse_err("PREFIX : <http://example/>\nDATA { :s ?p :o }");
    parse_err("PREFIX : <http://example/>\nDATA { ?s :p :o }");
    let e = parse_err("PREFIX : <http://example/>\nDATA { :s :p :o ~ ?r {| :p :z |} }");
    assert!(e.contains("DATA"), "变量 reifier 报错须指认上下文: {e}");
    // 对照：'a' 作 DATA 谓语合法（data-04）
    let rs = parse("PREFIX : <http://example/>\nDATA { :s a :T }");
    let SrlBlock::Data(rows) = &rs.blocks[0] else {
        panic!()
    };
    assert!(matches!(&rows[0].pred, Pred::A));
}

/// 覆盖：SRL-008 空注解块 `{| |}` 三面齐拒（data-bad-07 / pattern-bad-04 / template-bad-04）
#[test]
fn srl008_empty_annotation_block_rejected() {
    parse_err("PREFIX : <http://example/>\nDATA { :s :p :o ~:r {| |} }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { :s :p :o ~:r {| |} }");
    parse_err("PREFIX : <http://example/>\nRULE { :s :p :o ~:r {| |} } WHERE { ?a ?b ?c }");
}

/// 覆盖：SRL-009 词法尾点——`^^:datatype.` 局部名尾点成 DOT（data-bad-09）+
/// `1.` 十进尾点（data-bad-10）+ `_:b.` 标签尾点（data-bad-11）+
/// pattern 面对偶（terms-bad-02/03）
#[test]
fn srl009_trailing_dot_lexical_guards() {
    parse_err("PREFIX : <http://example/>\nDATA { :s :p \"xyx\"^^:datatype. . }");
    parse_err("PREFIX : <http://example/>\nDATA { :s :p 1. . }");
    parse_err("PREFIX : <http://example/>\nDATA { :s :p _:b. . }");
    parse_err("PREFIX : <http://example/>\nRULE { } WHERE { :s :p _:label. ; :q \"\" }");
    parse_err("PREFIX : <http://example/>\nRULE { } WHERE { :s :p 123. ; :q \"\" }");
    // 对照：尾点不消费的正确边界——`_:label.` 后 DOT 终结单语句合法
    parse("PREFIX : <http://example/>\nRULE { } WHERE { ?s :p _:b . }");
}

/// 覆盖：SRL-010 lang dir 大写拒（terms-bad-01 / pattern-bad-01 / template-bad-01，
/// 经 rena-rdf split_lang_dir 归一臂——方向值仅小写 ltr/rtl）
#[test]
fn srl010_lang_dir_case_guards() {
    parse_err("PREFIX : <http://example/>\nRULE { } WHERE { :s :p \"abc\"@en--LTR }");
    parse_err("PREFIX : <http://example/>\nDATA { :s :p \"abc\"@en--LTR }");
    parse_err("PREFIX : <http://example/>\nRULE { :s :p \"abc\"@en--LTR } WHERE { ?a ?b ?c }");
    // 对照：小写合法且 dir 入 AST
    let rs = parse("PREFIX : <http://example/>\nRULE { } WHERE { :s :p \"abc\"@en--ltr }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let GNode::Literal(l) = &ts[0].o else {
        panic!()
    };
    assert_eq!(l.lang.as_deref(), Some("en"));
    assert_eq!(l.dir, Some(rena_rdf::term::BaseDir::Ltr));
}

/// 覆盖：SRL-011 IRI 含空格拒（pattern-bad-02 / template-bad-02——IRIREF 禁字符
/// 预扫描回落 `<` 运算符臂后结构不成立）
#[test]
fn srl011_iri_with_space_rejected() {
    parse_err("PREFIX : <http://example/>\nRULE { } WHERE { <iri with space> :p \"abc\" }");
    parse_err(
        "PREFIX : <http://example/>\nRULE { <iri with space> :p \"abc\" } WHERE { ?a ?b ?c }",
    );
}

/// 覆盖：SRL-012 'a' 主语位拒（pattern-bad-03 / template-bad-03；谓语/宾语位合法对照
/// 见 srl007/pattern-02）
#[test]
fn srl012_a_as_subject_rejected() {
    parse_err("PREFIX : <http://example/>\nRULE { } WHERE { a :p \"abc\" }");
    parse_err("PREFIX : <http://example/>\nRULE { a :p \"abc\" } WHERE { ?a ?b ?c }");
    // 对照：'a' 谓语位（pattern-02）
    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { ?a a :T }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert!(matches!(&ts[0].pred, Pred::A));
}

/// 覆盖：SRL-013 模板位路径拒（template-bad-05 顶层 / template-bad-06 注解块内）
#[test]
fn srl013_template_path_rejected() {
    parse_err("PREFIX : <http://example/>\nRULE { :s :p1/:p2 :o } WHERE { ?a ?b ?c }");
    parse_err("PREFIX : <http://example/>\nRULE { :s :p :o {| :p1/:p2 :oz |} } WHERE { ?a ?b ?c }");
}

/// 覆盖：SRL-014 体位路径三形态（rule-paths-01/02/03：序列 / 逆+序列 / 'a' 成员）
#[test]
fn srl014_body_paths() {
    let rs = parse("PREFIX : <http://example/>\nRULE { } WHERE { :sx :p1/:p2 :o }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let Pred::Path(Path::Seq(ps)) = &ts[0].pred else {
        panic!("应为序列路径")
    };
    assert_eq!(ps.len(), 2);

    let rs = parse("PREFIX : <http://example/>\nRULE { } WHERE { ?x ^:p1/^:p2 ?o }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let Pred::Path(Path::Seq(ps)) = &ts[0].pred else {
        panic!()
    };
    assert!(matches!(&ps[0], Path::Inverse(_)));
    assert!(matches!(&ps[1], Path::Inverse(_)));

    let rs = parse("PREFIX : <http://example/>\nRULE { } WHERE { ?x :p1/a ?o }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let Pred::Path(Path::Seq(ps)) = &ts[0].pred else {
        panic!()
    };
    assert!(matches!(&ps[1], Path::A), "序列成员 'a' 保留");
}

/// 覆盖：SRL-015 注解/reifier 链全形态——多 reifier 段（pattern-11）+ 变量 reifier
/// （pattern-10）+ bnode 标签 reifier 与块内同名标签（pattern-12）+ 注解谓语多值
/// （pattern-08 / data-11）
#[test]
fn srl015_annotation_chains() {
    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { :s :p :o ~:r1 {| :q1 :z1 |} ~_:B {| :q1 :z1 |} }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    // [75] AnnotationPattern ::= ( Reifier | AnnotationBlock )*——`~r {| |}` 段 =
    // Reifier+Block 两目，双段共四目
    assert_eq!(ts[0].anns.len(), 4, "双 reifier 段 = 4 注解目");
    assert!(matches!(
        &ts[0].anns[0],
        AnnPat::Reifier(Some(ReifierId::Iri(_)))
    ));
    assert!(matches!(&ts[0].anns[1], AnnPat::Block(_)));
    assert!(matches!(
        &ts[0].anns[2],
        AnnPat::Reifier(Some(ReifierId::BNode(_)))
    ));
    assert!(matches!(&ts[0].anns[3], AnnPat::Block(_)));

    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { :s :p ?a ~ ?c1 {| ?b ?c2 |} }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert!(matches!(&ts[0].anns[0], AnnPat::Reifier(Some(ReifierId::Var(v))) if v == "c1"));

    // 注解块内多谓语多值 + 注解内字面量/lang/dir（pattern-08）
    let rs = parse(
        "PREFIX : <http://example/>\nRULE {} WHERE { :s :p :o {| ?b ?c , \"abc\", \"abc\"@en , \"abc\"@en--ltr ; :q2 1, true |} }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let AnnPat::Block(pos) = &ts[0].anns[0] else {
        panic!("裸块注解")
    };
    assert_eq!(pos.len(), 2, "双谓语");
    assert_eq!(pos[0].objects.len(), 4, "首谓语四值");
}

/// 覆盖：SRL-016 reified triple 与 triple term——语句级 reified block 脱糖为
/// 三元组+reifier 注解（[66] ReifiedTripleBlockPattern；pattern-13/14 锚）+
/// 宾语位 GNode::Reified 嵌套（[77]；pattern-15 锚）+ tt 体位含变量（pattern-16）
#[test]
fn srl016_reified_and_triple_term() {
    // 语句级：<< ?a ?b ?c ~:r >> = 三元组 (?a ?b ?c) + Reifier(:r) 注解
    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { << ?a ?b ?c ~:r >> }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert!(
        matches!(&ts[0].s, GNode::Var(_)),
        "reified 内部变量合法（体位）"
    );
    assert!(
        matches!(&ts[0].anns[0], AnnPat::Reifier(Some(ReifierId::Iri(_)))),
        "语句级 reified 脱糖携带 reifier 注解"
    );

    // 语句级 reified block + 续接属性表（pattern-15）：块脱糖为内层三元组 +
    // Reifier(None) 注解（fresh reifier），属性表落在 fresh reifier 主语上；
    // 其宾语位 `<< ?a ?b ?c >>` 为 GNode::Reified 嵌套
    let rs =
        parse("PREFIX : <http://example/>\nRULE {} WHERE { << :s :p :o >> :q << ?a ?b ?c  >> }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert_eq!(ts.len(), 2, "内层三元组 + 属性表三元组");
    assert!(matches!(&ts[0].anns[0], AnnPat::Reifier(None)));
    let GNode::BNode(reifier_label) = &ts[1].s else {
        panic!("属性表主语 = fresh reifier")
    };
    assert!(reifier_label.starts_with("_anon:"));
    assert!(matches!(&ts[1].o, GNode::Reified(_)), "宾语位 reified 节点");

    let rs =
        parse("PREFIX : <http://example/>\nRULE {} WHERE { <<( ?a ?b :o )>> :q <<( :s :p ?c )>> }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert!(matches!(&ts[0].s, GNode::TripleTerm(_)));
    assert!(matches!(&ts[0].o, GNode::TripleTerm(_)));
    // 谓语位变量仅体位（pattern-01 对照锚）：?b 谓语 + tt 内部 Verb::Var
    let GNode::TripleTerm(tt) = &ts[0].s else {
        panic!()
    };
    assert!(matches!(&tt.p, Verb::Var(_)));
}

/// 覆盖：SRL-017 collection/Nil/bnode plist——空表（pattern-17）/单值（18）/变量成员（19）/
/// 混合成员（20）/主语位（21~23）/plist 主语续接（26/27）/[] 宾语（27）
#[test]
fn srl017_collections_and_plists() {
    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { ?a :p () }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    assert!(matches!(&ts[0].o, GNode::Nil));

    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { (1 2 3) :p :z }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let GNode::Collection(items) = &ts[0].s else {
        panic!("主语 collection")
    };
    assert_eq!(items.len(), 3);

    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { [ ?b ?c ; :p :z ] :q [] }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let GNode::BNodePlist(pos) = &ts[0].s else {
        panic!("主语 plist")
    };
    assert_eq!(pos.len(), 2);
    // `[]` 宾语 = fresh ANON bnode（每现新名）
    assert!(matches!(&ts[0].o, GNode::BNode(ref l) if l.starts_with("_anon:")));
}

/// 覆盖：SRL-018 数字词法三形态（terms-10/11/12：double 指数 / integer / 负小数指数）
#[test]
fn srl018_numeric_lexicals() {
    let rs = parse(
        "PREFIX : <http://example/>\nRULE { } WHERE { ?s :p 123e+10 . ?s :q 123 . ?s :r -123.5e+10 }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let dt = |t: &GNode| match t {
        GNode::Literal(l) => l.datatype.as_ref().map(|d| d.0.clone()),
        _ => panic!("字面量"),
    };
    assert!(dt(&ts[0].o).unwrap().ends_with("#double"));
    assert!(dt(&ts[1].o).unwrap().ends_with("#integer"));
    let GNode::Literal(l) = &ts[2].o else {
        panic!()
    };
    assert_eq!(l.lexical, "-123.5e+10", "符号紧邻归并词法");
    assert!(l.datatype.as_ref().unwrap().0.ends_with("#double"));
}

/// 覆盖：SRL-019 字面量 datatype 归一——xsd:string → simple（#债36 归一对齐）
#[test]
fn srl019_literal_datatype_normalize() {
    let rs = parse("PREFIX : <http://example/>\nPREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\nRULE { } WHERE { ?s :p \"abc\"^^xsd:string }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Triples(ts) = &r.body[0] else {
        panic!()
    };
    let GNode::Literal(l) = &ts[0].o else {
        panic!()
    };
    assert!(l.datatype.is_none(), "xsd:string 摄入归一为 simple literal");
}

/// 覆盖：SRL-020 体元素四件——FILTER 前置/交错（filter-01/02）+ NOT 前置（not-02）+
/// NOT 内 plist（not-03）+ NOT 内注解（not-04）+ SET 赋值（eval-assign-02 形态锁）
#[test]
fn srl020_body_elements() {
    let rs = parse("PREFIX : <http://example/>\nRULE { } WHERE { FILTER( true ) ?s ?p ?o FILTER ( isURI(?s) ) }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    assert!(matches!(&r.body[0], BodyElt::Filter(_)));
    assert!(matches!(&r.body[1], BodyElt::Triples(_)));
    assert!(matches!(&r.body[2], BodyElt::Filter(_)));

    let rs = parse(
        "PREFIX : <http://example/>\nRULE { } WHERE { NOT { :a :b :c {| :saidBy :person |} } }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Not { body, .. } = &r.body[0] else {
        panic!()
    };
    assert_eq!(body.len(), 1);

    // SET 赋值（eval-assign-02 同形态）
    let rs = parse(
        "PREFIX : <http://example/>\nRULE { :s :p ?v1 } WHERE { :x :xv ?v SET( ?v1 := ?v + 1 ) }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Assign { var, expr } = &r.body[1] else {
        panic!("SET 赋值臂")
    };
    assert_eq!(var, "v1");
    assert!(matches!(expr, Expr::Add(_, _)));
}

/// 覆盖：SRL-021 表达式链全算符——关系/IN/NOT IN/算数/一元/内建/自定义调用/tt 表达式
#[test]
fn srl021_expression_chain() {
    let rs = parse(
        "PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?x FILTER( ?x + 1 * 2 > 3 && !(?x = 4) || ?x IN (1, 2, 3) ) }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Filter(e) = &r.body[1] else {
        panic!()
    };
    assert!(matches!(e, Expr::Or(_, _)));

    let rs = parse("PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?x FILTER( ?x NOT IN () ) }");
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Filter(e) = &r.body[1] else {
        panic!()
    };
    assert!(matches!(e, Expr::In { negated: true, list, .. } if list.is_empty()));

    // 内建 + 自定义 IRI 调用 + tt 表达式
    let rs = parse(
        "PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?x FILTER( CONCAT(STR(?x), :extra(?x), \"lit\") = \"ab\" ) }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Filter(Expr::Eq(l, _)) = &r.body[1] else {
        panic!()
    };
    let Expr::Builtin("CONCAT", args) = &**l else {
        panic!("CONCAT 内建")
    };
    assert_eq!(args.len(), 3);
    assert!(matches!(&args[1], Expr::Call(_, _)));

    let rs = parse(
        "PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?x FILTER( ?x = <<( :a :b :c )>> ) }",
    );
    let SrlBlock::Rule(r) = &rs.blocks[0] else {
        panic!()
    };
    let BodyElt::Filter(Expr::Eq(_, r)) = &r.body[1] else {
        panic!()
    };
    assert!(matches!(&**r, Expr::TripleTerm(_)));
}

/// 覆盖：SRL-022 深度护栏——表达式/嵌套超 MAX_DEPTH=128 拒（对齐 rena-sparql
/// MAX_EXPR_DEPTH 先例；Anti-DoS 面）
#[test]
fn srl022_depth_guard() {
    let mut deep = String::from("PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?x FILTER( ");
    for _ in 0..200 {
        deep.push_str("!( ");
    }
    deep.push_str("true");
    for _ in 0..200 {
        deep.push_str(" )");
    }
    deep.push_str(" ) }");
    let e = parse_err(&deep);
    assert!(e.contains("深度"), "深度报错须指认: {e}");
}

/// 覆盖：SPARQL 1.2 RL `GROUP` / `GROUND` 新语法 AST 结构与负语法拒收
#[test]
fn sparql12_rl_group_and_ground_syntax() {
    use rena_owl::srl::ast::{AggExpr, GroupElt};

    let rs = parse(
        r#"
PREFIX : <http://example/>
RULE { ?k :summary ?s } WHERE {
    GROUP BY ?k ?k2 {
        ?k :item ?v .
        FILTER(?v > 0) .
        SET(?w := ?v * 2) .
    } [ ?c := COUNT(*), ?dc := COUNT(DISTINCT *), ?vc := COUNT(?w), ?dvc := COUNT(DISTINCT ?w), ?s := SUM(?w), ?mn := MIN(?w), ?mx := MAX(?w) ]
    NOT GROUND { ?k :excluded true }
}
RULE { ?x :plain true } WHERE { GROUP { ?x :p ?o } [] . NOT { ?x :q ?o } }
"#,
    );
    assert_eq!(rs.blocks.len(), 2);
    let SrlBlock::Rule(r0) = &rs.blocks[0] else {
        panic!("块0应为规则")
    };
    let BodyElt::Group { keys, body, aggs } = &r0.body[0] else {
        panic!("首体元素应为 Group")
    };
    assert_eq!(keys, &vec!["k".to_string(), "k2".to_string()]);
    assert_eq!(body.len(), 3);
    assert!(matches!(body[0], GroupElt::Triples(_)));
    assert!(matches!(body[1], GroupElt::Filter(_)));
    assert!(matches!(body[2], GroupElt::Assign { ref var, .. } if var == "w"));
    assert_eq!(aggs.len(), 7);
    assert!(matches!(
        &aggs[0].agg,
        AggExpr::Count {
            distinct: false,
            arg: None
        }
    ));
    assert!(matches!(
        &aggs[1].agg,
        AggExpr::Count {
            distinct: true,
            arg: None
        }
    ));
    assert!(matches!(&aggs[2].agg, AggExpr::Count { distinct: false, arg: Some(v) } if v == "w"));
    assert!(matches!(&aggs[3].agg, AggExpr::Count { distinct: true, arg: Some(v) } if v == "w"));
    assert!(matches!(&aggs[4].agg, AggExpr::Sum { var } if var == "w"));
    assert!(matches!(&aggs[5].agg, AggExpr::Min { var } if var == "w"));
    assert!(matches!(&aggs[6].agg, AggExpr::Max { var } if var == "w"));
    assert!(matches!(
        r0.body[1],
        BodyElt::Not {
            ground_only: true,
            ..
        }
    ));

    let SrlBlock::Rule(r1) = &rs.blocks[1] else {
        panic!("块1应为规则")
    };
    assert!(matches!(
        &r1.body[0],
        BodyElt::Group { keys, aggs, .. } if keys.is_empty() && aggs.is_empty()
    ));
    assert!(matches!(
        r1.body[1],
        BodyElt::Not {
            ground_only: false,
            ..
        }
    ));

    // 旧关键字与非法 GROUP 语法拒收
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE DATA { ?s :p ?o }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { ?s :p ?o . NOT DATA { ?s :q ?o } }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { GROUP BY { ?s ?p ?o } [] }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { GROUP { ?s ?p ?o } }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { GROUP { NOT { ?s ?p ?o } } [] }");
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { GROUP { ?s ?p ?o } [ ?n := SUM(*) ] }");
    parse_err(
        "PREFIX : <http://example/>\nRULE {} WHERE { GROUP { ?s ?p ?o } [ ?n := COUNT(*), ] }",
    );
    parse_err("PREFIX : <http://example/>\nRULE {} WHERE { ?s ?p ?o FILTER(COUNT(?o) > 0) }");
}
