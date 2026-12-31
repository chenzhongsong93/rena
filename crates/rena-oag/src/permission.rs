//! 批 BW（ADR-BW4）：Agent 权限 v1——Agent 默认只写 draft/session。
//!
//! 设计依据：深查 10 §10.2（权限面）+ 批 AI ACL 先例（dataset 粒度）——
//! 本模块是**图粒度**防线（两层正交：rena-server ACL 管 dataset 级，
//! 本模块管 agent 命名图布局级）。
//!
//! 判定语义（fail-closed）：
//! - **基线集** = {ReadMemory, WriteDraft, WriteSession, SubmitPromote}——
//!   未显式授予的 Agent 按基线集判定（Agent 默认可写自己的 draft 图与
//!   session 图〔语义层 append_turn 在 rena-agent-sdk，批 BW2〕，**恒不可
//!   直写 semantic 图**）；
//! - **显式授予即全量替代**：grants 含该 agentId → 精确集判定（不含基线
//!   兜底——显式授予后未列出的 scope 一律拒绝，防「授予反而扩权」）；
//! - **DirectWriteSemantic 恒不在基线**且 v1 无授予通道（配置文件解析
//!   拒绝该 scope 名——枚举位预留 v3）；
//! - `write_target_allowed`：仅 draft 布局 + owner 段精确匹配 + WriteDraft
//!   通过 → true。session 图不经此函数（session 写只发生在语义层
//!   append_turn 原语内部〔rena-agent-sdk，走同一 begin_write〕）；
//!   semantic/episodic/procedural/audit/derivation/temporal 直写恒 false
//!   ——audit 图唯一写者 = 接口层原语（promote/review）。

use crate::memory::draft_owner;
use rena_rdf::term::NamedNode;
use std::collections::{HashMap, HashSet};

/// Agent 权限域（批 BW ADR-BW4 定版五枚举）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentScope {
    /// 读记忆图（context 邻域 / 语义层 recall〔rena-agent-sdk〕）
    ReadMemory,
    /// 写自己的 draft 图（draft_upsert）
    WriteDraft,
    /// 写 session 图（语义层 append_turn 原语〔rena-agent-sdk〕）
    WriteSession,
    /// 提交 promote 提案（submit_promote）
    SubmitPromote,
    /// 直写 semantic 图——基线恒拒，v1 无授予通道（预留位）
    DirectWriteSemantic,
}

impl AgentScope {
    /// scope 名 ↔ 枚举（parse_permissions 消费；DirectWriteSemantic 可解析出
    /// 但授予路径在 parse 层先拒——本函数返回 Some 仅为完备性）
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "ReadMemory" => Some(Self::ReadMemory),
            "WriteDraft" => Some(Self::WriteDraft),
            "WriteSession" => Some(Self::WriteSession),
            "SubmitPromote" => Some(Self::SubmitPromote),
            "DirectWriteSemantic" => Some(Self::DirectWriteSemantic),
            _ => None,
        }
    }
}

/// Agent 权限表（key = agentId → 显式授予集）。`grants` 私有——构造经
/// `baseline()` + `grant()`（编程面）或 `parse_permissions`（配置面）。
#[derive(Debug, Clone, Default)]
pub struct AgentPermissions {
    grants: HashMap<String, HashSet<AgentScope>>,
}

impl AgentPermissions {
    /// 基线表（空 grants——所有 Agent 按基线集判定）
    pub fn baseline() -> Self {
        Self {
            grants: HashMap::new(),
        }
    }

    /// 显式授予（**全量替代**语义：授予后该 agentId 的判定 = 精确集，
    /// 不再兜底基线——空迭代器 = 显式空集 = 全拒）。
    pub fn grant(&mut self, agent_id: &str, scopes: impl IntoIterator<Item = AgentScope>) {
        self.grants
            .entry(agent_id.to_string())
            .or_default()
            .extend(scopes);
    }
}

/// 基线集判定（ADR-BW4：Agent 默认只写 draft/session）
fn baseline_allows(scope: AgentScope) -> bool {
    matches!(
        scope,
        AgentScope::ReadMemory
            | AgentScope::WriteDraft
            | AgentScope::WriteSession
            | AgentScope::SubmitPromote
    )
}

/// 权限判定：None → 基线集；Some 且 grants 含 agentId → 精确集（显式授予
/// 即全量替代）；Some 且不含 → 基线集。DirectWriteSemantic 基线恒 false。
pub fn check(perms: Option<&AgentPermissions>, agent_id: &str, scope: AgentScope) -> bool {
    match perms {
        None => baseline_allows(scope),
        Some(p) => match p.grants.get(agent_id) {
            Some(set) => set.contains(&scope),
            None => baseline_allows(scope),
        },
    }
}

/// 配置文件解析（CLI `--agent-permissions <FILE>` 消费）：行式
/// `agentId=scope1,scope2`（`#` 注释、空行跳过；逗号分隔多 scope）。
///
/// fail-closed：缺 `=` / 空 agentId / 空 scope 名 / 未知 scope → Err；
/// 含 `DirectWriteSemantic` → Err（v1 无授予通道，预留位防配置面误开）。
pub fn parse_permissions(text: &str) -> Result<AgentPermissions, String> {
    let mut perms = AgentPermissions::baseline();
    for (lineno, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((agent_raw, scopes_raw)) = line.split_once('=') else {
            return Err(format!(
                "权限行 {}: 缺少 '='（期望 `agentId=scope1,scope2`）",
                lineno + 1
            ));
        };
        let agent_id = agent_raw.trim();
        if agent_id.is_empty() {
            return Err(format!("权限行 {}: agentId 为空", lineno + 1));
        }
        let mut set: HashSet<AgentScope> = HashSet::new();
        for part in scopes_raw.split(',') {
            let name = part.trim();
            if name.is_empty() {
                return Err(format!("权限行 {}: 空 scope 名", lineno + 1));
            }
            if name == "DirectWriteSemantic" {
                return Err("DirectWriteSemantic is not grantable in v1".into());
            }
            let Some(scope) = AgentScope::from_name(name) else {
                return Err(format!("权限行 {}: 未知 scope `{name}`", lineno + 1));
            };
            set.insert(scope);
        }
        perms.grants.insert(agent_id.to_string(), set);
    }
    Ok(perms)
}

/// Agent 通道直写目标图判定（fuseki 写端点防线 + oag 原语入口双层之一）：
/// 仅当 graph_iri 为本 ds 的 **draft 布局**且 owner 段 == agent_id 且
/// check(WriteDraft) 通过 → true；其余一律 false。
pub fn write_target_allowed(
    perms: Option<&AgentPermissions>,
    agent_id: &str,
    ds: &str,
    graph_iri: &NamedNode,
) -> bool {
    draft_owner(ds, graph_iri).as_deref() == Some(agent_id)
        && check(perms, agent_id, AgentScope::WriteDraft)
}
