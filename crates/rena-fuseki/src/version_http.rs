//! 批 BZ（ADR-BZ1/BZ2）：显式版本读 HTTP 面——版本坐标查询 + 快照钉扎注册表
//! 三动词 + `query?version=<ticketId>` 钉扎快照只读。
//!
//! **批 CA（ADR-CA1）语义升级**：`committedVersion` / 票 `version` = 持久版本
//! 坐标（txid）——跨进程持久（重启不回退）、集群跨节点同一（同 txid 前缀 =
//! 同状态）、单调允许 gap 绝不 reuse。钉扎票本体仍进程内（S3 诚实语义——
//! 重启后票失效 410，PITR 引导）；变的是坐标的持久性，不是票的生命周期。
//!
//! 设计圣经：`specs/2026-09-04-batchbz-versioned-upgrade-design/spec.md`
//! §3 ADR-BZ1/BZ2。核心语义钉版（spec §0 事实①）：MVCC 快照的时间方向性——
//! **只能「钉住当下、留住过去」，不能「回到未钉扎的过去」**；任意历史版本读 =
//! 备份 PITR 面（批 BV `--txid` 时点恢复），不在本模块。
//!
//! ## 端点（auth 档全 Read——钉扎注册表 = 读面管理，不改数据内容）
//!
//! | 方法+路径 | 功能 |
//! |---|---|
//! | GET `/dataset/{ds}/version` | `{committedVersion, pinnedCount}` |
//! | POST `/dataset/{ds}/pins` | 钉扎当前快照 → 201 `{ticketId, version, pinnedAtMs}` |
//! | GET `/dataset/{ds}/pins` | 钉扎列表（镜像表 + 活性探针自愈修剪） |
//! | DELETE `/dataset/{ds}/pins/{id}` | 释放 → 204；不存在 → 404 |
//! | `?version=<ticketId>`（query 端点参数） | 钉扎快照上只读查询 |
//!
//! ## 错误映射（精确文案钉版）
//!
//! - dataset 不存在 → 404（先于一切参数校验，与 query/update 面同序）；
//! - 引擎无钉扎能力（MemoryDataset——与批 BW 会话钉扎降级口径一致）→ 400；
//! - 钉扎上限（MAX_PINNED_SNAPSHOTS=128，fail-closed 泄露防线）→ 429；
//! - 票不存在/已释放 → **410 Gone** + PITR 引导文案（防「时间旅行 API」误用，
//!   spec §1.1-④）；
//! - 写端点（/update）带 version 参数 → 400「写只在当前版本」（update_http.rs）。
//!
//! ## 钉扎视图注入（PinnedDataset）
//!
//! 查询执行路径绑死 `ds.default_graph()`（rena-sparql exec/mod.rs
//! `execute_algebra_full` 唯一装配点逐字现状——无自定义 G 注入面）。本模块以
//! **包装器 Dataset 实现**完成零上游改动的注入：`default_graph()` 重定向到
//! `read_pinned(ticket)`（Arc 克隆廉价，DESCRIBE 二次取图同源一致），
//! `begin_write` 恒 Unsupported（只读纵深——写面拒绝在 update_http 前置）。
//! 缓存注入面裁决：HNSW 共享缓存 / EC 三函数索引的解析钩读取**当前**版本图
//! （state.rs resolve_hnsw/resolve_ec 经真实 dataset）——钉扎查询不注入
//! （routes.rs run_query_impl 置 None：knn_ann 算子回退内建路径于钉扎图
//! 查询期建索引〔正确但 O(n)〕；EC 三函数 fail-closed UnknownFunction 显式
//! 拒绝——不静默给当前版本结果）。stats 仅影响计划选序不影响结果，保留。

use crate::state::AppState;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_rdf::Quad;
use rena_storage::{Dataset, StorageError, TenantId, WriteTx};
use serde_json::{json, Value};

/// 引擎无钉扎能力的精确文案（400——诚实降级面，ADR-BZ1 memory 口径）
pub(crate) const PIN_UNSUPPORTED: &str =
    "该引擎不支持快照钉扎（MemoryDataset 等无 MVCC 快照钉扎能力——钉扎语义 disk 原生，ADR-BZ1）";

/// 410 Gone 引导文案（ADR-BZ2 钉版——「只能读仍被钉扎的版本」+ PITR 引导）
pub(crate) fn gone_message(ticket_id: u64) -> String {
    format!(
        "pinned ticket {ticket_id} 不存在或已释放：只能读仍被钉扎的版本（MVCC 时间方向性——\
         钉住当下、留住过去）；任意历史版本读 = 备份 PITR 面（rena backup / restore --txid）"
    )
}

// ---------------------------------------------------------------------------
// PinnedDataset——钉扎快照只读 Dataset 视图（`?version=` 注入面，见模块注释）
// ---------------------------------------------------------------------------

/// 只读视图的 WriteTx 占位（Dataset 关联类型要求——begin_write 恒 Err，
/// 本类型永不实例化）
pub(crate) struct NeverTx;

impl WriteTx for NeverTx {
    fn insert(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn remove(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

/// 钉扎快照只读 Dataset 包装器：`default_graph()` 重定向到钉扎票对应的
/// 快照视图，其余读面元数据（tenant/committed_version）透传内层
pub(crate) struct PinnedDataset<'a, D: Dataset> {
    inner: &'a D,
    ticket_id: u64,
}

impl<D: Dataset> Dataset for PinnedDataset<'_, D> {
    type G = D::G;
    type Tx = NeverTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }
    fn default_graph(&self) -> Result<Self::G, StorageError> {
        self.inner.read_pinned(self.ticket_id)
    }
    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

impl<'a, D: Dataset> PinnedDataset<'a, D> {
    /// 构造即验证票活性（eager 读一次——410/400 前置精确映射；执行期
    /// `default_graph()` 重取钉扎视图（read_pinned = Arc 克隆，廉价）。
    /// 竞态注记：验证后、执行前 release 插队的微窗口内，执行期
    /// PinnedTicketNotFound 经 Eval 冒泡——routes.rs 钉扎臂归一映射 410
    pub(crate) fn pin(inner: &'a D, ticket_id: u64) -> Result<Self, (StatusCode, String)> {
        inner.read_pinned(ticket_id).map_err(|e| match e {
            StorageError::PinnedTicketNotFound(_) => (StatusCode::GONE, gone_message(ticket_id)),
            StorageError::Unsupported => (StatusCode::BAD_REQUEST, PIN_UNSUPPORTED.to_string()),
            other => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("钉扎快照读取失败: {other}"),
            ),
        })?;
        Ok(Self { inner, ticket_id })
    }
}

// ---------------------------------------------------------------------------
// 端点 handler
// ---------------------------------------------------------------------------

/// GET /dataset/{ds}/version——当前已提交版本 + 钉扎计数（Read 档）
pub async fn version_get<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    Ok(Json(json!({
        "committedVersion": dataset.committed_version(),
        "pinnedCount": dataset.pinned_count(),
    }))
    .into_response())
}

/// POST /dataset/{ds}/pins——钉扎当前快照 → 201 `{ticketId, version, pinnedAtMs}`。
/// 镜像表同步（GET /pins 枚举面——Dataset trait 无枚举面，镜像 = 装配层承载）；
/// 镜像写失败（锁毒化）时回滚钉扎保持两侧一致
pub async fn pin_post<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let ticket = match dataset.pin_snapshot() {
        Ok(t) => t,
        Err(StorageError::Unsupported) => {
            return Err((StatusCode::BAD_REQUEST, PIN_UNSUPPORTED.to_string()))
        }
        Err(StorageError::PinLimitExceeded(max)) => {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                format!("钉扎快照数超上限 {max}（fail-closed 泄露防线——显式 DELETE /pins/{{id}} 释放后重试）"),
            ))
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("快照钉扎失败: {e}"),
            ))
        }
    };
    // registry → pins 固定锁序。仅当前 incarnation 可登记镜像；若钉扎期间
    // admin delete 已摘册，回滚引擎票并返回 404，不在清理后回填脏票。
    let datasets = st.datasets.read().map_err(|_| {
        let _ = dataset.release_pinned(ticket.id);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "dataset registry lock poisoned".to_string(),
        )
    })?;
    if !datasets
        .get(&ds)
        .is_some_and(|current| std::sync::Arc::ptr_eq(current, &dataset))
    {
        let _ = dataset.release_pinned(ticket.id);
        return Err((StatusCode::NOT_FOUND, format!("dataset not found: {ds}")));
    }
    match st.pins.write() {
        Ok(mut mirror) => {
            mirror.insert((ds.clone(), ticket.id), ticket.clone());
        }
        Err(_) => {
            // 镜像锁毒化：回滚钉扎（两侧一致——不留镜像外黑票）
            let _ = dataset.release_pinned(ticket.id);
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "pins 镜像表锁毒化".to_string(),
            ));
        }
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "ticketId": ticket.id,
            "version": ticket.version,
            "pinnedAtMs": ticket.pinned_at_ms,
        })),
    )
        .into_response())
}

/// GET /dataset/{ds}/pins——钉扎列表（镜像表为枚举源；read_pinned 活性探针
/// 修剪自愈——进程重启/dataset 重建后注册表空态的镜像残留在此摘除）。
/// `pinnedCount` 恒以 dataset.pinned_count() 权威值为准
pub async fn pins_list<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let mut mirror = st.pins.write().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "pins 镜像表锁毒化".to_string(),
        )
    })?;
    let mut stale: Vec<(String, u64)> = Vec::new();
    let mut out: Vec<Value> = Vec::new();
    for ((d, id), t) in mirror.iter() {
        if d != &ds {
            continue;
        }
        if dataset.read_pinned(*id).is_ok() {
            out.push(json!({
                "ticketId": t.id,
                "version": t.version,
                "pinnedAtMs": t.pinned_at_ms,
            }));
        } else {
            stale.push((d.clone(), *id));
        }
    }
    for k in stale {
        mirror.remove(&k);
    }
    out.sort_by_key(|v| v["ticketId"].as_u64().unwrap_or(0));
    Ok(Json(json!({
        "pins": out,
        "pinnedCount": dataset.pinned_count(),
    }))
    .into_response())
}

/// DELETE /dataset/{ds}/pins/{id}——显式释放 → 204；票不存在/已释放 → 404；
/// id 非 u64 → 400。锁序：镜像写锁 → 引擎注册表（单向——pin_post 先引擎后
/// 镜像不持锁交叉，无锁序倒置）
pub async fn pin_delete<D>(
    Path((ds, id_s)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let id: u64 = id_s.parse().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            format!("票 id 须为 u64 整数（收到 {id_s}）"),
        )
    })?;
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let mut mirror = st.pins.write().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "pins 镜像表锁毒化".to_string(),
        )
    })?;
    match dataset.release_pinned(id) {
        Ok(()) => {
            mirror.remove(&(ds, id));
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(StorageError::PinnedTicketNotFound(_)) => {
            // 引擎侧缺席 = 权威不在——镜像同步摘除（自愈）后 404
            mirror.remove(&(ds, id));
            Err((
                StatusCode::NOT_FOUND,
                format!("pinned ticket {id} 不存在或已释放"),
            ))
        }
        Err(StorageError::Unsupported) => {
            Err((StatusCode::BAD_REQUEST, PIN_UNSUPPORTED.to_string()))
        }
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("钉扎释放失败: {e}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    //! 批 BZ 单元：文案/视图装配纯函数面（HTTP 行为锁在 tests/int_bz_version.rs）

    use super::*;

    #[test]
    fn bz_gone_message_has_pitr_guidance() {
        let m = gone_message(7);
        assert!(m.contains("7"), "票 id 入文案：{m}");
        assert!(m.contains("PITR"), "PITR 引导在文案内：{m}");
        assert!(m.contains("--txid"), "恢复参数指引在文案内：{m}");
    }

    #[test]
    fn bz_pin_unsupported_message_names_engine_semantics() {
        assert!(PIN_UNSUPPORTED.contains("不支持快照钉扎"));
        assert!(PIN_UNSUPPORTED.contains("disk"));
    }
}
