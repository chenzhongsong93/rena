// 覆盖:§2.4 OWL-106~130（批 CE P2 #9：EL/QL 双 profile + PerfectRef 重写层 + profile 词汇检查）
//! EL = 补全规则表（class 层闭包 + Skolem 哨兵 chase）；QL = 查询重写（不物化）；
//! 等价锚 = QL 重写求值 vs RL 前向物化逐行对拍。

use rena_owl::engine::{
    compute_closure, quad_cmp, DatalogEngine, MaterializeLimits, RuleEngine, RulesetSpec,
};
use rena_owl::error::ReasonerError;
use rena_owl::profiles::{
    check_profile_constructs, el_skolem_iri, owl_el_rules, Profile, OWL_EL_RULE_IDS,
};
use rena_owl::ql_rewrite::{rewrite_ql, QlError, QlPattern, QlTerm};
use rena_owl::rule::vocab;
use rena_owl::stratify::compile;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::{HashMap, HashSet};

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
/// 词汇谓语 quad（s/o 均为命名节点）
fn tv(p_iri: &str, s: &str, o: &str) -> Quad {
    Quad::triple(nnt(s), NamedNode::new(p_iri), nnt(o))
}
/// 宾语为任意 term 的词汇谓语 quad（bnode/列表承载用）
fn tv_t(p_iri: &str, s: &str, o: Term) -> Quad {
    Quad::triple(nnt(s), NamedNode::new(p_iri), o)
}
fn bt(p_iri: &str, s: Term, o: Term) -> Quad {
    Quad::triple(s, NamedNode::new(p_iri), o)
}

fn el_closure(base: &[Quad]) -> Vec<Quad> {
    compute_closure(base, owl_el_rules(), &MaterializeLimits::default())
        .expect("EL 物化")
        .derived
}

fn has(derived: &[Quad], s: Term, p_iri: &str, o: Term) -> bool {
    derived
        .iter()
        .any(|q| q.g.is_none() && q.s == s && q.p == NamedNode::new(p_iri) && q.o == o)
}

/// 列表链构建（测试侧 rdf:List：bnode first/rest）
fn list_quads(items: &[Term], base: &mut Vec<Quad>, head: Term) {
    let mut cur = head;
    for (i, item) in items.iter().enumerate() {
        base.push(bt(vocab::RDF_FIRST, cur.clone(), item.clone()));
        let next = if i + 1 == items.len() {
            voc(vocab::RDF_NIL)
        } else {
            Term::BlankNode(format!("_:lst{}", base.len()))
        };
        base.push(bt(vocab::RDF_REST, cur.clone(), next.clone()));
        cur = next;
    }
}

// ===== EL profile =====

// 覆盖:§2.4 OWL-106（EL 规则表审计锚：24 ID 全 el- 前缀命名空间 + 实例全覆盖 + 可分层注册）
#[test]
fn owl106_el_rule_table_audit() {
    let rules = owl_el_rules();
    assert_eq!(OWL_EL_RULE_IDS.len(), 24, "EL 补全规则表实数");
    assert_eq!(rules.len(), 24, "一 ID 一实例");
    for r in &rules {
        assert!(
            r.spec_id.starts_with("el-"),
            "spec_id 须 el- 前缀：{}",
            r.spec_id
        );
        assert!(
            OWL_EL_RULE_IDS.contains(&r.spec_id),
            "未知 ID {}",
            r.spec_id
        );
    }
    for id in OWL_EL_RULE_IDS {
        assert!(rules.iter().any(|r| r.spec_id == id), "规则 {id} 缺实例");
    }
    // 与 RL 78 ID 零交集（并存不串味的静态面）
    for id in rena_owl::owl_rl::OWL_RL_RULE_IDS {
        assert!(!OWL_EL_RULE_IDS.contains(&id), "EL/RL ID 碰撞 {id}");
    }
    compile(rules).expect("EL 表可分层注册");
}

// 覆盖:§2.4 OWL-107（EL 分类链：A⊑B⊑C 传递闭包——class 层 cax-sco 形态）
#[test]
fn owl107_el_subclass_chain() {
    let base = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        tv(vocab::RDFS_SUBCLASSOF, "B", "C"),
    ];
    let d = el_closure(&base);
    assert!(has(&d, nnt("A"), vocab::RDFS_SUBCLASSOF, nnt("C")));
}

// 覆盖:§2.4 OWL-108（EL intersection 实例面：cls-int1/int2 形态复用——y:c1∧y:c2 ⇒ y:c；y:c ⇒ y:c1/c2）
#[test]
fn owl108_el_intersection_instances() {
    let mut base = vec![];
    list_quads(
        &[nnt("C1"), nnt("C2")],
        &mut base,
        Term::BlankNode("_:il".into()),
    );
    base.push(tv_t(
        vocab::OWL_INTERSECTIONOF,
        "C",
        Term::BlankNode("_:il".into()),
    ));
    base.push(tv(vocab::RDF_TYPE, "y", "C1"));
    base.push(tv(vocab::RDF_TYPE, "y", "C2"));
    base.push(tv(vocab::RDF_TYPE, "z", "C"));
    let d = el_closure(&base);
    assert!(
        has(&d, nnt("y"), vocab::RDF_TYPE, nnt("C")),
        "cls-int1 归属"
    );
    assert!(
        has(&d, nnt("z"), vocab::RDF_TYPE, nnt("C1")),
        "cls-int2 反推 c1"
    );
    assert!(
        has(&d, nnt("z"), vocab::RDF_TYPE, nnt("C2")),
        "cls-int2 反推 c2"
    );
}

// 覆盖:§2.4 OWL-109（EL intersection 类层：C≡C1⊓C2 ⇒ C⊑C1/C2；X⊑C1∧X⊑C2 ⇒ X⊑C）
#[test]
fn owl109_el_intersection_class_layer() {
    let mut base = vec![];
    list_quads(
        &[nnt("C1"), nnt("C2")],
        &mut base,
        Term::BlankNode("_:il".into()),
    );
    base.push(tv_t(
        vocab::OWL_INTERSECTIONOF,
        "C",
        Term::BlankNode("_:il".into()),
    ));
    base.push(tv(vocab::RDFS_SUBCLASSOF, "X", "C1"));
    base.push(tv(vocab::RDFS_SUBCLASSOF, "X", "C2"));
    let d = el_closure(&base);
    assert!(
        has(&d, nnt("C"), vocab::RDFS_SUBCLASSOF, nnt("C1")),
        "C⊓D ⊑ C"
    );
    assert!(has(&d, nnt("C"), vocab::RDFS_SUBCLASSOF, nnt("C2")));
    assert!(
        has(&d, nnt("X"), vocab::RDFS_SUBCLASSOF, nnt("C")),
        "组合面 X⊑C"
    );
}

// 覆盖:§2.4 OWL-110（EL someValuesFrom 组合：A⊑∃R.B ∧ B⊑C ∧ R⊑S ⇒ A⊑∃S.C——
// Skolem 哨兵限制节点确定性命名锚）
#[test]
fn owl110_el_svf_composition() {
    let base = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A", "R1"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("R")),
        tv(vocab::RDFS_SUBCLASSOF, "B", "C"),
        tv(vocab::RDFS_SUBPROPERTYOF, "R", "S"),
    ];
    let d = el_closure(&base);
    // 组合两步：A⊑sk(∃R.C)（el-svf-c）→ A⊑sk(∃S.C)（el-svf-r）
    let sk = el_skolem_iri("el-svf", &[&nnt("S"), &nnt("C")]);
    assert!(
        has(
            &d,
            nnt("A"),
            vocab::RDFS_SUBCLASSOF,
            Term::NamedNode(sk.clone())
        ),
        "A⊑∃S.C 组合派生"
    );
    assert!(has(
        &d,
        Term::NamedNode(sk.clone()),
        vocab::OWL_ONPROPERTY,
        nnt("S")
    ));
    assert!(has(
        &d,
        Term::NamedNode(sk.clone()),
        vocab::OWL_SOMEVALUESFROM,
        nnt("C")
    ));
}

// 覆盖:§2.4 OWL-111（EL 具身 chase：x:A ∧ A⊑∃R.B ⇒ x R sk ∧ sk:B——
// Skolem 哨兵个体确定性（两次独立物化同名逐字对拍））
#[test]
fn owl111_el_chase_skolem_deterministic() {
    let base = vec![
        tv(vocab::RDF_TYPE, "x", "A"),
        tv(vocab::RDFS_SUBCLASSOF, "A", "R1"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("R")),
    ];
    let d1 = el_closure(&base);
    let d2 = el_closure(&base);
    assert_eq!(d1, d2, "两次物化逐字一致（Skolem 确定性）");
    let sk = el_skolem_iri("el-chase", &[&nnt("x"), &nnt("R1")]);
    assert!(sk.0.starts_with("urn:rena:el:skolem:"), "哨兵个体命名前缀");
    assert!(
        has(
            &d1,
            nnt("x"),
            &format!("{EX}R"),
            Term::NamedNode(sk.clone())
        ),
        "具身 R 边"
    );
    assert!(
        has(&d1, Term::NamedNode(sk), vocab::RDF_TYPE, nnt("B")),
        "哨兵个体类型"
    );
}

// 覆盖:§2.4 OWL-112（EL hasValue：cls-hv1/hv2 形态——u:X∧X=hasValue(p,y) ⇒ u p y；u p y ⇒ u:X）
#[test]
fn owl112_el_has_value() {
    let base = vec![
        tv_t(vocab::OWL_HASVALUE, "X", nnt("y")),
        tv_t(vocab::OWL_ONPROPERTY, "X", nnt("p")),
        tv(vocab::RDF_TYPE, "u", "X"),
        t("v", "p", "y"),
    ];
    let d = el_closure(&base);
    assert!(has(&d, nnt("u"), &format!("{EX}p"), nnt("y")), "hv1 具身");
    assert!(has(&d, nnt("v"), vocab::RDF_TYPE, nnt("X")), "hv2 反推");
}

// 覆盖:§2.4 OWL-113（EL role chain：prp-spo 族——链长 2 propertyChainAxiom + subPropertyOf 实例面）
#[test]
fn owl113_el_role_chain() {
    let mut base = vec![];
    list_quads(
        &[nnt("p1"), nnt("p2")],
        &mut base,
        Term::BlankNode("_:cl".into()),
    );
    base.push(tv_t(
        vocab::OWL_PROPERTYCHAINAXIOM,
        "p",
        Term::BlankNode("_:cl".into()),
    ));
    base.push(tv(vocab::RDFS_SUBPROPERTYOF, "q", "q2"));
    base.push(t("x", "p1", "y1"));
    base.push(t("y1", "p2", "y2"));
    base.push(t("a", "q", "b"));
    let d = el_closure(&base);
    assert!(
        has(&d, nnt("x"), &format!("{EX}p"), nnt("y2")),
        "链长 2 组合"
    );
    assert!(
        has(&d, nnt("a"), &format!("{EX}q2"), nnt("b")),
        "spo1 实例面"
    );
}

// 覆盖:§2.4 OWL-114（EL domain/range：p domain C ∧ x p y ⇒ x:C；p range D ⇒ y:D）
#[test]
fn owl114_el_domain_range() {
    let base = vec![
        tv(vocab::RDFS_DOMAIN, "p", "C"),
        tv(vocab::RDFS_RANGE, "p", "D"),
        t("x", "p", "y"),
    ];
    let d = el_closure(&base);
    assert!(has(&d, nnt("x"), vocab::RDF_TYPE, nnt("C")));
    assert!(has(&d, nnt("y"), vocab::RDF_TYPE, nnt("D")));
}

// 覆盖:§2.4 OWL-115（EL 配额守卫：循环存在量词 TBox（A⊑∃R.A）chase 无界——
// MaterializeLimits 复用，超限 fail-closed QuotaExceeded 不静默截断）
#[test]
fn owl115_el_quota_guard() {
    let base = vec![
        tv(vocab::RDF_TYPE, "x", "A"),
        tv(vocab::RDFS_SUBCLASSOF, "A", "R1"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("A")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("R")),
    ];
    let limits = MaterializeLimits {
        max_derived_triples: 64,
        ..MaterializeLimits::default()
    };
    let err = compute_closure(&base, owl_el_rules(), &limits).expect_err("须触发配额");
    assert!(
        matches!(err, ReasonerError::QuotaExceeded { .. }),
        "循环 chase 须 fail-closed 配额错，实见 {err}"
    );
}

// 覆盖:§2.4 OWL-116（EL/RL 同引擎双注册并存互不妨碍：规则表不串味 +
// 双侧物化各得其所——EL 产哨兵个体、RL 永不产 urn:rena:el:skolem 面）
#[test]
fn owl116_el_rl_coexist_no_crosstalk() {
    let mut engine = DatalogEngine::default();
    let rl = engine
        .register_ruleset(RulesetSpec::BuiltinOwlRl(Default::default()))
        .expect("RL 注册");
    let el = engine
        .register_ruleset(RulesetSpec::BuiltinOwlEl)
        .expect("EL 注册");
    // 静态面：规则 ID 命名空间互不相交
    let rl_ids: HashSet<&str> = engine
        .get_ruleset(rl)
        .expect("rl")
        .rules()
        .iter()
        .map(|r| r.id)
        .collect();
    for r in engine.get_ruleset(el).expect("el").rules() {
        assert!(!rl_ids.contains(r.id), "EL 规则 {} 与 RL 串味", r.id);
    }
    let base = vec![
        tv(vocab::RDF_TYPE, "x", "A"),
        tv(vocab::RDFS_SUBCLASSOF, "A", "R1"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("R")),
    ];
    let rl_out = engine
        .compute(&base, rl, &MaterializeLimits::default())
        .expect("RL 物化");
    let el_out = engine
        .compute(&base, el, &MaterializeLimits::default())
        .expect("EL 物化");
    let sk = el_skolem_iri("el-chase", &[&nnt("x"), &nnt("R1")]);
    assert!(
        el_out
            .derived
            .iter()
            .any(|q| q.o == Term::NamedNode(sk.clone())),
        "EL chase 哨兵派生"
    );
    assert!(
        !rl_out
            .derived
            .iter()
            .any(|q| format!("{:?}{:?}{:?}", q.s, q.p, q.o).contains("urn:rena:el:skolem")),
        "RL 永不产哨兵个体"
    );
    // 共享面（cls-svf1 形态 RL 也有）：数据面已有 R 边时的归属两侧同真——
    // 以 RL 侧 svf1 派生存在性证 RL 未被 EL 注册扰动
    let base2 = vec![
        tv_t(vocab::OWL_SOMEVALUESFROM, "X", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "X", nnt("R")),
        t("u", "R", "w"),
        tv(vocab::RDF_TYPE, "w", "B"),
    ];
    let rl2 = engine
        .compute(&base2, rl, &MaterializeLimits::default())
        .expect("RL 二物化");
    assert!(
        has(&rl2.derived, nnt("u"), vocab::RDF_TYPE, nnt("X")),
        "RL cls-svf1 零退化"
    );
    let el2 = engine
        .compute(&base2, el, &MaterializeLimits::default())
        .expect("EL 二物化");
    assert!(
        has(&el2.derived, nnt("u"), vocab::RDF_TYPE, nnt("X")),
        "EL el-cls-svf1 同面"
    );
}

// ===== QL profile =====

/// 迷你求值器（测试侧）：QL 并集查询对 quads 逐模式回溯匹配，产出绑定集
///（Any = 无名占位不入绑定；Var 绑定；Const 等值匹配——p 位 Const 须 NamedNode）
fn eval_union(data: &[Quad], union: &[Vec<QlPattern>]) -> HashSet<Vec<(String, Term)>> {
    let mut out = HashSet::new();
    for q in union {
        let mut partial: Vec<HashMap<String, Term>> = vec![HashMap::new()];
        for pat in q {
            let mut next = Vec::new();
            for bind in &partial {
                for quad in data {
                    if quad.g.is_some() {
                        continue;
                    }
                    let mut b2 = bind.clone();
                    if match_term(&pat.s, &quad.s, &mut b2)
                        && match_pred(&pat.p, &quad.p, &mut b2)
                        && match_term(&pat.o, &quad.o, &mut b2)
                    {
                        next.push(b2);
                    }
                }
            }
            partial = next;
        }
        for b in partial {
            let mut row: Vec<(String, Term)> = b.into_iter().collect();
            row.sort();
            out.insert(row);
        }
    }
    out
}

fn match_term(pat: &QlTerm, t: &Term, bind: &mut HashMap<String, Term>) -> bool {
    match pat {
        QlTerm::Any => true,
        QlTerm::Const(c) => c == t,
        QlTerm::Var(name) => match bind.get(name) {
            Some(b) => b == t,
            None => {
                bind.insert(name.clone(), t.clone());
                true
            }
        },
    }
}

fn match_pred(pat: &QlTerm, p: &NamedNode, bind: &mut HashMap<String, Term>) -> bool {
    match pat {
        QlTerm::Any => true,
        QlTerm::Const(Term::NamedNode(c)) => c == p,
        QlTerm::Const(_) => false,
        QlTerm::Var(name) => match bind.get(name) {
            Some(Term::NamedNode(b)) => b == p,
            Some(_) => false,
            None => {
                bind.insert(name.clone(), Term::NamedNode(p.clone()));
                true
            }
        },
    }
}

fn var(s: &str) -> QlTerm {
    QlTerm::Var(s.to_string())
}
fn cn(local: &str) -> QlTerm {
    QlTerm::Const(nnt(local))
}
fn type_pat(x: &str, class: &str) -> QlPattern {
    QlPattern::new(var(x), QlTerm::Const(voc(vocab::RDF_TYPE)), cn(class))
}

/// 并集中存在等于 pat 的单原子查询（位置无关——union 内查询已排序）
fn union_has(union: &[Vec<QlPattern>], pat: QlPattern) -> bool {
    union.iter().any(|q| q.len() == 1 && q[0] == pat)
}

// 覆盖:§2.4 OWL-117（RulesetSpec::BuiltinOwlQl 注册 + 物化面恒等：空派生 +
// query_rewriting 诚实标记 + TBox 可取回；绝不以前向物化冒充 QL）
#[test]
fn owl117_ql_spec_identity_materialize() {
    let tbox = vec![tv(vocab::RDFS_SUBCLASSOF, "A", "B")];
    let mut engine = DatalogEngine::default();
    let id = engine
        .register_ruleset(RulesetSpec::BuiltinOwlQl { tbox: tbox.clone() })
        .expect("QL 注册");
    // compute 面（quad 集事实基）
    let base = vec![tv(vocab::RDF_TYPE, "i", "A")];
    let res = engine
        .compute(&base, id, &MaterializeLimits::default())
        .expect("QL compute");
    assert!(res.derived.is_empty(), "QL 不物化——空派生");
    assert!(res.stats.query_rewriting, "query_rewriting 诚实标记");
    // materialize 面（snapshot 事实基）
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("begin_write");
    for q in &base {
        tx.insert(q).expect("insert");
    }
    tx.commit().expect("commit");
    let g = ds.default_graph().expect("graph");
    let res2 = engine
        .materialize(&g, id, &MaterializeLimits::default())
        .expect("QL materialize");
    assert!(res2.derived.is_empty() && res2.stats.query_rewriting);
    // TBox 取回（重写期消费面）
    let got = engine.get_ruleset(id).expect("rs").ql_tbox().expect("tbox");
    assert_eq!(got, tbox.as_slice());
}

// 覆盖:§2.4 OWL-118（QL PerfectRef：A(x) ← A'(x)（A'⊑A））
#[test]
fn owl118_ql_rewrite_subclass() {
    let tbox = vec![tv(vocab::RDFS_SUBCLASSOF, "A1", "A")];
    let union = rewrite_ql(&[type_pat("x", "A")], &tbox).expect("重写");
    assert!(union_has(&union, type_pat("x", "A")), "原查询恒在并集");
    assert!(union_has(&union, type_pat("x", "A1")), "A(x) ← A1(x)");
    assert_eq!(union.len(), 2);
}

// 覆盖:§2.4 OWL-119（QL PerfectRef：P(x,y) ← Q(x,y)（Q⊑P））
#[test]
fn owl119_ql_rewrite_subproperty() {
    let tbox = vec![tv(vocab::RDFS_SUBPROPERTYOF, "q", "p")];
    let union = rewrite_ql(&[QlPattern::new(var("x"), cn("p"), var("y"))], &tbox).expect("重写");
    assert!(union_has(
        &union,
        QlPattern::new(var("x"), cn("q"), var("y"))
    ));
}

// 覆盖:§2.4 OWL-120（QL PerfectRef：P(x,y) ← Q(y,x)（Q⊑P⁻——inverseOf 双向对称））
#[test]
fn owl120_ql_rewrite_inverse() {
    let tbox = vec![tv(vocab::OWL_INVERSEOF, "q", "p")];
    let union = rewrite_ql(&[QlPattern::new(var("x"), cn("p"), var("y"))], &tbox).expect("重写");
    assert!(
        union_has(&union, QlPattern::new(var("y"), cn("q"), var("x"))),
        "P(x,y) ← Q(y,x)"
    );
    // 对称面：Q(x,y) ← P(y,x)
    let union2 = rewrite_ql(&[QlPattern::new(var("x"), cn("q"), var("y"))], &tbox).expect("重写");
    assert!(union_has(
        &union2,
        QlPattern::new(var("y"), cn("p"), var("x"))
    ));
}

// 覆盖:§2.4 OWL-121（QL PerfectRef：A(x) ← P(x,_)（domain））
#[test]
fn owl121_ql_rewrite_domain() {
    let tbox = vec![tv(vocab::RDFS_DOMAIN, "p", "A")];
    let union = rewrite_ql(&[type_pat("x", "A")], &tbox).expect("重写");
    assert!(union_has(
        &union,
        QlPattern::new(var("x"), cn("p"), QlTerm::Any)
    ));
}

// 覆盖:§2.4 OWL-122（QL PerfectRef：A(x) ← P(_,x)（range））
#[test]
fn owl122_ql_rewrite_range() {
    let tbox = vec![tv(vocab::RDFS_RANGE, "p", "A")];
    let union = rewrite_ql(&[type_pat("x", "A")], &tbox).expect("重写");
    assert!(union_has(
        &union,
        QlPattern::new(QlTerm::Any, cn("p"), var("x"))
    ));
}

// 覆盖:§2.4 OWL-123（QL PerfectRef 类含 from 限制形态：∃P._⊑A ⇒ A(x) ← P(x,_)）
#[test]
fn owl123_ql_rewrite_exists_restriction() {
    let tbox = vec![
        tv_t(vocab::RDFS_SUBCLASSOF, "R1", nnt("A")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("p")),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
    ];
    let union = rewrite_ql(&[type_pat("x", "A")], &tbox).expect("重写");
    assert!(
        union_has(&union, QlPattern::new(var("x"), cn("p"), QlTerm::Any)),
        "A(x) ← P(x,_)"
    );
}

// 覆盖:§2.4 OWL-124（QL 不动点：A1⊑A2⊑A3 多步传递全链入并集）
#[test]
fn owl124_ql_fixpoint_chain() {
    let tbox = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A1", "A2"),
        tv(vocab::RDFS_SUBCLASSOF, "A2", "A3"),
    ];
    let union = rewrite_ql(&[type_pat("x", "A3")], &tbox).expect("重写");
    assert!(union_has(&union, type_pat("x", "A2")));
    assert!(union_has(&union, type_pat("x", "A1")), "传递闭包两步");
}

// 覆盖:§2.4 OWL-125（QL 预算护栏：稠密全连接 TBox 并集爆炸超 MAX_REWRITE_UNION
// fail-closed BudgetExceeded——批 CE §11 R5 登记面）
#[test]
fn owl125_ql_budget_exceeded() {
    // 112 类全连接 C_i⊑C_j（i<j）→ 闭包 6216 对 + 再叠属性全连接 × 双原子组合
    let mut tbox = Vec::new();
    let n = 120;
    for i in 0..n {
        for j in i + 1..n {
            tbox.push(tv(
                vocab::RDFS_SUBCLASSOF,
                &format!("C{i}"),
                &format!("C{j}"),
            ));
            tbox.push(tv(
                vocab::RDFS_SUBPROPERTYOF,
                &format!("p{i}"),
                &format!("p{j}"),
            ));
        }
    }
    let err = rewrite_ql(
        &[
            type_pat("x", &format!("C{}", n - 1)),
            QlPattern::new(var("x"), cn(&format!("p{}", n - 1)), var("y")),
        ],
        &tbox,
    )
    .expect_err("须预算护栏");
    assert!(
        matches!(err, QlError::BudgetExceeded { .. }),
        "超限须 BudgetExceeded，实见 {err}"
    );
}

// 覆盖:§2.4 OWL-126（QL 多原子 BGP：并集组合面——A(x)∧P(x,y) 双原子交叉重写共存）
#[test]
fn owl126_ql_multi_atom_bgp() {
    let tbox = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A1", "A"),
        tv(vocab::RDFS_SUBPROPERTYOF, "q", "p"),
    ];
    let union = rewrite_ql(
        &[
            type_pat("x", "A"),
            QlPattern::new(var("x"), cn("p"), var("y")),
        ],
        &tbox,
    )
    .expect("重写");
    let mut combo = vec![
        type_pat("x", "A1"),
        QlPattern::new(var("x"), cn("q"), var("y")),
    ];
    combo.sort();
    assert!(union.contains(&combo), "双原子交叉组合须在并集");
    assert!(
        union.len() >= 4,
        "恒等 + 两单步 + 组合，实见 {}",
        union.len()
    );
}

// 覆盖:§2.4 OWL-127（等价锚一：QL 重写求值 vs RL 前向物化逐行对拍——
// subClassOf + inverseOf 混合 TBox；查询 ?x type A / ?u p ?v 双形态）
#[test]
fn owl127_ql_vs_rl_parity_subclass_inverse() {
    let tbox = vec![
        tv(vocab::RDFS_SUBCLASSOF, "B", "A"),
        tv(vocab::OWL_INVERSEOF, "q", "p"),
    ];
    let abox = vec![tv(vocab::RDF_TYPE, "i", "B"), t("i", "q", "j")];
    // RL 参照：tbox ∪ abox 前向物化后求值原查询
    let mut closure_base = tbox.clone();
    closure_base.extend(abox.iter().cloned());
    let mut derived = compute_closure(
        &closure_base,
        rena_owl::owl_rl::owl_rl_rules(&Default::default()),
        &MaterializeLimits::default(),
    )
    .expect("RL 物化")
    .derived;
    closure_base.append(&mut derived);
    closure_base.sort_by(quad_cmp);
    closure_base.dedup();
    // QL：重写后对原生 abox 求值
    for query in [
        vec![type_pat("x", "A")],
        vec![QlPattern::new(var("u"), cn("p"), var("v"))],
    ] {
        let union = rewrite_ql(&query, &tbox).expect("QL 重写");
        let ql_rows = eval_union(&abox, &union);
        let rl_rows = eval_union(&closure_base, std::slice::from_ref(&query));
        assert_eq!(ql_rows, rl_rows, "QL/RL 逐行对拍：{query:?}");
        assert!(!ql_rows.is_empty(), "锚查询须有命中");
    }
}

// 覆盖:§2.4 OWL-128（等价锚二：domain + range + subPropertyOf 混合——
// ?x type D / ?y type R 双查询逐行对拍）
#[test]
fn owl128_ql_vs_rl_parity_domain_range() {
    let tbox = vec![
        tv(vocab::RDFS_SUBPROPERTYOF, "p", "p2"),
        tv(vocab::RDFS_DOMAIN, "p", "D"),
        tv(vocab::RDFS_RANGE, "p2", "R"),
    ];
    let abox = vec![t("a", "p", "b")];
    let mut closure_base = tbox.clone();
    closure_base.extend(abox.iter().cloned());
    let derived = compute_closure(
        &closure_base,
        rena_owl::owl_rl::owl_rl_rules(&Default::default()),
        &MaterializeLimits::default(),
    )
    .expect("RL 物化")
    .derived;
    closure_base.extend(derived);
    closure_base.sort_by(quad_cmp);
    closure_base.dedup();
    for query in [vec![type_pat("x", "D")], vec![type_pat("y", "R")]] {
        let union = rewrite_ql(&query, &tbox).expect("QL 重写");
        let ql_rows = eval_union(&abox, &union);
        let rl_rows = eval_union(&closure_base, std::slice::from_ref(&query));
        assert_eq!(ql_rows, rl_rows, "QL/RL 逐行对拍：{query:?}");
        assert!(!ql_rows.is_empty());
    }
}

// 覆盖:§2.4 OWL-129（profile 词汇检查 EL：unionOf/allValuesFrom/sameAs/多成员
// oneOf 违例检出；EL 子集内 TBox（sco/intersectionOf/someValuesFrom/hasValue/
// propertyChainAxiom/单例 oneOf）零违例）
#[test]
fn owl129_profile_check_el() {
    let mut bad = vec![
        tv_t(vocab::OWL_UNIONOF, "C", Term::BlankNode("_:l1".into())),
        tv_t(vocab::OWL_ALLVALUESFROM, "R", nnt("B")),
        tv(vocab::OWL_SAMEAS, "a", "b"),
    ];
    list_quads(
        &[nnt("m1"), nnt("m2")],
        &mut bad,
        Term::BlankNode("_:o1".into()),
    );
    bad.push(tv_t(vocab::OWL_ONEOF, "E", Term::BlankNode("_:o1".into())));
    let report = check_profile_constructs(&bad, Profile::OwlEl);
    for expect in [
        vocab::OWL_UNIONOF,
        vocab::OWL_ALLVALUESFROM,
        vocab::OWL_SAMEAS,
        vocab::OWL_ONEOF,
    ] {
        assert!(
            report.iter().any(|v| v.construct == expect),
            "EL 违例须检出 {expect}，实见 {report:?}"
        );
    }
    // 干净 EL 子集零违例（含单例 oneOf——EL++ 公名面）
    let mut good = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("r")),
        tv_t(vocab::OWL_HASVALUE, "H", nnt("i")),
    ];
    list_quads(
        &[nnt("C1"), nnt("C2")],
        &mut good,
        Term::BlankNode("_:g1".into()),
    );
    good.push(tv_t(
        vocab::OWL_INTERSECTIONOF,
        "C",
        Term::BlankNode("_:g1".into()),
    ));
    list_quads(
        &[nnt("p1"), nnt("p2")],
        &mut good,
        Term::BlankNode("_:g2".into()),
    );
    good.push(tv_t(
        vocab::OWL_PROPERTYCHAINAXIOM,
        "p",
        Term::BlankNode("_:g2".into()),
    ));
    list_quads(&[nnt("solo")], &mut good, Term::BlankNode("_:g3".into()));
    good.push(tv_t(vocab::OWL_ONEOF, "N", Term::BlankNode("_:g3".into())));
    assert!(
        check_profile_constructs(&good, Profile::OwlEl).is_empty(),
        "EL 子集内零违例"
    );
}

// 覆盖:§2.4 OWL-130（profile 词汇检查 QL：intersectionOf/hasValue/oneOf/
// propertyChainAxiom/TransitiveProperty 违例检出；QL 子集内 TBox 零违例；
// RL = 全集恒空报告）
#[test]
fn owl130_profile_check_ql() {
    let bad = vec![
        tv_t(
            vocab::OWL_INTERSECTIONOF,
            "C",
            Term::BlankNode("_:q1".into()),
        ),
        tv_t(vocab::OWL_HASVALUE, "H", nnt("i")),
        tv_t(vocab::OWL_ONEOF, "E", Term::BlankNode("_:q2".into())),
        tv_t(
            vocab::OWL_PROPERTYCHAINAXIOM,
            "p",
            Term::BlankNode("_:q3".into()),
        ),
        // 主会话核验修正（A1 残留未实跑）：tv 的 o 经 nnt 加 ex.org 前缀——
        // 全 IRI 值须走 voc/raw 形态（不加前缀）
        tv_t(
            vocab::RDF_TYPE,
            "t1",
            Term::NamedNode(NamedNode::new(vocab::OWL_TRANSITIVEPROPERTY)),
        ),
    ];
    let report = check_profile_constructs(&bad, Profile::OwlQl);
    for expect in [
        vocab::OWL_INTERSECTIONOF,
        vocab::OWL_HASVALUE,
        vocab::OWL_ONEOF,
        vocab::OWL_PROPERTYCHAINAXIOM,
        vocab::OWL_TRANSITIVEPROPERTY,
    ] {
        assert!(
            report.iter().any(|v| v.construct == expect),
            "QL 违例须检出 {expect}，实见 {report:?}"
        );
    }
    let good = vec![
        tv(vocab::RDFS_SUBCLASSOF, "A", "B"),
        tv(vocab::RDFS_SUBPROPERTYOF, "p", "q"),
        tv(vocab::OWL_INVERSEOF, "q", "r"),
        tv(vocab::RDFS_DOMAIN, "p", "D"),
        tv(vocab::RDFS_RANGE, "p", "R"),
        tv_t(vocab::OWL_SOMEVALUESFROM, "R1", nnt("B")),
        tv_t(vocab::OWL_ONPROPERTY, "R1", nnt("p")),
    ];
    assert!(
        check_profile_constructs(&good, Profile::OwlQl).is_empty(),
        "QL 子集内零违例"
    );
    assert!(
        check_profile_constructs(&bad, Profile::OwlRl).is_empty(),
        "RL 全集恒空报告"
    );
}
