//! 批 BU（ADR-BU6）：集群面 HTTP 端点——raft 内部消息注入 + /$/cluster/status
//! + /$/cluster/members（批 BU T4：成员变更——ADR-BU5 单步制）。
//!
//! 边界（ADR-BU7）：fuseki 不依赖 raft/rena-server——经 `ClusterMessageSink`
//! trait 注入（AuthPolicy 先例）；实现方 = rena-server ClusterNode。
//! 消息端点不走 auth（集群内部网段 + X-Cluster-Secret 校验在实现方）；
//! status/members 端点走 Admin 档（与 /$/datasets 同挂载纪律）。

use crate::state::AppState;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;

/// 内部消息端点路由模板（**共享单源**：fuseki 路由注册与 rena-server
/// HttpTransport 的 URL 拼接共用——编译期一致，防「发送 URL 与路由模板
/// 漂移」复发〔e2e 发现的 404 根治〕；`v7` 协议代次独立路由）
pub const INTERNAL_MSG_ROUTE_TEMPLATE: &str = "/cluster/internal/v7/msg/{dataset}";
/// 旧版集群内部消息端点（仅用于向启用集群模式的 v7 节点返回 409 协议代次围栏）
pub const LEGACY_INTERNAL_MSG_ROUTE_TEMPLATE: &str = "/cluster/internal/msg/{dataset}";

/// 集群消息/状态注入面（rena-server 实现——fuseki 零 raft 依赖）
pub trait ClusterMessageSink: Send + Sync {
    /// 注入 raft 消息（dataset 定位 + secret 校验 + bytes = eraftpb Message）
    fn inject(&self, dataset: &str, secret: &str, bytes: &[u8]) -> Result<(), String>;
    /// /$/cluster/status 数据源（节点/组/角色/水位/当前成员表）
    fn status(&self) -> serde_json::Value;
    /// 成员变更提案（/$/cluster/members——路由到目标组的 ConfChange 事件，
    /// 单步制一次一步；ack 在该 entry 本节点 apply 时 resolve）。
    /// `action` ∈ "add"|"remove"；Err 携带 NotLeader/在途/超时语义文案。
    fn propose_member_change(
        &self,
        dataset: &str,
        action: &str,
        node_id: u64,
    ) -> Result<(), String>;
}

/// POST /cluster/internal/msg/{dataset}——eraftpb 二进制体（path 定位——
/// fuseki 无 serde 依赖，Path 为 axum 内置）
pub async fn post_internal_msg<D>(
    State(app): State<AppState<D>>,
    axum::extract::Path(dataset): axum::extract::Path<String>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse
where
    D: rena_storage::Dataset,
{
    let Some(sink) = &app.cluster else {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "本进程未启用集群模式".to_string(),
        );
    };
    let secret = headers
        .get("X-Cluster-Secret")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    match sink.inject(&dataset, secret, &body) {
        Ok(()) => (axum::http::StatusCode::OK, String::new()),
        Err(e) if e.contains("secret") => (axum::http::StatusCode::UNAUTHORIZED, e),
        Err(e) => (axum::http::StatusCode::NOT_FOUND, e),
    }
}

/// POST /cluster/internal/msg/{dataset} 旧代围栏：单机模式保持 404，集群模式返回 409 Conflict
pub async fn post_legacy_internal_msg_conflict<D>(
    State(app): State<AppState<D>>,
) -> impl IntoResponse
where
    D: rena_storage::Dataset,
{
    if app.cluster.is_none() {
        return (
            axum::http::StatusCode::NOT_FOUND,
            "本进程未启用集群模式".to_string(),
        );
    }
    (
        axum::http::StatusCode::CONFLICT,
        "集群内部消息协议已升级，请改用 /cluster/internal/v7/msg/{dataset}".to_string(),
    )
}

/// GET /$/cluster/status——节点/组总览（Admin 档——挂载层 ACL 纪律与 /$/datasets 同）
pub async fn get_cluster_status<D>(State(app): State<AppState<D>>) -> impl IntoResponse
where
    D: rena_storage::Dataset,
{
    match &app.cluster {
        Some(sink) => axum::Json(sink.status()).into_response(),
        None => (
            axum::http::StatusCode::NOT_FOUND,
            "本进程未启用集群模式".to_string(),
        )
            .into_response(),
    }
}

/// POST /$/cluster/members——成员变更（批 BU T4，ADR-BU5 单步制 ConfChangeV2：
/// 3→4→5 一次一步）。body：`{"action":"add"|"remove","nodeId":N}`，可选
/// `"dataset":"name"`（缺席 = 本节点全部已注册组——「节点入集群」按节点粒度
/// 全组同参，与 --cluster-init 同参哲学一致）。
///
/// 错误映射：400 形态非法 / 404 集群未启用或 dataset 未注册 / 409 非 leader
///（客户端应从 /$/cluster/status 找 leader 重发）/ 504 提交超时（选举中或
/// 多数派失联——变更未确认，可安全重试：单步在途会被明确拒绝而非双提交）。
/// 多组按序提交：中途失败时返回首个错误（此前已确认的组不回滚——Raft
/// 组间无跨组原子性，阶段 1 已知边界，操作方经 status 复核后重发剩余组）。
pub async fn post_cluster_members<D>(
    State(app): State<AppState<D>>,
    axum::Json(body): axum::Json<serde_json::Value>,
) -> axum::response::Response
where
    D: rena_storage::Dataset,
{
    use axum::http::StatusCode;
    use serde_json::json;

    let Some(sink) = &app.cluster else {
        return (StatusCode::NOT_FOUND, "本进程未启用集群模式".to_string()).into_response();
    };
    // 形态校验（fail-fast：未知 action/非法 nodeId 不进共识通道）
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if action != "add" && action != "remove" {
        return (
            StatusCode::BAD_REQUEST,
            format!(r#"action 须为 "add"|"remove"（收到 {action:?}）"#),
        )
            .into_response();
    }
    let Some(node_id) = body.get("nodeId").and_then(|v| v.as_u64()) else {
        return (
            StatusCode::BAD_REQUEST,
            "nodeId 须为正整数（u64）".to_string(),
        )
            .into_response();
    };
    if node_id == 0 {
        return (StatusCode::BAD_REQUEST, "nodeId 不可为 0".to_string()).into_response();
    }
    let dataset_opt = body.get("dataset").and_then(|v| v.as_str());

    let targets: Vec<String> = match dataset_opt {
        Some(ds) => vec![ds.to_string()],
        None => sink
            .status()
            .get("groups")
            .and_then(|g| g.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g.get("dataset").and_then(|d| d.as_str()))
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default(),
    };
    if targets.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            "本节点无已注册集群 dataset（显式指定 dataset 字段或先开库）".to_string(),
        )
            .into_response();
    }

    let mut applied: Vec<serde_json::Value> = Vec::new();
    for ds in &targets {
        match sink.propose_member_change(ds, action, node_id) {
            Ok(()) => applied.push(json!({ "dataset": ds, "ok": true })),
            Err(e) => {
                // 首个错误即返回（已确认组在 applied 中可见——操作方复核面）
                let status = if e.contains("NotLeader") {
                    StatusCode::CONFLICT
                } else if e.contains("超时") {
                    StatusCode::GATEWAY_TIMEOUT
                } else if e.contains("未在本节点注册") {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                return (
                    status,
                    axum::Json(json!({ "error": e, "applied": applied })),
                )
                    .into_response();
            }
        }
    }
    (
        StatusCode::OK,
        axum::Json(json!({
            "action": action,
            "nodeId": node_id,
            "applied": applied,
            "status": sink.status(),
        })),
    )
        .into_response()
}
