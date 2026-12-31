//! OWL 2 RL/RDF 规则库（W3C owl2-profiles §4.3 Table 4-9，78 条实数——ADR-G1 取证 1）。
//! 逐条语义以规范 HTML 原文抽取为准（附录 A 映射表）；LIST 缩写按规范 Table 3
//! 展开为 rdf:first/rdf:rest 三元组原子，固定链长 2/3 特化（ADR-G4）；
//! false 头部 → RuleHead::Conflict（ADR-G1）；eq-ref/eq-sym 默认惰化可配（ADR-G6）。

use crate::rule::{
    atom, clit, cnn, pos, v, vocab, BodyAtom, BuiltinAtom, LiteralCheck, RlConfig, Rule, RuleHead,
    RuleTerm, TripleAtom,
};

/// 规范规则 ID 全集（Table 4-9 归属顺序；ADR-G1 取证 1 程序化抽取逐字）
pub const OWL_RL_RULE_IDS: [&str; 78] = [
    // Table 4 The Semantics of Equality（9）
    "eq-ref",
    "eq-sym",
    "eq-trans",
    "eq-rep-s",
    "eq-rep-p",
    "eq-rep-o",
    "eq-diff1",
    "eq-diff2",
    "eq-diff3",
    // Table 5 The Semantics of Properties（20）
    "prp-ap",
    "prp-dom",
    "prp-rng",
    "prp-fp",
    "prp-ifp",
    "prp-irp",
    "prp-symp",
    "prp-asyp",
    "prp-trp",
    "prp-spo1",
    "prp-spo2",
    "prp-eqp1",
    "prp-eqp2",
    "prp-pdw",
    "prp-adp",
    "prp-inv1",
    "prp-inv2",
    "prp-key",
    "prp-npa1",
    "prp-npa2",
    // Table 6 The Semantics of Classes（19）
    "cls-thing",
    "cls-nothing1",
    "cls-nothing2",
    "cls-int1",
    "cls-int2",
    "cls-uni",
    "cls-com",
    "cls-svf1",
    "cls-svf2",
    "cls-avf",
    "cls-hv1",
    "cls-hv2",
    "cls-maxc1",
    "cls-maxc2",
    "cls-maxqc1",
    "cls-maxqc2",
    "cls-maxqc3",
    "cls-maxqc4",
    "cls-oo",
    // Table 7 The Semantics of Class Axioms（5）
    "cax-sco",
    "cax-eqc1",
    "cax-eqc2",
    "cax-dw",
    "cax-adc",
    // Table 8 The Semantics of Datatypes（5）
    "dt-type1",
    "dt-type2",
    "dt-eq",
    "dt-diff",
    "dt-not-type",
    // Table 9 The Semantics of Schema Vocabulary（20）
    "scm-cls",
    "scm-sco",
    "scm-eqc1",
    "scm-eqc2",
    "scm-op",
    "scm-dp",
    "scm-spo",
    "scm-eqp1",
    "scm-eqp2",
    "scm-dom1",
    "scm-dom2",
    "scm-rng1",
    "scm-rng2",
    "scm-hv",
    "scm-svf1",
    "scm-svf2",
    "scm-avf1",
    "scm-avf2",
    "scm-int",
    "scm-uni",
];

// —— 构造辅助 ——

pub(crate) fn rule(
    id: &'static str,
    spec_id: &'static str,
    body: Vec<BodyAtom>,
    head: Vec<TripleAtom>,
) -> Rule {
    Rule {
        id,
        spec_id,
        body,
        head: RuleHead::Triples(head),
    }
}

pub(crate) fn conflict(
    id: &'static str,
    spec_id: &'static str,
    body: Vec<BodyAtom>,
    focus: &'static str,
) -> Rule {
    Rule {
        id,
        spec_id,
        body,
        head: RuleHead::Conflict { focus },
    }
}

fn ty() -> RuleTerm {
    cnn(vocab::RDF_TYPE)
}
fn same() -> RuleTerm {
    cnn(vocab::OWL_SAMEAS)
}
fn sco() -> RuleTerm {
    cnn(vocab::RDFS_SUBCLASSOF)
}
fn spo() -> RuleTerm {
    cnn(vocab::RDFS_SUBPROPERTYOF)
}
fn eqc() -> RuleTerm {
    cnn(vocab::OWL_EQUIVALENTCLASS)
}
fn eqp() -> RuleTerm {
    cnn(vocab::OWL_EQUIVALENTPROPERTY)
}
fn first() -> RuleTerm {
    cnn(vocab::RDF_FIRST)
}
fn rest() -> RuleTerm {
    cnn(vocab::RDF_REST)
}
fn nil() -> RuleTerm {
    cnn(vocab::RDF_NIL)
}
fn thing() -> RuleTerm {
    cnn(vocab::OWL_THING)
}
fn nothing() -> RuleTerm {
    cnn(vocab::OWL_NOTHING)
}

/// LIST 链长 2 展开（规范 Table 3 逐字：first/rest/nil 三元组合取）
pub(crate) fn list2(l: RuleTerm, e1: RuleTerm, e2: RuleTerm, z: &'static str) -> Vec<BodyAtom> {
    vec![
        pos(l.clone(), first(), e1),
        pos(l, rest(), v(z)),
        pos(v(z), first(), e2),
        pos(v(z), rest(), nil()),
    ]
}

/// LIST 链长 3 展开
pub(crate) fn list3(
    l: RuleTerm,
    e1: RuleTerm,
    e2: RuleTerm,
    e3: RuleTerm,
    z2: &'static str,
    z3: &'static str,
) -> Vec<BodyAtom> {
    vec![
        pos(l.clone(), first(), e1),
        pos(l, rest(), v(z2)),
        pos(v(z2), first(), e2),
        pos(v(z2), rest(), v(z3)),
        pos(v(z3), first(), e3),
        pos(v(z3), rest(), nil()),
    ]
}

/// OWL RL 78 条 → 内部规则实例（92 实例全配置；默认惰化 eq-ref/eq-sym 后为 90）
pub fn owl_rl_rules(config: &RlConfig) -> Vec<Rule> {
    let mut rs: Vec<Rule> = Vec::new();

    // ===== Table 4 The Semantics of Equality（9 个规范 ID）=====
    if config.eq_reflexive {
        // eq-ref: T(?s,?p,?o) ⇒ T(?s,sameAs,?s) T(?p,sameAs,?p) T(?o,sameAs,?o)【默认惰化，ADR-G6】
        rs.push(rule(
            "eq-ref",
            "eq-ref",
            vec![pos(v("s"), v("p"), v("o"))],
            vec![
                atom(v("s"), same(), v("s")),
                atom(v("p"), same(), v("p")),
                atom(v("o"), same(), v("o")),
            ],
        ));
    }
    if config.eq_symmetric {
        // eq-sym: T(?x,sameAs,?y) ⇒ T(?y,sameAs,?x)【默认惰化，ADR-G6】
        rs.push(rule(
            "eq-sym",
            "eq-sym",
            vec![pos(v("x"), same(), v("y"))],
            vec![atom(v("y"), same(), v("x"))],
        ));
    }
    rs.push(rule(
        "eq-trans",
        "eq-trans",
        vec![pos(v("x"), same(), v("y")), pos(v("y"), same(), v("z"))],
        vec![atom(v("x"), same(), v("z"))],
    ));
    rs.push(rule(
        "eq-rep-s",
        "eq-rep-s",
        vec![pos(v("s"), same(), v("s2")), pos(v("s"), v("p"), v("o"))],
        vec![atom(v("s2"), v("p"), v("o"))],
    ));
    rs.push(rule(
        "eq-rep-p",
        "eq-rep-p",
        vec![pos(v("p"), same(), v("p2")), pos(v("s"), v("p"), v("o"))],
        vec![atom(v("s"), v("p2"), v("o"))],
    ));
    rs.push(rule(
        "eq-rep-o",
        "eq-rep-o",
        vec![pos(v("o"), same(), v("o2")), pos(v("s"), v("p"), v("o"))],
        vec![atom(v("s"), v("p"), v("o2"))],
    ));
    rs.push(conflict(
        "eq-diff1",
        "eq-diff1",
        vec![
            pos(v("x"), same(), v("y")),
            pos(v("x"), cnn(vocab::OWL_DIFFERENTFROM), v("y")),
        ],
        "x",
    ));
    // eq-diff2（AllDifferent members，链长 2 特化：i=1,j=2 对）
    let mut body = vec![
        pos(v("x"), ty(), cnn(vocab::OWL_ALLDIFFERENT)),
        pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
    ];
    body.extend(list2(v("l"), v("z1"), v("z2"), "zl"));
    body.push(pos(v("z1"), same(), v("z2")));
    rs.push(conflict("eq-diff2-l2", "eq-diff2", body, "z1"));
    // eq-diff3（AllDifferent distinctMembers，链长 2 特化）
    let mut body = vec![
        pos(v("x"), ty(), cnn(vocab::OWL_ALLDIFFERENT)),
        pos(v("x"), cnn(vocab::OWL_DISTINCTMEMBERS), v("l")),
    ];
    body.extend(list2(v("l"), v("z1"), v("z2"), "zl"));
    body.push(pos(v("z1"), same(), v("z2")));
    rs.push(conflict("eq-diff3-l2", "eq-diff3", body, "z1"));

    // ===== Table 5 The Semantics of Properties（20 个规范 ID）=====
    // prp-ap: 空体 run-once，对每个内建标注属性产 T(ap, type, AnnotationProperty)
    rs.push(rule(
        "prp-ap",
        "prp-ap",
        vec![],
        vocab::BUILTIN_ANNOTATION_PROPERTIES
            .iter()
            .map(|ap| atom(cnn(ap), ty(), cnn(vocab::OWL_ANNOTATIONPROPERTY)))
            .collect(),
    ));
    rs.push(rule(
        "prp-dom",
        "prp-dom",
        vec![
            pos(v("p"), cnn(vocab::RDFS_DOMAIN), v("c")),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("x"), ty(), v("c"))],
    ));
    rs.push(rule(
        "prp-rng",
        "prp-rng",
        vec![
            pos(v("p"), cnn(vocab::RDFS_RANGE), v("c")),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("y"), ty(), v("c"))],
    ));
    rs.push(rule(
        "prp-fp",
        "prp-fp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_FUNCTIONALPROPERTY)),
            pos(v("x"), v("p"), v("y1")),
            pos(v("x"), v("p"), v("y2")),
        ],
        vec![atom(v("y1"), same(), v("y2"))],
    ));
    rs.push(rule(
        "prp-ifp",
        "prp-ifp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_INVERSEFUNCTIONALPROPERTY)),
            pos(v("x1"), v("p"), v("y")),
            pos(v("x2"), v("p"), v("y")),
        ],
        vec![atom(v("x1"), same(), v("x2"))],
    ));
    rs.push(conflict(
        "prp-irp",
        "prp-irp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_IRREFLEXIVEPROPERTY)),
            pos(v("x"), v("p"), v("x")),
        ],
        "x",
    ));
    rs.push(rule(
        "prp-symp",
        "prp-symp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_SYMMETRICPROPERTY)),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("y"), v("p"), v("x"))],
    ));
    rs.push(conflict(
        "prp-asyp",
        "prp-asyp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_ASYMMETRICPROPERTY)),
            pos(v("x"), v("p"), v("y")),
            pos(v("y"), v("p"), v("x")),
        ],
        "x",
    ));
    rs.push(rule(
        "prp-trp",
        "prp-trp",
        vec![
            pos(v("p"), ty(), cnn(vocab::OWL_TRANSITIVEPROPERTY)),
            pos(v("x"), v("p"), v("y")),
            pos(v("y"), v("p"), v("z")),
        ],
        vec![atom(v("x"), v("p"), v("z"))],
    ));
    rs.push(rule(
        "prp-spo1",
        "prp-spo1",
        vec![pos(v("p1"), spo(), v("p2")), pos(v("x"), v("p1"), v("y"))],
        vec![atom(v("x"), v("p2"), v("y"))],
    ));
    // prp-spo2（propertyChainAxiom，链长 2/3 特化，ADR-G4）
    let mut body = vec![pos(v("p"), cnn(vocab::OWL_PROPERTYCHAINAXIOM), v("l"))];
    body.extend(list2(v("l"), v("p1"), v("p2"), "zl"));
    body.extend([
        pos(v("x"), v("p1"), v("y1")),
        pos(v("y1"), v("p2"), v("y2")),
    ]);
    rs.push(rule(
        "prp-spo2-l2",
        "prp-spo2",
        body,
        vec![atom(v("x"), v("p"), v("y2"))],
    ));
    let mut body = vec![pos(v("p"), cnn(vocab::OWL_PROPERTYCHAINAXIOM), v("l"))];
    body.extend(list3(v("l"), v("p1"), v("p2"), v("p3"), "zl2", "zl3"));
    body.extend([
        pos(v("x"), v("p1"), v("y1")),
        pos(v("y1"), v("p2"), v("y2")),
        pos(v("y2"), v("p3"), v("y3")),
    ]);
    rs.push(rule(
        "prp-spo2-l3",
        "prp-spo2",
        body,
        vec![atom(v("x"), v("p"), v("y3"))],
    ));
    rs.push(rule(
        "prp-eqp1",
        "prp-eqp1",
        vec![pos(v("p1"), eqp(), v("p2")), pos(v("x"), v("p1"), v("y"))],
        vec![atom(v("x"), v("p2"), v("y"))],
    ));
    rs.push(rule(
        "prp-eqp2",
        "prp-eqp2",
        vec![pos(v("p1"), eqp(), v("p2")), pos(v("x"), v("p2"), v("y"))],
        vec![atom(v("x"), v("p1"), v("y"))],
    ));
    rs.push(conflict(
        "prp-pdw",
        "prp-pdw",
        vec![
            pos(v("p1"), cnn(vocab::OWL_PROPERTYDISJOINTWITH), v("p2")),
            pos(v("x"), v("p1"), v("y")),
            pos(v("x"), v("p2"), v("y")),
        ],
        "x",
    ));
    // prp-adp（AllDisjointProperties members，链长 2 特化）
    let mut body = vec![
        pos(v("x"), ty(), cnn(vocab::OWL_ALLDISJOINTPROPERTIES)),
        pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
    ];
    body.extend(list2(v("l"), v("p1"), v("p2"), "zl"));
    body.extend([pos(v("u"), v("p1"), v("w")), pos(v("u"), v("p2"), v("w"))]);
    rs.push(conflict("prp-adp-l2", "prp-adp", body, "u"));
    rs.push(rule(
        "prp-inv1",
        "prp-inv1",
        vec![
            pos(v("p1"), cnn(vocab::OWL_INVERSEOF), v("p2")),
            pos(v("x"), v("p1"), v("y")),
        ],
        vec![atom(v("y"), v("p2"), v("x"))],
    ));
    rs.push(rule(
        "prp-inv2",
        "prp-inv2",
        vec![
            pos(v("p1"), cnn(vocab::OWL_INVERSEOF), v("p2")),
            pos(v("y"), v("p2"), v("x")),
        ],
        vec![atom(v("x"), v("p1"), v("y"))],
    ));
    // prp-key（hasKey，链长 1/2 特化）
    rs.push(rule(
        "prp-key-l1",
        "prp-key",
        vec![
            pos(v("c"), cnn(vocab::OWL_HASKEY), v("u")),
            pos(v("u"), first(), v("p1")),
            pos(v("u"), rest(), nil()),
            pos(v("x"), ty(), v("c")),
            pos(v("x"), v("p1"), v("z1")),
            pos(v("y"), ty(), v("c")),
            pos(v("y"), v("p1"), v("z1")),
        ],
        vec![atom(v("x"), same(), v("y"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_HASKEY), v("u"))];
    body.extend(list2(v("u"), v("p1"), v("p2"), "zl"));
    body.extend([
        pos(v("x"), ty(), v("c")),
        pos(v("x"), v("p1"), v("z1")),
        pos(v("x"), v("p2"), v("z2")),
        pos(v("y"), ty(), v("c")),
        pos(v("y"), v("p1"), v("z1")),
        pos(v("y"), v("p2"), v("z2")),
    ]);
    rs.push(rule(
        "prp-key-l2",
        "prp-key",
        body,
        vec![atom(v("x"), same(), v("y"))],
    ));
    rs.push(conflict(
        "prp-npa1",
        "prp-npa1",
        vec![
            pos(v("x"), cnn(vocab::OWL_SOURCEINDIVIDUAL), v("i1")),
            pos(v("x"), cnn(vocab::OWL_ASSERTIONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_TARGETINDIVIDUAL), v("i2")),
            pos(v("i1"), v("p"), v("i2")),
        ],
        "x",
    ));
    rs.push(conflict(
        "prp-npa2",
        "prp-npa2",
        vec![
            pos(v("x"), cnn(vocab::OWL_SOURCEINDIVIDUAL), v("i")),
            pos(v("x"), cnn(vocab::OWL_ASSERTIONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_TARGETVALUE), v("lt")),
            pos(v("i"), v("p"), v("lt")),
        ],
        "x",
    ));

    // ===== Table 6 The Semantics of Classes（19 个规范 ID）=====
    rs.push(rule(
        "cls-thing",
        "cls-thing",
        vec![],
        vec![atom(thing(), ty(), cnn(vocab::OWL_CLASS))],
    ));
    rs.push(rule(
        "cls-nothing1",
        "cls-nothing1",
        vec![],
        vec![atom(nothing(), ty(), cnn(vocab::OWL_CLASS))],
    ));
    rs.push(conflict(
        "cls-nothing2",
        "cls-nothing2",
        vec![pos(v("x"), ty(), nothing())],
        "x",
    ));
    // cls-int1（intersectionOf ⇒ 成员类型交，链长 2/3 特化）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.extend([pos(v("y"), ty(), v("c1")), pos(v("y"), ty(), v("c2"))]);
    rs.push(rule(
        "cls-int1-l2",
        "cls-int1",
        body,
        vec![atom(v("y"), ty(), v("c"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    body.extend([
        pos(v("y"), ty(), v("c1")),
        pos(v("y"), ty(), v("c2")),
        pos(v("y"), ty(), v("c3")),
    ]);
    rs.push(rule(
        "cls-int1-l3",
        "cls-int1",
        body,
        vec![atom(v("y"), ty(), v("c"))],
    ));
    // cls-int2（交成员反推，多头合取）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.push(pos(v("y"), ty(), v("c")));
    rs.push(rule(
        "cls-int2-l2",
        "cls-int2",
        body,
        vec![atom(v("y"), ty(), v("c1")), atom(v("y"), ty(), v("c2"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    body.push(pos(v("y"), ty(), v("c")));
    rs.push(rule(
        "cls-int2-l3",
        "cls-int2",
        body,
        vec![
            atom(v("y"), ty(), v("c1")),
            atom(v("y"), ty(), v("c2")),
            atom(v("y"), ty(), v("c3")),
        ],
    ));
    // cls-uni（unionOf 成员 ⇒ 并，按成员位拆实例——Horn 头合取语义，ADR-G4）
    //（适配：任务书原文按 pick 索引分支，此处与 cls-oo 同形按（实例名, 成员变量）直列，实例 ID 不变）
    for (name, member) in [("cls-uni-l2a", "c1"), ("cls-uni-l2b", "c2")] {
        let mut body = vec![pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l"))];
        body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
        body.push(pos(v("y"), ty(), v(member)));
        rs.push(rule(
            name,
            "cls-uni",
            body,
            vec![atom(v("y"), ty(), v("c"))],
        ));
    }
    for (name, member) in [
        ("cls-uni-l3a", "c1"),
        ("cls-uni-l3b", "c2"),
        ("cls-uni-l3c", "c3"),
    ] {
        let mut body = vec![pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l"))];
        body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
        body.push(pos(v("y"), ty(), v(member)));
        rs.push(rule(
            name,
            "cls-uni",
            body,
            vec![atom(v("y"), ty(), v("c"))],
        ));
    }
    rs.push(conflict(
        "cls-com",
        "cls-com",
        vec![
            pos(v("c1"), cnn(vocab::OWL_COMPLEMENTOF), v("c2")),
            pos(v("x"), ty(), v("c1")),
            pos(v("x"), ty(), v("c2")),
        ],
        "x",
    ));
    rs.push(rule(
        "cls-svf1",
        "cls-svf1",
        vec![
            pos(v("x"), cnn(vocab::OWL_SOMEVALUESFROM), v("y")),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), v("p"), v("w")),
            pos(v("w"), ty(), v("y")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));
    rs.push(rule(
        "cls-svf2",
        "cls-svf2",
        vec![
            pos(v("x"), cnn(vocab::OWL_SOMEVALUESFROM), thing()),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), v("p"), v("w")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));
    rs.push(rule(
        "cls-avf",
        "cls-avf",
        vec![
            pos(v("x"), cnn(vocab::OWL_ALLVALUESFROM), v("y")),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("w")),
        ],
        vec![atom(v("w"), ty(), v("y"))],
    ));
    rs.push(rule(
        "cls-hv1",
        "cls-hv1",
        vec![
            pos(v("x"), cnn(vocab::OWL_HASVALUE), v("y")),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), ty(), v("x")),
        ],
        vec![atom(v("u"), v("p"), v("y"))],
    ));
    rs.push(rule(
        "cls-hv2",
        "cls-hv2",
        vec![
            pos(v("x"), cnn(vocab::OWL_HASVALUE), v("y")),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), v("p"), v("y")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));
    // maxCardinality "0"/"1"^^xsd:nonNegativeInteger（规范 Table 6 逐字常量）
    let zero = clit("0", vocab::XSD_NONNEGATIVEINTEGER);
    let one = clit("1", vocab::XSD_NONNEGATIVEINTEGER);
    rs.push(conflict(
        "cls-maxc1",
        "cls-maxc1",
        vec![
            pos(v("x"), cnn(vocab::OWL_MAXCARDINALITY), zero.clone()),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y")),
        ],
        "u",
    ));
    rs.push(rule(
        "cls-maxc2",
        "cls-maxc2",
        vec![
            pos(v("x"), cnn(vocab::OWL_MAXCARDINALITY), one.clone()),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y1")),
            pos(v("u"), v("p"), v("y2")),
        ],
        vec![atom(v("y1"), same(), v("y2"))],
    ));
    rs.push(conflict(
        "cls-maxqc1",
        "cls-maxqc1",
        vec![
            pos(
                v("x"),
                cnn(vocab::OWL_MAXQUALIFIEDCARDINALITY),
                zero.clone(),
            ),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_ONCLASS), v("c")),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y")),
            pos(v("y"), ty(), v("c")),
        ],
        "u",
    ));
    rs.push(conflict(
        "cls-maxqc2",
        "cls-maxqc2",
        vec![
            pos(
                v("x"),
                cnn(vocab::OWL_MAXQUALIFIEDCARDINALITY),
                zero.clone(),
            ),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_ONCLASS), thing()),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y")),
        ],
        "u",
    ));
    rs.push(rule(
        "cls-maxqc3",
        "cls-maxqc3",
        vec![
            pos(v("x"), cnn(vocab::OWL_MAXQUALIFIEDCARDINALITY), one.clone()),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_ONCLASS), v("c")),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y1")),
            pos(v("y1"), ty(), v("c")),
            pos(v("u"), v("p"), v("y2")),
            pos(v("y2"), ty(), v("c")),
        ],
        vec![atom(v("y1"), same(), v("y2"))],
    ));
    rs.push(rule(
        "cls-maxqc4",
        "cls-maxqc4",
        vec![
            pos(v("x"), cnn(vocab::OWL_MAXQUALIFIEDCARDINALITY), one.clone()),
            pos(v("x"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("x"), cnn(vocab::OWL_ONCLASS), thing()),
            pos(v("u"), ty(), v("x")),
            pos(v("u"), v("p"), v("y1")),
            pos(v("u"), v("p"), v("y2")),
        ],
        vec![atom(v("y1"), same(), v("y2"))],
    ));
    // cls-oo（oneOf 枚举成员，按成员位拆实例，链长 2/3 特化）
    for (name, member) in [("cls-oo-l2a", "c1"), ("cls-oo-l2b", "c2")] {
        let mut body = vec![pos(v("c"), cnn(vocab::OWL_ONEOF), v("l"))];
        body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
        rs.push(rule(
            name,
            "cls-oo",
            body,
            vec![atom(v(member), ty(), v("c"))],
        ));
    }
    for (name, member) in [
        ("cls-oo-l3a", "c1"),
        ("cls-oo-l3b", "c2"),
        ("cls-oo-l3c", "c3"),
    ] {
        let mut body = vec![pos(v("c"), cnn(vocab::OWL_ONEOF), v("l"))];
        body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
        rs.push(rule(
            name,
            "cls-oo",
            body,
            vec![atom(v(member), ty(), v("c"))],
        ));
    }

    // ===== Table 7 The Semantics of Class Axioms（5 个规范 ID）=====
    rs.push(rule(
        "cax-sco",
        "cax-sco",
        vec![pos(v("c1"), sco(), v("c2")), pos(v("x"), ty(), v("c1"))],
        vec![atom(v("x"), ty(), v("c2"))],
    ));
    rs.push(rule(
        "cax-eqc1",
        "cax-eqc1",
        vec![pos(v("c1"), eqc(), v("c2")), pos(v("x"), ty(), v("c1"))],
        vec![atom(v("x"), ty(), v("c2"))],
    ));
    rs.push(rule(
        "cax-eqc2",
        "cax-eqc2",
        vec![pos(v("c1"), eqc(), v("c2")), pos(v("x"), ty(), v("c2"))],
        vec![atom(v("x"), ty(), v("c1"))],
    ));
    rs.push(conflict(
        "cax-dw",
        "cax-dw",
        vec![
            pos(v("c1"), cnn(vocab::OWL_DISJOINTWITH), v("c2")),
            pos(v("x"), ty(), v("c1")),
            pos(v("x"), ty(), v("c2")),
        ],
        "x",
    ));
    // cax-adc（AllDisjointClasses members，链长 2 特化：i=1,j=2 对）
    let mut body = vec![
        pos(v("x"), ty(), cnn(vocab::OWL_ALLDISJOINTCLASSES)),
        pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
    ];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.extend([pos(v("z"), ty(), v("c1")), pos(v("z"), ty(), v("c2"))]);
    rs.push(conflict("cax-adc-l2", "cax-adc", body, "z"));

    // ===== Table 8 The Semantics of Datatypes（5 个规范 ID，ADR-G1 内建谓词）=====
    // dt-type1: 空体 run-once，对每个受支持 datatype 产 T(dt, type, rdfs:Datatype)
    rs.push(rule(
        "dt-type1",
        "dt-type1",
        vec![],
        vocab::SUPPORTED_DATATYPES
            .iter()
            .map(|dt| atom(cnn(dt), ty(), cnn(vocab::RDFS_DATATYPE)))
            .collect(),
    ));
    rs.push(rule(
        "dt-type2",
        "dt-type2",
        vec![
            pos(v("s"), v("p"), v("o")),
            BodyAtom::Builtin(BuiltinAtom::LiteralType {
                lit: "o",
                dt: "dt",
                check: LiteralCheck::WellTyped,
            }),
        ],
        vec![atom(v("o"), ty(), v("dt"))],
    ));
    rs.push(rule(
        "dt-eq",
        "dt-eq",
        vec![
            pos(v("s1"), v("p1"), v("o1")),
            pos(v("s2"), v("p2"), v("o2")),
            BodyAtom::Builtin(BuiltinAtom::SameValue { a: "o1", b: "o2" }),
        ],
        vec![atom(v("o1"), same(), v("o2"))],
    ));
    rs.push(rule(
        "dt-diff",
        "dt-diff",
        vec![
            pos(v("s1"), v("p1"), v("o1")),
            pos(v("s2"), v("p2"), v("o2")),
            BodyAtom::Builtin(BuiltinAtom::DifferentValue { a: "o1", b: "o2" }),
        ],
        vec![atom(v("o1"), cnn(vocab::OWL_DIFFERENTFROM), v("o2"))],
    ));
    rs.push(conflict(
        "dt-not-type",
        "dt-not-type",
        vec![
            pos(v("s"), v("p"), v("o")),
            BodyAtom::Builtin(BuiltinAtom::LiteralType {
                lit: "o",
                dt: "dt",
                check: LiteralCheck::IllTyped,
            }),
        ],
        "o",
    ));

    // ===== Table 9 The Semantics of Schema Vocabulary（20 个规范 ID）=====
    rs.push(rule(
        "scm-cls",
        "scm-cls",
        vec![pos(v("c"), ty(), cnn(vocab::OWL_CLASS))],
        vec![
            atom(v("c"), sco(), v("c")),
            atom(v("c"), eqc(), v("c")),
            atom(v("c"), sco(), thing()),
            atom(nothing(), sco(), v("c")),
        ],
    ));
    rs.push(rule(
        "scm-sco",
        "scm-sco",
        vec![pos(v("c1"), sco(), v("c2")), pos(v("c2"), sco(), v("c3"))],
        vec![atom(v("c1"), sco(), v("c3"))],
    ));
    // scm-eqc1 规范原文为双头（Table 9：c1 sco c2 与 c2 sco c1 双向），T4 评审修复轮
    // 补第二头反向 sco——equivalentClass 传递闭包（A≡B∧B≡C⇒A≡C 经 sco 双向 + scm-eqc2）
    // 的反向边来源；规则 ID/实例计数不变（78 ID / 92 实例）
    rs.push(rule(
        "scm-eqc1",
        "scm-eqc1",
        vec![pos(v("c1"), eqc(), v("c2"))],
        vec![atom(v("c1"), sco(), v("c2")), atom(v("c2"), sco(), v("c1"))],
    ));
    rs.push(rule(
        "scm-eqc2",
        "scm-eqc2",
        vec![pos(v("c1"), sco(), v("c2")), pos(v("c2"), sco(), v("c1"))],
        vec![atom(v("c1"), eqc(), v("c2"))],
    ));
    rs.push(rule(
        "scm-op",
        "scm-op",
        vec![pos(v("p"), ty(), cnn(vocab::OWL_OBJECTPROPERTY))],
        vec![atom(v("p"), spo(), v("p")), atom(v("p"), eqp(), v("p"))],
    ));
    rs.push(rule(
        "scm-dp",
        "scm-dp",
        vec![pos(v("p"), ty(), cnn(vocab::OWL_DATATYPEPROPERTY))],
        vec![atom(v("p"), spo(), v("p")), atom(v("p"), eqp(), v("p"))],
    ));
    rs.push(rule(
        "scm-spo",
        "scm-spo",
        vec![pos(v("p1"), spo(), v("p2")), pos(v("p2"), spo(), v("p3"))],
        vec![atom(v("p1"), spo(), v("p3"))],
    ));
    // scm-eqp1 规范原文为双头（W3C Table 9：T(?p1,eqp,?p2) ⇒ T(?p1,spo,?p2)
    // 且 T(?p2,spo,?p1)，与 scm-eqc1 完全同构），批 G 终审 M-1 修复补第二头
    // 反向 spo——scm-eqc1 同型漏网；equivalentProperty 对称/传递闭包
    // （A≡p B∧B≡p C⇒A≡p C 经 spo 双向 + scm-spo 传递 + scm-eqp2 合成）
    // 的反向边来源；规则 ID/实例计数不变（78 ID / 92 实例）
    rs.push(rule(
        "scm-eqp1",
        "scm-eqp1",
        vec![pos(v("p1"), eqp(), v("p2"))],
        vec![atom(v("p1"), spo(), v("p2")), atom(v("p2"), spo(), v("p1"))],
    ));
    rs.push(rule(
        "scm-eqp2",
        "scm-eqp2",
        vec![pos(v("p1"), spo(), v("p2")), pos(v("p2"), spo(), v("p1"))],
        vec![atom(v("p1"), eqp(), v("p2"))],
    ));
    rs.push(rule(
        "scm-dom1",
        "scm-dom1",
        vec![
            pos(v("p"), cnn(vocab::RDFS_DOMAIN), v("c1")),
            pos(v("c1"), sco(), v("c2")),
        ],
        vec![atom(v("p"), cnn(vocab::RDFS_DOMAIN), v("c2"))],
    ));
    rs.push(rule(
        "scm-dom2",
        "scm-dom2",
        vec![
            pos(v("p2"), cnn(vocab::RDFS_DOMAIN), v("c")),
            pos(v("p1"), spo(), v("p2")),
        ],
        vec![atom(v("p1"), cnn(vocab::RDFS_DOMAIN), v("c"))],
    ));
    rs.push(rule(
        "scm-rng1",
        "scm-rng1",
        vec![
            pos(v("p"), cnn(vocab::RDFS_RANGE), v("c1")),
            pos(v("c1"), sco(), v("c2")),
        ],
        vec![atom(v("p"), cnn(vocab::RDFS_RANGE), v("c2"))],
    ));
    rs.push(rule(
        "scm-rng2",
        "scm-rng2",
        vec![
            pos(v("p2"), cnn(vocab::RDFS_RANGE), v("c")),
            pos(v("p1"), spo(), v("p2")),
        ],
        vec![atom(v("p1"), cnn(vocab::RDFS_RANGE), v("c"))],
    ));
    rs.push(rule(
        "scm-hv",
        "scm-hv",
        vec![
            pos(v("c1"), cnn(vocab::OWL_HASVALUE), v("i")),
            pos(v("c1"), cnn(vocab::OWL_ONPROPERTY), v("p1")),
            pos(v("c2"), cnn(vocab::OWL_HASVALUE), v("i")),
            pos(v("c2"), cnn(vocab::OWL_ONPROPERTY), v("p2")),
            pos(v("p1"), spo(), v("p2")),
        ],
        vec![atom(v("c1"), sco(), v("c2"))],
    ));
    rs.push(rule(
        "scm-svf1",
        "scm-svf1",
        vec![
            pos(v("c1"), cnn(vocab::OWL_SOMEVALUESFROM), v("y1")),
            pos(v("c1"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("c2"), cnn(vocab::OWL_SOMEVALUESFROM), v("y2")),
            pos(v("c2"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("y1"), sco(), v("y2")),
        ],
        vec![atom(v("c1"), sco(), v("c2"))],
    ));
    rs.push(rule(
        "scm-svf2",
        "scm-svf2",
        vec![
            pos(v("c1"), cnn(vocab::OWL_SOMEVALUESFROM), v("y")),
            pos(v("c1"), cnn(vocab::OWL_ONPROPERTY), v("p1")),
            pos(v("c2"), cnn(vocab::OWL_SOMEVALUESFROM), v("y")),
            pos(v("c2"), cnn(vocab::OWL_ONPROPERTY), v("p2")),
            pos(v("p1"), spo(), v("p2")),
        ],
        vec![atom(v("c1"), sco(), v("c2"))],
    ));
    rs.push(rule(
        "scm-avf1",
        "scm-avf1",
        vec![
            pos(v("c1"), cnn(vocab::OWL_ALLVALUESFROM), v("y1")),
            pos(v("c1"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("c2"), cnn(vocab::OWL_ALLVALUESFROM), v("y2")),
            pos(v("c2"), cnn(vocab::OWL_ONPROPERTY), v("p")),
            pos(v("y1"), sco(), v("y2")),
        ],
        vec![atom(v("c1"), sco(), v("c2"))],
    ));
    rs.push(rule(
        "scm-avf2",
        "scm-avf2",
        vec![
            pos(v("c1"), cnn(vocab::OWL_ALLVALUESFROM), v("y")),
            pos(v("c1"), cnn(vocab::OWL_ONPROPERTY), v("p1")),
            pos(v("c2"), cnn(vocab::OWL_ALLVALUESFROM), v("y")),
            pos(v("c2"), cnn(vocab::OWL_ONPROPERTY), v("p2")),
            pos(v("p1"), spo(), v("p2")),
        ],
        vec![atom(v("c2"), sco(), v("c1"))],
    )); // 规范原文方向：?c2 ⊑ ?c1（ADR-G1 取证抽取逐字）
        // scm-int（intersectionOf ⇒ 子类，多头合取，链长 2/3 特化）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    rs.push(rule(
        "scm-int-l2",
        "scm-int",
        body,
        vec![atom(v("c"), sco(), v("c1")), atom(v("c"), sco(), v("c2"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    rs.push(rule(
        "scm-int-l3",
        "scm-int",
        body,
        vec![
            atom(v("c"), sco(), v("c1")),
            atom(v("c"), sco(), v("c2")),
            atom(v("c"), sco(), v("c3")),
        ],
    ));
    // scm-uni（unionOf 成员 ⇒ 子类，多头合取，链长 2/3 特化）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    rs.push(rule(
        "scm-uni-l2",
        "scm-uni",
        body,
        vec![atom(v("c1"), sco(), v("c")), atom(v("c2"), sco(), v("c"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    rs.push(rule(
        "scm-uni-l3",
        "scm-uni",
        body,
        vec![
            atom(v("c1"), sco(), v("c")),
            atom(v("c2"), sco(), v("c")),
            atom(v("c3"), sco(), v("c")),
        ],
    ));

    // ===== 批 T ADR-T3：LIST 任意长度实例族（Debt #17① 清偿）=====
    // 图行走内建（BuiltinAtom::ListMembers/ChainReach/AllMembersOk/KeyMatch/Distinct）
    // 承载任意长度——链长 2/3 特化实例保留（既有锚不动，同四元组派生 FactStore 去重
    // 零冲突）；附录 A「链长 ≥4 不完备」标注自本族落地消除。
    // ① prp-spo2-any：p propertyChainAxiom [p1..pn] ∧ x 经 p1∘…∘pn 连通 y ⇒ x p y
    rs.push(rule(
        "prp-spo2-any",
        "prp-spo2",
        vec![
            pos(v("p"), cnn(vocab::OWL_PROPERTYCHAINAXIOM), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ChainReach {
                list: "l",
                start: "x",
                end: "y",
            }),
        ],
        vec![atom(v("x"), v("p"), v("y"))],
    ));
    // ② prp-key-any：c hasKey [p1..pn] ∧ x/y type c ∧ 逐键等值 ⇒ x sameAs y
    rs.push(rule(
        "prp-key-any",
        "prp-key",
        vec![
            pos(v("c"), cnn(vocab::OWL_HASKEY), v("u")),
            pos(v("x"), ty(), v("c")),
            pos(v("y"), ty(), v("c")),
            BodyAtom::Builtin(BuiltinAtom::KeyMatch {
                list: "u",
                x: "x",
                y: "y",
            }),
        ],
        vec![atom(v("x"), same(), v("y"))],
    ));
    // ③ cls-int1-any：c intersectionOf [c1..cn] ∧ y type 全员 ⇒ y type c
    rs.push(rule(
        "cls-int1-any",
        "cls-int1",
        vec![
            pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l")),
            BodyAtom::Builtin(BuiltinAtom::AllMembersOk { list: "l", y: "y" }),
        ],
        vec![atom(v("y"), ty(), v("c"))],
    ));
    // ④ cls-int2-any：c intersectionOf [..] ∧ y type c ⇒ y type 逐员 ci
    rs.push(rule(
        "cls-int2-any",
        "cls-int2",
        vec![
            pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l")),
            pos(v("y"), ty(), v("c")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "ci",
            }),
        ],
        vec![atom(v("y"), ty(), v("ci"))],
    ));
    // ⑤ cls-uni-any：c unionOf [..] ∧ y type 成员 ci ⇒ y type c
    rs.push(rule(
        "cls-uni-any",
        "cls-uni",
        vec![
            pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "ci",
            }),
            pos(v("y"), ty(), v("ci")),
        ],
        vec![atom(v("y"), ty(), v("c"))],
    ));
    // ⑥ cls-oo-any：c oneOf [..] ⇒ 逐员 ci type c
    rs.push(rule(
        "cls-oo-any",
        "cls-oo",
        vec![
            pos(v("c"), cnn(vocab::OWL_ONEOF), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "ci",
            }),
        ],
        vec![atom(v("ci"), ty(), v("c"))],
    ));
    // ⑦ scm-int-any：c intersectionOf [..] ⇒ c sco 逐员 ci
    rs.push(rule(
        "scm-int-any",
        "scm-int",
        vec![
            pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "ci",
            }),
        ],
        vec![atom(v("c"), sco(), v("ci"))],
    ));
    // ⑧ scm-uni-any：c unionOf [..] ⇒ 逐员 ci sco c
    rs.push(rule(
        "scm-uni-any",
        "scm-uni",
        vec![
            pos(v("c"), cnn(vocab::OWL_UNIONOF), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "ci",
            }),
        ],
        vec![atom(v("ci"), sco(), v("c"))],
    ));
    // ⑨ eq-diff2-any：AllDifferent members 任意两员 sameAs ⇒ 冲突
    //    （z1/z2 双成员位 + sameAs 原子——同项重复成员面与 l2 特化同口径留档）
    rs.push(conflict(
        "eq-diff2-any",
        "eq-diff2",
        vec![
            pos(v("x"), ty(), cnn(vocab::OWL_ALLDIFFERENT)),
            pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "z1",
            }),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "z2",
            }),
            pos(v("z1"), same(), v("z2")),
        ],
        "z1",
    ));
    // ⑩ eq-diff3-any：AllDifferent distinctMembers 同形
    rs.push(conflict(
        "eq-diff3-any",
        "eq-diff3",
        vec![
            pos(v("x"), ty(), cnn(vocab::OWL_ALLDIFFERENT)),
            pos(v("x"), cnn(vocab::OWL_DISTINCTMEMBERS), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "z1",
            }),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "z2",
            }),
            pos(v("z1"), same(), v("z2")),
        ],
        "z1",
    ));
    // ⑪ cax-adc-any：AllDisjointClasses 成员 distinct-pair 同实例 ⇒ 冲突
    rs.push(conflict(
        "cax-adc-any",
        "cax-adc",
        vec![
            pos(v("x"), ty(), cnn(vocab::OWL_ALLDISJOINTCLASSES)),
            pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "c1",
            }),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "c2",
            }),
            BodyAtom::Builtin(BuiltinAtom::Distinct { a: "c1", b: "c2" }),
            pos(v("z"), ty(), v("c1")),
            pos(v("z"), ty(), v("c2")),
        ],
        "z",
    ));
    // ⑫ prp-adp-any：AllDisjointProperties 成员 distinct-pair 同 (u,w) ⇒ 冲突
    rs.push(conflict(
        "prp-adp-any",
        "prp-adp",
        vec![
            pos(v("x"), ty(), cnn(vocab::OWL_ALLDISJOINTPROPERTIES)),
            pos(v("x"), cnn(vocab::OWL_MEMBERS), v("l")),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "p1",
            }),
            BodyAtom::Builtin(BuiltinAtom::ListMembers {
                list: "l",
                out: "p2",
            }),
            BodyAtom::Builtin(BuiltinAtom::Distinct { a: "p1", b: "p2" }),
            pos(v("u"), v("p1"), v("w")),
            pos(v("u"), v("p2"), v("w")),
        ],
        "u",
    ));

    rs
}
