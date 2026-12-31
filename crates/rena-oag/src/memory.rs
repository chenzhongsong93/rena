//! 批 BW（ADR-BW1~BW5）+ 批 BW2 瘦身（ADR-BW2-2/BW2-4）：AgentMemory
//! **机制层**——Agent-KG 协同 v2 骨架的库层。
//!
//! 设计圣经 `specs/2026-09-03-batchbw-agentkg-design/spec.md` +
//! `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`；
//! 深查 10 §4.2（八图方案）/§5.2-3（context 深度/会话快照）/§6.1（截断）
//! /§10.2（四原语 trait）+ 批 BO（committed_version）/批 AP（audit 先例）。
//!
//! - **ADR-BW1 八类命名图布局**：`urn:rena:agent:{ds}:{kind}` 单源
//!   （`memory_graph_iri`）；draft 图 IRI 含 agentId 段（权限 owner 校验）；
//! - **批 BW2 定位处置（ADR-POS1「Agent 友好 = 机制齐全 + 协议标准，不含
//!   语义」）**：本模块只留机制面——八图 IRI 布局 / 会话绑定 MVCC 快照 /
//!   context BFS 原语 / draft_upsert + submit_promote + review_proposal
//!   （两段写 + 人在环**终决**状态机）；**语义面**（turn 对话模型
//!   `append_turn`/`TurnInput` + recall 检索策略 `recall`/`RecallQuery` 等）
//!   迁往 `rena-agent-sdk`（应用侧可选参考实现，非数据库核心承诺）；
//! - **ADR-BW3 会话绑定 MVCC 快照**：`AgentSessionTable<D>` 持 `D::G`
//!   （DiskDataset = `Arc<Snapshot>` 结构共享钉扎——会话世界观版本冻结；
//!   MemoryDataset = 共享 Store 读当前，**降级诚实**：钉扎语义仅 disk 原生
//!   成立，INT-214 锁定差异面）；
//! - **ADR-BW5 + 批 BW2（ADR-BW2-4）状态机**：draft→promote 两段写
//!   （Pending→Executed/Rejected **终决型**——ReviewDecision::Modify 多轮
//!   打回工作流 = 语义，已摘除；应用侧等价 = reject + 修改 draft + 重新
//!   submit）；决策与执行在 begin_write 单写者门内串行；proposal 记录持久
//!   在 audit 图——**跨重启恢复是 v1 语义**（非内存态）；
//! - **批 BZ（ADR-BZ5）会话 resume**：`AgentSessionTable::resume`——进程
//!   重启后读 session 图持久记录，显式重钉**当前**快照入表 + drift 诚实
//!   报告（应用裁决接受/放弃会话）；幂等（表内已活不重钉）。**不做**历史
//!   回读（设计事实①：未钉扎历史不可得——真历史读 = 备份 PITR 面批 BV）。
//!
//! 与批 AP 审计图（`urn:rena:oag:audit` 全局 ToolCall 流水）正交：本模块
//! `urn:rena:agent:{ds}:audit` = Proposal/CommitRecord 状态机记录。

use crate::permission::{self, AgentPermissions, AgentScope};
use crate::vocab::{self, agent};
use rena_action::edit::MAX_EDIT_SET;
use rena_rdf::datetime::DateTime;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

// —— xsd 词法类型 IRI（audit.rs 同串钉版——vocab 单源纪律不越界引依赖）——
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

/// 会话表上限（ADR-BW3 R3：防无界增长——超限 open → Err）
pub const MAX_AGENT_SESSIONS: usize = 10_000;
/// context BFS 深度上限（深查 10 §5.2）
pub const MAX_CONTEXT_DEPTH: u8 = 3;
/// context BFS 边数上限（深查 10 §6.1——超大度截断 + truncated 标志）
pub const MAX_CONTEXT_EDGES: usize = 10_000;

/// 会话 IRI 全局序号（进程内唯一性次锚——epoch_nanos 前缀主锚）
static SESSION_SEQ: AtomicU64 = AtomicU64::new(0);
/// proposal IRI 全局序号（fresh_call_id 同型）
static PROPOSAL_SEQ: AtomicU64 = AtomicU64::new(0);

fn epoch_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// 当前时刻 xsd:dateTime 词法（audit.rs P_AT 写入同款——DateTime::now_utc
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

fn bool_lit(b: bool) -> Term {
    typed(if b { "true" } else { "false" }, XSD_BOOLEAN)
}

fn dt_lit(lexical: &str) -> Term {
    typed(lexical, XSD_DATETIME)
}

fn rdf_type() -> NamedNode {
    NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type")
}

/// IRI 布局段校验（agent 图 IRI 以 `:` 分段——段值含 `:` 将破坏
/// is_agent_graph/draft_owner 解析的歧义性，摄入边界拒绝）
fn validate_segment(s: &str, what: &str) -> Result<(), String> {
    if s.is_empty() {
        Err(format!("{what} 不能为空"))
    } else if s.contains(':') {
        Err(format!("{what} 不能包含 ':'（agent 图 IRI 布局段分隔符）"))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// ADR-BW1：八类命名图 IRI 单源
// ---------------------------------------------------------------------------

/// 记忆图类别（八类命名图布局——memory_graph_iri 的参数形态）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryKind {
    /// 语义记忆（promote 流程审批后写入）
    Semantic,
    /// 情景记忆（语义层 append_turn archive=true 时归档〔rena-agent-sdk〕）
    Episodic,
    /// 过程记忆（预留位——本批不写，IRI 钉版）
    Procedural,
    /// 工作草稿（单 Agent 会话，owner = agentId 段）
    Draft {
        agent_id: String,
        command_id: String,
    },
    /// 会话图（单 Agent 会话）
    Session { session_id: String },
    /// 审计图（ToolCall/Proposal/CommitRecord）
    Audit,
    /// 推理派生标记（预留位——衔接批 W，本批不写）
    Derivation,
    /// 双时态注解（promote 流程 annotate=true 时写）
    Temporal,
}

/// 八图 IRI 单源：`urn:rena:agent:{ds}:{kind}`（draft/session 含双段/单段）
pub fn memory_graph_iri(ds: &str, kind: &MemoryKind) -> NamedNode {
    let iri = match kind {
        MemoryKind::Semantic => format!("urn:rena:agent:{ds}:semantic"),
        MemoryKind::Episodic => format!("urn:rena:agent:{ds}:episodic"),
        MemoryKind::Procedural => format!("urn:rena:agent:{ds}:procedural"),
        MemoryKind::Draft {
            agent_id,
            command_id,
        } => {
            format!("urn:rena:agent:{ds}:draft:{agent_id}:{command_id}")
        }
        MemoryKind::Session { session_id } => format!("urn:rena:agent:{ds}:session:{session_id}"),
        MemoryKind::Audit => format!("urn:rena:agent:{ds}:audit"),
        MemoryKind::Derivation => format!("urn:rena:agent:{ds}:derivation"),
        MemoryKind::Temporal => format!("urn:rena:agent:{ds}:temporal"),
    };
    NamedNode::new(iri)
}

/// IRI 是否属于该 ds 的八类 agent 记忆布局（写防线/枚举面消费）
pub fn is_agent_graph(ds: &str, iri: &NamedNode) -> bool {
    let Some(rest) = iri.0.strip_prefix(&format!("urn:rena:agent:{ds}:")) else {
        return false;
    };
    match rest {
        "semantic" | "episodic" | "procedural" | "audit" | "derivation" | "temporal" => true,
        _ => {
            let parts: Vec<&str> = rest.split(':').collect();
            match parts.as_slice() {
                ["session", sid] => !sid.is_empty(),
                ["draft", agent_id, cmd] => !agent_id.is_empty() && !cmd.is_empty(),
                _ => false,
            }
        }
    }
}

/// draft 图 IRI → owner agentId 段（非 draft 布局 / 异 ds → None）
pub fn draft_owner(ds: &str, iri: &NamedNode) -> Option<String> {
    let rest = iri.0.strip_prefix(&format!("urn:rena:agent:{ds}:"))?;
    let parts: Vec<&str> = rest.split(':').collect();
    match parts.as_slice() {
        ["draft", agent_id, cmd] if !agent_id.is_empty() && !cmd.is_empty() => {
            Some(agent_id.to_string())
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// ADR-BW3：会话绑定 MVCC 快照（会话表）
// ---------------------------------------------------------------------------

/// 会话元数据（open 产出、get/refresh 刷新——HTTP 层 JSON 呈现同源）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSessionMeta {
    pub session_id: String,
    pub agent_id: String,
    pub dataset: String,
    /// open/refresh 时刻的已提交数据版本（DiskDataset = 钉扎快照版本）
    pub snapshot_version: u64,
    pub created_at: String,
    pub refreshed_at: String,
}

/// 批 BZ（ADR-BZ5）resume 产出：跨重启重钉 + drift 诚实报告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeOutcome {
    /// 会话元数据（幂等臂 = 表内 meta 原样；重钉臂 = 持久记录重建——
    /// snapshot_version = **记录版本**〔会话世界观锚，当前版本经 drift
    /// 字段呈报；refresh 后推进〕）
    pub meta: AgentSessionMeta,
    /// 版本漂移 = Some((记录版本, 当前已提交版本))——drift_of 判定口径
    /// （簿记提交 +1 吸收）；None = 无漂移。应用裁决接受/放弃会话。
    pub drift: Option<(Option<u64>, Option<u64>)>,
    /// true = 本次重钉入表；false = 表内已活（幂等）
    pub resumed: bool,
}

/// drift 判定口径（ADR-BZ5）：open/refresh 记录的 snapshotVersion 是各自
/// 簿记提交（session 记录写 / refreshedAt 写）**之前**捕获的版本，簿记提交
/// 恰推进一版 ⇒ recorded+1 = 簿记后稳态。故 current ≤ recorded+1 → 无 drift
/// （current−recorded−1 = 簿记后的外部提交数）；任一侧版本缺观测（None——
/// 引擎无版本观测 / 持久记录版本缺席或词法损坏）→ 不等即 Some 诚实呈报
/// 原始对，不静默补零。
/// **批 CA（ADR-CA1）：坐标 = durable txid**——跨进程/跨节点同一：跨重启
/// resume 的 drift 从「吸收窗运气」（进程复位恒 ≤+1，BZ v1 边界）升级为
/// 精确口径（重启后 current = 持久恢复值，外部写逐笔可见）；簿记 +1
/// 吸收窗维持（记录先于簿记提交写入的 chicken-egg 不变）。
fn drift_of(recorded: Option<u64>, current: Option<u64>) -> Option<(Option<u64>, Option<u64>)> {
    match (recorded, current) {
        (Some(r), Some(c)) if c <= r.saturating_add(1) => None,
        (r, c) if r == c => None,
        _ => Some((recorded, current)),
    }
}

/// 读 session 图持久记录单条（subject = session 图 IRI 本身，open() 写入面
/// 同款布局）——resume 重钉臂的记录读取原语。
fn read_session_quad<G: Graph>(
    view: &G,
    g: &NamedNode,
    subject: &Term,
    p: NamedNode,
) -> Option<Term> {
    view.quads_in_graph(g, Some(subject), Some(&p), None)
        .next()
        .map(|q| q.o)
}

struct SessionEntry<D: Dataset> {
    meta: AgentSessionMeta,
    /// 会话钉扎的世界观视图（DiskGraph = Arc<Snapshot> 结构共享——持有即
    /// 版本冻结；MemoryGraph = 共享 Store 读当前，降级诚实标注）
    pinned: D::G,
}

/// Agent 会话表（ADR-BW3）：session_id → 钉扎快照 + 元数据。
/// `context` 在 read 锁内于 pinned 视图执行（Graph trait 无 Clone bound，
/// 不 clone 出锁外——锁内执行 + 查询有界〔depth≤3/limit 10k〕安全）。
pub struct AgentSessionTable<D: Dataset> {
    sessions: RwLock<HashMap<String, SessionEntry<D>>>,
    /// 活跃 + 在途 open/resume 的名额；慢存储操作锁外执行时仍保证上限。
    reserved: AtomicUsize,
    /// open/refresh/resume/close 的状态发布顺序；不阻塞 get/context 的表读锁。
    mutation: Mutex<()>,
}

struct SessionReservation<'a> {
    reserved: &'a AtomicUsize,
    kept: bool,
}

impl SessionReservation<'_> {
    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for SessionReservation<'_> {
    fn drop(&mut self) {
        if !self.kept {
            self.reserved.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl<D: Dataset + Send + Sync + 'static> Default for AgentSessionTable<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: Dataset + Send + Sync + 'static> AgentSessionTable<D> {
    pub fn new() -> Self {
        Self {
            sessions: RwLock::new(HashMap::new()),
            reserved: AtomicUsize::new(0),
            mutation: Mutex::new(()),
        }
    }

    fn reserve_slot(&self) -> Result<SessionReservation<'_>, String> {
        self.reserved
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                (current < MAX_AGENT_SESSIONS).then_some(current + 1)
            })
            .map_err(|_| "agent session limit exceeded".to_string())?;
        Ok(SessionReservation {
            reserved: &self.reserved,
            kept: false,
        })
    }

    /// 开会话：生成 session_id + 钉扎 `default_graph()` 快照 + 版本记录 +
    /// 同一 begin_write 事务在 session 图写 `agent:Session` 首条
    /// （subject = session 图 IRI 本身：type/agentId/openedAt/snapshotVersion）。
    /// 上限 MAX_AGENT_SESSIONS 超限 Err。
    pub fn open(&self, ds: &D, dataset: &str, agent_id: &str) -> Result<AgentSessionMeta, String> {
        validate_segment(agent_id, "agent id")?;
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| "session mutation lock poisoned".to_string())?;
        // 容量原子 reservation，存储/Raft 提交锁外执行；失败由 RAII 自动归还。
        let reservation = self.reserve_slot()?;
        let session_id = format!(
            "s-{}-{}",
            epoch_nanos(),
            SESSION_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let pinned = ds
            .default_graph()
            .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
        // 批 CA（ADR-CA4）：坐标同源读取——从钉扎视图本体取持久 txid（消
        // 「读坐标与取视图」两读错位窗口）；无快照绑定引擎（MemoryGraph）
        // 回退 committed_version 进程内纪元（降级口径不变）。
        // 批 CA（ADR-CA1）：坐标值 = durable txid——跨进程持久、集群跨节点
        // 同一（旧进程内计数口径废除，BZ 附录登记项清偿）
        let snapshot_version = pinned
            .snapshot_txid()
            .or_else(|| ds.committed_version())
            .unwrap_or(0);
        let now = now_dt();
        let meta = AgentSessionMeta {
            session_id: session_id.clone(),
            agent_id: agent_id.to_string(),
            dataset: dataset.to_string(),
            snapshot_version,
            created_at: now.clone(),
            refreshed_at: now,
        };
        // session 图首条（subject = session 图 IRI 本身）
        let g = memory_graph_iri(
            dataset,
            &MemoryKind::Session {
                session_id: session_id.clone(),
            },
        );
        let subject = Term::NamedNode(g.clone());
        let mut tx = ds
            .begin_write()
            .map_err(|e| format!("会话事务开启失败: {e}"))?;
        for (p, o) in [
            (rdf_type(), Term::NamedNode(agent(vocab::T_SESSION))),
            (agent(vocab::P_AGENT_ID), str_lit(agent_id)),
            (agent(vocab::P_OPENED_AT), dt_lit(&meta.created_at)),
            (agent(vocab::P_SNAPSHOT_VERSION), int_lit(snapshot_version)),
        ] {
            tx.insert(&Quad {
                g: Some(g.clone()),
                s: subject.clone(),
                p,
                o,
            })
            .map_err(|e| format!("会话记录写入失败: {e}"))?;
        }
        tx.commit().map_err(|e| format!("会话记录提交失败: {e}"))?;
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session table lock poisoned".to_string())?;
        sessions.insert(
            session_id,
            SessionEntry {
                meta: meta.clone(),
                pinned,
            },
        );
        reservation.keep();
        Ok(meta)
    }

    /// 会话元数据查询（clone 返回——表锁不外泄）。保留既有兼容签名；需要区分
    /// 「不存在」与锁损坏的服务端路径必须调用 `try_get`。
    pub fn get(&self, session_id: &str) -> Option<AgentSessionMeta> {
        self.try_get(session_id).ok().flatten()
    }

    /// 会话元数据 checked 查询：锁损坏显式传播，不伪装成 session 不存在。
    pub fn try_get(&self, session_id: &str) -> Result<Option<AgentSessionMeta>, String> {
        self.sessions
            .read()
            .map_err(|_| "session table lock poisoned".to_string())
            .map(|sessions| sessions.get(session_id).map(|entry| entry.meta.clone()))
    }

    /// 快照重绑：重新 default_graph() 替换 pinned + 版本更新 + session 图
    /// refreshedAt quad 事务更新（remove 旧值 + insert 新值）。
    pub fn refresh(&self, ds: &D, session_id: &str) -> Result<AgentSessionMeta, String> {
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| "session mutation lock poisoned".to_string())?;
        let old_meta = self
            .sessions
            .read()
            .map_err(|_| "session table lock poisoned".to_string())?
            .get(session_id)
            .map(|entry| entry.meta.clone())
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        let pinned = ds
            .default_graph()
            .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
        // 批 CA（ADR-CA4）：同源读取——钉扎视图本体的持久 txid（消两读窗口）
        let version = pinned
            .snapshot_txid()
            .or_else(|| ds.committed_version())
            .unwrap_or(0);
        let now = now_dt();
        let g = memory_graph_iri(
            &old_meta.dataset,
            &MemoryKind::Session {
                session_id: session_id.to_string(),
            },
        );
        let subject = Term::NamedNode(g.clone());
        let mut tx = ds
            .begin_write()
            .map_err(|e| format!("会话刷新事务开启失败: {e}"))?;
        // remove 旧 refreshedAt（首刷时 quad 缺席 → false 容忍）
        tx.remove(&Quad {
            g: Some(g.clone()),
            s: subject.clone(),
            p: agent(vocab::P_REFRESHED_AT),
            o: dt_lit(&old_meta.refreshed_at),
        })
        .map_err(|e| format!("会话刷新写入失败: {e}"))?;
        tx.insert(&Quad {
            g: Some(g.clone()),
            s: subject,
            p: agent(vocab::P_REFRESHED_AT),
            o: dt_lit(&now),
        })
        .map_err(|e| format!("会话刷新写入失败: {e}"))?;
        tx.commit().map_err(|e| format!("会话刷新提交失败: {e}"))?;
        let mut sessions = self
            .sessions
            .write()
            .map_err(|_| "session table lock poisoned".to_string())?;
        let entry = sessions
            .get_mut(session_id)
            .ok_or_else(|| format!("session closed during refresh: {session_id}"))?;
        entry.pinned = pinned;
        entry.meta.snapshot_version = version;
        entry.meta.refreshed_at = now;
        Ok(entry.meta.clone())
    }

    /// 跨重启会话重钉（批 BZ ADR-BZ5）：读 session 图持久记录 → 表缺席时按
    /// open() 同款路径重钉**当前**快照入表（DiskDataset = Arc<Snapshot>
    /// 结构共享；MemoryDataset = 跟随 open() 降级形态读当前）+ drift 诚实
    /// 报告（应用裁决接受/放弃会话）。
    ///
    /// 语义钉版：
    /// - **幂等**：表内已活 → 原样返回（resumed=false；drift 按表内钉扎
    ///   版本 vs 当前 committed_version 同口径判定）；
    /// - **非 open 别名**：session 图无该会话任何元数据记录 → Err
    ///   「session not found / never opened」——resume 不凭空造会话；
    ///   记录残缺（agentId/openedAt 缺失或非字面量）→ Err 精确文案；
    /// - **重钉当前、不做历史回读**：设计事实①——MVCC 快照只能「钉住当
    ///   下、留住过去」，未钉扎的历史版本不可得；要回到记录版本读 = 备份
    ///   PITR 面（批 BV `--txid` 时点恢复），本方法不做。drift =
    ///   (记录版本, 当前版本) 即引导应用裁决的诚实通道；
    /// - **只读持久面**：不写 session 图（HTTP 面 Read 档语义——持久
    ///   snapshotVersion 保持 open/refresh 原记录，作为 drift 判定锚；
    ///   应用接受漂移后走 refresh() 推进记录）；
    /// - 重建 meta.snapshot_version = **记录版本**（会话世界观锚——当前
    ///   版本经 drift 字段呈报），created_at = 持久 openedAt，
    ///   refreshed_at = 持久 refreshedAt（无则回退 openedAt——与 open
    ///   产出逐字一致）。
    ///
    /// drift 判定口径见 `drift_of`（open/refresh 的簿记提交恰为
    /// recorded+1，吸收后「无外部写 = 无 drift」成立）。
    pub fn resume(&self, ds: &D, ds_name: &str, session_id: &str) -> Result<ResumeOutcome, String> {
        validate_segment(session_id, "session id")?;
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| "session mutation lock poisoned".to_string())?;
        let current = ds.committed_version();
        // ① 幂等臂：短读锁命中即返回。
        {
            let sessions = self
                .sessions
                .read()
                .map_err(|_| "session table lock poisoned".to_string())?;
            if let Some(entry) = sessions.get(session_id) {
                if entry.meta.dataset != ds_name {
                    return Err(format!(
                        "session {session_id} 属于 dataset {}，与请求 {ds_name} 不符",
                        entry.meta.dataset
                    ));
                }
                return Ok(ResumeOutcome {
                    meta: entry.meta.clone(),
                    drift: drift_of(Some(entry.meta.snapshot_version), current),
                    resumed: false,
                });
            }
        }
        let reservation = self.reserve_slot()?;
        // ② 重钉臂：先重钉当前快照（open() 同款路径），记录读取与钉扎同
        //    视图（版本自洽——pinned 即重钉快照）
        let g = memory_graph_iri(
            ds_name,
            &MemoryKind::Session {
                session_id: session_id.to_string(),
            },
        );
        let subject = Term::NamedNode(g.clone());
        let pinned = ds
            .default_graph()
            .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
        // 批 CA（ADR-CA4）：drift 的 current 与重钉视图同源（视图本体持久
        // txid；无快照绑定引擎回退 committed_version 纪元）
        let current = pinned.snapshot_txid().or_else(|| ds.committed_version());
        // 无任何元数据记录（type 首条缺席）→ Err（resume 不是 open 的别名）
        if read_session_quad(&pinned, &g, &subject, rdf_type()).is_none() {
            return Err(format!("session not found / never opened: {session_id}"));
        }
        let agent_id = match read_session_quad(&pinned, &g, &subject, agent(vocab::P_AGENT_ID)) {
            Some(Term::Literal(l)) => l.lexical,
            _ => {
                return Err(format!(
                    "session 记录损坏（agentId 缺失/非字面量）: {session_id}"
                ))
            }
        };
        let opened_at = match read_session_quad(&pinned, &g, &subject, agent(vocab::P_OPENED_AT)) {
            Some(Term::Literal(l)) => l.lexical,
            _ => {
                return Err(format!(
                    "session 记录损坏（openedAt 缺失/非字面量）: {session_id}"
                ))
            }
        };
        // 记录版本缺席/词法损坏 → None（drift 诚实呈 (None, current)，不静默补 0）
        let recorded =
            match read_session_quad(&pinned, &g, &subject, agent(vocab::P_SNAPSHOT_VERSION)) {
                Some(Term::Literal(l)) => l.lexical.parse::<u64>().ok(),
                _ => None,
            };
        let refreshed_at =
            match read_session_quad(&pinned, &g, &subject, agent(vocab::P_REFRESHED_AT)) {
                Some(Term::Literal(l)) => l.lexical,
                _ => opened_at.clone(),
            };
        let meta = AgentSessionMeta {
            session_id: session_id.to_string(),
            agent_id,
            dataset: ds_name.to_string(),
            // 记录版本优先；记录损坏时回退当前钉扎版本（drift 已诚实呈 None 侧）
            snapshot_version: recorded.or(current).unwrap_or(0),
            created_at: opened_at,
            refreshed_at,
        };
        let drift = drift_of(recorded, current);
        self.sessions
            .write()
            .map_err(|_| "session table lock poisoned".to_string())?
            .insert(
                session_id.to_string(),
                SessionEntry {
                    meta: meta.clone(),
                    pinned,
                },
            );
        reservation.keep();
        Ok(ResumeOutcome {
            meta,
            drift,
            resumed: true,
        })
    }

    /// 关会话：表摘除（session 图数据保留——会话记录是持久审计面）。保留既有
    /// 兼容签名；需要区分「不存在」与锁损坏的服务端路径必须调用 `try_close`。
    pub fn close(&self, session_id: &str) -> bool {
        self.try_close(session_id).unwrap_or(false)
    }

    /// checked 关闭：锁损坏显式返回 Err，调用方不得把内部失败伪装成 404。
    pub fn try_close(&self, session_id: &str) -> Result<bool, String> {
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| "session mutation lock poisoned".to_string())?;
        let removed = self
            .sessions
            .write()
            .map_err(|_| "session table lock poisoned".to_string())?
            .remove(session_id)
            .is_some();
        if removed {
            self.reserved.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(removed)
    }

    /// dataset 生命周期摘除：清除该库全部进程内会话及其钉扎视图；持久 session
    /// 图保留供同一实例恢复审计，但同名新 incarnation 不继承旧进程内条目。
    /// 锁损坏必须阻断 dataset 生命周期动作，避免摘册成功却残留旧 incarnation。
    pub fn close_dataset(&self, dataset: &str) -> Result<usize, String> {
        let _mutation = self
            .mutation
            .lock()
            .map_err(|_| "session mutation lock poisoned".to_string())?;
        let removed = {
            let mut sessions = self
                .sessions
                .write()
                .map_err(|_| "session table lock poisoned".to_string())?;
            let before = sessions.len();
            sessions.retain(|_, entry| entry.meta.dataset != dataset);
            before - sessions.len()
        };
        if removed > 0 {
            self.reserved.fetch_sub(removed, Ordering::AcqRel);
        }
        Ok(removed)
    }

    /// 世界模型上下文（原语③）：read 锁内、pinned 视图上自 seed 双向 BFS。
    /// depth ≤ 3、limit ∈ 1..=10_000 强制（超限 Err——HTTP 层 400 前置校验，
    /// 库层防御性 Err 明确）；边数达 limit 即停且 truncated = true。
    /// 批 BX（ADR-BX2）：BFS 本体与校验下沉 `neighborhood_bfs` 单源——
    /// 本方法与 WS streaming 端点（fuseki ws_http.rs，`default_graph()`
    /// 最新视图）同一函数消费（单源零漂移）。
    pub fn context(
        &self,
        session_id: &str,
        seed: &NamedNode,
        depth: u8,
        limit: usize,
    ) -> Result<SubgraphResult, String> {
        let sessions = self
            .sessions
            .read()
            .map_err(|_| "session table lock poisoned".to_string())?;
        let entry = sessions
            .get(session_id)
            .ok_or_else(|| format!("session not found: {session_id}"))?;
        neighborhood_bfs(&entry.pinned, seed, depth, limit)
    }

    /// 在册会话数
    pub fn len(&self) -> usize {
        self.sessions.read().map(|s| s.len()).unwrap_or(0)
    }

    /// 会话表是否为空
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// BFS 子图结果（context 原语输出——nodes 含 seed；edges = (s,p,o) 三元组）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubgraphResult {
    pub nodes: Vec<Term>,
    pub edges: Vec<(Term, Term, Term)>,
    pub truncated: bool,
}

/// 邻域 BFS 单源（批 BX ADR-BX2 公开面）：`AgentSessionTable::context`
/// （会话钉扎视图）与 fuseki WS streaming 端点（`default_graph()` 最新视图）
/// 同一函数消费——单源零漂移（fuseki 侧 oag 单测锁两入口同参结果全等）。
/// depth ≤ MAX_CONTEXT_DEPTH、limit ∈ 1..=MAX_CONTEXT_EDGES 强制（超界
/// Err——调用方映射 400 / WS Error 帧，不 close）。
pub fn neighborhood_bfs<G: Graph>(
    g: &G,
    seed: &NamedNode,
    depth: u8,
    limit: usize,
) -> Result<SubgraphResult, String> {
    if depth > MAX_CONTEXT_DEPTH {
        return Err(format!(
            "context depth {depth} exceeds max {MAX_CONTEXT_DEPTH}"
        ));
    }
    if limit == 0 || limit > MAX_CONTEXT_EDGES {
        return Err(format!(
            "context limit {limit} out of range 1..={MAX_CONTEXT_EDGES}"
        ));
    }
    Ok(bfs_subgraph(g, seed, depth, limit))
}

/// 钉扎视图上的双向 BFS（批 L 锚定 BFS 同型——quads 点查逐跳）：
/// 每跳对 front 各节点查出边 (n,_,_) 与入边 (_,_,n)；visited 去重防自环/
/// 重复边；边数达 limit 即停（truncated=true）。
fn bfs_subgraph<G: Graph>(graph: &G, seed: &NamedNode, depth: u8, limit: usize) -> SubgraphResult {
    let seed_term = Term::NamedNode(seed.clone());
    let mut visited: HashSet<Term> = HashSet::new();
    visited.insert(seed_term.clone());
    let mut nodes: Vec<Term> = vec![seed_term.clone()];
    let mut edge_seen: HashSet<(Term, NamedNode, Term)> = HashSet::new();
    let mut edges: Vec<(Term, Term, Term)> = Vec::new();
    let mut front: Vec<Term> = vec![seed_term];
    let mut truncated = false;
    'walk: for _ in 0..depth {
        let mut next_front: Vec<Term> = Vec::new();
        for node in &front {
            // 出边 (n,_,_) 与入边 (_,_,n) 双向扫
            for q in graph
                .quads(Some(node), None, None)
                .chain(graph.quads(None, None, Some(node)))
            {
                let key = (q.s.clone(), q.p.clone(), q.o.clone());
                if !edge_seen.insert(key) {
                    continue; // 重复边（多路径到达）去重
                }
                if edges.len() >= limit {
                    truncated = true;
                    break 'walk;
                }
                for t in [&q.s, &q.o] {
                    if !visited.contains(t) {
                        visited.insert(t.clone());
                        nodes.push(t.clone());
                        next_front.push(t.clone());
                    }
                }
                edges.push((q.s, Term::NamedNode(q.p), q.o));
            }
        }
        if next_front.is_empty() {
            break;
        }
        front = next_front;
    }
    SubgraphResult {
        nodes,
        edges,
        truncated,
    }
}

// ---------------------------------------------------------------------------
// ADR-BW4/BW5：draft→promote 两段写（批 BW2 起语义原语 append/recall 迁
// rena-agent-sdk——本模块仅机制面）
// ---------------------------------------------------------------------------

/// 新 proposal IRI：`urn:rena:agent:proposal:{epoch_nanos}-{seq}`
/// （fresh_call_id 同款手滚「时间戳+计数器」——进程内唯一 + 纳秒前缀）
pub fn fresh_proposal_id() -> NamedNode {
    let seq = PROPOSAL_SEQ.fetch_add(1, Ordering::Relaxed);
    NamedNode::new(format!("urn:rena:agent:proposal:{}-{seq}", epoch_nanos()))
}

/// 原语④·一段 draft_upsert：权限（WriteDraft）→ 单事务 insert（目标图 =
/// `draft:{agentId}:{commandId}`，输入 quads 的 graph 字段被重写——调用方
/// 给默认图三元组即可）→ 返回 (图 IRI, 提交条数)。
/// 幂等（已存在 insert 返回 false 不算错）；条数上限 = MAX_EDIT_SET（100k，
/// EditSet 校验同界）。
pub fn draft_upsert<D: Dataset>(
    ds: &D,
    perms: Option<&AgentPermissions>,
    meta: &AgentSessionMeta,
    command_id: &str,
    quads: Vec<Quad>,
) -> Result<(NamedNode, usize), String> {
    if !permission::check(perms, &meta.agent_id, AgentScope::WriteDraft) {
        return Err("permission denied: WriteDraft".into());
    }
    validate_segment(command_id, "command id")?;
    if quads.len() > MAX_EDIT_SET {
        return Err(format!(
            "draft quads exceed cap: {} > {MAX_EDIT_SET}",
            quads.len()
        ));
    }
    let draft_iri = memory_graph_iri(
        &meta.dataset,
        &MemoryKind::Draft {
            agent_id: meta.agent_id.clone(),
            command_id: command_id.to_string(),
        },
    );
    let count = quads.len();
    let mut tx = ds
        .begin_write()
        .map_err(|e| format!("draft 事务开启失败: {e}"))?;
    for q in &quads {
        tx.insert(&Quad {
            g: Some(draft_iri.clone()),
            s: q.s.clone(),
            p: q.p.clone(),
            o: q.o.clone(),
        })
        .map_err(|e| format!("draft 写入失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("draft 提交失败: {e}"))?;
    Ok((draft_iri, count))
}

/// 原语④·二段 a submit_promote：权限（SubmitPromote）+ draft 图 IRI 形态
/// 校验（本 ds 的 draft 布局 + owner == 本 agent）+ 非空校验 →
/// `agent:Proposal`（Pending）落 audit 图（独立小事务——batch AP
/// write_tool_call_audit 同款）。返回 proposal IRI。
pub fn submit_promote<D: Dataset>(
    ds: &D,
    perms: Option<&AgentPermissions>,
    meta: &AgentSessionMeta,
    draft_graph: &NamedNode,
    summary: &str,
) -> Result<NamedNode, String> {
    if !permission::check(perms, &meta.agent_id, AgentScope::SubmitPromote) {
        return Err("permission denied: SubmitPromote".into());
    }
    match draft_owner(&meta.dataset, draft_graph) {
        None => {
            return Err(format!("not an agent draft graph: {}", draft_graph.0));
        }
        Some(owner) if owner != meta.agent_id => {
            return Err(format!(
                "draft graph not owned by agent {}: {}",
                meta.agent_id, draft_graph.0
            ));
        }
        Some(_) => {}
    }
    let graph = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    let triple_count = graph.count_quads_in_graph(draft_graph, None, None, None);
    if triple_count == 0 {
        return Err("draft graph is empty".into());
    }
    let pid = fresh_proposal_id();
    let audit_iri = memory_graph_iri(&meta.dataset, &MemoryKind::Audit);
    let pid_term = Term::NamedNode(pid.clone());
    let now = now_dt();
    let mut writes: Vec<Quad> = Vec::new();
    {
        let mut push = |p: NamedNode, o: Term| {
            writes.push(Quad {
                g: Some(audit_iri.clone()),
                s: pid_term.clone(),
                p,
                o,
            });
        };
        push(rdf_type(), Term::NamedNode(agent(vocab::T_PROPOSAL)));
        push(
            agent(vocab::P_STATE),
            Term::NamedNode(agent(vocab::STATE_PENDING)),
        );
        push(
            agent(vocab::P_DRAFT_GRAPH),
            Term::NamedNode(draft_graph.clone()),
        );
        push(agent(vocab::P_SUBMITTED_BY), str_lit(&meta.agent_id));
        push(agent(vocab::P_SUBMITTED_AT), dt_lit(&now));
        push(agent(vocab::P_SUMMARY), str_lit(summary));
        push(agent(vocab::P_TRIPLE_COUNT), int_lit(triple_count as u64));
    }
    let mut tx = ds
        .begin_write()
        .map_err(|e| format!("提案事务开启失败: {e}"))?;
    for q in &writes {
        tx.insert(q).map_err(|e| format!("提案写入失败: {e}"))?;
    }
    tx.commit().map_err(|e| format!("提案提交失败: {e}"))?;
    Ok(pid)
}

/// 原语④·二段 b 人在环决策（ADR-BW5 状态机；批 BW2 ADR-BW2-4 收敛为
/// **终决型**两臂——Modify 多轮打回工作流 = 语义已摘除，应用侧等价 =
/// reject + 修改 draft + 重新 submit）
#[derive(Debug, Clone)]
pub enum ReviewDecision {
    /// 批准并执行 promote（单事务三写：semantic + temporal 注解 + CommitRecord
    /// + 状态→Executed）
    Approve { annotate: bool, by: String },
    /// 驳回（状态迁移 + rejectReason；draft 保留；semantic 图零变化）
    Reject { reason: String, by: String },
}

/// 决策结果（state = "Executed"|"Rejected"；triple_count =
/// Approve→promote 条数 / Reject→0）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewOutcome {
    pub state: String,
    pub triple_count: usize,
    pub proposal: NamedNode,
}

/// 原语④·二段 b review_proposal：先读 audit 图 proposal 当前 state——
/// 不存在 → Err("proposal not found")；非 Pending → Err("already decided:
/// {state}")。决策与执行在同一 begin_write 事务（持写门后读——disk 形态
/// 读后写零 TOCTOU 窗口；proposal 记录持久在图，跨重启可续决策）。
pub fn review_proposal<D: Dataset>(
    ds: &D,
    dataset: &str,
    pid: &NamedNode,
    decision: ReviewDecision,
) -> Result<ReviewOutcome, String> {
    // 持写门后读（批 BO 口径：门内读 = 最新已提交状态）
    let mut tx = ds
        .begin_write()
        .map_err(|e| format!("决策事务开启失败: {e}"))?;
    let graph = ds
        .default_graph()
        .map_err(|e| format!("默认图读视图获取失败: {e}"))?;
    let audit_iri = memory_graph_iri(dataset, &MemoryKind::Audit);
    let pid_term = Term::NamedNode(pid.clone());

    // 当前状态（subject=pid + predicate=state 的 audit quad）
    let state_quad = graph
        .quads_in_graph(
            &audit_iri,
            Some(&pid_term),
            Some(&agent(vocab::P_STATE)),
            None,
        )
        .next()
        .ok_or_else(|| "proposal not found".to_string())?;
    let Term::NamedNode(state_nn) = &state_quad.o else {
        return Err(format!("proposal state 词法损坏: {}", pid.0));
    };
    let state_local = state_nn
        .0
        .strip_prefix(vocab::AGENT_NS)
        .unwrap_or(&state_nn.0)
        .to_string();
    if state_local != vocab::STATE_PENDING {
        return Err(format!("already decided: {state_local}"));
    }
    // proposal 指向的 draft 图
    let draft_iri = graph
        .quads_in_graph(
            &audit_iri,
            Some(&pid_term),
            Some(&agent(vocab::P_DRAFT_GRAPH)),
            None,
        )
        .next()
        .and_then(|q| match q.o {
            Term::NamedNode(n) => Some(n),
            _ => None,
        })
        .ok_or_else(|| format!("proposal draftGraph 缺失: {}", pid.0))?;

    let now = now_dt();
    let pending_quad = Quad {
        g: Some(audit_iri.clone()),
        s: pid_term.clone(),
        p: agent(vocab::P_STATE),
        o: Term::NamedNode(agent(vocab::STATE_PENDING)),
    };
    match decision {
        ReviewDecision::Approve { annotate, by } => {
            let semantic_iri = memory_graph_iri(dataset, &MemoryKind::Semantic);
            let temporal_iri = memory_graph_iri(dataset, &MemoryKind::Temporal);
            let mut promoted = 0usize;
            for q in graph.quads_in_graph(&draft_iri, None, None, None) {
                // ① draft → semantic（graph 重写，s/p/o 原样）
                tx.insert(&Quad {
                    g: Some(semantic_iri.clone()),
                    s: q.s.clone(),
                    p: q.p.clone(),
                    o: q.o.clone(),
                })
                .map_err(|e| format!("promote 写入失败: {e}"))?;
                // ② temporal 注解：<<s p o>> agent:recordedAt "now"（RDF 1.2
                // triple term 主语——批 Q1/Q2 内存/disk 全链已通）
                if annotate {
                    let subject = Term::Triple(Arc::new(TripleTerm::new(
                        q.s.clone(),
                        q.p.clone(),
                        q.o.clone(),
                    )));
                    tx.insert(&Quad {
                        g: Some(temporal_iri.clone()),
                        s: subject,
                        p: agent(vocab::P_RECORDED_AT),
                        o: dt_lit(&now),
                    })
                    .map_err(|e| format!("temporal 注解写入失败: {e}"))?;
                }
                promoted += 1;
            }
            // ③ audit：状态迁移（remove Pending + insert Executed）+ 决策者
            //    + CommitRecord（subject = {pid}:commit）
            tx.remove(&pending_quad)
                .map_err(|e| format!("提案状态迁移失败: {e}"))?;
            let commit_term = Term::NamedNode(NamedNode::new(format!("{}:commit", pid.0)));
            let mut writes: Vec<Quad> = Vec::new();
            {
                let mut push_proposal = |p: NamedNode, o: Term| {
                    writes.push(Quad {
                        g: Some(audit_iri.clone()),
                        s: pid_term.clone(),
                        p,
                        o,
                    });
                };
                push_proposal(
                    agent(vocab::P_STATE),
                    Term::NamedNode(agent(vocab::STATE_EXECUTED)),
                );
                push_proposal(agent(vocab::P_DECIDED_BY), str_lit(&by));
                push_proposal(agent(vocab::P_DECIDED_AT), dt_lit(&now));
                let mut push_commit = |p: NamedNode, o: Term| {
                    writes.push(Quad {
                        g: Some(audit_iri.clone()),
                        s: commit_term.clone(),
                        p,
                        o,
                    });
                };
                push_commit(rdf_type(), Term::NamedNode(agent(vocab::T_COMMIT_RECORD)));
                push_commit(agent(vocab::P_PROPOSAL), Term::NamedNode(pid.clone()));
                push_commit(agent(vocab::P_COMMITTED_AT), dt_lit(&now));
                push_commit(agent(vocab::P_TRIPLE_COUNT), int_lit(promoted as u64));
                push_commit(agent(vocab::P_ANNOTATED), bool_lit(annotate));
            }
            for q in &writes {
                tx.insert(q).map_err(|e| format!("提案状态写入失败: {e}"))?;
            }
            tx.commit().map_err(|e| format!("决策提交失败: {e}"))?;
            Ok(ReviewOutcome {
                state: vocab::STATE_EXECUTED.to_string(),
                triple_count: promoted,
                proposal: pid.clone(),
            })
        }
        ReviewDecision::Reject { reason, by } => {
            tx.remove(&pending_quad)
                .map_err(|e| format!("提案状态迁移失败: {e}"))?;
            let mut writes: Vec<Quad> = Vec::new();
            {
                let mut push = |p: NamedNode, o: Term| {
                    writes.push(Quad {
                        g: Some(audit_iri.clone()),
                        s: pid_term.clone(),
                        p,
                        o,
                    });
                };
                push(
                    agent(vocab::P_STATE),
                    Term::NamedNode(agent(vocab::STATE_REJECTED)),
                );
                push(agent(vocab::P_REJECT_REASON), str_lit(&reason));
                push(agent(vocab::P_DECIDED_BY), str_lit(&by));
                push(agent(vocab::P_DECIDED_AT), dt_lit(&now));
            }
            for q in &writes {
                tx.insert(q).map_err(|e| format!("提案状态写入失败: {e}"))?;
            }
            tx.commit().map_err(|e| format!("决策提交失败: {e}"))?;
            Ok(ReviewOutcome {
                state: vocab::STATE_REJECTED.to_string(),
                triple_count: 0,
                proposal: pid.clone(),
            })
        }
    }
}
