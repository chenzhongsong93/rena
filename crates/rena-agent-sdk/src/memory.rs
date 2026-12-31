//! 批 BW2（ADR-BW2-2）：Agent 记忆**语义层**——turn 对话模型 + recall
//! 检索策略 + episodic 归档，从 rena-oag `memory.rs` 逐字迁出（仅 import
//! 改向；机制面 `memory_graph_iri`/`MemoryKind`/`AgentSessionMeta` 单源消费
//! rena-oag，不复制）。
//!
//! 定位注记（ADR-POS1）：本模块是「应用 schema 约定」的**参考实现**——
//! 数据库核心承诺 = rena-oag 机制层；应用可用自己的 schema + SPARQL 在
//! 同一机制面上等价自建（本 crate 非核心承诺，可被应用自写替代）。
//!
//! - `append_turn`（session/episodic 写）：session 图写 `agent:AgentTurn`
//!   （turnIndex = 会话内已有 turn 计数 + 1——图内 type 计数，图小可全扫；
//!   单写者门内 count→write 串行）；archive_episodic=true 时同事务追加
//!   episodic 图事件（IRI = `{turn IRI}:event`）；
//! - `recall`（v1 结构化检索——向量混合明确不做，spec 登记）：① session
//!   段最近 window 个 turn 倒序 + q 子串命中 observation/decision；
//!   ② kinds 段 Episodic/Semantic/Procedural 各图全扫子串匹配；合并稳定
//!   输出（session 先、kinds 按声明序去重后），总上限 k。

use crate::vocab as sv;
use rena_oag::memory::{memory_graph_iri, AgentSessionMeta, MemoryKind};
use rena_oag::vocab::{self, agent};
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::Dataset;
use rena_storage::{Graph, WriteTx};

// —— xsd 词法类型 IRI（rena-oag memory.rs 同串钉版——各自私有复制不跨
// crate 暴露私有 helper，批 BW2 迁移纪律）——
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";

/// recall 命中总数缺省上限（k=0/未给时）
pub const DEFAULT_RECALL_K: usize = 50;
/// recall session 段窗口缺省（window=0/未给时）
pub const DEFAULT_RECALL_WINDOW: usize = 10;

/// 当前时刻 xsd:dateTime 词法（rena-oag 同款——DateTime::now_utc
/// .to_lexical() = `YYYY-MM-DDTHH:MM:SSZ`，仓内时间格式化先例单源复用）
fn now_dt() -> String {
    DateTime::now_utc().to_lexical()
}

fn typed(lexical: impl Into<String>, dt: &str) -> Term {
    Term::Literal(Literal {
        lexical: lexical.into(),
        datatype: Some(NamedNode::new(dt)),
        lang: None,
        dir: None,
    })
}

fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn int_lit(n: u64) -> Term {
    typed(n.to_string(), XSD_INTEGER)
}

fn dt_lit(lexical: &str) -> Term {
    typed(lexical, XSD_DATETIME)
}

fn rdf_type() -> NamedNode {
    NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
}

/// Term 文本形态（recall q 子串匹配用——rena-oag audit.rs term_summary
/// 同型：字面量取词法、IRI 取全串、bnode `_:label`、triple term 递归
/// `<<s p o>>`）
fn term_text(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(tt) => {
            format!(
                "<<{} <{}> {}>>",
                term_text(tt.s()),
                tt.p.0,
                term_text(tt.o())
            )
        }
    }
}

/// xsd:integer 词法 → u64（turnIndex/计数读回）
fn int_lexical(t: &Term) -> Option<u64> {
    match t {
        Term::Literal(l) => l.lexical.parse().ok(),
        _ => None,
    }
}

/// append_turn 输入（原语①语义面）
#[derive(Debug, Clone)]
pub struct TurnInput {
    pub observation: String,
    pub decision: Option<String>,
    /// true 时同事务把观察事件归档 episodic 图（agent:EpisodicEvent）
    pub archive_episodic: bool,
}

/// append：session 图写 `agent:AgentTurn`（turnIndex = 会话内已有
/// turn 计数 + 1——图内 type 计数，图小可全扫；单写者门内 count→write 串行）；
/// archive_episodic=true 时同事务追加 episodic 图事件（IRI = `{turn IRI}:event`）。
/// 返回 turn IRI（`{session 图 IRI}:turn-{n}`）。
pub fn append_turn<D: Dataset>(
    ds: &D,
    meta: &AgentSessionMeta,
    turn: TurnInput,
) -> Result<NamedNode, String> {
    let session_iri = memory_graph_iri(
        &meta.dataset,
        &MemoryKind::Session {
            session_id: meta.session_id.clone(),
        },
    );
    let graph = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    // turnIndex = 已有 AgentTurn type quad 计数 + 1
    let turn_index = graph.count_quads_in_graph(
        &session_iri,
        None,
        Some(&rdf_type()),
        Some(&Term::NamedNode(agent(sv::T_AGENT_TURN))),
    ) + 1;
    let turn_iri = NamedNode::new(format!("{}:turn-{turn_index}", session_iri.0));
    let turn_term = Term::NamedNode(turn_iri.clone());
    let now = now_dt();
    let mut writes: Vec<Quad> = Vec::new();
    {
        let mut push = |p: NamedNode, o: Term| {
            writes.push(Quad {
                g: Some(session_iri.clone()),
                s: turn_term.clone(),
                p,
                o,
            });
        };
        push(rdf_type(), Term::NamedNode(agent(sv::T_AGENT_TURN)));
        push(
            agent(sv::P_IN_SESSION),
            Term::NamedNode(session_iri.clone()),
        );
        push(agent(vocab::P_AGENT_ID), str_lit(&meta.agent_id));
        push(agent(sv::P_TURN_INDEX), int_lit(turn_index as u64));
        push(agent(sv::P_OBSERVATION), str_lit(&turn.observation));
        if let Some(decision) = &turn.decision {
            push(agent(sv::P_DECISION), str_lit(decision));
        }
        push(agent(vocab::P_AT), dt_lit(&now));
    }
    if turn.archive_episodic {
        let episodic_iri = memory_graph_iri(&meta.dataset, &MemoryKind::Episodic);
        let event = Term::NamedNode(NamedNode::new(format!("{}:event", turn_iri.0)));
        for (p, o) in [
            (rdf_type(), Term::NamedNode(agent(sv::T_EPISODIC_EVENT))),
            (
                agent(sv::P_IN_SESSION),
                Term::NamedNode(session_iri.clone()),
            ),
            (agent(sv::P_OBSERVATION), str_lit(&turn.observation)),
            (agent(vocab::P_AT), dt_lit(&now)),
        ] {
            writes.push(Quad {
                g: Some(episodic_iri.clone()),
                s: event.clone(),
                p,
                o,
            });
        }
    }
    let mut tx = ds
        .begin_write()
        .map_err(|e| format!("turn 事务开启失败: {e}"))?;
    for q in &writes {
        tx.insert(q).map_err(|e| format!("turn 写入失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("turn 提交失败: {e}"))?;
    Ok(turn_iri)
}

/// recall 检索目标图类别（MemoryKind-lite：recall 可达的三记忆图 + session）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecallKind {
    Session,
    Episodic,
    Semantic,
    Procedural,
}

/// recall 查询（原语②语义面）：k=0 → 缺省 50；window=0 → 缺省 10
#[derive(Debug, Clone)]
pub struct RecallQuery {
    /// 关键词子串匹配（None = 不过滤全收）
    pub q: Option<String>,
    /// 追加扫描的记忆图（session 段恒含——Session 值等价幂等）
    pub kinds: Vec<RecallKind>,
    pub k: usize,
    /// session 段窗口（最近 window 个 turn，倒序）
    pub window: usize,
}

/// recall 命中（v1 结构化检索——向量混合明确不做，spec 登记）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHit {
    pub graph: NamedNode,
    pub subject: Term,
    pub predicate: Term,
    pub object: Term,
    /// session 段命中的 turn IRI（记忆图段 = None）
    pub turn: Option<NamedNode>,
}

/// recall：① session 段——最近 window 个 turn 倒序，q 子串命中
/// observation/decision 才收（None 全收），每命中 turn 输出其 observation
/// quad + turn 字段；② kinds 段——Episodic/Semantic/Procedural 各图全扫，
/// q 匹配 = s/p/o 任一 Term 文本含子串。合并稳定输出（session 先、kinds
/// 按声明序去重后），总上限 k。
pub fn recall<D: Dataset>(
    ds: &D,
    meta: &AgentSessionMeta,
    q: &RecallQuery,
) -> Result<Vec<MemoryHit>, String> {
    let k = if q.k == 0 { DEFAULT_RECALL_K } else { q.k };
    let window = if q.window == 0 {
        DEFAULT_RECALL_WINDOW
    } else {
        q.window
    };
    let graph = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    let session_iri = memory_graph_iri(
        &meta.dataset,
        &MemoryKind::Session {
            session_id: meta.session_id.clone(),
        },
    );
    let obs_p = agent(sv::P_OBSERVATION);
    let dec_p = agent(sv::P_DECISION);
    let mut hits: Vec<MemoryHit> = Vec::new();

    // ① session 段（最近 window 个 turn，倒序）
    let mut turns: Vec<(u64, NamedNode)> = graph
        .quads_in_graph(&session_iri, None, Some(&agent(sv::P_TURN_INDEX)), None)
        .filter_map(|q| {
            let idx = int_lexical(&q.o)?;
            let Term::NamedNode(s) = q.s else {
                return None;
            };
            Some((idx, s))
        })
        .collect();
    turns.sort_by_key(|(idx, _)| std::cmp::Reverse(*idx));
    for (_, turn_iri) in turns.into_iter().take(window) {
        if hits.len() >= k {
            break;
        }
        let turn_term = Term::NamedNode(turn_iri.clone());
        let mut observation: Option<Term> = None;
        let mut decision: Option<String> = None;
        for quad in graph.quads_in_graph(&session_iri, Some(&turn_term), None, None) {
            if quad.p == obs_p {
                observation = Some(quad.o);
            } else if quad.p == dec_p {
                if let Term::Literal(l) = quad.o {
                    decision = Some(l.lexical);
                }
            }
        }
        let Some(obs) = observation else {
            continue;
        };
        let matched = q.q.as_ref().is_none_or(|sub| {
            let obs_hit = term_text(&obs).contains(sub.as_str());
            let dec_hit = decision
                .as_deref()
                .is_some_and(|d| d.contains(sub.as_str()));
            obs_hit || dec_hit
        });
        if matched {
            hits.push(MemoryHit {
                graph: session_iri.clone(),
                subject: turn_term,
                predicate: Term::NamedNode(obs_p.clone()),
                object: obs,
                turn: Some(turn_iri),
            });
        }
    }

    // ② kinds 段（Episodic/Semantic/Procedural——声明序去重后各扫一次）
    let mut scanned = [false; 3]; // [Episodic, Semantic, Procedural]
    for kind in &q.kinds {
        if hits.len() >= k {
            break;
        }
        let slot = match kind {
            RecallKind::Session => continue, // session 段恒含（①已出）
            RecallKind::Episodic => 0,
            RecallKind::Semantic => 1,
            RecallKind::Procedural => 2,
        };
        if scanned[slot] {
            continue;
        }
        scanned[slot] = true;
        let kind_mem = match kind {
            RecallKind::Episodic => MemoryKind::Episodic,
            RecallKind::Semantic => MemoryKind::Semantic,
            RecallKind::Procedural => MemoryKind::Procedural,
            RecallKind::Session => unreachable!("已 continue"),
        };
        let iri = memory_graph_iri(&meta.dataset, &kind_mem);
        for quad in graph.quads_in_graph(&iri, None, None, None) {
            if hits.len() >= k {
                break;
            }
            let matched = q.q.as_ref().is_none_or(|sub| {
                term_text(&quad.s).contains(sub.as_str())
                    || quad.p.0.contains(sub.as_str())
                    || term_text(&quad.o).contains(sub.as_str())
            });
            if matched {
                hits.push(MemoryHit {
                    graph: iri.clone(),
                    subject: quad.s,
                    predicate: Term::NamedNode(quad.p),
                    object: quad.o,
                    turn: None,
                });
            }
        }
    }
    Ok(hits)
}
