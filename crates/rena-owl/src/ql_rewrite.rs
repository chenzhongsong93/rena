//! OWL 2 QL 查询重写层（批 CE，P2 #9，ADR-CE1）：PerfectRef 式 BGP 重写。
//!
//! QL 的存在意义 = OBDA 不物化——本模块**只做 TBox 驱动的查询期重写**
//! （BGP → BGP 并集），重写产物在原生数据上求值；绝不用前向物化冒充
//! （批 CE §0 表 P2 #9 质疑①裁决）。引擎接线：`RulesetSpec::BuiltinOwlQl`
//! 注册期存 TBox（`RuleSet::ql_tbox` 取回），materialize/compute 恒等空派生
//! + `MaterializeStats::query_rewriting` 诚实标记。
//!
//! 重写规则集（PerfectRef 核心面，TBox 含含闭包预计算后逐原子应用）：
//! - `A(x) ← A'(x)`（A'⊑A，含 equivalentClass 双向 + 传递闭包）；
//! - `P(x,y) ← Q(x,y)`（Q⊑P，含 equivalentProperty + 传递闭包）；
//! - `P(x,y) ← Q(y,x)`（Q⊑P⁻——inverseOf 对称闭包 + subPropertyOf 传播）；
//! - `A(x) ← P(x,_)`（domain(P,A) 或 ∃P 限制 ⊑ A——「类含 from 限制形态」：
//!   T(r, subClassOf, A) ∧ T(r, onProperty, P) ∧ T(r, someValuesFrom, _)）；
//! - `A(x) ← P(_,x)`（range(P,A)，或 onProperty 为 inverse 节点的 ∃P⁻ 限制）。
//!
//! 终止性：重写并集基数硬上限 `MAX_REWRITE_UNION`（批 CE §11 R5 QL 并集爆炸
//! 风险登记），超限 fail-closed `QlError::BudgetExceeded`（不静默截断）。
//!
//! 模式类型选择理由（批 CE 任务书「标注选择理由」）：模式是**库面公开类型**，
//! rena-rdf 无模式类型（模式属 SPARQL AST 居 rena-sparql，rena-owl lib 红线
//! 禁依赖），故自定义最小结构 `QlPattern`/`QlTerm`——三位 Var(String)/Const(Term)/
//! Any（`_` 无名占位，每次现身独立），零依赖、与引擎内部 RuleTerm（'static 名）
//! 解耦。

use crate::rule::vocab;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{HashSet, VecDeque};

/// 重写并集基数硬上限（批 CE §11 R5）
pub const MAX_REWRITE_UNION: usize = 10_000;

/// QL 模式项（变量 / 常量 / 无名占位 `_`）
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum QlTerm {
    Var(String),
    Const(Term),
    /// 无名存在占位（PerfectRef `_`；每次现身独立——求值面按只现一次变量处理）
    Any,
}

/// QL 三元组模式（s/p/o 三位；p 位 Const 须为 NamedNode 才有重写面）
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QlPattern {
    pub s: QlTerm,
    pub p: QlTerm,
    pub o: QlTerm,
}

impl QlPattern {
    pub fn new(s: QlTerm, p: QlTerm, o: QlTerm) -> Self {
        Self { s, p, o }
    }
    /// 类断言便捷构造（`x rdf:type C`）
    pub fn class_atom(x: QlTerm, class: NamedNode) -> Self {
        Self {
            s: x,
            p: QlTerm::Const(Term::NamedNode(vocab::nn(vocab::RDF_TYPE))),
            o: QlTerm::Const(Term::NamedNode(class)),
        }
    }
}

/// QL 重写错误（fail-closed 契约）
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QlError {
    /// 重写并集超预算（批 CE §11 R5；actual = 达阈瞬间的并集基数）
    #[error("QL 重写并集超预算：已 {actual} 超上限 {max}")]
    BudgetExceeded { actual: usize, max: usize },
}

/// TBox 索引（注册期/重写期一次性构建；闭包预计算）
struct TboxIndex {
    /// 类含闭包（严格向：A'⊑A 且 A'≠A；NamedNode 对）
    subc: HashSet<(NamedNode, NamedNode)>,
    /// 属性含闭包（严格向）
    subp: HashSet<(NamedNode, NamedNode)>,
    /// 逆属性闭包（对称：(P,Q) ∈ inv ⇒ (Q,P) ∈ inv；含 spo 传播）
    inv: HashSet<(NamedNode, NamedNode)>,
    /// domain 闭包（(P, C)：dom(P,C)，沿 spo/inv 传播后）
    dom: HashSet<(NamedNode, NamedNode)>,
    /// range 闭包
    rng: HashSet<(NamedNode, NamedNode)>,
    /// ∃P 限制含类（(P, A)：∃P._ ⊑ A——「类含 from 限制形态」；A(x) → P(x,_)）
    from_exists: HashSet<(NamedNode, NamedNode)>,
    /// ∃P⁻ 限制含类（(P, A)：∃P⁻._ ⊑ A；A(x) → P(_,x)）
    from_exists_inv: HashSet<(NamedNode, NamedNode)>,
}

fn nn_of(t: &Term) -> Option<NamedNode> {
    match t {
        Term::NamedNode(n) => Some(n.clone()),
        _ => None,
    }
}

/// TBox → 索引（闭包预计算至不动点；病态臂〔非 IRI 端点〕跳过不报错——
/// 词汇检查归 check_profile_constructs，重写面对不可消费公理保守忽略）
fn build_index(tbox: &[Quad]) -> TboxIndex {
    let sco = vocab::nn(vocab::RDFS_SUBCLASSOF);
    let spo = vocab::nn(vocab::RDFS_SUBPROPERTYOF);
    let eqc = vocab::nn(vocab::OWL_EQUIVALENTCLASS);
    let eqp = vocab::nn(vocab::OWL_EQUIVALENTPROPERTY);
    let inv_p = vocab::nn(vocab::OWL_INVERSEOF);
    let dom_p = vocab::nn(vocab::RDFS_DOMAIN);
    let rng_p = vocab::nn(vocab::RDFS_RANGE);
    let onp = vocab::nn(vocab::OWL_ONPROPERTY);
    let svf = vocab::nn(vocab::OWL_SOMEVALUESFROM);

    let mut subc: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    let mut subp: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    let mut inv: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    let mut dom: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    let mut rng: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    for q in tbox {
        let (Some(a), Some(b)) = (nn_of(&q.s), nn_of(&q.o)) else {
            continue;
        };
        if q.p == sco || q.p == eqc {
            if a != b {
                subc.insert((a.clone(), b.clone()));
            }
            if q.p == eqc && a != b {
                subc.insert((b, a));
            }
        } else if q.p == spo || q.p == eqp {
            if a != b {
                subp.insert((a.clone(), b.clone()));
            }
            if q.p == eqp && a != b {
                subp.insert((b, a));
            }
        } else if q.p == inv_p {
            inv.insert((a.clone(), b.clone()));
            inv.insert((b, a));
        } else if q.p == dom_p {
            dom.insert((a, b));
        } else if q.p == rng_p {
            rng.insert((a, b));
        }
    }
    // 不动点：传递闭包 + inv 沿 spo 传播 + dom/rng 沿 spo/inv 传播
    loop {
        let before = subc.len() + subp.len() + inv.len() + dom.len() + rng.len();
        let subc_new: Vec<(NamedNode, NamedNode)> = subc
            .iter()
            .flat_map(|(a, b)| {
                subc.iter()
                    .filter(move |(b2, _)| b2 == b)
                    .map(move |(_, c)| (a.clone(), c.clone()))
            })
            .filter(|(a, c)| a != c)
            .collect();
        subc.extend(subc_new);
        let subp_new: Vec<(NamedNode, NamedNode)> = subp
            .iter()
            .flat_map(|(a, b)| {
                subp.iter()
                    .filter(move |(b2, _)| b2 == b)
                    .map(move |(_, c)| (a.clone(), c.clone()))
            })
            .filter(|(a, c)| a != c)
            .collect();
        subp.extend(subp_new);
        // inv 沿 spo 传播：Q⊑P ∧ P⁻=P' ⇒ Q⁻=P'
        let inv_new: Vec<(NamedNode, NamedNode)> = inv
            .iter()
            .flat_map(|(p, p2)| {
                subp.iter()
                    .filter(move |(_q, p_sup)| p_sup == p)
                    .map(move |(q, _)| (q.clone(), p2.clone()))
            })
            .collect();
        inv.extend(inv_new);
        // dom/rng 沿 spo 传播：Q⊑P ∧ dom(P,C) ⇒ dom(Q,C)
        let dom_new: Vec<(NamedNode, NamedNode)> = dom
            .iter()
            .flat_map(|(p, c)| {
                subp.iter()
                    .filter(move |(_q, p_sup)| p_sup == p)
                    .map(move |(q, _)| (q.clone(), c.clone()))
            })
            .collect();
        dom.extend(dom_new);
        let rng_new: Vec<(NamedNode, NamedNode)> = rng
            .iter()
            .flat_map(|(p, c)| {
                subp.iter()
                    .filter(move |(_q, p_sup)| p_sup == p)
                    .map(move |(q, _)| (q.clone(), c.clone()))
            })
            .collect();
        rng.extend(rng_new);
        // dom/rng 沿 inv 互换：P⁻=Q ⇒ dom(P,C)⇔rng(Q,C)
        let mut swap_new: Vec<(NamedNode, NamedNode)> = Vec::new();
        for (p, q) in &inv {
            for (p2, c) in &dom {
                if p2 == p {
                    swap_new.push((q.clone(), c.clone()));
                }
            }
        }
        rng.extend(swap_new);
        let mut swap_new: Vec<(NamedNode, NamedNode)> = Vec::new();
        for (p, q) in &inv {
            for (p2, c) in &rng {
                if p2 == p {
                    swap_new.push((q.clone(), c.clone()));
                }
            }
        }
        dom.extend(swap_new);
        if subc.len() + subp.len() + inv.len() + dom.len() + rng.len() == before {
            break;
        }
    }
    // ∃ 限制含类：r = ∃P._ ∧ r⊑A ⇒ from_exists(P, A)；onProperty 为 inverse
    // 节点（T(ip, inverseOf, P)）⇒ from_exists_inv(P, A)。沿 subc 传播：
    // A⊑A' ⇒ (P, A')；沿 subp 传播：Q⊑P ⇒ (Q, A)。
    let mut from_exists: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    let mut from_exists_inv: HashSet<(NamedNode, NamedNode)> = HashSet::new();
    for r in tbox.iter().filter(|q| q.p == onp) {
        let Some(sup) = tbox
            .iter()
            .find(|q| q.p == sco && q.s == r.s)
            .and_then(|q| nn_of(&q.o))
        else {
            continue;
        };
        // r 须确为 someValuesFrom 限制（存在 svf 边；任意 filler——QL 重写 ⊥ 近似）
        if !tbox.iter().any(|q| q.p == svf && q.s == r.s) {
            continue;
        }
        match nn_of(&r.o) {
            Some(p) => {
                from_exists.insert((p, sup));
            }
            None => {
                // inverse 节点：T(r.o, inverseOf, P)
                for iv in tbox.iter().filter(|q| q.p == inv_p && q.s == r.o) {
                    if let Some(p) = nn_of(&iv.o) {
                        from_exists_inv.insert((p, sup.clone()));
                    }
                }
            }
        }
    }
    loop {
        let before = from_exists.len() + from_exists_inv.len();
        let fe_new: Vec<(NamedNode, NamedNode)> = from_exists
            .iter()
            .flat_map(|(p, a)| {
                subc.iter()
                    .filter(move |(_, a2)| a2 == a)
                    .map(move |(a_sub, _)| (p.clone(), a_sub.clone()))
                    .chain(
                        subp.iter()
                            .filter(move |(_, p2)| p2 == p)
                            .map(move |(q, _)| (q.clone(), a.clone())),
                    )
            })
            .collect();
        from_exists.extend(fe_new);
        let fei_new: Vec<(NamedNode, NamedNode)> = from_exists_inv
            .iter()
            .flat_map(|(p, a)| {
                subc.iter()
                    .filter(move |(_, a2)| a2 == a)
                    .map(move |(a_sub, _)| (p.clone(), a_sub.clone()))
                    .chain(
                        subp.iter()
                            .filter(move |(_, p2)| p2 == p)
                            .map(move |(q, _)| (q.clone(), a.clone())),
                    )
            })
            .collect();
        from_exists_inv.extend(fei_new);
        if from_exists.len() + from_exists_inv.len() == before {
            break;
        }
    }
    TboxIndex {
        subc,
        subp,
        inv,
        dom,
        rng,
        from_exists,
        from_exists_inv,
    }
}

/// PerfectRef 单原子重写步（`q[i]` 原位替换产出新查询集；零产出 = 该原子无重写面）
fn rewrite_atom(idx: &TboxIndex, q: &[QlPattern], i: usize, out: &mut Vec<Vec<QlPattern>>) {
    let atom = &q[i];
    let mut push = |pat: QlPattern| {
        let mut q2 = q.to_vec();
        q2[i] = pat;
        out.push(q2);
    };
    let rdf_type = QlTerm::Const(Term::NamedNode(vocab::nn(vocab::RDF_TYPE)));
    if atom.p == rdf_type {
        // 类原子 A(x)
        let QlTerm::Const(Term::NamedNode(a)) = &atom.o else {
            return;
        };
        for (a_sub, _) in idx.subc.iter().filter(|(_, sup)| sup == a) {
            push(QlPattern::new(
                atom.s.clone(),
                rdf_type.clone(),
                QlTerm::Const(Term::NamedNode(a_sub.clone())),
            ));
        }
        for (p, _) in idx.dom.iter().filter(|(_, c)| c == a) {
            push(QlPattern::new(
                atom.s.clone(),
                QlTerm::Const(Term::NamedNode(p.clone())),
                QlTerm::Any,
            ));
        }
        for (p, _) in idx.rng.iter().filter(|(_, c)| c == a) {
            push(QlPattern::new(
                QlTerm::Any,
                QlTerm::Const(Term::NamedNode(p.clone())),
                atom.s.clone(),
            ));
        }
        for (p, _) in idx.from_exists.iter().filter(|(_, c)| c == a) {
            push(QlPattern::new(
                atom.s.clone(),
                QlTerm::Const(Term::NamedNode(p.clone())),
                QlTerm::Any,
            ));
        }
        for (p, _) in idx.from_exists_inv.iter().filter(|(_, c)| c == a) {
            push(QlPattern::new(
                QlTerm::Any,
                QlTerm::Const(Term::NamedNode(p.clone())),
                atom.s.clone(),
            ));
        }
        return;
    }
    // 属性原子 P(x,y)（p 位常量 IRI 才有 spo/inv 重写面）
    let QlTerm::Const(Term::NamedNode(p)) = &atom.p else {
        return;
    };
    for (q_sub, _) in idx.subp.iter().filter(|(_, sup)| sup == p) {
        push(QlPattern::new(
            atom.s.clone(),
            QlTerm::Const(Term::NamedNode(q_sub.clone())),
            atom.o.clone(),
        ));
    }
    for (q_inv, _) in idx.inv.iter().filter(|(_, p2)| p2 == p) {
        push(QlPattern::new(
            atom.o.clone(),
            QlTerm::Const(Term::NamedNode(q_inv.clone())),
            atom.s.clone(),
        ));
    }
}

/// PerfectRef BGP 重写（批 CE，P2 #9）：`patterns` = 合取 BGP，`tbox` = QL TBox
/// 公理集。返回并集查询集（含原查询——PerfectRef 恒含恒等元）；逐原子重写至
/// 不动点，并集基数超 `MAX_REWRITE_UNION` fail-closed `QlError::BudgetExceeded`。
pub fn rewrite_ql(patterns: &[QlPattern], tbox: &[Quad]) -> Result<Vec<Vec<QlPattern>>, QlError> {
    let idx = build_index(tbox);
    let mut union: Vec<Vec<QlPattern>> = Vec::new();
    let mut seen: HashSet<Vec<QlPattern>> = HashSet::new();
    let mut queue: VecDeque<Vec<QlPattern>> = VecDeque::new();
    let mut initial: Vec<QlPattern> = patterns.to_vec();
    initial.sort();
    queue.push_back(initial.clone());
    seen.insert(initial);
    while let Some(q) = queue.pop_front() {
        // seen 集已保证 q 唯一（首次出队即入并集）
        union.push(q.clone());
        if union.len() > MAX_REWRITE_UNION {
            return Err(QlError::BudgetExceeded {
                actual: union.len(),
                max: MAX_REWRITE_UNION,
            });
        }
        for i in 0..q.len() {
            let mut news = Vec::new();
            rewrite_atom(&idx, &q, i, &mut news);
            for mut q2 in news {
                q2.sort();
                if seen.insert(q2.clone()) {
                    queue.push_back(q2);
                }
            }
        }
    }
    Ok(union)
}
