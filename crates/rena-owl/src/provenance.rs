//! 推理证明链（批 AS，ADR-AS1~AS3；P2 验收标准第 7 条前半——「推理证明链
//! （provenance，可追溯隐含三元组的推理路径）」库级清偿）。
//!
//! 技术路线 = 深查 07 §3.4 Evee（KR2024）：物化期存 derivation 记录（规则实例 +
//! 前提）→ 查询期后向遍历抽证明。ELK 已证明该路线多项式可行；rena 只取算法思想
//! （不需要 Evee 库本身——Java/ELK 绑定）。
//!
//! 双深查提案收口（spec §0）：内存/会话级取深查 07 §4.3 方案 A 的逻辑结构
//! （rule_id + 前提集）；对外表达取深查 04 §4.5 的 RDF-star 形态（derivedBy/
//! basedOn 词汇表）——字节级布局（31B/48B）属落盘向，本批不落盘（批 W 落盘
//! 裁决一致：持久介质归组装层）。
//!
//! 证明语义边界（ADR-AS1 裁决④ + §1）：分层 Datalog 证明只记**正前提**（body
//! Pos 原子实例化；Neg 原子不进前提集——NAF 负前提表达归 v3）；同一 quad 多推导
//! 路径 **first-wins**（首条推导保留；多路径全集 + min-size/min-depth DP 选优
//! 归 v3，Evee §「证明大小可优化」）。

use crate::error::ReasonerError;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 证明词汇表命名空间（批 AS 定版，对齐批 AP oag: 命名惯例）
pub const PROOF_NS: &str = "https://rena.dev/owl#";
/// `<<结论>> provenance:derivedBy <规则 IRI>`——结论由哪条规则推出
pub const PROOF_DERIVED_BY: &str = "https://rena.dev/owl#derivedBy";
/// `<<结论>> provenance:basedOn <<前提>>`——结论的证据前提（每前提一条）
pub const PROOF_BASED_ON: &str = "https://rena.dev/owl#basedOn";
/// 规则 IRI 前缀：`urn:rena:rule:{id}`（id = 规则集规则名，如 "scm-sco"）
pub const RULE_IRI_PREFIX: &str = "urn:rena:rule:";

/// 后向遍历深度上限（fail-closed 护栏，批 K EXISTS 预算同型）
pub const MAX_PROOF_DEPTH: usize = 256;
/// 后向遍历展开节点数上限（防病态 DAG 膨胀——Reference 引用语义下正常面远低于此）
pub const MAX_PROOF_NODES: usize = 10_000;

/// 单条派生记录（ADR-AS1）：产出点首录（first-wins）——rule = 规则名
/// （OWL RL 78 内建 id / Custom 规则 id）；premises = body Pos 原子经完整替换
/// 实例化的正前提集（图位与结论一致 = first_g；Builtin/Neg 不进前提集）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Derivation {
    pub rule: String,
    pub premises: Vec<Quad>,
}

/// 派生记录表（物化期记录器 + 查询期求证面）。记录预算由
/// `MaterializeLimits::max_derivation_records` 把守（超限停记不停推——derivation
/// 是辅助观测面非语义依赖，派生集正确性不受影响；truncated 诚实标记）。
#[derive(Debug, Clone, Default)]
pub struct DerivationLog {
    map: HashMap<Quad, Derivation>,
    pub truncated: bool,
}

impl DerivationLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn get(&self, q: &Quad) -> Option<&Derivation> {
        self.map.get(q)
    }

    /// 表键集快照（会话层同步校验/测试面）
    pub fn keys(&self) -> impl Iterator<Item = &Quad> {
        self.map.keys()
    }

    /// 消费为裸映射（ClosureResult/DeletionOutcome 承载面）
    pub fn into_map(self) -> HashMap<Quad, Derivation> {
        self.map
    }

    /// 产出点记录（engine 内部）：first-wins——同 quad 已有记录不覆盖（首条推导
    /// 保留，ADR-AS1 裁决④）；预算超限停记 + truncated 标记（推理继续，诚实观测）。
    pub(crate) fn record(&mut self, q: Quad, rule: &str, premises: Vec<Quad>, max_records: u64) {
        if max_records == 0 {
            return; // 记录关闭（零开销形态）
        }
        if self.map.len() as u64 >= max_records {
            self.truncated = true;
            return;
        }
        self.map.entry(q).or_insert_with(|| Derivation {
            rule: rule.to_string(),
            premises,
        });
    }
}

/// 证明树节点（ADR-AS2）：conclusion 的推导 = rule + premises；前提为断言
/// （终点）、派生（递归展开）或引用（已展开过的派生——循环推导环/共享子证明，
/// 防止 DAG 树状展开膨胀）。
#[derive(Debug, Clone, PartialEq)]
pub struct ProofNode {
    pub conclusion: Quad,
    pub rule: String,
    pub premises: Vec<ProofPremise>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ProofPremise {
    /// 断言事实（证明终点）；记录截断场景下「缺失记录的派生前提」亦诚实呈现为
    /// Asserted（观测降级——truncated 已在 stats 标记，非语义错误）
    Asserted(Quad),
    /// 派生前提——证明递归展开
    Derived(Box<ProofNode>),
    /// 已展开过的派生 quad（引用语义：其证明已在本证明树别处出现）
    Reference(Quad),
}

/// explain 后向遍历（Evee 路线，ADR-AS2）：从 target 起沿 derivation 表回溯至
/// 断言前提。target 无记录 → `NotDerived`（fail-closed 语义门——调用方
/// ReasonerSession::explain 已按三态文案门控，本函数面向裸表：泛 NotDerived）。
pub fn explain_quad(
    log: &HashMap<Quad, Derivation>,
    target: &Quad,
) -> Result<ProofNode, ReasonerError> {
    if !log.contains_key(target) {
        return Err(ReasonerError::NotDerived(format!(
            "quad {target:?} 无 derivation 记录"
        )));
    }
    let mut seen: HashSet<Quad> = HashSet::new();
    seen.insert(target.clone());
    let mut budget = MAX_PROOF_NODES;
    explain_node(log, target, &mut seen, &mut budget, 0)
}

fn explain_node(
    log: &HashMap<Quad, Derivation>,
    q: &Quad,
    seen: &mut HashSet<Quad>,
    budget: &mut usize,
    depth: usize,
) -> Result<ProofNode, ReasonerError> {
    if depth > MAX_PROOF_DEPTH {
        return Err(ReasonerError::QuotaExceeded {
            what: "证明链深度",
            actual: depth as u64,
            max: MAX_PROOF_DEPTH as u64,
        });
    }
    if *budget == 0 {
        return Err(ReasonerError::QuotaExceeded {
            what: "证明链节点数",
            actual: MAX_PROOF_NODES as u64,
            max: MAX_PROOF_NODES as u64,
        });
    }
    *budget -= 1;
    let d = log
        .get(q)
        .ok_or_else(|| ReasonerError::NotDerived(format!("quad {q:?} 无 derivation 记录")))?;
    let mut premises = Vec::with_capacity(d.premises.len());
    for p in &d.premises {
        if log.contains_key(p) {
            if seen.contains(p) {
                // 循环推导环（如 eq-sym 互推）/ 共享子证明——引用收口，保证有限性
                premises.push(ProofPremise::Reference(p.clone()));
            } else {
                seen.insert(p.clone());
                premises.push(ProofPremise::Derived(Box::new(explain_node(
                    log,
                    p,
                    seen,
                    budget,
                    depth + 1,
                )?)));
            }
        } else {
            premises.push(ProofPremise::Asserted(p.clone()));
        }
    }
    Ok(ProofNode {
        conclusion: q.clone(),
        rule: d.rule.clone(),
        premises,
    })
}

/// 规则名 → 规则 IRI（`urn:rena:rule:{id}`）。IRIREF 禁字符 fail-closed
/// （NamedNode 构造无校验——Custom 规则名是用户输入面，拼接点必须自守）。
fn rule_iri(rule: &str) -> Result<NamedNode, ReasonerError> {
    if rule.is_empty()
        || rule
            .chars()
            .any(|c| c.is_whitespace() || "<>\"{}|^`\\".contains(c))
    {
        return Err(ReasonerError::Unsupported(format!(
            "规则名 {rule:?} 含 IRIREF 禁字符，不可构造规则 IRI（fail-closed）"
        )));
    }
    Ok(NamedNode::new(format!("{RULE_IRI_PREFIX}{rule}")))
}

fn quad_triple_term(q: &Quad) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(
        q.s.clone(),
        q.p.clone(),
        q.o.clone(),
    )))
}

/// 证明树 → RDF-star quad 集（ADR-AS3，深查 04 §4.5 表达形态）：
/// - 每节点：`<<结论>> provenance:derivedBy <urn:rena:rule:{id}>`
/// - 每前提：`<<结论>> provenance:basedOn <<前提>>`（含断言/引用/派生前提）
/// - `Derived` 前提递归展开为独立节点（扁平集）；`Reference` 前提只挂引用边
///   （其证明已展开，不重复产出）。
///
/// 全部 quad 落 `graph`（None = 默认图）；嵌套 triple term 经 Term::Triple 递归
/// 构造（批 C star 序列化器 `<<( )>>` 全链支持——证明集可直接装载 rena 查询面）。
pub fn proof_to_quads(
    proof: &ProofNode,
    graph: Option<NamedNode>,
) -> Result<Vec<Quad>, ReasonerError> {
    let mut out = Vec::new();
    emit_proof_node(proof, &graph, &mut out)?;
    Ok(out)
}

fn emit_proof_node(
    node: &ProofNode,
    g: &Option<NamedNode>,
    out: &mut Vec<Quad>,
) -> Result<(), ReasonerError> {
    let subj = quad_triple_term(&node.conclusion);
    out.push(Quad {
        g: g.clone(),
        s: subj.clone(),
        p: NamedNode::new(PROOF_DERIVED_BY),
        o: Term::NamedNode(rule_iri(&node.rule)?),
    });
    for p in &node.premises {
        let pq = match p {
            ProofPremise::Asserted(q) | ProofPremise::Reference(q) => q,
            ProofPremise::Derived(n) => &n.conclusion,
        };
        out.push(Quad {
            g: g.clone(),
            s: subj.clone(),
            p: NamedNode::new(PROOF_BASED_ON),
            o: quad_triple_term(pq),
        });
        if let ProofPremise::Derived(n) = p {
            emit_proof_node(n, g, out)?;
        }
    }
    Ok(())
}
