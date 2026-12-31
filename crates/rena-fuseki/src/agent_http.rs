//! 批 BW（ADR-BW6）+ 批 BW2 收缩（ADR-BW2-3/BW2-4）：Agent-KG 协同 HTTP
//! 端点族（**机制端面**）。
//!
//! 设计圣经：`specs/2026-09-03-batchbw-agentkg-design/spec.md`
//! §6（端点表）+ `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`
//! §2/§3 + 深查 10 §4.2/§5.3/§10.2（AgentMemory/会话快照/权限）。
//!
//! ## 路由（`/dataset/{ds}/agent` 前缀，**现态 10 条**——批 BW2 由 11→9，批 BZ 再增 resume）
//!
//! | 方法+路径 | 功能 | auth Op |
//! |---|---|---|
//! | POST `/agent/sessions` | `{agentId}` → 201 `{sessionId, agentId, snapshotVersion, createdAt}` | Read |
//! | GET `/agent/sessions/{sid}` | 会话机制元数据五字段（批 BW2 摘除 turnCount——计 AgentTurn = 语义糖） | Read |
//! | POST `/agent/sessions/{sid}/refresh` | 重绑快照 → `{snapshotVersion}` | Read |
//! | POST `/agent/sessions/{sid}/resume` | 批 BZ（ADR-BZ5）：跨重启重钉 + drift 报告（只读持久面） | Read |
//! | DELETE `/agent/sessions/{sid}` | 表摘除（204；session 图数据保留） | Read |
//! | GET `/agent/memory/context` | `?sessionId=&seed=&depth=&limit=`（钉扎快照 BFS） | Read |
//! | POST `/agent/memory/draft` | `{sessionId, commandId?, turtle}` → 201 `{draftGraph, count}` | Write |
//! | POST `/agent/promote` | `{sessionId, draftGraph, summary}` → 201 `{proposalId, state}` | Write |
//! | GET `/agent/proposals` | `?state=pending\|all` → `{proposals[]}`（audit 图查询） | Read |
//! | POST `/agent/proposals/{pid}/review` | `{decision: approve\|reject, by?, reason?, annotate?}`（批 BW2 起 modify 移除 → 400 精确指认） | Write |
//!
//! **批 BW2 移除**（ADR-POS1 边界公式「Agent 友好 = 机制齐全 + 协议标准，
//! 不含语义」）：POST `/agent/memory/append` + POST `/agent/memory/recall`
//! ——turn 对话模型 / recall 检索策略 = 应用 schema 语义，库层面迁
//! `rena-agent-sdk`（应用可选参考实现）；HTTP 端面在 = 承诺在，故真移除
//! （路由/auth classify 同步摘除 → fail-closed 404/401-403 面）。
//!
//! ## 语义要点
//!
//! - **会话/context/draft/promote/review 业务逻辑单源在 rena-oag
//!   `memory.rs`**（机制层）——本文件只做参数解析 + 错误码映射 + 审计写入；
//! - 错误码（spec §6）：404（会话/proposal/dataset 不存在）/ 400（参数缺失、
//!   depth>3、limit 超界、turtle 解析失败、空 draft submit、decision=modify）
//!   / 403（图粒度权限拒绝）/ 409（proposal 已决）/ 413（quads 超 EditSet
//!   100k 上限）/ 429（会话表上限 MAX_AGENT_SESSIONS）；
//! - 审计：**三写**原语各落一条 ToolCall 审计（draft/promote-submit/
//!   promote-review——批 BW2 起 append 审计随端点移除；
//!   `urn:rena:oag:audit` 图，tool 名 `agent-draft`/`agent-promote-submit`/
//!   `agent-promote-review`——批 AP `write_tool_call_audit` 单源；调用期
//!   失败〔error 档〕同入审计，请求级拒绝〔body 解析失败〕不入——ADR-AP3
//!   同口径）；
//! - 词汇：`agent:` = `https://rena.dev/agent#`（spec §1 ADR-BW1 钉版；
//!   rena-oag vocab.rs AGENT_NS 常量 + `agent()` 构造器单源——本文件消费）。

use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_oag::audit::{write_tool_call_audit, ToolCallAudit};
use rena_oag::memory::{
    draft_upsert, memory_graph_iri, review_proposal, submit_promote, AgentSessionMeta, MemoryKind,
    ReviewDecision,
};
use rena_oag::permission::AgentPermissions;
use rena_oag::vocab;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// rdf:type（rena-oag audit.rs rdf_type 同串裸钉）
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// draft 端点 commandId 缺省自动生成序号（进程级唯一——`cmd-{n}`；
/// fresh_call_id 同款「时间戳+计数器」思路的简化形态：单进程内递增足够，
/// draft 图 IRI 含 agentId+commandId 双段天然按会话隔离）
static CMD_SEQ: AtomicU64 = AtomicU64::new(0);

/// 简单字面量构造（审计参数摘要用）
fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// 库层 Err 串 → HTTP 状态码（spec §6 错误表）。只有穷举的客户端错误
/// 白名单映射 4xx；未知文案一律 500，避免存储/锁/持久数据损坏被误报为 400。
fn agent_err_code(e: &str) -> StatusCode {
    let low = e.to_lowercase();
    if low.contains("notleader") || low.contains("非 leader") {
        StatusCode::CONFLICT
    } else if low.contains("提交超时") || low.contains("timeout") {
        StatusCode::GATEWAY_TIMEOUT
    } else if low.contains("agent session limit exceeded") {
        StatusCode::TOO_MANY_REQUESTS
    } else if low.starts_with("session not found") || low == "proposal not found" {
        StatusCode::NOT_FOUND
    } else if low.starts_with("already decided:") {
        StatusCode::CONFLICT
    } else if low.starts_with("permission denied:") {
        StatusCode::FORBIDDEN
    } else if low.starts_with("draft quads exceed cap:") {
        StatusCode::PAYLOAD_TOO_LARGE
    } else if low.starts_with("agent id ")
        || low.starts_with("session id ")
        || low.starts_with("command id ")
        || low.starts_with("session ") && low.contains("属于 dataset")
        || low.starts_with("not an agent draft graph:")
        || low.starts_with("draft graph not owned by agent ")
        || low == "draft graph is empty"
        || low.starts_with("context depth ")
        || low.starts_with("context limit ")
    {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Term → N-Triples 词法串（context/proposals 出口呈现——Term 无 Display，
/// 裸钉最小序列化：IRI `<...>` / bnode `_:x` / 字面量带转义+后缀 /
/// triple term `<<s p o>>` 递归）。批 BX（ADR-BX2）：pub(crate)——WS
/// streaming 端点（ws_http.rs）neighborhood 结果同源消费（Term 呈现一致）
pub(crate) fn term_to_nt(t: &Term) -> String {
    fn lit_str(l: &Literal) -> String {
        let mut out = String::with_capacity(l.lexical.len() + 2);
        out.push('"');
        for c in l.lexical.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '"' => out.push_str("\\\""),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c => out.push(c),
            }
        }
        out.push('"');
        if let Some(lang) = &l.lang {
            out.push('@');
            out.push_str(lang);
            if let Some(dir) = &l.dir {
                out.push_str("--");
                out.push_str(dir.as_str());
            }
        } else if let Some(dt) = &l.datatype {
            out.push_str("^^<");
            out.push_str(&dt.0);
            out.push('>');
        }
        out
    }
    match t {
        Term::NamedNode(n) => format!("<{}>", n.0),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => lit_str(l),
        Term::Triple(tt) => format!(
            "<<{} <{}> {}>>",
            term_to_nt(tt.s()),
            tt.p.0,
            term_to_nt(tt.o())
        ),
    }
}

/// 字面量词法提取（proposals 列表呈现——IRI 取全串）
fn term_lexical(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(tt) => format!(
            "<<{} <{}> {}>>",
            term_lexical(tt.s()),
            tt.p.0,
            term_lexical(tt.o())
        ),
    }
}

/// agent 端点审计写入（ADR-AP3 独立小事务同款——写入失败 warn 不吞调用
/// 结果；tool_type 恒 "agent"）
fn audit_agent_call<D: Dataset>(
    dataset: &D,
    vu: &Option<axum::Extension<crate::auth::VerifiedUser>>,
    tool: &str,
    params: Vec<(String, Term)>,
    status: &str,
    receipt: Option<String>,
    elapsed_ms: u128,
) {
    let audit = ToolCallAudit {
        tool: tool.to_string(),
        tool_type: "agent",
        params,
        tenant: dataset.tenant(),
        agent: crate::action_http::user_term(vu),
        status: status.to_string(),
        duration_ms: elapsed_ms,
        receipt,
    };
    if let Err(e) = write_tool_call_audit(dataset, &audit) {
        tracing::warn!("agent 端点审计写入失败（tool={tool}）：{e}");
    }
}

/// body JSON 解析（请求级失败 400——不入审计，ADR-AP3 同口径）
fn parse_body(body: &[u8]) -> Result<Value, (StatusCode, String)> {
    serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("body JSON 解析失败: {e}")))
}

/// 必填字符串字段
fn req_str(v: &Value, key: &str) -> Result<String, (StatusCode, String)> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, format!("缺 {key} 字段")))
}

/// 可选字符串字段（null/缺席 → None）
fn opt_str(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

/// IRI 字符串 → NamedNode（非绝对 IRI → 400；gsp.rs is_absolute_iri 同判）
fn parse_iri_field(s: &str, field: &str) -> Result<NamedNode, (StatusCode, String)> {
    if crate::gsp::is_absolute_iri(s) {
        Ok(NamedNode::new(s))
    } else {
        Err((StatusCode::BAD_REQUEST, format!("{field} 非绝对 IRI: {s}")))
    }
}

/// Turtle 文本 → quads（draft/removeTurtle 双消费——解析目标默认图，
/// graph 字段由库层重写为 draft 图 IRI / remove 匹配基准）
fn parse_turtle_quads(text: &str) -> Result<Vec<Quad>, (StatusCode, String)> {
    TurtleStarParser
        .parse(text.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Turtle 解析失败: {e}")))
}

/// 注册表只保护名称映射：短读锁内克隆 dataset handle，存储重活在锁外执行。
fn dataset_handle<D: Dataset>(st: &AppState<D>, ds: &str) -> Result<Arc<D>, (StatusCode, String)> {
    let datasets = st.datasets.read().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "dataset registry lock poisoned".into(),
        )
    })?;
    datasets
        .get(ds)
        .map(Arc::clone)
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))
}

/// 会话查询与 dataset 归属校验单源。表锁损坏显式 500；跨库 sessionId 是
/// 客户端请求错误，不能借另一库句柄写入原库命名空间。
fn session_meta<D>(
    st: &AppState<D>,
    ds: &str,
    sid: &str,
) -> Result<AgentSessionMeta, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let meta = st
        .agent_sessions
        .try_get(sid)
        .map_err(|e| (agent_err_code(&e), e))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("session not found: {sid}")))?;
    if meta.dataset != ds {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "session {sid} 属于 dataset {}，与请求 {ds} 不符",
                meta.dataset
            ),
        ));
    }
    Ok(meta)
}

// ---------------------------------------------------------------------------
// 会话生命周期（ADR-BW3）
// ---------------------------------------------------------------------------

/// POST /dataset/{ds}/agent/sessions——开启会话（body `{agentId}`）。
/// 成功 201 `{sessionId, agentId, snapshotVersion, createdAt}`；会话表超限
/// （MAX_AGENT_SESSIONS）→ 429。
pub async fn session_open<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let v = parse_body(&body)?;
    let agent_id = req_str(&v, "agentId")?;
    // 批 CC E2E-023/CA 捕获：集群态 open 内部同步等待 Raft apply，若直接
    // 占用 Tokio worker，会饿死同进程接收 peer HTTP 消息的 runtime，形成
    // “10s 超时一释放 worker，事务立即提交”的自阻塞。统一下沉 blocking pool。
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        match st.agent_sessions.open(dataset.as_ref(), &ds, &agent_id) {
            Ok(meta) => Ok((
                StatusCode::CREATED,
                Json(json!({
                    "sessionId": meta.session_id,
                    "agentId": meta.agent_id,
                    "snapshotVersion": meta.snapshot_version,
                    "createdAt": meta.created_at,
                })),
            )
                .into_response()),
            Err(e) => Err((agent_err_code(&e), e)),
        }
    })
    .await
}

/// GET /dataset/{ds}/agent/sessions/{sid}——会话**机制元数据五字段**
/// （sessionId/agentId/dataset/snapshotVersion/createdAt/refreshedAt；
/// 批 BW2 ADR-BW2-3 摘除 turnCount——计 AgentTurn 属语义糖，随语义层迁出）。
pub async fn session_get<D>(
    Path((ds, sid)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let _dataset = dataset_handle(&st, &ds)?;
    let meta = session_meta(&st, &ds, &sid)?;
    Ok(Json(json!({
        "sessionId": meta.session_id,
        "agentId": meta.agent_id,
        "dataset": meta.dataset,
        "snapshotVersion": meta.snapshot_version,
        "createdAt": meta.created_at,
        "refreshedAt": meta.refreshed_at,
    }))
    .into_response())
}

/// POST /dataset/{ds}/agent/sessions/{sid}/refresh——重绑快照视图 →
/// `{snapshotVersion}`（版本推进；会话不存在 → 404）。
pub async fn session_refresh<D>(
    Path((ds, sid)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        let _meta = session_meta(&st, &ds, &sid)?;
        match st.agent_sessions.refresh(dataset.as_ref(), &sid) {
            Ok(meta) => {
                Ok(Json(json!({ "snapshotVersion": meta.snapshot_version })).into_response())
            }
            Err(e) => Err((agent_err_code(&e), e)),
        }
    })
    .await
}

/// POST /dataset/{ds}/agent/sessions/{sid}/resume——批 BZ（ADR-BZ5）：会话
/// 跨进程/跨重启重钉当前快照 + drift 诚实报告（**只读持久面**——不写 session
/// 图，持久 snapshotVersion 保持 open/refresh 原记录作 drift 判定锚；应用
/// 接受漂移后走 refresh 推进）。200 `{sessionId, agentId, snapshotVersion,
/// drift: {recorded, current}|null, resumed}`；会话从未开启 → 404（库层
/// 「session not found」文案透传）；会话属于他 dataset → 400（库层文案）。
pub async fn session_resume<D>(
    Path((ds, sid)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        match st.agent_sessions.resume(dataset.as_ref(), &ds, &sid) {
            Ok(out) => {
                let drift = match out.drift {
                    Some((recorded, current)) => {
                        json!({ "recorded": recorded, "current": current })
                    }
                    None => Value::Null,
                };
                Ok(Json(json!({
                    "sessionId": out.meta.session_id,
                    "agentId": out.meta.agent_id,
                    "snapshotVersion": out.meta.snapshot_version,
                    "drift": drift,
                    "resumed": out.resumed,
                }))
                .into_response())
            }
            Err(e) => Err((agent_err_code(&e), e)),
        }
    })
    .await
}

/// DELETE /dataset/{ds}/agent/sessions/{sid}——关闭会话（表摘除；session
/// 图数据保留——spec §1 生命周期口径）。true → 204；false → 404。
pub async fn session_close<D>(
    Path((ds, sid)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let _dataset = dataset_handle(&st, &ds)?;
    let _meta = session_meta(&st, &ds, &sid)?;
    match st
        .agent_sessions
        .try_close(&sid)
        .map_err(|e| (agent_err_code(&e), e))?
    {
        true => Ok(StatusCode::NO_CONTENT.into_response()),
        false => Err((StatusCode::NOT_FOUND, format!("session not found: {sid}"))),
    }
}

// ---------------------------------------------------------------------------
// 机制原语：context（ADR-BW2；批 BW2 起 append/recall 语义端面移除——
// ADR-BW2-3，库层面迁 rena-agent-sdk）
// ---------------------------------------------------------------------------

/// GET /dataset/{ds}/agent/memory/context——`?sessionId=&seed=&depth=&limit=`
/// （depth 缺省 1 / 上限 3；limit 缺省 1000 / 上限 10_000——spec §2 原语③
/// 深查 10 §5.2/§6.1 钉版）→ `{nodes, edges, truncated}`（钉扎快照 BFS）。
pub async fn memory_context<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 参数解析（缺省/上界——超界 400 精确指认）
    let sid = params
        .get("sessionId")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "缺 sessionId 参数".into()))?
        .clone();
    let seed_s = params
        .get("seed")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (StatusCode::BAD_REQUEST, "缺 seed 参数".into()))?;
    let seed = parse_iri_field(seed_s, "seed")?;
    let depth: u8 = match params.get("depth") {
        None => 1,
        Some(s) => s
            .parse()
            .map_err(|_| (StatusCode::BAD_REQUEST, format!("depth 须为整数: {s}")))?,
    };
    if depth > 3 {
        return Err((StatusCode::BAD_REQUEST, "depth must be <= 3".into()));
    }
    let limit: usize = match params.get("limit") {
        None => 1000,
        Some(s) => s
            .parse()
            .map_err(|_| (StatusCode::BAD_REQUEST, format!("limit 须为整数: {s}")))?,
    };
    if limit > 10_000 {
        return Err((StatusCode::BAD_REQUEST, "limit must be <= 10000".into()));
    }
    crate::routes::run_blocking(move || {
        let _dataset = dataset_handle(&st, &ds)?;
        let _meta = session_meta(&st, &ds, &sid)?;
        let result = st
            .agent_sessions
            .context(&sid, &seed, depth, limit)
            .map_err(|e| (agent_err_code(&e), e))?;
        let nodes: Vec<String> = result.nodes.iter().map(term_to_nt).collect();
        let edges: Vec<Value> = result
            .edges
            .iter()
            .map(|(s, p, o)| json!([term_to_nt(s), term_to_nt(p), term_to_nt(o)]))
            .collect();
        Ok(Json(json!({
            "nodes": nodes,
            "edges": edges,
            "truncated": result.truncated,
        }))
        .into_response())
    })
    .await
}

// ---------------------------------------------------------------------------
// draft → promote 两段写（ADR-BW4/BW5）
// ---------------------------------------------------------------------------

/// POST /dataset/{ds}/agent/memory/draft——body `{sessionId, commandId?,
/// turtle}`（commandId 缺省 `cmd-{n}` 自动生成）→ 201 `{draftGraph, count}`。
/// Turtle 解析失败 → 400；权限拒绝 → 403；超 EditSet 100k 上限 → 413。
pub async fn memory_draft<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let start = Instant::now();
    let v = parse_body(&body)?;
    let sid = req_str(&v, "sessionId")?;
    let turtle = req_str(&v, "turtle")?;
    let command_id = opt_str(&v, "commandId")
        .unwrap_or_else(|| format!("cmd-{}", CMD_SEQ.fetch_add(1, Ordering::Relaxed)));
    // 解析先行（请求级失败不入审计——ADR-AP3 口径）
    let quads = parse_turtle_quads(&turtle)?;
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        let meta = session_meta(&st, &ds, &sid)?;
        let perms: Option<&AgentPermissions> = st.agent_perms.as_deref();
        match draft_upsert(dataset.as_ref(), perms, &meta, &command_id, quads) {
            Ok((graph, count)) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-draft",
                    vec![
                        ("sessionId".into(), lit(&sid)),
                        ("commandId".into(), lit(&command_id)),
                    ],
                    "ok",
                    Some(graph.0.clone()),
                    start.elapsed().as_millis(),
                );
                // 批 BB（ADR-BB2）：写 touch——统计缓存世代失效
                st.touch_data_version();
                Ok((
                    StatusCode::CREATED,
                    Json(json!({ "draftGraph": graph.0, "count": count })),
                )
                    .into_response())
            }
            Err(e) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-draft",
                    vec![
                        ("sessionId".into(), lit(&sid)),
                        ("commandId".into(), lit(&command_id)),
                    ],
                    "error",
                    None,
                    start.elapsed().as_millis(),
                );
                Err((agent_err_code(&e), e))
            }
        }
    })
    .await
}

/// POST /dataset/{ds}/agent/promote——body `{sessionId, draftGraph, summary}`
/// → 201 `{proposalId, state: "pending"}`。draftGraph 坏 IRI → 400；空
/// draft → 400；权限 → 403；布局不符 → 400（spec §6 错误表）。
pub async fn promote_submit<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let start = Instant::now();
    let v = parse_body(&body)?;
    let sid = req_str(&v, "sessionId")?;
    let draft_s = req_str(&v, "draftGraph")?;
    let draft_graph = parse_iri_field(&draft_s, "draftGraph")?;
    let summary = opt_str(&v, "summary").unwrap_or_default();
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        let meta = session_meta(&st, &ds, &sid)?;
        let perms: Option<&AgentPermissions> = st.agent_perms.as_deref();
        let params = vec![
            ("sessionId".into(), lit(&sid)),
            ("draftGraph".into(), lit(&draft_s)),
        ];
        match submit_promote(dataset.as_ref(), perms, &meta, &draft_graph, &summary) {
            Ok(proposal) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-promote-submit",
                    params,
                    "ok",
                    Some(proposal.0.clone()),
                    start.elapsed().as_millis(),
                );
                Ok((
                    StatusCode::CREATED,
                    Json(json!({ "proposalId": proposal.0, "state": "pending" })),
                )
                    .into_response())
            }
            Err(e) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-promote-submit",
                    params,
                    "error",
                    None,
                    start.elapsed().as_millis(),
                );
                Err((agent_err_code(&e), e))
            }
        }
    })
    .await
}

/// GET /dataset/{ds}/agent/proposals——`?state=pending|all`（缺省 pending）
/// → `{proposals: [...]}`（audit 图查询——proposal 状态机持久面，spec §5
/// 跨重启可查）。
pub async fn proposals_list<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let state_filter = crate::routes::query_param(&raw.unwrap_or_default(), "state")
        .unwrap_or_else(|| "pending".to_string());
    if state_filter != "pending" && state_filter != "all" {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("state 参数仅 pending|all（收到 {state_filter}）"),
        ));
    }
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let audit_graph = memory_graph_iri(&ds, &MemoryKind::Audit);
        let rdf_type = NamedNode::new(RDF_TYPE);
        // type = agent:Proposal 的主体集
        let subjects: Vec<Term> = g
            .quads_in_graph(
                &audit_graph,
                None,
                Some(&rdf_type),
                Some(&Term::NamedNode(vocab::agent(vocab::T_PROPOSAL))),
            )
            .map(|q| q.s)
            .collect();
        let mut out: Vec<Value> = Vec::new();
        for s in &subjects {
            let mut state = Value::Null;
            let mut draft_graph = Value::Null;
            let mut submitted_by = Value::Null;
            let mut submitted_at = Value::Null;
            let mut summary = Value::Null;
            let mut decided_by = Value::Null;
            let mut decided_at = Value::Null;
            let mut reject_reason = Value::Null;
            let mut triple_count = Value::Null;
            for q in g.quads_in_graph(&audit_graph, Some(s), None, None) {
                let local =
                    q.p.0
                        .strip_prefix(vocab::AGENT_NS)
                        .unwrap_or(&q.p.0)
                        .to_string();
                let val = term_lexical(&q.o);
                match local.as_str() {
                    "state" => {
                        // state 个体 IRI（agent:Pending 等）→ 本地名小写呈现
                        state = Value::String(val.rsplit('#').next().unwrap_or(&val).to_lowercase())
                    }
                    "draftGraph" => draft_graph = Value::String(val),
                    "submittedBy" => submitted_by = Value::String(val),
                    "submittedAt" => submitted_at = Value::String(val),
                    "summary" => summary = Value::String(val),
                    "decidedBy" => decided_by = Value::String(val),
                    "decidedAt" => decided_at = Value::String(val),
                    "rejectReason" => reject_reason = Value::String(val),
                    "tripleCount" => {
                        triple_count = val.parse::<u64>().map(Value::from).unwrap_or(Value::Null)
                    }
                    _ => {}
                }
            }
            // 状态过滤：pending → 仅 agent:Pending；all → 全部
            if state_filter == "pending" && state.as_str() != Some("pending") {
                continue;
            }
            let proposal_id = match s {
                Term::NamedNode(n) => n.0.clone(),
                _ => term_to_nt(s),
            };
            out.push(json!({
                "proposalId": proposal_id,
                "state": state,
                "draftGraph": draft_graph,
                "submittedBy": submitted_by,
                "submittedAt": submitted_at,
                "summary": summary,
                "tripleCount": triple_count,
                "decidedBy": decided_by,
                "decidedAt": decided_at,
                "rejectReason": reject_reason,
            }));
        }
        Ok(Json(json!({ "proposals": out })).into_response())
    })
    .await
}

/// POST /dataset/{ds}/agent/proposals/{pid}/review——body `{decision:
/// "approve"|"reject", by?, reason?, annotate?}` →
/// 200 `{state, tripleCount, proposal}`。审批者身份：auth 层 VerifiedUser
/// 优先，body `by` 次之，缺省 "anonymous"；已决 → 409；未知 pid → 404。
/// 批 BW2（ADR-BW2-4）：decision 仅收 approve|reject——`modify` 已移除，
/// 收到返回 400 且文案精确指认「打回修改 = reject + 修改 draft + 重新
/// submit」（Modify 多轮打回 = 审批工作流语义，随语义层迁出）。
pub async fn proposal_review<D>(
    Path((ds, pid)): Path<(String, String)>,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let start = Instant::now();
    let v = parse_body(&body)?;
    let decision_s = req_str(&v, "decision")?;
    let pid_nn = parse_iri_field(&pid, "pid")?;
    // 审批者身份（ADR-BW5：HTTP 层取 VerifiedUser 或 body 显式字段）
    let by = vu
        .as_ref()
        .map(|e| e.user.clone())
        .filter(|u| !u.is_empty())
        .or_else(|| opt_str(&v, "by"))
        .unwrap_or_else(|| "anonymous".to_string());
    let decision = match decision_s.as_str() {
        "approve" => ReviewDecision::Approve {
            annotate: v.get("annotate").and_then(|x| x.as_bool()).unwrap_or(true),
            by,
        },
        "reject" => ReviewDecision::Reject {
            reason: req_str(&v, "reason")?,
            by,
        },
        // 批 BW2（ADR-BW2-4）：modify 已移除——精确指认应用侧等价模式
        "modify" => {
            return Err((
                StatusCode::BAD_REQUEST,
                "modify 已移除：打回修改 = reject + 修改 draft + 重新 submit".to_string(),
            ))
        }
        other => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("decision 须为 approve|reject（收到 {other}）"),
            ))
        }
    };
    crate::routes::run_blocking(move || {
        let dataset = dataset_handle(&st, &ds)?;
        let params = vec![
            ("proposalId".into(), lit(&pid)),
            ("decision".into(), lit(&decision_s)),
        ];
        match review_proposal(dataset.as_ref(), &ds, &pid_nn, decision) {
            Ok(outcome) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-promote-review",
                    params,
                    "ok",
                    Some(outcome.proposal.0.clone()),
                    start.elapsed().as_millis(),
                );
                // 批 BB（ADR-BB2）：写 touch（approve 写 semantic/temporal——
                // 统计缓存世代失效）
                st.touch_data_version();
                Ok(Json(json!({
                    "state": outcome.state,
                    "tripleCount": outcome.triple_count,
                    "proposal": outcome.proposal.0,
                }))
                .into_response())
            }
            Err(e) => {
                audit_agent_call(
                    dataset.as_ref(),
                    &vu,
                    "agent-promote-review",
                    params,
                    "error",
                    None,
                    start.elapsed().as_millis(),
                );
                Err((agent_err_code(&e), e))
            }
        }
    })
    .await
}

#[cfg(test)]
mod cc_error_mapping_tests {
    use super::*;

    #[test]
    fn cluster_storage_errors_map_to_topology_statuses() {
        assert_eq!(
            agent_err_code("NotLeader: 本节点 n2 非 leader（hint: n1）"),
            StatusCode::CONFLICT
        );
        assert_eq!(
            agent_err_code("会话记录提交失败: 写提交超时"),
            StatusCode::GATEWAY_TIMEOUT
        );
        for internal in [
            "dataset registry lock poisoned",
            "draft 事务开启失败: io error",
            "默认图读视图获取失败: disk down",
            "决策提交失败: wal corrupted",
            "proposal state 词法损坏: urn:p",
            "proposal draftGraph 缺失: urn:p",
            "unknown storage error",
            "capacity manager failure",
        ] {
            assert_eq!(
                agent_err_code(internal),
                StatusCode::INTERNAL_SERVER_ERROR,
                "内部错误不得伪装为客户端错误：{internal}"
            );
        }
        assert_eq!(
            agent_err_code("session not found: s-nope"),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            agent_err_code("draft graph is empty"),
            StatusCode::BAD_REQUEST
        );
    }
}
