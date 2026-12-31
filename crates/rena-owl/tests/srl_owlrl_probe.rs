//! SRL-081~083（批 S2 T7，ADR-S2-6「OWL RL → 统一 RuleEngine（SRL 承载）迁移评估」
//! 实证探针）：SRL 表达的 RL 子集与 Datalog 引擎双轨对拍——派生集语义等价锁 +
//! 形态差计时探针（println 观测，不设阈值断言——性能数字入 ADR-S2-6 定稿，门禁
//! 不绑墙钟）。
//!
//! 编号分配：
//! - SRL-081 核心三规则（scm-sco/cax-sco/prp-dom——逐字镜像 owl_rl.rs 定义）语义对拍
//! - SRL-082 LIST 承载（cls-int1-l2 链长 2 交集）——SRL 集合语法 `( ?c1 ?c2 )` vs
//!   Datalog first/rest 链展开
//! - SRL-083 计时探针（规模基 × 双引擎 × 10 迭代；派生集等价断言保留为持久锁）

use rena_owl::engine::{compute_closure, MaterializeLimits};
use rena_owl::rule::{atom, cnn, pos, v, vocab, BodyAtom, Rule, RuleHead, RuleTerm, TripleAtom};
use rena_owl::srl::{
    check_wellformed, eval_ruleset, parse_ruleset, stratify_ruleset, SrlFnEvaluator, SrlGraph,
    SrlTriple,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset};
use std::collections::HashSet;
use std::time::Instant;

// ---------------------------------------------------------------------------
// 夹具
// ---------------------------------------------------------------------------

/// 测试桥（同 srl_eval.rs：eval_srl_fn 单源直达——本探针规则无表达式调用，
/// 桥承载为生产接线形态镜像）
struct SparqlBridge(rena_storage::memory::MemoryGraph);

impl SrlFnEvaluator for SparqlBridge {
    fn eval_fn(
        &self,
        name: &str,
        args: Vec<Option<Term>>,
    ) -> Result<Option<Term>, rena_owl::error::ReasonerError> {
        rena_sparql::exec::eval_srl_fn(&self.0, name, args)
            .map_err(|e| rena_owl::error::ReasonerError::Unsupported(format!("{e}")))
    }
}

fn bridge() -> SparqlBridge {
    SparqlBridge(MemoryDataset::new(1).default_graph().expect("graph"))
}

const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
const OWL: &str = "http://www.w3.org/2002/07/owl#";
const EX: &str = "http://ex.org/";

fn ex(local: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
}

fn qt(s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s,
        p: NamedNode::new(p),
        o,
    }
}

fn ty() -> RuleTerm {
    cnn(vocab::RDF_TYPE)
}
fn sco() -> RuleTerm {
    cnn(vocab::RDFS_SUBCLASSOF)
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

fn r(id: &'static str, body: Vec<BodyAtom>, head: Vec<TripleAtom>) -> Rule {
    Rule {
        id,
        spec_id: id,
        body,
        head: RuleHead::Triples(head),
    }
}

/// Datalog 侧三规则——逐字镜像 owl_rl.rs L867-870 / L760-763 / L281-287
fn datalog_core_rules() -> Vec<Rule> {
    vec![
        // scm-sco
        r(
            "scm-sco",
            vec![pos(v("c1"), sco(), v("c2")), pos(v("c2"), sco(), v("c3"))],
            vec![atom(v("c1"), sco(), v("c3"))],
        ),
        // cax-sco
        r(
            "cax-sco",
            vec![pos(v("c1"), sco(), v("c2")), pos(v("x"), ty(), v("c1"))],
            vec![atom(v("x"), ty(), v("c2"))],
        ),
        // prp-dom
        r(
            "prp-dom",
            vec![
                pos(v("p"), cnn(vocab::RDFS_DOMAIN), v("c")),
                pos(v("x"), v("p"), v("y")),
            ],
            vec![atom(v("x"), ty(), v("c"))],
        ),
    ]
}

/// cls-int1-l2（owl_rl.rs L510-518 + list2 L164-171 逐字镜像）
fn datalog_int_rule() -> Rule {
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend([
        pos(v("l"), first(), v("c1")),
        pos(v("l"), rest(), v("zl")),
        pos(v("zl"), first(), v("c2")),
        pos(v("zl"), rest(), nil()),
        pos(v("y"), ty(), v("c1")),
        pos(v("y"), ty(), v("c2")),
    ]);
    r("cls-int1-l2", body, vec![atom(v("y"), ty(), v("c"))])
}

/// SRL 侧等价文本（前缀绝对 IRI——与 Datalog 常量同串）
const SRL_PFX: &str = "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n\
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n\
PREFIX owl: <http://www.w3.org/2002/07/owl#>\n";

const SRL_CORE: &str = "RULE { ?c1 rdfs:subClassOf ?c3 } WHERE { ?c1 rdfs:subClassOf ?c2 . ?c2 rdfs:subClassOf ?c3 }\n\
RULE { ?x rdf:type ?c2 } WHERE { ?c1 rdfs:subClassOf ?c2 . ?x rdf:type ?c1 }\n\
RULE { ?x rdf:type ?c } WHERE { ?p rdfs:domain ?c . ?x ?p ?y }\n";

const SRL_INT: &str = "RULE { ?y rdf:type ?c } WHERE { ?c owl:intersectionOf (?c1 ?c2) . ?y rdf:type ?c1 . ?y rdf:type ?c2 }\n";

fn srl_eval(text: &str, base: &[Quad]) -> HashSet<SrlTriple> {
    let rs = parse_ruleset(text).expect("解析");
    check_wellformed(&rs).expect("良构");
    let strata = stratify_ruleset(&rs).expect("分层");
    let mut g = SrlGraph::default();
    for q in base {
        assert!(q.g.is_none(), "探针基图恒默认图");
        g.insert((q.s.clone(), q.p.clone(), q.o.clone()));
    }
    let gi =
        eval_ruleset(&rs, &strata, &g, &bridge(), &MaterializeLimits::default()).expect("SRL 求值");
    gi.iter().cloned().collect()
}

fn datalog_eval(rules: Vec<Rule>, base: &[Quad]) -> HashSet<SrlTriple> {
    let res = compute_closure(base, rules, &MaterializeLimits::default()).expect("Datalog 物化");
    res.derived.into_iter().map(|q| (q.s, q.p, q.o)).collect()
}

/// 核心对拍基：类链 c0 sco c1 … sco c{n-1} + n*8 实例 type c0 + m 对 (xj p yj) + p domain c{h}
fn core_base(classes: usize, instances: usize, pairs: usize, dom_hit: usize) -> Vec<Quad> {
    let mut b = Vec::new();
    for i in 0..classes.saturating_sub(1) {
        b.push(qt(
            ex(&format!("c{i}")),
            &format!("{RDFS}subClassOf"),
            ex(&format!("c{}", i + 1)),
        ));
    }
    for i in 0..instances {
        b.push(qt(ex(&format!("i{i}")), &format!("{RDF}type"), ex("c0")));
    }
    b.push(qt(
        ex("p"),
        &format!("{RDFS}domain"),
        ex(&format!("c{dom_hit}")),
    ));
    for j in 0..pairs {
        b.push(qt(
            ex(&format!("x{j}")),
            &format!("{EX}p"),
            ex(&format!("y{j}")),
        ));
    }
    b
}

// ---------------------------------------------------------------------------
// 锁
// ---------------------------------------------------------------------------

/// 覆盖:§2.2 SRL-081——核心三规则双引擎派生集语义等价（小规模锚 + 全等集比对）
#[test]
fn srl081_core_rules_parity() {
    let base = core_base(6, 8, 4, 3);
    let dl = datalog_eval(datalog_core_rules(), &base);
    let srl = srl_eval(&format!("{SRL_PFX}{SRL_CORE}"), &base);
    assert_eq!(
        dl,
        srl,
        "核心三规则派生集分歧（datalog {} / srl {}）",
        dl.len(),
        srl.len()
    );
    // 锚：i0 经 cax-sco 达链顶 c5；x0 经 prp-dom 得 c3
    assert!(srl.contains(&(ex("i0"), NamedNode::new(format!("{RDF}type")), ex("c5"))));
    assert!(srl.contains(&(ex("x0"), NamedNode::new(format!("{RDF}type")), ex("c3"))));
}

/// 覆盖:§2.2 SRL-082——LIST 承载（cls-int1-l2）：SRL 集合语法 vs Datalog first/rest
/// 链展开，派生集等价 + nil 终结语义钉版
#[test]
fn srl082_list_carrying_rule_parity() {
    // 交集公理：ci owl:intersectionOf (ca cb)（first/rest 链手工铺）
    let mut base = vec![
        qt(
            ex("ci"),
            &format!("{OWL}intersectionOf"),
            Term::BlankNode("l0".into()),
        ),
        qt(
            Term::BlankNode("l0".into()),
            &format!("{RDF}first"),
            ex("ca"),
        ),
        qt(
            Term::BlankNode("l0".into()),
            &format!("{RDF}rest"),
            Term::BlankNode("l1".into()),
        ),
        qt(
            Term::BlankNode("l1".into()),
            &format!("{RDF}first"),
            ex("cb"),
        ),
        qt(
            Term::BlankNode("l1".into()),
            &format!("{RDF}rest"),
            Term::NamedNode(NamedNode::new(format!("{RDF}nil"))),
        ),
    ];
    for i in 0..5 {
        base.push(qt(ex(&format!("m{i}")), &format!("{RDF}type"), ex("ca")));
        base.push(qt(ex(&format!("m{i}")), &format!("{RDF}type"), ex("cb")));
    }
    // 单类型成员（非交成员）不派生
    base.push(qt(ex("solo"), &format!("{RDF}type"), ex("ca")));
    let dl = datalog_eval(vec![datalog_int_rule()], &base);
    let srl = srl_eval(&format!("{SRL_PFX}{SRL_INT}"), &base);
    assert_eq!(dl, srl, "LIST 规则派生集分歧");
    assert_eq!(srl.len(), 5, "五员交集派生: {:?}", srl);
    assert!(
        !srl.iter().any(|(s, _, _)| *s == ex("solo")),
        "单类型成员不派生"
    );
}

/// 覆盖:§2.2 SRL-083——计时探针（10 类链 × 30 实例 × 20 对，双引擎 5 迭代均值；
/// println 观测入 ADR-S2-6，门禁不绑墙钟；派生集等价断言为持久锁）。
/// 规模注记：常驻档须秒级（debug 构建下 cax-sco 派生 类×实例 级膨胀——40 类 ×
/// 320 实例档实测 datalog 6.7s/srl 19.8s 每轮，非门禁材料）；ADR 引用的大档
/// 数字为手动 `--nocapture` 复跑产物。
#[test]
fn srl083_dual_engine_timing_probe() {
    let base = core_base(10, 30, 20, 5);
    let iters = 5;
    let t0 = Instant::now();
    let mut dl = HashSet::new();
    for _ in 0..iters {
        dl = datalog_eval(datalog_core_rules(), &base);
    }
    let dl_us = t0.elapsed().as_micros() / iters;
    let t1 = Instant::now();
    let mut srl = HashSet::new();
    for _ in 0..iters {
        srl = srl_eval(&format!("{SRL_PFX}{SRL_CORE}"), &base);
    }
    let srl_us = t1.elapsed().as_micros() / iters;
    assert_eq!(
        dl,
        srl,
        "探针规模派生集分歧（{} / {}）",
        dl.len(),
        srl.len()
    );
    println!(
        "ADR-S2-6 探针：base={} derived={} | datalog 半朴素 {dl_us}µs/iter | srl 逐层全量 {srl_us}µs/iter | 比 {:.1}x",
        base.len(),
        dl.len(),
        srl_us as f64 / dl_us.max(1) as f64
    );
}
