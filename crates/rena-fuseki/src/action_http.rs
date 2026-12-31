//! 批 AO（ADR-AO1/AO3）：action HTTP 挂载 + OAG bulk-insert 端点。
//!
//! 设计圣经：`docs/research/深查/01-rena-行为层设计.md` §7 论证 3（落地形态：
//! HTTP `/{tenant}/action/{actionType}` 端点——rena-fuseki 挂载 rena-action
//! handler，Fuseki 兼容端点不动）+ §6.2（HTTP 状态码约定）；
//! `docs/research/深查/03-rena-GraphRAG后端设计.md` §4.2/§6.2（批量写入）。
//!
//! ## ADR-AO1 路由形态（台账落档）
//!
//! - `POST /dataset/{ds}/action/{local}`——**短路径**：路径段 = ActionType IRI
//!   本地名（最后一个 `#`/`/` 后段，如 `UpdateChapterWordCount`）；注册表按
//!   「IRI 后缀唯一」解析——**本地名歧义（多个挂载类型共享本地名）→ 404 +
//!   指引全 IRI 形态**（不静默择一）；
//! - `POST /dataset/{ds}/action?actionType={全 IRI}`——**全 IRI 形态**（歧义
//!   回退面；query 参数 RFC 3986 解码同 GSP ?graph= 口径）；
//! - `GET /dataset/{ds}/action`——列出已挂载 ActionType（IRI + version）。
//!
//! ## 请求/响应契约
//!
//! - body = JSON `{"params": {"chapterId": 12, ...}}`（`params` 可缺省 = 空参数
//!   Action，深查 §6.1 合法）；值→Term 映射（ADR-AO1 钉版）：整数 →
//!   xsd:integer、浮点 → xsd:double、布尔 → xsd:boolean、字符串 → 简单字面量
//!   （datatype_matches 按 xsd:string 判定——SHACL 面兼容）、
//!   `{"@id": "iri"}` 单键对象 → IRI；null/数组/其他对象 → 400；
//! - 响应 = ActionReceipt JSON `{exec_id, status, edits_applied}`；
//! - 状态码（深查 §6.2 / ActionError 模块注释映射约定）：ParamValidation/
//!   CriteriaFailed → **422**（前者结构化 = sh:ValidationReport 的
//!   sparql-results+json 形态〔rena-shacl to_sparql_json 单源〕，后者携带
//!   sh:message）；EditSetTooLarge → **413**；解析类（body JSON/参数形态/
//!   InvalidDefinition/Unsupported/UnknownParam/TemplateUnbound/IllegalEdit）
//!   → **400**；type 未知 → **404**；Storage/Sparql → **500**；
//! - ActionContext 组装（ADR-AO1）：tenant = `dataset.tenant()`（任务书口径
//!   「default」在 TenantId=u32 现实下落为数据所在租户——审计 rena:tenant 与
//!   数据租户一致，CLI 部署恒 1）；user 从 auth 层 VerifiedUser 扩展取
//!   （`urn:rena:user:{tenant}:{user}` IRI 化；无 auth 则 None = 匿名）。
//!
//! ## ADR-AO3 bulk-insert 端点
//!
//! - `POST /dataset/{ds}/oag/bulk-insert`——body = Turtle/NQ/JSON-LD 等
//!   （Content-Type 分派复用 GSP parser_for_content_type，star 解析器族）；
//!   查询参数 `?graph={IRI}` 目标命名图 / `?default` / 缺省 = 默认图（GSP
//!   口径差异：GSP 须显式二选一，bulk-insert 缺省默认图——批量写主形态）；
//!   体内图名一律被目标参数覆盖（GSP §4.2 同口径）；
//! - 单事务语义/幂等/413/400 零残留 = rena-oag `bulk_insert` 单源（模块注释
//!   详 ADR-AO3 裁决）；响应 `{applied}` = 编辑集条数（已存在幂等 no-op 计入）；
//! - body 上限 32MB 显式挂载（`BULK_MAX_BODY_BYTES`——MAX_EDIT_SET 100k ×
//!   ~200B Turtle 词法 + 余量；shacl 8MB 先例同 DefaultBodyLimit 挂载法）；
//!   **端点恒可用**（不依赖 --actions-file——批量写是 GSP 同级原语，非
//!   ActionType 挂载面）。
//!
//! ## 装配（批 AP ADR-AP1 归口清偿——原批 AO 降级裁决 #1 消解）
//!
//! `ActionMount` = 共享 `ActionRegistry` 单成员：列表端点/短路径后缀解析经
//! `registry.action_types()` 枚举面实现（批 AP 落地 `action_types()`）——
//! **运行期经 `mount.registry` 直接注册的 ActionType 自此列表/短路径可见**
//! （批 AO 快照形态的「装载面注册者才可见」缺口语义消解）；列表序 =
//! IRI 字典序（枚举面排序稳定契约，ACT-012 锚）。

use crate::gsp;
use crate::routes::pct_decode_query;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_action::executor::{ActionContext, ActionExecutor};
use rena_action::side_effect::{SideEffectError, SideEffectSink};
use rena_action::{ActionError, ActionReceipt, ActionRegistry, ExecStatus};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::shape::rdf_nn;
use rena_storage::{Dataset, WriteTx};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

/// bulk-insert body 上限（32MB——ADR-AO3：MAX_EDIT_SET 100k quads × ~200B
/// Turtle 词法 ≈ 20MB + 余量；axum DefaultBodyLimit 显式挂载，shacl 8MB 先例）
pub const BULK_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

/// action 挂载面（批 AP ADR-AP1）：共享注册表单成员（枚举面消费——列表/
/// 短路径解析经 `registry.action_types()`，运行期注册者可见）。pub 字段 =
/// 测试/装配面可注入函数注册（生产装载面只注册 ActionType；ActionFunction
/// 注册归部署方代码）。
/// 批 CE（P3 #11 回拉①）：`webhook_sink` = 副作用投递汇（None = 未配置——
/// 声明了 webhook 的 ActionType 投递记审计 `error: no_sink_configured`
/// 可观测不静默）；生产实现 = [`HttpSideEffectSink`]，CLI 注入点
/// （--action-webhook-allowed-hosts）归收口挂线
pub struct ActionMount {
    /// 共享注册表（ActionExecutor 装配源 + 枚举面）
    pub registry: Arc<ActionRegistry>,
    /// webhook 投递汇（批 CE；None = 未配置）
    pub webhook_sink: Option<Arc<dyn SideEffectSink>>,
}

impl ActionMount {
    /// 批 CE：注入 webhook 投递汇（builder 形态——收口装配面消费）
    pub fn with_webhook_sink(mut self, sink: Arc<dyn SideEffectSink>) -> Self {
        self.webhook_sink = Some(sink);
        self
    }
}

/// 装载 actions 文件（ADR-AO1）：Turtle 文件含 ActionType 定义 quads——
/// TurtleStarParser 解析全量 quads，`?at a rena:ActionType` 主语逐一
/// `register_action_type_from_quads`（编译期校验 fail-closed：任一失败 →
/// Err 整体拒，CLI 启动期 fail-fast 不静默降级）。
pub fn load_actions_file(path: &std::path::Path) -> Result<ActionMount, String> {
    let data = std::fs::read(path)
        .map_err(|e| format!("--actions-file 读取失败（{}）：{e}", path.display()))?;
    load_actions_bytes(&data, &path.display().to_string())
}

/// 装载入口（字节面——CLI 读盘 / 测试内联双消费）
pub fn load_actions_bytes(data: &[u8], src: &str) -> Result<ActionMount, String> {
    let quads: Vec<Quad> = TurtleStarParser
        .parse(data)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("--actions-file Turtle 解析失败（{src}）：{e}"))?;
    let at_class = Term::NamedNode(rena_action::vocab::rena(rena_action::vocab::T_ACTION_TYPE));
    // 声明主语收集（装载期去重 + 空文档 fail-fast 判定；列表/解析面不再
    // 消费本列表——枚举面经 registry，批 AP ADR-AP1）
    let mut iris: Vec<NamedNode> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for q in &quads {
        if q.p == rdf_nn("type") && q.o == at_class {
            if let Term::NamedNode(n) = &q.s {
                if seen.insert(n.0.clone()) {
                    iris.push(n.clone());
                }
            }
        }
    }
    if iris.is_empty() {
        return Err(format!(
            "--actions-file 无 ActionType 声明（须含 `?at a rena:ActionType` 语句）：{src}"
        ));
    }
    let registry = Arc::new(ActionRegistry::new());
    for iri in &iris {
        registry
            .register_action_type_from_quads(&quads, iri)
            .map_err(|e| format!("--actions-file ActionType 注册失败（{}）：{e}", iri.0))?;
    }
    Ok(ActionMount {
        registry,
        webhook_sink: None,
    })
}

/// IRI 本地名（最后一个 `#`/`/` 后段）——rena-action action_type.rs 私有
/// `local_name` 同逻辑（跨 crate 复制 8 行，口径注释互指）
fn local_name(iri: &str) -> &str {
    match iri.rfind(['#', '/']) {
        Some(i) => &iri[i + 1..],
        None => iri,
    }
}

/// 短路径后缀解析（批 AP ADR-AP1：经 registry 枚举面——运行期注册者可解析）：
/// 唯一命中 → Some(IRI)；零命中 → None；歧义 → Err(候选集)（404 不静默择一，
/// ADR-AO1 行为保持）
fn resolve_by_local_name(
    mount: &ActionMount,
    local: &str,
) -> Result<Option<NamedNode>, Vec<String>> {
    let types = mount.registry.action_types();
    let hits: Vec<&NamedNode> = types
        .iter()
        .map(|t| &t.iri)
        .filter(|i| local_name(&i.0) == local)
        .collect();
    match hits.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some((*one).clone())),
        many => Err(many.iter().map(|n| n.0.clone()).collect()),
    }
}

/// Content-Type 头提取（缺失按空串——分派 415，不猜默认格式；gsp.rs 同口径）
fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// 已认证身份 → 审计 submitted_by IRI（`urn:rena:user:{tenant}:{user}`——
/// v2 无用户注册表，IRI 化约定；ADR-AO1）。批 AP（ADR-AP3）：tools 调用
/// 端点审计 oag:agent 同口径复用
pub(crate) fn user_term(vu: &Option<axum::Extension<crate::auth::VerifiedUser>>) -> Option<Term> {
    vu.as_ref().map(|e| {
        Term::NamedNode(NamedNode::new(format!(
            "urn:rena:user:{}:{}",
            e.tenant, e.user
        )))
    })
}

/// GET /dataset/{ds}/action——列出已挂载 ActionType（IRI + version，**IRI
/// 字典序**——批 AP ADR-AP1：经 registry 枚举面，运行期注册者可见）。
pub async fn action_list<D>(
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
    let _ = dataset; // dataset 存在性判定先行（与 GSP 错误优先级同序）
    let Some(mount) = &st.action else {
        return Err((
            StatusCode::NOT_FOUND,
            "action 面未装配（--actions-file）".into(),
        ));
    };
    let types: Vec<Value> = mount
        .registry
        .action_types()
        .iter()
        .map(|c| json!({ "iri": c.iri.0, "version": c.version }))
        .collect();
    Ok(Json(json!({ "actionTypes": types })).into_response())
}

/// POST /dataset/{ds}/action/{local}——短路径提交（IRI 本地名唯一解析）。
/// 批 CE：`?version=` 函数版本钉版（回拉④）
pub async fn action_submit_local<D>(
    Path((ds, local)): Path<(String, String)>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let version = query_param_u64(raw.as_deref().unwrap_or(""), "version")?;
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let Some(mount) = &st.action else {
            return Err((
                StatusCode::NOT_FOUND,
                "action 面未装配（--actions-file）".into(),
            ));
        };
        let iri = match resolve_by_local_name(mount, &local) {
            Ok(Some(iri)) => iri,
            Ok(None) => {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("未知 Action type 本地名：{local}（GET /dataset/{ds}/action 列出已挂载类型）"),
                ))
            }
            Err(candidates) => {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!(
                        "本地名歧义（{candidates:?}）——请用全 IRI 形态：POST /dataset/{ds}/action?actionType={{全 IRI}}"
                    ),
                ))
            }
        };
        let (resp, _) =
            action_submit_impl_opts(&st, &ds, &dataset, mount, &iri, &vu, &body, version)?;
        Ok(resp)
    })
    .await
}

/// POST /dataset/{ds}/action?actionType={全 IRI}——全 IRI 形态提交（歧义回退面）
pub async fn action_submit_full<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw = raw.unwrap_or_default();
    let Some(iri_s) = query_param_action_type(&raw) else {
        return Err((
            StatusCode::BAD_REQUEST,
            "缺 actionType 查询参数（全 IRI 形态）".into(),
        ));
    };
    // 批 CE（P3 #11 回拉④）：?version= 函数版本钉版
    let version = query_param_u64(&raw, "version")?;
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let Some(mount) = &st.action else {
            return Err((
                StatusCode::NOT_FOUND,
                "action 面未装配（--actions-file）".into(),
            ));
        };
        let iri = NamedNode::new(iri_s);
        if mount.registry.action_type(&iri.0).is_none() {
            return Err((
                StatusCode::NOT_FOUND,
                format!("未注册的 Action type: {}", iri.0),
            ));
        }
        let (resp, _) =
            action_submit_impl_opts(&st, &ds, &dataset, mount, &iri, &vu, &body, version)?;
        Ok(resp)
    })
    .await
}

/// action 提交结果概要（批 AP ADR-AP2：OAG tools 调用端点 ActionTool 分派
/// 的审计/呈现消费——exec_id + 终态）
pub(crate) struct ActionOutcome {
    /// 终态（"Committed"|"NoOp"——ExecStatus 映射，穷尽 match）
    pub status: &'static str,
    /// 执行 IRI（ActionReceipt.exec_id——审计 receipt 摘要）
    pub exec_id: Option<String>,
}

/// 提交主体（dataset/mount/IRI 已解析）：body JSON → Params → 七阶段管线 →
/// ActionReceipt JSON / ActionError 状态码映射。
///
/// 批 AP（ADR-AP2）：升 pub(crate) + 返回 (Response, ActionOutcome)——OAG
/// tools 调用端点 ActionTool 分派复用本管线（同 handler 逻辑抽公共函数，
/// 任务书口径）；action 端点两形态调用方丢弃 Outcome。
/// 批 CE：委托 `action_submit_impl_opts`（version = None 不钉版——签名
/// 保持，oag_tools_http 调用面零改动）
pub(crate) fn action_submit_impl<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &Arc<D>,
    mount: &ActionMount,
    iri: &NamedNode,
    vu: &Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: &[u8],
) -> Result<(Response, ActionOutcome), (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    action_submit_impl_opts(st, ds_name, dataset, mount, iri, vu, body, None)
}

/// 批 CE（P3 #11 回拉④）：钉版提交主体（`function_version` = HTTP `?version=`
/// 面；None = 最新版/定义面钉版回退，rena-action submit_with_options 单源）
#[allow(clippy::too_many_arguments)]
pub(crate) fn action_submit_impl_opts<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &Arc<D>,
    mount: &ActionMount,
    iri: &NamedNode,
    vu: &Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: &[u8],
    function_version: Option<u64>,
) -> Result<(Response, ActionOutcome), (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let params = parse_params_body(body)?;
    let cx = ActionContext {
        // tenant = 数据所在租户（ADR-AO1：任务书「default」口径在 TenantId=u32
        // 现实下的落地——审计 rena:tenant 与数据租户一致）
        tenant: dataset.tenant(),
        submitted_by: user_term(vu),
    };
    match exec_one_submission(
        st,
        ds_name,
        dataset,
        mount,
        iri,
        &params,
        &cx,
        function_version,
    ) {
        Ok(receipt) => {
            let status = match receipt.status {
                ExecStatus::Committed => "Committed",
                ExecStatus::NoOp => "NoOp",
                // 单提交路径 Failed/NotAttempted 结构性不可达（失败经 Err）——
                // 防御臂（批量面标记词同源）
                ExecStatus::Failed => "Failed",
                ExecStatus::NotAttempted => "NotAttempted",
            };
            let exec_id = receipt.exec_id.0.clone();
            Ok((
                Json(json!({
                    "exec_id": receipt.exec_id.0,
                    "status": status,
                    "edits_applied": receipt.edits_applied,
                }))
                .into_response(),
                ActionOutcome {
                    status,
                    exec_id: Some(exec_id),
                },
            ))
        }
        Err(e) => Ok((
            action_error_response(e),
            ActionOutcome {
                status: "error",
                exec_id: None,
            },
        )),
    }
}

/// 批 CE：推理派生态暂存槽（prepare→commit→publish 两阶段的跨 hook 通道——
/// 原 action_submit_impl 内联形态的提取单源，submit/revert/batch 三面共用）
type PreparedSlot = Arc<std::sync::Mutex<Option<crate::reasoning_http::PreparedReasoningState>>>;

/// 批 CE：执行器装配单源——推理写门 Arc + 写后 hook（prepare 两阶段）+
/// webhook sink 注入。返回 (executor, prepared_slot, reasoning_lock)；
/// **调用方持锁纪律**：reasoning_lock 须在业务段全程持 guard（批 CC 锁序：
/// reasoner_write_lock → 存储写门），每次提交成功后经
/// `publish_prepared` 发布
fn wire_executor<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &Arc<D>,
    mount: &ActionMount,
) -> Result<ExecutorAssembly, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let reasoning_lock = if st.reasoner.is_some() {
        Some(
            st.reasoner_write_lock(ds_name)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?,
        )
    } else {
        None
    };
    let prepared_state: PreparedSlot = Arc::new(std::sync::Mutex::new(None));
    let mut executor = ActionExecutor::new(Arc::clone(&mount.registry));
    if st.reasoner.is_some() {
        let st2 = st.clone();
        let ds2 = ds_name.to_string();
        let dataset2 = Arc::clone(dataset);
        let prepared2 = Arc::clone(&prepared_state);
        executor = executor.with_post_write_hook(Arc::new(
            move |tx: &mut dyn rena_storage::WriteTx,
                  del: &[rena_rdf::term::Quad],
                  ins: &[rena_rdf::term::Quad]|
                  -> Result<(), rena_action::error::ActionError> {
                let prepared = crate::reasoning_http::prepare_reasoning_write(
                    &st2,
                    &ds2,
                    dataset2.as_ref(),
                    tx,
                    del,
                    ins,
                )
                .map_err(rena_action::error::ActionError::Storage)?;
                *prepared2.lock().map_err(|_| {
                    rena_action::error::ActionError::Storage(
                        "prepared reasoning state lock poisoned".to_string(),
                    )
                })? = prepared;
                Ok(())
            },
        ));
    }
    // 批 CE（P3 #11 回拉①）：webhook sink 注入（Arc 共享 → Box 适配——
    // rena-action 任务书签名为 Box<dyn SideEffectSink>）
    if let Some(sink) = &mount.webhook_sink {
        executor = executor.with_side_effect_sink(Box::new(ArcSink(Arc::clone(sink))));
    }
    Ok((executor, prepared_state, reasoning_lock))
}

/// executor 装配产物（批 CE clippy type_complexity 修复——执行器 +
/// prepared 槽 + 推理门三元组）
type ExecutorAssembly = (
    ActionExecutor,
    PreparedSlot,
    Option<Arc<std::sync::Mutex<()>>>,
);

/// 批 CE：prepared 槽发布（commit 成功后——take + commit_reasoning_state +
/// 写 touch 统计世代失效，批 BB ADR-BB2 口径）
fn publish_prepared<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &Arc<D>,
    slot: &PreparedSlot,
) -> Result<(), ActionError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let prepared = slot
        .lock()
        .map_err(|_| ActionError::Storage("prepared reasoning state lock poisoned".to_string()))?
        .take();
    crate::reasoning_http::commit_reasoning_state(st, ds_name, dataset.as_ref(), prepared)
        .map_err(ActionError::Storage)?;
    st.touch_data_version();
    Ok(())
}

/// 批 CE：单条提交执行（submit/batch 共用——七阶段 + 推理两阶段 + webhook +
/// 指标）。失败 = ActionError 原样上抛（调用方决定状态码映射/批量 Failed
/// 回执包装）
#[allow(clippy::too_many_arguments)]
fn exec_one_submission<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &Arc<D>,
    mount: &ActionMount,
    iri: &NamedNode,
    params: &rena_action::Params,
    cx: &ActionContext,
    function_version: Option<u64>,
) -> Result<ActionReceipt, ActionError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let (executor, prepared_state, reasoning_lock) =
        wire_executor(st, ds_name, dataset, mount).map_err(|(_, msg)| ActionError::Storage(msg))?;
    let _reasoning_guard = reasoning_lock
        .as_ref()
        .map(|lock| {
            lock.lock()
                .map_err(|_| ActionError::Storage("reasoner write lock poisoned".to_string()))
        })
        .transpose()?;
    let receipt =
        executor.submit_with_options(dataset.as_ref(), iri, params, cx, function_version)?;
    publish_prepared(st, ds_name, dataset, &prepared_state)?;
    // 批 CE（P3 #11 回拉④监控面）：函数调用 Prometheus 计数
    // `rena_action_function_calls_total{function,version}`（指标注册点留
    // fuseki 侧——rena-action 零 metrics 依赖保持；进程级单例 recorder 经
    // /$/metrics 渲染，observability 既有面）
    if let Some((firi, fver)) = &receipt.function_version {
        metrics::counter!(
            "rena_action_function_calls_total",
            "function" => firi.clone(),
            "version" => fver.to_string()
        )
        .increment(1);
    }
    Ok(receipt)
}

/// raw query 取 u64 参数（批 CE：?version= 钉版面；非正整数 → 400）
fn query_param_u64(raw: &str, key: &str) -> Result<Option<u64>, (StatusCode, String)> {
    let mut found = None;
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if pct_decode_query(k) == key {
            let s = pct_decode_query(v);
            let n = s.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("?{key}= 必须正整数（收到 {s:?}）"),
                )
            })?;
            found = Some(n);
        }
    }
    Ok(found)
}

/// raw query 取字符串参数（批 CE：revert ?exec= 面；同名 last-wins 同 GSP
/// 登记口径）
fn query_param_str(raw: &str, key: &str) -> Option<String> {
    let mut found = None;
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if pct_decode_query(k) == key {
            found = Some(pct_decode_query(v));
        }
    }
    found
}

// ---------------------------------------------------------------------------
// 批 CE（P3 #11 回拉③）：revert / batch 端点 handler（路由挂载归收口——
// routes.rs 加 `/dataset/{ds}/action/revert` POST + `/dataset/{ds}/action/batch`
// POST 两条；静态段优先于 /action/{local} 通配，matchit 语义保证）
// ---------------------------------------------------------------------------

/// POST /dataset/{ds}/action/revert?exec={执行 IRI}——撤销一次已提交 Action
/// （Admin 档，auth classify 钉版）。
///
/// 语义 = rena-action `ActionExecutor::submit_revert`：审计自足逆编辑集 +
/// 链一致性校验（after 仍在 ∧ before 仍缺，否则 **409 + 冲突清单 JSON**）+
/// 版本验证持门管线（并发规范 §5 等价模式）+ revert 自身入审计
/// （rena:RevertAction + rena:reverts 链 + submittedBy 继承请求身份）。
/// 响应：`{reverted: true, execId, newExecId, status, edits_applied}`。
pub async fn action_revert<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw = raw.unwrap_or_default();
    let Some(exec_s) = query_param_str(&raw, "exec") else {
        return Err((
            StatusCode::BAD_REQUEST,
            "缺 exec 查询参数（?exec={执行 IRI}）".into(),
        ));
    };
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let Some(mount) = &st.action else {
            return Err((
                StatusCode::NOT_FOUND,
                "action 面未装配（--actions-file）".into(),
            ));
        };
        let exec_iri = NamedNode::new(exec_s.clone());
        let cx = ActionContext {
            tenant: dataset.tenant(),
            submitted_by: user_term(&vu),
        };
        let (executor, prepared_state, reasoning_lock) = wire_executor(&st, &ds, &dataset, mount)?;
        let _reasoning_guard = reasoning_lock
            .as_ref()
            .map(|lock| {
                lock.lock().map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "reasoner write lock poisoned".to_string(),
                    )
                })
            })
            .transpose()?;
        match executor.submit_revert(dataset.as_ref(), &exec_iri, &cx) {
            Ok(receipt) => {
                publish_prepared(&st, &ds, &dataset, &prepared_state)
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let status = match receipt.status {
                    ExecStatus::Committed => "Committed",
                    _ => "NoOp",
                };
                Ok(Json(json!({
                    "reverted": true,
                    "execId": exec_iri.0,
                    "newExecId": receipt.exec_id.0,
                    "status": status,
                    "edits_applied": receipt.edits_applied,
                }))
                .into_response())
            }
            // 409 冲突清单等结构化 body 须保留——走完整 Response 通道
            // （Err 通道 (StatusCode, String) 会丢 JSON 冲突清单）
            Err(e) => Ok(action_error_response(e)),
        }
    })
    .await
}

/// POST /dataset/{ds}/action/batch?failFast={true|false}——批量提交（Write
/// 档）。body = JSON 数组：
/// `[{"actionType": "<全 IRI 或本地名>", "params": {...}, "version": N?}, ...]`
///
/// 语义 = rena-action `submit_batch` 同口径：**逐 action 独立单事务**
/// （原子性粒度 = 单 action，已提交不回滚）；failFast=true 首错即停（后续
/// 回执标 NotAttempted）；回执数组与提交数组等长同序。actionType 解析：
/// 全 IRI 精确命中优先，否则本地名唯一解析（歧义/未知 → 该项 Failed 回执
/// 不阻塞其他项）。
pub async fn action_batch<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    vu: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw = raw.unwrap_or_default();
    let fail_fast = query_param_str(&raw, "failFast")
        .map(|v| v == "true" || v == "1")
        .unwrap_or(false);
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let Some(mount) = &st.action else {
            return Err((
                StatusCode::NOT_FOUND,
                "action 面未装配（--actions-file）".into(),
            ));
        };
        let items = parse_batch_body(&body)?;
        let cx = ActionContext {
            tenant: dataset.tenant(),
            submitted_by: user_term(&vu),
        };
        let mut receipts: Vec<Value> = Vec::with_capacity(items.len());
        let mut halted = false;
        for item in items {
            if halted {
                receipts.push(json!({
                    "status": "NotAttempted",
                    "edits_applied": 0,
                }));
                continue;
            }
            // actionType 解析（全 IRI 精确 → 本地名唯一；失败 = 该项 Failed
            // 回执——不执行不阻塞其他项）
            let resolved = if let Some(t) = mount.registry.action_type(&item.action_type) {
                Some(t.iri.clone())
            } else {
                match resolve_by_local_name(mount, &item.action_type) {
                    Ok(Some(iri)) => Some(iri),
                    _ => None,
                }
            };
            let Some(iri) = resolved else {
                receipts.push(json!({
                    "status": "Failed",
                    "edits_applied": 0,
                    "error": format!("未知/歧义 Action type: {}", item.action_type),
                }));
                if fail_fast {
                    halted = true;
                }
                continue;
            };
            match exec_one_submission(
                &st,
                &ds,
                &dataset,
                mount,
                &iri,
                &item.params,
                &cx,
                item.version,
            ) {
                Ok(r) => {
                    let status = match r.status {
                        ExecStatus::Committed => "Committed",
                        _ => "NoOp",
                    };
                    receipts.push(json!({
                        "exec_id": r.exec_id.0,
                        "status": status,
                        "edits_applied": r.edits_applied,
                    }));
                }
                Err(e) => {
                    receipts.push(json!({
                        "status": "Failed",
                        "edits_applied": 0,
                        "error": e.to_string(),
                    }));
                    if fail_fast {
                        halted = true;
                    }
                }
            }
        }
        Ok(Json(json!({ "receipts": receipts })).into_response())
    })
    .await
}

/// 批 CE：batch body 单项（解析期形态——actionType 字符串待 handler 解析）
struct BatchItem {
    action_type: String,
    params: rena_action::Params,
    version: Option<u64>,
}

/// batch body JSON 数组解析（400 语义——结构性错误整请求拒，不部分执行）：
/// 顶层数组；每项 object 必含 `actionType` 字符串；`params` 同单提交契约
/// （json_value_to_term 单源）；`version` 可选正整数
fn parse_batch_body(body: &[u8]) -> Result<Vec<BatchItem>, (StatusCode, String)> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("body JSON 解析失败: {e}")))?;
    let arr = v.as_array().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "batch body 顶层须为 JSON 数组".to_string(),
        )
    })?;
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let obj = item.as_object().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("batch 第 {i} 项须为 object（{{actionType, params?, version?}}）"),
            )
        })?;
        let action_type = obj
            .get("actionType")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("batch 第 {i} 项缺 actionType 字符串"),
                )
            })?
            .to_string();
        // params 复用单提交契约（{\"params\": {...}} 包装后走单源映射）
        let params = parse_params_body(
            serde_json::to_string(
                &json!({ "params": obj.get("params").cloned().unwrap_or(Value::Null) }),
            )
            .map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("batch 第 {i} 项 params 序列化: {e}"),
                )
            })?
            .as_bytes(),
        )
        .map_err(|(code, msg)| (code, format!("batch 第 {i} 项: {msg}")))?;
        let version = match obj.get("version") {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => n
                .as_u64()
                .filter(|v| *v > 0)
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("batch 第 {i} 项 version 须正整数"),
                    )
                })
                .map(Some)?,
            Some(_) => {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("batch 第 {i} 项 version 须正整数"),
                ))
            }
        };
        out.push(BatchItem {
            action_type,
            params,
            version,
        });
    }
    Ok(out)
}

/// ActionError → HTTP 响应（深查 §6.2 / error.rs 模块注释映射约定，
/// ADR-AO1 钉版）：ParamValidation → 422 结构化（sh:ValidationReport 的
/// sparql-results+json 形态）；CriteriaFailed → 422 携 sh:message；
/// EditSetTooLarge → 413；定义/解析类 → 400；UnknownActionType → 404；
/// Storage/Sparql → 500。
/// 批 CE（P3 #11 回拉③④）：AuditEntryNotFound → 404；RevertConflict →
/// **409 + 冲突清单 JSON**（逐条 quad 结构化）；FunctionVersionConflict →
/// 409（`functionVersionConflict` + latest 报告，任务书钉版字段名）
fn action_error_response(e: ActionError) -> Response {
    let (code, body): (StatusCode, Value) = match &e {
        ActionError::ParamValidation { report } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "param_validation", "report": report.to_sparql_json() }),
        ),
        ActionError::CriteriaFailed { message } => (
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "criteria_failed", "message": message }),
        ),
        ActionError::EditSetTooLarge { .. } => (
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "error": "edit_set_too_large", "message": e.to_string() }),
        ),
        ActionError::UnknownActionType(iri) => (
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown_action_type", "message": iri }),
        ),
        ActionError::UnknownFunction(iri) => (
            StatusCode::NOT_FOUND,
            json!({ "error": "unknown_function", "message": iri }),
        ),
        ActionError::AuditEntryNotFound(id) => (
            StatusCode::NOT_FOUND,
            json!({ "error": "audit_entry_not_found", "message": id }),
        ),
        ActionError::RevertConflict { conflicts } => (
            StatusCode::CONFLICT,
            json!({
                "error": "revert_conflict",
                "message": e.to_string(),
                "conflicts": conflicts.iter().map(quad_json).collect::<Vec<_>>(),
            }),
        ),
        ActionError::FunctionVersionConflict {
            function,
            requested,
            latest,
        } => (
            StatusCode::CONFLICT,
            json!({
                "error": "functionVersionConflict",
                "function": function,
                "requested": requested,
                "latest": latest,
            }),
        ),
        ActionError::InvalidDefinition(_)
        | ActionError::Unsupported(_)
        | ActionError::UnknownParam(_)
        | ActionError::TemplateUnbound { .. }
        | ActionError::IllegalEdit(_) => (
            StatusCode::BAD_REQUEST,
            json!({ "error": "bad_request", "message": e.to_string() }),
        ),
        ActionError::Storage(_) | ActionError::Sparql(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({ "error": "internal", "message": e.to_string() }),
        ),
    };
    (code, Json(body)).into_response()
}

/// 批 CE：Term → JSON（revert 冲突清单结构化呈现——无 Display 依赖，
/// 手工分形态）
fn term_json(t: &Term) -> Value {
    match t {
        Term::NamedNode(n) => json!({ "type": "iri", "value": n.0 }),
        Term::BlankNode(b) => json!({ "type": "bnode", "value": b }),
        Term::Literal(l) => json!({
            "type": "literal",
            "value": l.lexical,
            "datatype": l.datatype.as_ref().map(|d| d.0.as_str()),
            "lang": l.lang,
        }),
        Term::Triple(tt) => json!({
            "type": "triple",
            "s": term_json(tt.s()),
            "p": tt.p.0,
            "o": term_json(tt.o()),
        }),
    }
}

/// 批 CE：Quad → JSON（冲突清单条目——g/s/p/o 四面）
fn quad_json(q: &Quad) -> Value {
    json!({
        "g": q.g.as_ref().map(|g| g.0.as_str()),
        "s": term_json(&q.s),
        "p": q.p.0,
        "o": term_json(&q.o),
    })
}

// ---------------------------------------------------------------------------
// 批 CE（P3 #11 回拉①）：webhook 出站面——HttpSideEffectSink
// （ADR-CE2：rena-action 零网络保持；出站 HTTP 落本装配层，reqwest
// blocking + std 线程垫片 = 批 AR provider_http 先例）
// ---------------------------------------------------------------------------

/// webhook host 白名单（SSRF 守卫——任务书钉版：**缺省 loopback-only**；
/// 配置注入点 `--action-webhook-allowed-hosts` 归收口挂线）。
///
/// 匹配语义：URL authority 的 host 段**精确**匹配（大小写不敏感；端口/
/// userinfo 剥离；IPv6 `[::1]` 括号形态归一）——不做后缀/通配匹配
/// （fail-closed：白名单外 = 拒）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookAllowedHosts {
    hosts: Vec<String>,
}

impl WebhookAllowedHosts {
    /// 缺省 = loopback-only（127.0.0.1 / localhost / ::1）
    pub fn loopback_only() -> Self {
        Self {
            hosts: vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "::1".to_string(),
            ],
        }
    }

    /// 显式主机集（收口 CLI 注入面；空集 = 全拒）
    pub fn from_hosts(hosts: Vec<String>) -> Self {
        Self {
            hosts: hosts.into_iter().map(|h| h.to_ascii_lowercase()).collect(),
        }
    }

    /// URL host 白名单判定（scheme 缺失/无 authority/空 host → 拒）
    pub fn allows(&self, url: &str) -> bool {
        let Some((_, rest)) = url.split_once("://") else {
            return false;
        };
        let authority = rest.split('/').next().unwrap_or("");
        // userinfo 剥离（user:pass@host——取最后一个 @ 后段）
        let host_port = authority.rsplit('@').next().unwrap_or("");
        let host = if let Some(stripped) = host_port.strip_prefix('[') {
            // IPv6 括号形态：[::1]:8080
            stripped.split(']').next().unwrap_or("")
        } else {
            host_port.split(':').next().unwrap_or("")
        };
        if host.is_empty() {
            return false;
        }
        let host = host.to_ascii_lowercase();
        self.hosts.contains(&host)
    }
}

impl Default for WebhookAllowedHosts {
    fn default() -> Self {
        Self::loopback_only()
    }
}

/// HTTP webhook 投递实现（任务书钉版：reqwest blocking + std 线程垫片 +
/// **超时 5s + 1 次重试** + host 白名单 fail-closed）。
///
/// 成功判据 = 对端 2xx；其余（网络错/超时/非 2xx/白名单拒）一律 Err——
/// 调用方（rena-action executor）记审计 `rena:webhookStatus`，不回滚事务。
/// payload = ActionReceipt 的最小 JSON 投影（execId/status/editsApplied——
/// 无参数/编辑集载荷外发面，最小信息面纪律）。
/// client 为 per-call 构造（垫片线程内——webhook 低频面，连接池复用收益
/// 不抵跨线程 'static 借用复杂度；批 AR 的 OnceLock 惰性共享形态在长驻
/// provider 场景保留，此处裁简）
/// Arc 共享 sink → Box<dyn> 适配（主会话收口补齐——CE-A4 残留引用；
/// `with_side_effect_sink` 签名 Box<dyn SideEffectSink>，注册表持 Arc）
struct ArcSink(Arc<dyn SideEffectSink>);

impl SideEffectSink for ArcSink {
    fn deliver(&self, url: &str, payload: &ActionReceipt) -> Result<(), SideEffectError> {
        self.0.deliver(url, payload)
    }
}

pub struct HttpSideEffectSink {
    allowed: WebhookAllowedHosts,
    timeout: Duration,
    /// 重试次数（任务书 = 1；构造面可调，测试面 0 加速失败路径）
    retries: u32,
}

impl HttpSideEffectSink {
    pub fn new(allowed: WebhookAllowedHosts) -> Self {
        Self {
            allowed,
            timeout: Duration::from_secs(5),
            retries: 1,
        }
    }

    /// 测试面：重试次数/超时覆盖（默认 1 次 / 5s）
    pub fn with_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

/// reqwest blocking 垫片（批 AR provider_http run_blocking 同模式——
/// blocking client 在 tokio 上下文线程构造/调用均 panic，独立 std 线程
/// 执行消调用方上下文耦合；垫片线程 panic → Err 不跨线程传播）
fn run_blocking_sink<T, F>(f: F) -> Result<T, SideEffectError>
where
    F: FnOnce() -> Result<T, SideEffectError> + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name("rena-webhook".to_string())
        .spawn(f)
        .map_err(|e| SideEffectError(format!("webhook 工作线程启动失败：{e}")))?
        .join()
        .unwrap_or_else(|_| Err(SideEffectError("webhook 工作线程 panic".to_string())))
}

impl SideEffectSink for HttpSideEffectSink {
    fn deliver(&self, url: &str, payload: &ActionReceipt) -> Result<(), SideEffectError> {
        if !self.allowed.allows(url) {
            return Err(SideEffectError(format!(
                "webhook host 不在白名单（SSRF 守卫 fail-closed）: {url}"
            )));
        }
        let body = json!({
            "execId": payload.exec_id.0,
            "status": match payload.status {
                ExecStatus::Committed => "Committed",
                ExecStatus::NoOp => "NoOp",
                ExecStatus::Failed => "Failed",
                ExecStatus::NotAttempted => "NotAttempted",
            },
            "editsApplied": payload.edits_applied,
        });
        let url_owned = url.to_string();
        let retries = self.retries;
        let timeout = self.timeout;
        run_blocking_sink(move || {
            let client = reqwest::blocking::Client::builder()
                // egress 显式性裁决（批 AR ADR-AR1 同口径）：不消费系统代理
                // 环境变量——SSRF 流量路径可预期 + Windows 系统代理劫持
                // 127.0.0.1 环境坑结构性免疫
                .no_proxy()
                .timeout(timeout)
                .connect_timeout(timeout)
                .build()
                .map_err(|e| SideEffectError(format!("HTTP client 构造失败：{e}")))?;
            let mut last_err: Option<String> = None;
            for _attempt in 0..=retries {
                match client.post(&url_owned).json(&body).send() {
                    Ok(resp) if resp.status().is_success() => return Ok(()),
                    Ok(resp) => {
                        last_err = Some(format!("对端非 2xx: {}", resp.status()));
                    }
                    Err(e) => {
                        last_err = Some(e.to_string());
                    }
                }
            }
            Err(SideEffectError(
                last_err.unwrap_or_else(|| "未知投递失败".to_string()),
            ))
        })
    }
}

/// body JSON → Params（ADR-AO1 契约）：顶层 object，`params` 键可缺省（空参数
/// Action 合法——深查 §6.1）；params 须 object；值→Term 映射失败 → 400
///（JSON 解析错误同 400——解析类）。批 AP（ADR-AP2）：pub(crate)——OAG
/// tools 调用端点复用同一 body 契约与 JSON→Term 映射（同源防漂移）
pub(crate) fn parse_params_body(body: &[u8]) -> Result<rena_action::Params, (StatusCode, String)> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("body JSON 解析失败: {e}")))?;
    let obj = v.as_object().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "body 顶层须为 JSON object（{\"params\": {...}}）".to_string(),
        )
    })?;
    let params_val = match obj.get("params") {
        None | Some(Value::Null) => &Value::Object(serde_json::Map::new()),
        Some(p) => p,
    };
    let params_obj = params_val.as_object().ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            "params 须为 JSON object（参数名 → 值）".to_string(),
        )
    })?;
    let mut params = rena_action::Params::new();
    for (name, val) in params_obj {
        let term = json_value_to_term(val).map_err(|msg| {
            (
                StatusCode::BAD_REQUEST,
                format!("参数 {name} 值形态不支持: {msg}"),
            )
        })?;
        params.insert(name.clone(), term);
    }
    Ok(params)
}

/// JSON 值 → Term（ADR-AO1 钉版）：整数 → xsd:integer / 浮点 → xsd:double /
/// 布尔 → xsd:boolean / 字符串 → 简单字面量（RDF 1.1 语义即 xsd:string，
/// rena-shacl datatype_matches 同判兼容）/ `{"@id": "iri"}` 单键对象 → IRI；
/// 其余 → Err
fn json_value_to_term(v: &Value) -> Result<Term, String> {
    fn typed(lexical: String, dt: &str) -> Term {
        Term::Literal(Literal {
            lexical,
            datatype: Some(NamedNode::new(dt)),
            lang: None,
            dir: None,
        })
    }
    match v {
        Value::Bool(b) => Ok(typed(
            b.to_string(),
            "http://www.w3.org/2001/XMLSchema#boolean",
        )),
        Value::Number(n) => {
            if n.is_i64() || n.is_u64() {
                Ok(typed(
                    n.to_string(),
                    "http://www.w3.org/2001/XMLSchema#integer",
                ))
            } else {
                Ok(typed(
                    n.to_string(),
                    "http://www.w3.org/2001/XMLSchema#double",
                ))
            }
        }
        Value::String(s) => Ok(Term::Literal(Literal {
            lexical: s.clone(),
            // 简单字面量：RDF 1.1 语义即 xsd:string（datatype_matches 同判）
            datatype: None,
            lang: None,
            dir: None,
        })),
        Value::Object(map) => match (map.len(), map.get("@id")) {
            (1, Some(Value::String(iri))) => Ok(Term::NamedNode(NamedNode::new(iri.clone()))),
            _ => Err("仅支持 {\"@id\": \"IRI\"} 单键对象（IRI 参数形态）".into()),
        },
        Value::Null => Err("null 不支持（参数缺省 = 不传该参数）".into()),
        Value::Array(_) => Err("数组不支持（v2 参数标量面）".into()),
    }
}

/// raw query 取 actionType 参数（RFC 3986 解码——同 GSP ?graph= 口径，
/// routes.rs pct_decode_query 单源；同名 last-wins 同 GSP 登记口径）
fn query_param_action_type(raw: &str) -> Option<String> {
    let mut found = None;
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if pct_decode_query(k) == "actionType" {
            found = Some(pct_decode_query(v));
        }
    }
    found
}

// ---------------------------------------------------------------------------
// ADR-AO3：bulk-insert 端点
// ---------------------------------------------------------------------------

/// bulk-insert 图目标（gsp.rs GspTarget 同构——该类型 crate 内私有，独立枚举）
enum BulkTarget {
    Default,
    Named(NamedNode),
}

/// bulk-insert 图目标解析：`?graph={绝对 IRI}` → Named / `?default` → Default /
/// **缺省 → Default**（GSP 口径差异：GSP 须显式二选一，bulk-insert 缺省默认图
/// ——批量写主形态，ADR-AO3）；`?graph=` 与 `?default` 同现 → 400；graph 非绝对
/// IRI → 400（gsp.rs is_absolute_iri 复用）；`?annotations=` 显式拒绝（v2 不做，
/// 不静默忽略——ADR-AO3 范围铁律）
fn parse_bulk_target(raw: Option<&str>) -> Result<BulkTarget, (StatusCode, String)> {
    let mut graph: Option<String> = None;
    let mut default = false;
    for pair in raw.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        match pct_decode_query(k).as_str() {
            "graph" => graph = Some(pct_decode_query(v)),
            "default" => default = true,
            "annotations" => {
                // v2 不做（ADR-AO3 范围铁律）——出现即显式拒绝，不静默忽略
                return Err((
                    StatusCode::BAD_REQUEST,
                    "?annotations= 多候选注解面 v2 不做（深查 §4.2 annotations 归自演化轮 v3）"
                        .into(),
                ));
            }
            _ => {} // 未知参数忽略（GSP 同口径）
        }
    }
    match (graph, default) {
        (Some(_), true) => Err((
            StatusCode::BAD_REQUEST,
            "?graph= 与 ?default 不可同现".into(),
        )),
        (Some(g), false) => {
            if gsp::is_absolute_iri(&g) {
                Ok(BulkTarget::Named(NamedNode::new(g)))
            } else {
                Err((StatusCode::BAD_REQUEST, format!("?graph= 非绝对 IRI: {g}")))
            }
        }
        (None, _) => Ok(BulkTarget::Default),
    }
}

/// POST /dataset/{ds}/oag/bulk-insert——批量写入（ADR-AO3）：Content-Type 分派
/// 复用 GSP parser_for_content_type（star 解析器族）→ quads（图名目标覆盖）→
/// rena-oag `bulk_insert` 单事务单源。响应 `{applied}`（编辑集条数——已存在
/// 幂等 no-op 计入，集合语义）。
pub async fn oag_bulk_insert<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let target = parse_bulk_target(raw.as_deref())?;
        let parser = gsp::parser_for_content_type(content_type(&headers))?;
        // 解析全量收集（全量面 = Debt #5 同类 v1 口径；体内图名一律被目标参数
        // 覆盖——GSP §4.2 同口径）→ 解析失败 400 且零写入（事务尚未开启，
        // 结构性零残留）
        let g = match &target {
            BulkTarget::Default => None,
            BulkTarget::Named(nn) => Some(nn.clone()),
        };
        let mut quads: Vec<Quad> = Vec::new();
        for res in parser.parse(&body) {
            let mut q = res.map_err(|e| (StatusCode::BAD_REQUEST, format!("RDF parse: {e}")))?;
            q.g = g.clone();
            quads.push(q);
        }
        // 批 AX（ADR-AX2）：推理启用时组合路径——EditSet 校验（oag 单源）→ tx 应用
        // → apply_reasoning_write 同事务物化 → commit；未启用走 oag 既有一体路径
        let applied = if st.reasoner.is_some() {
            let mut edit_set = rena_action::edit::EditSet::new();
            for q in quads {
                edit_set.push(
                    rena_action::edit::QuadEdit::Insert(q),
                    rena_action::edit::EditProvenance {
                        source: rena_action::edit::EditSource::Function(
                            rena_oag::bulk_insert::BULK_SOURCE.to_string(),
                        ),
                        params: Vec::new(),
                    },
                );
            }
            edit_set.validate().map_err(bulk_error_response)?;
            let reasoning_lock = st
                .reasoner_write_lock(&ds)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            let _reasoning_guard = reasoning_lock.lock().map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "reasoner write lock poisoned".to_string(),
                )
            })?;
            let mut tx = dataset
                .begin_write()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            let n = rena_oag::bulk_insert::bulk_insert_tx(tx.as_mut(), &edit_set)
                .map_err(bulk_error_response)?;
            let ins: Vec<rena_rdf::term::Quad> = edit_set
                .edits
                .iter()
                .filter_map(|e| match e {
                    rena_action::edit::QuadEdit::Insert(q) => Some(q.clone()),
                    _ => None,
                })
                .collect();
            let prepared = crate::reasoning_http::prepare_reasoning_write(
                &st,
                &ds,
                dataset.as_ref(),
                tx.as_mut(),
                &[],
                &ins,
            )
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            tx.commit()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            crate::reasoning_http::commit_reasoning_state(&st, &ds, dataset.as_ref(), prepared)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
            n
        } else {
            rena_oag::bulk_insert::bulk_insert(dataset.as_ref(), quads)
                .map_err(bulk_error_response)?
        };
        // 批 BB（ADR-BB2）：写 touch——统计缓存世代失效
        st.touch_data_version();
        Ok(Json(json!({ "applied": applied })).into_response())
    })
    .await
}

/// bulk_insert ActionError → HTTP 映射（ADR-AO3）：EditSetTooLarge → 413 /
/// IllegalEdit → 400 / Storage → 500；其余 ActionError 形态 bulk 路径结构性
/// 不可达（无 ActionType/无函数/无模板）——防御性 500
fn bulk_error_response(e: ActionError) -> (StatusCode, String) {
    match e {
        ActionError::EditSetTooLarge { .. } => (StatusCode::PAYLOAD_TOO_LARGE, e.to_string()),
        ActionError::IllegalEdit(_) => (StatusCode::BAD_REQUEST, e.to_string()),
        ActionError::Storage(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg),
        other => (StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}
