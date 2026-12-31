//! 批 T T3 行为锁：Debt #17① LIST 任意长度链清偿（ADR-T3）
//! ——图行走内建族（ListMembers/ChainReach/AllMembersOk/KeyMatch/Distinct）承载
//! 链长 ≥4 形态（v1 固定链长 2/3 特化不完备面关闭）+ 病态列表 fail-closed +
//! 特化/任意长度双通路同派生去重锚。
//! 测试设计 §2.4 OWL-062~066。

use rena_owl::engine::{compute_closure, MaterializeLimits};
use rena_owl::owl_rl::owl_rl_rules;
use rena_owl::rule::{vocab, RlConfig};
use rena_rdf::term::{NamedNode, Quad, Term};

const EX: &str = "http://ex.org/";

fn nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{EX}{local}"))
}
fn nnt(local: &str) -> Term {
    Term::NamedNode(nn(local))
}
fn voc(iri: &str) -> Term {
    Term::NamedNode(NamedNode::new(iri))
}
fn t(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(nnt(s), nn(p), nnt(o))
}
fn tv(p: &str, s: &str, o: &str) -> Quad {
    Quad::triple(nnt(s), NamedNode::new(p), nnt(o))
}

/// RDF 列表物化（命名节点链 ex:{pfx}1..n——可读性优先；nil 终结）
fn list_quads(pfx: &str, items: &[&str]) -> (Term, Vec<Quad>) {
    let mut qs = Vec::new();
    let n = items.len();
    for (i, item) in items.iter().enumerate() {
        let node = format!("{pfx}{}", i + 1);
        qs.push(Quad::triple(
            nnt(&node),
            NamedNode::new(vocab::RDF_FIRST),
            nnt(item),
        ));
        let next = if i + 1 < n {
            nnt(&format!("{pfx}{}", i + 2))
        } else {
            voc(vocab::RDF_NIL)
        };
        qs.push(Quad::triple(
            nnt(&node),
            NamedNode::new(vocab::RDF_REST),
            next,
        ));
    }
    (nnt(&format!("{pfx}1")), qs)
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

/// 覆盖:OWL-062（prp-spo2-any 链长 4：p chain [p1 p2 p3 p4] 连通 ⇒ x p y；
/// 断链对照不派生；病态列表〔环〕fail-closed 不触发）
#[test]
fn owl062_chain_any_len4() {
    let (l, mut qs) = list_quads("cl", &["p1", "p2", "p3", "p4"]);
    let mut base = vec![Quad::triple(
        nnt("p"),
        NamedNode::new(vocab::OWL_PROPERTYCHAINAXIOM),
        l,
    )];
    base.append(&mut qs);
    base.extend([
        t("a", "p1", "b"),
        t("b", "p2", "c"),
        t("c", "p3", "d"),
        t("d", "p4", "e"),
    ]);
    let d = closure(&base);
    assert!(
        has(&d, nnt("a"), &format!("{EX}p"), nnt("e")),
        "链长 4 propertyChainAxiom 连通 ⇒ a p e（v1 特化面外，任意长度实例覆盖）"
    );

    // 断链对照：摘 d p4 e → 不派生
    let mut broken = base.clone();
    broken.retain(|q| !(q.s == nnt("d") && q.p == nn("p4")));
    let d2 = closure(&broken);
    assert!(
        !has(&d2, nnt("a"), &format!("{EX}p"), nnt("e")),
        "断链 ⇒ 不派生"
    );

    // 病态列表（rest 环 l2→l1）fail-closed：不触发不 panic
    let (cl_head, mut cyc) = list_quads("cy", &["p1", "p2"]);
    cyc.retain(|q| !(q.s == nnt("cy2") && q.p == NamedNode::new(vocab::RDF_REST)));
    cyc.push(Quad::triple(
        nnt("cy2"),
        NamedNode::new(vocab::RDF_REST),
        nnt("cy1"),
    ));
    let mut base3 = vec![Quad::triple(
        nnt("p"),
        NamedNode::new(vocab::OWL_PROPERTYCHAINAXIOM),
        cl_head,
    )];
    base3.append(&mut cyc);
    base3.extend([t("a", "p1", "b"), t("b", "p2", "c")]);
    let d3 = closure(&base3);
    assert!(
        !has(&d3, nnt("a"), &format!("{EX}p"), nnt("c")),
        "环形病态列表 fail-closed（v1 特化同：rest 链不匹配不触发）"
    );
}

/// 覆盖:OWL-063（cls-int1/int2-any 链长 4：四员交全满足 ⇒ type c；
/// y type c ⇒ type 逐员）
#[test]
fn owl063_int_any_len4() {
    let (l, mut qs) = list_quads("il", &["c1", "c2", "c3", "c4"]);
    let mut base = vec![Quad::triple(
        nnt("c"),
        NamedNode::new(vocab::OWL_INTERSECTIONOF),
        l,
    )];
    base.append(&mut qs);
    for ci in ["c1", "c2", "c3", "c4"] {
        base.push(tv(vocab::RDF_TYPE, "y", ci));
    }
    let d = closure(&base);
    assert!(
        has(&d, nnt("y"), vocab::RDF_TYPE, nnt("c")),
        "cls-int1-any：四员交全满足 ⇒ y type c"
    );
    // cls-int2-any 反推：y2 type c ⇒ type 逐员
    let mut base2 = vec![Quad::triple(
        nnt("c"),
        NamedNode::new(vocab::OWL_INTERSECTIONOF),
        {
            let (l2, _) = list_quads("il", &["c1", "c2", "c3", "c4"]);
            l2
        },
    )];
    base2.extend(base[1..].iter().cloned()); // 列表四元组
    base2.push(tv(vocab::RDF_TYPE, "y2", "c"));
    let d2 = closure(&base2);
    for ci in ["c1", "c2", "c3", "c4"] {
        assert!(
            has(&d2, nnt("y2"), vocab::RDF_TYPE, nnt(ci)),
            "cls-int2-any：y2 type c ⇒ y2 type {ci}"
        );
    }
}

/// 覆盖:OWL-064（cls-uni/cls-oo/scm-int/scm-uni-any 链长 4 四面）
#[test]
fn owl064_uni_oo_scm_any_len4() {
    let (ul, mut uqs) = list_quads("ul", &["u1", "u2", "u3", "u4"]);
    let (ol, mut oqs) = list_quads("ol", &["i1", "i2", "i3", "i4"]);
    let mut base = vec![
        Quad::triple(nnt("cu"), NamedNode::new(vocab::OWL_UNIONOF), ul),
        Quad::triple(nnt("co"), NamedNode::new(vocab::OWL_ONEOF), ol),
    ];
    base.append(&mut uqs);
    base.append(&mut oqs);
    base.push(tv(vocab::RDF_TYPE, "y", "u3")); // 第三员
    let d = closure(&base);
    assert!(
        has(&d, nnt("y"), vocab::RDF_TYPE, nnt("cu")),
        "cls-uni-any：y type u3 ⇒ y type cu"
    );
    for ii in ["i1", "i2", "i3", "i4"] {
        assert!(
            has(&d, nnt(ii), vocab::RDF_TYPE, nnt("co")),
            "cls-oo-any：{ii} type co"
        );
    }
    // scm-int/scm-uni-any
    let (sl, mut sqs) = list_quads("sl", &["s1", "s2", "s3", "s4"]);
    let (tl2, mut tqs) = list_quads("tl", &["t1", "t2", "t3", "t4"]);
    let mut base2 = vec![
        Quad::triple(nnt("ci"), NamedNode::new(vocab::OWL_INTERSECTIONOF), sl),
        Quad::triple(nnt("cv"), NamedNode::new(vocab::OWL_UNIONOF), tl2),
    ];
    base2.append(&mut sqs);
    base2.append(&mut tqs);
    let d2 = closure(&base2);
    for si in ["s1", "s2", "s3", "s4"] {
        assert!(
            has(&d2, nnt("ci"), vocab::RDFS_SUBCLASSOF, nnt(si)),
            "scm-int-any：ci sco {si}"
        );
    }
    for ti in ["t1", "t2", "t3", "t4"] {
        assert!(
            has(&d2, nnt(ti), vocab::RDFS_SUBCLASSOF, nnt("cv")),
            "scm-uni-any：{ti} sco cv"
        );
    }
}

/// 覆盖:OWL-065（prp-key-any 三键：全键等值 ⇒ sameAs；一键异 ⇒ 不派生）
#[test]
fn owl065_key_any_len3() {
    let (kl, mut kqs) = list_quads("kl", &["k1", "k2", "k3"]);
    let mut base = vec![Quad::triple(
        nnt("c"),
        NamedNode::new(vocab::OWL_HASKEY),
        kl,
    )];
    base.append(&mut kqs);
    base.extend([
        tv(vocab::RDF_TYPE, "x", "c"),
        tv(vocab::RDF_TYPE, "y", "c"),
        t("x", "k1", "v1"),
        t("y", "k1", "v1"),
        t("x", "k2", "v2"),
        t("y", "k2", "v2"),
        t("x", "k3", "v3"),
        t("y", "k3", "v3"),
    ]);
    let d = closure(&base);
    assert!(
        has(&d, nnt("x"), vocab::OWL_SAMEAS, nnt("y")),
        "三键全等 ⇒ x sameAs y（链长 3 键面任意长度实例覆盖）"
    );
    // 一键异对照：y k3 值不同 → 不派生
    let mut base2 = base.clone();
    base2.retain(|q| !(q.s == nnt("y") && q.p == nn("k3")));
    base2.push(t("y", "k3", "other"));
    let d2 = closure(&base2);
    assert!(
        !has(&d2, nnt("x"), vocab::OWL_SAMEAS, nnt("y")),
        "k3 键值异 ⇒ 不派生"
    );
}

/// 覆盖:OWL-066（pairwise 族任意长度：eq-diff2 链长 4 同值冲突 /
/// cax-adc 链长 4 异类同实例冲突 / Distinct 守卫防同项自对〔c type c 不误报〕）
#[test]
fn owl066_pairwise_any_len4() {
    // eq-diff2-any：四员 AllDifferent，z2 sameAs z4 ⇒ 冲突
    let (al, mut aqs) = list_quads("al", &["z1", "z2", "z3", "z4"]);
    let mut base = vec![
        tv(vocab::RDF_TYPE, "ad", "x-placeholder"), // 占位后改写
    ];
    base.clear();
    base.push(Quad::triple(
        nnt("ad"),
        NamedNode::new(vocab::RDF_TYPE),
        voc(vocab::OWL_ALLDIFFERENT),
    ));
    base.push(Quad::triple(
        nnt("ad"),
        NamedNode::new(vocab::OWL_MEMBERS),
        al,
    ));
    base.append(&mut aqs);
    base.push(tv(vocab::OWL_SAMEAS, "z2", "z4"));
    let d = closure(&base);
    let nothing = voc(vocab::OWL_NOTHING);
    assert!(
        has(&d, nnt("z2"), vocab::RDF_TYPE, nothing.clone()),
        "eq-diff2-any：members 链长 4 中 z2 sameAs z4 ⇒ 冲突"
    );

    // cax-adc-any：四员 AllDisjointClasses，z type c1 ∧ z type c3 ⇒ 冲突；
    // Distinct 守卫：c1 单员实例不误报
    let (dl, mut dqs) = list_quads("dl", &["d1", "d2", "d3", "d4"]);
    let mut base2 = vec![
        Quad::triple(
            nnt("adc"),
            NamedNode::new(vocab::RDF_TYPE),
            voc(vocab::OWL_ALLDISJOINTCLASSES),
        ),
        Quad::triple(nnt("adc"), NamedNode::new(vocab::OWL_MEMBERS), dl),
    ];
    base2.append(&mut dqs);
    base2.push(tv(vocab::RDF_TYPE, "z", "d1"));
    base2.push(tv(vocab::RDF_TYPE, "z", "d3"));
    base2.push(tv(vocab::RDF_TYPE, "solo", "d2"));
    let d2 = closure(&base2);
    assert!(
        has(&d2, nnt("z"), vocab::RDF_TYPE, nothing.clone()),
        "cax-adc-any：z type d1 ∧ type d3（distinct pair）⇒ 冲突"
    );
    assert!(
        !has(&d2, nnt("solo"), vocab::RDF_TYPE, nothing),
        "Distinct 守卫：单类实例不触同项自对（c1==c2 排除）"
    );
}
