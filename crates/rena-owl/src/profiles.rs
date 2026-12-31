//! OWL 2 profiles（批 CE，P2 #9，ADR-CE1）：EL / QL / RL 三 profile trait 并存。
//!
//! - **EL** = 补全规则表（`owl_el_rules`）——class 层闭包（subClassOf 传递 /
//!   intersection 类层 + 实例层〔RL cls-int1/2 形态复用〕/ someValuesFrom 组合
//!   / hasValue / role chain〔prp-spo 族〕/ domain/range）+ 具身 RHS 存在量词
//!   走 Skolem 哨兵个体（`el_skolem_iri` 确定性命名）受控 chase，配额守卫复用
//!   MaterializeLimits。规则表 spec_id 以 `el-` 前缀命名空间化，与 RL 78 条
//!   并存互不妨碍（同引擎双注册不串味）。
//! - **QL** = 查询重写层（`crate::ql_rewrite`，不物化）——本文件仅承载 profile
//!   词汇检查。
//! - **RL** = 既有 Datalog 78 条（`crate::owl_rl`）。
//!
//! `check_profile_constructs` = profile 词汇检查：列出子集外公理构造（库面只出
//! 报告；严格档拒收/宽档 WARN 由调用方裁决——批 CE 任务书逐字口径）。

use crate::owl_rl::{list2, list3, rule as rl_rule};
use crate::rule::{atom, cnn, pos, v, vocab, BodyAtom, BuiltinAtom, Rule, RuleTerm};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::HashSet;

/// OWL 2 profile 枚举（RL 列入供三 profile 统一检查入口；RL = 全集恒零违例）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Profile {
    OwlEl,
    OwlQl,
    OwlRl,
}

impl Profile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Profile::OwlEl => "owl-el",
            Profile::OwlQl => "owl-ql",
            Profile::OwlRl => "owl-rl",
        }
    }
}

/// profile 词汇违例（子集外构造指认；库面只出报告不拒收）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileViolation {
    /// 违例构造（谓语/类 IRI 或构造名）
    pub construct: String,
    /// 所在主语（定位用；构造级违例时可为空串）
    pub subject: String,
    pub detail: String,
}

// —— Skolem 哨兵个体（EL 具身 chase）——

/// Skolem 哨兵个体 IRI 前缀（EL 受控 chase 具身 RHS 存在量词产物）
pub const EL_SKOLEM_PREFIX: &str = "urn:rena:el:skolem:";

/// 确定性 Skolem 命名：FNV-1a 64（seed ‖ 各输入项串行化）。零新依赖；
/// 同 seed+同输入恒同名（物化幂等——FactStore 去重吸收重放，跨次物化同名
/// 可审计）。项串行化 = 类标签 + 内容（IRI/bnode/字面量三族分隔符防拼接歧义）。
pub fn el_skolem_iri(seed: &str, inputs: &[&Term]) -> NamedNode {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a offset basis
    let mut feed = |bytes: &[u8]| {
        for b in bytes {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3); // FNV prime
        }
    };
    feed(seed.as_bytes());
    for t in inputs {
        feed(&[0xff]); // 项分隔
        match t {
            Term::NamedNode(n) => {
                feed(b"iri:");
                feed(n.0.as_bytes());
            }
            Term::BlankNode(l) => {
                feed(b"bn:");
                feed(l.as_bytes());
            }
            Term::Literal(l) => {
                feed(b"lit:");
                feed(l.lexical.as_bytes());
                if let Some(d) = &l.datatype {
                    feed(b"^^");
                    feed(d.0.as_bytes());
                }
                if let Some(lang) = &l.lang {
                    feed(b"@");
                    feed(lang.as_bytes());
                }
            }
            Term::Triple(_) => feed(b"tt"),
        }
    }
    NamedNode::new(format!("{EL_SKOLEM_PREFIX}{h:016x}"))
}

// —— EL 补全规则表 ——

/// EL 规则表规范 ID 全集（审计锚，OWL-106）
pub const OWL_EL_RULE_IDS: [&str; 24] = [
    "el-cax-sco",
    "el-cax-eqc1",
    "el-cax-eqc2",
    "el-scm-spo",
    "el-scm-eqp1",
    "el-scm-eqp2",
    "el-int-sco-l2",
    "el-int-sco-l3",
    "el-int-compose-l2",
    "el-int-compose-l3",
    "el-cls-int1-l2",
    "el-cls-int2-l2",
    "el-svf-c",
    "el-svf-r",
    "el-svf-chase",
    "el-cls-svf1",
    "el-cls-svf2",
    "el-cls-hv1",
    "el-cls-hv2",
    "el-prp-spo1",
    "el-prp-spo2-l2",
    "el-prp-spo2-l3",
    "el-prp-dom",
    "el-prp-rng",
];

fn ty() -> RuleTerm {
    cnn(vocab::RDF_TYPE)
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
fn svf() -> RuleTerm {
    cnn(vocab::OWL_SOMEVALUESFROM)
}
fn onp() -> RuleTerm {
    cnn(vocab::OWL_ONPROPERTY)
}
fn hv() -> RuleTerm {
    cnn(vocab::OWL_HASVALUE)
}
fn thing() -> RuleTerm {
    cnn(vocab::OWL_THING)
}

fn skolem(seed: &'static str, inputs: &'static [&'static str], out: &'static str) -> BodyAtom {
    BodyAtom::Builtin(BuiltinAtom::Skolem { seed, inputs, out })
}

/// OWL EL 补全规则表（批 CE，P2 #9）。class 层闭包 + 实例层具身 chase：
///
/// - subclass 传递 / equivalentClass·equivalentProperty 双向降级 / subPropertyOf 传递；
/// - intersection：类层（C≡A⊓B ⇒ C⊑A/C⊑B；A⊑C₁∧A⊑C₂ ⇒ A⊑C）+ 实例层
///   （RL cls-int1/cls-int2 链长 2 形态复用）；
/// - someValuesFrom 组合：A⊑∃R.B ∧ B⊑C ⇒ A⊑∃R.C（el-svf-c）；A⊑∃R.B ∧ R⊑S ⇒
///   A⊑∃S.B（el-svf-r）——RHS 存在量词节点 = Skolem 哨兵限制节点
///   `sk("el-svf", P, C)`（确定性，同 (P,C) 恒同节点 ⇒ 组合链终止 = 类有限集饱和）；
/// - 具身 chase：x:A ∧ A⊑r ∧ r=∃R.B ⇒ x R sk("el-chase", x, r) ∧ sk:B——
///   循环存在量词 TBox（A⊑∃R.A）由 MaterializeLimits 配额 fail-closed 守卫；
/// - hasValue（RL cls-hv1/hv2 形态复用）/ role chain（prp-spo1 + spo2 链长 2/3
///   特化）/ domain / range。
#[allow(clippy::vec_init_then_push)] // EL 规则表逐段构建（分组注释可读性优先，清单体量超 vec![] 字面量舒适区）
pub fn owl_el_rules() -> Vec<Rule> {
    let mut rs: Vec<Rule> = Vec::new();

    // —— 类层脚手架 ——
    // el-cax-sco: T(c1,sco,c2) ∧ T(c2,sco,c3) ⇒ T(c1,sco,c3)
    rs.push(rl_rule(
        "el-cax-sco",
        "el-cax-sco",
        vec![pos(v("c1"), sco(), v("c2")), pos(v("c2"), sco(), v("c3"))],
        vec![atom(v("c1"), sco(), v("c3"))],
    ));
    // el-cax-eqc1/eqc2: equivalentClass ⇒ 双向 subClassOf
    rs.push(rl_rule(
        "el-cax-eqc1",
        "el-cax-eqc1",
        vec![pos(v("c1"), eqc(), v("c2"))],
        vec![atom(v("c1"), sco(), v("c2"))],
    ));
    rs.push(rl_rule(
        "el-cax-eqc2",
        "el-cax-eqc2",
        vec![pos(v("c1"), eqc(), v("c2"))],
        vec![atom(v("c2"), sco(), v("c1"))],
    ));
    // el-scm-spo: subPropertyOf 传递
    rs.push(rl_rule(
        "el-scm-spo",
        "el-scm-spo",
        vec![pos(v("p1"), spo(), v("p2")), pos(v("p2"), spo(), v("p3"))],
        vec![atom(v("p1"), spo(), v("p3"))],
    ));
    // el-scm-eqp1/eqp2: equivalentProperty ⇒ 双向 subPropertyOf
    rs.push(rl_rule(
        "el-scm-eqp1",
        "el-scm-eqp1",
        vec![pos(v("p1"), eqp(), v("p2"))],
        vec![atom(v("p1"), spo(), v("p2"))],
    ));
    rs.push(rl_rule(
        "el-scm-eqp2",
        "el-scm-eqp2",
        vec![pos(v("p1"), eqp(), v("p2"))],
        vec![atom(v("p2"), spo(), v("p1"))],
    ));

    // —— intersection（类层 + 实例层）——
    // el-int-sco-l2/l3: T(c,intersectionOf,[c1..cn]) ⇒ T(c,sco,ci)（C⊓D ⊑ C/D）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    rs.push(rl_rule(
        "el-int-sco-l2",
        "el-int-sco-l2",
        body,
        vec![atom(v("c"), sco(), v("c1")), atom(v("c"), sco(), v("c2"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    rs.push(rl_rule(
        "el-int-sco-l3",
        "el-int-sco-l3",
        body,
        vec![
            atom(v("c"), sco(), v("c1")),
            atom(v("c"), sco(), v("c2")),
            atom(v("c"), sco(), v("c3")),
        ],
    ));
    // el-int-compose-l2/l3: A⊑C₁ ∧ A⊑C₂ ∧ C≡C₁⊓C₂ ⇒ A⊑C
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.extend([pos(v("a"), sco(), v("c1")), pos(v("a"), sco(), v("c2"))]);
    rs.push(rl_rule(
        "el-int-compose-l2",
        "el-int-compose-l2",
        body,
        vec![atom(v("a"), sco(), v("c"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list3(v("l"), v("c1"), v("c2"), v("c3"), "zl2", "zl3"));
    body.extend([
        pos(v("a"), sco(), v("c1")),
        pos(v("a"), sco(), v("c2")),
        pos(v("a"), sco(), v("c3")),
    ]);
    rs.push(rl_rule(
        "el-int-compose-l3",
        "el-int-compose-l3",
        body,
        vec![atom(v("a"), sco(), v("c"))],
    ));
    // el-cls-int1-l2 / el-cls-int2-l2（RL cls-int1/cls-int2 链长 2 形态复用：
    // 实例层交集归属/反推）
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.extend([pos(v("y"), ty(), v("c1")), pos(v("y"), ty(), v("c2"))]);
    rs.push(rl_rule(
        "el-cls-int1-l2",
        "el-cls-int1-l2",
        body,
        vec![atom(v("y"), ty(), v("c"))],
    ));
    let mut body = vec![pos(v("c"), cnn(vocab::OWL_INTERSECTIONOF), v("l"))];
    body.extend(list2(v("l"), v("c1"), v("c2"), "zl"));
    body.push(pos(v("y"), ty(), v("c")));
    rs.push(rl_rule(
        "el-cls-int2-l2",
        "el-cls-int2-l2",
        body,
        vec![atom(v("y"), ty(), v("c1")), atom(v("y"), ty(), v("c2"))],
    ));

    // —— someValuesFrom 组合 + 具身 chase ——
    // el-svf-c: A⊑r ∧ r=∃R.B ∧ B⊑C ⇒ A⊑sk(∃R.C)（Skolem 哨兵限制节点，
    // inputs = (R,C)——同 (R,C) 恒同节点，组合链在类有限集上饱和终止）
    rs.push(rl_rule(
        "el-svf-c",
        "el-svf-c",
        vec![
            pos(v("a"), sco(), v("r")),
            pos(v("r"), svf(), v("b")),
            pos(v("r"), onp(), v("p")),
            pos(v("b"), sco(), v("c")),
            skolem("el-svf", &["p", "c"], "r2"),
        ],
        vec![
            atom(v("a"), sco(), v("r2")),
            atom(v("r2"), onp(), v("p")),
            atom(v("r2"), svf(), v("c")),
        ],
    ));
    // el-svf-r: A⊑r ∧ r=∃R.B ∧ R⊑S ⇒ A⊑sk(∃S.B)
    rs.push(rl_rule(
        "el-svf-r",
        "el-svf-r",
        vec![
            pos(v("a"), sco(), v("r")),
            pos(v("r"), svf(), v("b")),
            pos(v("r"), onp(), v("p")),
            pos(v("p"), spo(), v("s")),
            skolem("el-svf", &["s", "b"], "r2"),
        ],
        vec![
            atom(v("a"), sco(), v("r2")),
            atom(v("r2"), onp(), v("s")),
            atom(v("r2"), svf(), v("b")),
        ],
    ));
    // el-svf-chase: x:A ∧ A⊑r ∧ r=∃R.B ⇒ x R sk(x,r) ∧ sk(x,r):B（具身哨兵个体）
    rs.push(rl_rule(
        "el-svf-chase",
        "el-svf-chase",
        vec![
            pos(v("x"), ty(), v("a")),
            pos(v("a"), sco(), v("r")),
            pos(v("r"), svf(), v("b")),
            pos(v("r"), onp(), v("p")),
            skolem("el-chase", &["x", "r"], "w"),
        ],
        vec![atom(v("x"), v("p"), v("w")), atom(v("w"), ty(), v("b"))],
    ));
    // el-cls-svf1/svf2（RL 形态复用：数据面已有 R 边 ⇒ 归属 ∃R.B / ∃R.Thing）
    rs.push(rl_rule(
        "el-cls-svf1",
        "el-cls-svf1",
        vec![
            pos(v("x"), svf(), v("y")),
            pos(v("x"), onp(), v("p")),
            pos(v("u"), v("p"), v("w")),
            pos(v("w"), ty(), v("y")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));
    rs.push(rl_rule(
        "el-cls-svf2",
        "el-cls-svf2",
        vec![
            pos(v("x"), svf(), thing()),
            pos(v("x"), onp(), v("p")),
            pos(v("u"), v("p"), v("w")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));

    // —— hasValue（RL cls-hv1/hv2 形态复用）——
    rs.push(rl_rule(
        "el-cls-hv1",
        "el-cls-hv1",
        vec![
            pos(v("x"), hv(), v("y")),
            pos(v("x"), onp(), v("p")),
            pos(v("u"), ty(), v("x")),
        ],
        vec![atom(v("u"), v("p"), v("y"))],
    ));
    rs.push(rl_rule(
        "el-cls-hv2",
        "el-cls-hv2",
        vec![
            pos(v("x"), hv(), v("y")),
            pos(v("x"), onp(), v("p")),
            pos(v("u"), v("p"), v("y")),
        ],
        vec![atom(v("u"), ty(), v("x"))],
    ));

    // —— role chain（prp-spo 族）+ domain/range ——
    rs.push(rl_rule(
        "el-prp-spo1",
        "el-prp-spo1",
        vec![pos(v("p1"), spo(), v("p2")), pos(v("x"), v("p1"), v("y"))],
        vec![atom(v("x"), v("p2"), v("y"))],
    ));
    let mut body = vec![pos(v("p"), cnn(vocab::OWL_PROPERTYCHAINAXIOM), v("l"))];
    body.extend(list2(v("l"), v("p1"), v("p2"), "zl"));
    body.extend([
        pos(v("x"), v("p1"), v("y1")),
        pos(v("y1"), v("p2"), v("y2")),
    ]);
    rs.push(rl_rule(
        "el-prp-spo2-l2",
        "el-prp-spo2-l2",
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
    rs.push(rl_rule(
        "el-prp-spo2-l3",
        "el-prp-spo2-l3",
        body,
        vec![atom(v("x"), v("p"), v("y3"))],
    ));
    rs.push(rl_rule(
        "el-prp-dom",
        "el-prp-dom",
        vec![
            pos(v("p"), cnn(vocab::RDFS_DOMAIN), v("c")),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("x"), ty(), v("c"))],
    ));
    rs.push(rl_rule(
        "el-prp-rng",
        "el-prp-rng",
        vec![
            pos(v("p"), cnn(vocab::RDFS_RANGE), v("c")),
            pos(v("x"), v("p"), v("y")),
        ],
        vec![atom(v("y"), ty(), v("c"))],
    ));

    rs
}

// —— profile 词汇检查 ——

/// owl:minCardinality（vocab 未收常量，本地串）
const OWL_MINCARDINALITY: &str = "http://www.w3.org/2002/07/owl#minCardinality";
const OWL_CARDINALITY: &str = "http://www.w3.org/2002/07/owl#cardinality";
const OWL_REFLEXIVEPROPERTY: &str = "http://www.w3.org/2002/07/owl#ReflexiveProperty";
const OWL_HASSELF: &str = "http://www.w3.org/2002/07/owl#hasSelf";

/// 谓语级子集外构造（p 位命中即违例）
fn forbidden_predicates(profile: Profile) -> &'static [&'static str] {
    match profile {
        Profile::OwlRl => &[],
        Profile::OwlEl => &[
            vocab::OWL_UNIONOF,
            vocab::OWL_COMPLEMENTOF,
            vocab::OWL_ALLVALUESFROM,
            vocab::OWL_MAXCARDINALITY,
            vocab::OWL_MAXQUALIFIEDCARDINALITY,
            OWL_HASSELF,
            vocab::OWL_HASKEY,
            vocab::OWL_SAMEAS,
            vocab::OWL_DIFFERENTFROM,
            vocab::OWL_INVERSEOF,
            vocab::OWL_DISTINCTMEMBERS,
            vocab::OWL_MEMBERS,
            vocab::OWL_ONCLASS,
            OWL_MINCARDINALITY,
            OWL_CARDINALITY,
        ],
        Profile::OwlQl => &[
            vocab::OWL_INTERSECTIONOF,
            vocab::OWL_UNIONOF,
            vocab::OWL_COMPLEMENTOF,
            vocab::OWL_ALLVALUESFROM,
            vocab::OWL_HASVALUE,
            vocab::OWL_ONEOF,
            vocab::OWL_MAXCARDINALITY,
            vocab::OWL_MAXQUALIFIEDCARDINALITY,
            OWL_HASSELF,
            vocab::OWL_HASKEY,
            vocab::OWL_PROPERTYCHAINAXIOM,
            vocab::OWL_SAMEAS,
            vocab::OWL_DIFFERENTFROM,
            vocab::OWL_DISTINCTMEMBERS,
            vocab::OWL_MEMBERS,
            vocab::OWL_ONCLASS,
            OWL_MINCARDINALITY,
            OWL_CARDINALITY,
        ],
    }
}

/// 类型级子集外构造（T(·, rdf:type, T) 命中即违例）
fn forbidden_types(profile: Profile) -> &'static [&'static str] {
    match profile {
        Profile::OwlRl => &[],
        Profile::OwlEl => &[
            vocab::OWL_FUNCTIONALPROPERTY,
            vocab::OWL_INVERSEFUNCTIONALPROPERTY,
            vocab::OWL_SYMMETRICPROPERTY,
            vocab::OWL_ASYMMETRICPROPERTY,
            vocab::OWL_IRREFLEXIVEPROPERTY,
            vocab::OWL_ALLDIFFERENT,
            vocab::OWL_ALLDISJOINTCLASSES,
            vocab::OWL_ALLDISJOINTPROPERTIES,
        ],
        Profile::OwlQl => &[
            vocab::OWL_TRANSITIVEPROPERTY,
            vocab::OWL_FUNCTIONALPROPERTY,
            vocab::OWL_INVERSEFUNCTIONALPROPERTY,
            vocab::OWL_SYMMETRICPROPERTY,
            vocab::OWL_ASYMMETRICPROPERTY,
            OWL_REFLEXIVEPROPERTY,
            vocab::OWL_IRREFLEXIVEPROPERTY,
            vocab::OWL_ALLDIFFERENT,
            vocab::OWL_ALLDISJOINTCLASSES,
            vocab::OWL_ALLDISJOINTPROPERTIES,
        ],
    }
}

/// profile 词汇检查（批 CE，P2 #9）：扫描 quads，列出 profile 子集外公理构造。
/// 库面只出报告——严格档拒收 / 宽档 WARN 由调用方裁决。RL = 全集恒空报告。
///
/// 粒度：谓语级（restriction/公理承载谓语）+ 类型级（属性特征/AllXxx 容器类）+
/// EL oneOf 特案（EL++ 仅容单例 oneOf——first/rest 链长 ≥2 才违例）。
pub fn check_profile_constructs(quads: &[Quad], profile: Profile) -> Vec<ProfileViolation> {
    if profile == Profile::OwlRl {
        return Vec::new();
    }
    let mut out = Vec::new();
    let forbidden_p: HashSet<&str> = forbidden_predicates(profile).iter().copied().collect();
    let forbidden_t: HashSet<&str> = forbidden_types(profile).iter().copied().collect();
    let rdf_type = vocab::nn(vocab::RDF_TYPE);
    for q in quads {
        if forbidden_p.contains(q.p.0.as_str()) {
            out.push(ProfileViolation {
                construct: q.p.0.clone(),
                subject: term_label(&q.s),
                detail: format!("{} 子集外谓语构造", profile.as_str()),
            });
        }
        if q.p == rdf_type {
            if let Term::NamedNode(o) = &q.o {
                if forbidden_t.contains(o.0.as_str()) {
                    out.push(ProfileViolation {
                        construct: o.0.clone(),
                        subject: term_label(&q.s),
                        detail: format!("{} 子集外类型构造", profile.as_str()),
                    });
                }
            }
        }
    }
    // EL oneOf 特案：单例容（EL++ 公名），≥2 成员违例
    if profile == Profile::OwlEl {
        let first = vocab::nn(vocab::RDF_FIRST);
        let rest = vocab::nn(vocab::RDF_REST);
        let nil = Term::NamedNode(vocab::nn(vocab::RDF_NIL));
        for q in quads {
            if q.p.0 != vocab::OWL_ONEOF {
                continue;
            }
            // 链长：沿 first/rest 计数（断链按已见计——病态列表不掩盖违例面）
            let mut len = 0usize;
            let mut cur = q.o.clone();
            loop {
                if cur == nil {
                    break;
                }
                let Some(f) = quads
                    .iter()
                    .find(|f| f.p == first && f.s == cur)
                    .map(|f| f.o.clone())
                else {
                    break;
                };
                let _ = f;
                len += 1;
                let Some(nx) = quads
                    .iter()
                    .find(|f| f.p == rest && f.s == cur)
                    .map(|f| f.o.clone())
                else {
                    break;
                };
                cur = nx;
            }
            if len >= 2 {
                out.push(ProfileViolation {
                    construct: vocab::OWL_ONEOF.to_string(),
                    subject: term_label(&q.s),
                    detail: format!("owl-el 仅容单例 oneOf（EL++ 公名面），实见 {len} 成员"),
                });
            }
        }
    }
    out
}

fn term_label(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(l) => l.clone(),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(_) => "<triple-term>".to_string(),
    }
}
