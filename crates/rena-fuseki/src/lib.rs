//! rena-fuseki — HTTP 协议层（P0：SPARQL query 端点 + 健康/服务信息；
//! 批 H T1：AppState 泛型化 ADR-H1，支持 DiskDataset 经 HTTP；
//! 批 H T3：/update 端点两形态 + LOAD 路径白名单 ADR-H3；
//! 批 H T4：GSP /data 四动词 + Content-Type 七格式分派 ADR-H4；
//! 批 H T6：可观测性——tracing 请求 span + traceId 500 + /$/metrics ADR-H6/H7）
//!
//! 模块树（功能详细设计 §3.6 / §2.2.6 子集）：routes（端点→handler）+ state（共享状态）
//! + update_http（/update 端点 + LOAD 白名单预检）+ gsp（GSP /data 四动词）
//! + observability（traceId 中间件 + metrics 进程级单例 + /$/metrics handler）。
//!   协议层响应为 W3C 原生格式，不套 ApiResponse（红线 6）；错误经 HTTP 状态码 + 协议错误体。

pub mod async_jobs;
pub mod auth;
pub(crate) mod aux_cache;
pub(crate) mod bnode_sanitize;
pub use aux_cache::{
    AuxCacheBudgetStats, DEFAULT_AUX_CACHE_MAX_BYTES, DEFAULT_AUX_CACHE_MAX_ENTRIES_PER_TABLE,
};
pub(crate) mod dataset_export;
pub mod service_desc;
pub(crate) mod ui_context;
pub mod ui_security;
// 批 BW（ADR-BW6）：Agent-KG 协同端点族（会话生命周期 + 记忆四原语 +
// draft→promote 两段写）——消费方仅 routes.rs 路由注册，同 crate 内可见
//（ec_http/reasoning_http 同口径）；业务单源在 rena-oag memory.rs
pub(crate) mod agent_http;
// 批 BX（ADR-BX2）：WebSocket streaming 端点（单跳邻域低延迟路径——
// 二进制帧协议 + neighborhood_bfs 单源；axum "ws" feature 消费方）
pub(crate) mod ws_http;
// 批 BS（ADR-BS3）：Event Calculus HTTP 装配——EcFnResolver（三函数
// CustomFnResolver 注入）+ GET /dataset/{ds}/ec/intervals 端点（消费面 =
// routes.rs 路由注册 + build_exec_config 注入，同 crate 内可见同口径）
pub(crate) mod ec_http;
// 批 AO（ADR-AO1/AO3）：action HTTP 挂载（ActionMount 装载 + action 端点）+
// OAG bulk-insert 端点——rena-action/rena-oag 消费面（端点挂载 = 装配层职责，
// 深查 01 §7 论证 3 明示「rena-fuseki 挂载 rena-action 的 handler」；核心
// 查询/存储路径零改动，None = 禁用零行为变化）
pub mod action_http;
/// 批 BU（ADR-BU6）：集群面端点——raft 消息注入 + /$/cluster/status
///（ClusterMessageSink trait 注入，fuseki 零 raft 依赖）
pub mod cluster_http;
// 批 AR（ADR-AR2/AR4）：neurosym HTTP 挂载（管理端点 + NeurosymRegistry →
// ScoreResolver 生产适配 + metrics 包装）——批 AQ「HTTP provider 批再升
// 正式依赖」兑现（fuseki src 依赖 rena-neurosym；None = 禁用零行为变化）
pub mod neurosym_http;
// 批 AP（ADR-AP2/AP3）：OAG tools HTTP 挂载（发现/调用端点 + 审计 calls 档
// 写入）——rena-oag tools/audit 消费面（深查 03 §4.6/§4.3；None = 禁用
// 零行为变化）
pub mod deprecation;
pub mod oag_guard;
pub mod oag_tools_http;
// 批 BX2（ADR-BX2-2/BX2-3）：MCP 端点 rmcp 官方 SDK 适配（RenaMcpServer
// 手写 ServerHandler + per-dataset StreamableHttpService 惰性表——批 BX
// 手搓 JSON-RPC 面 mcp_http.rs 作废删除；消费方仅 routes.rs 路由注册 +
// state.rs 服务表字段，同 crate 内可见〔agent_http 同口径〕）
pub(crate) mod mcp_rmcp;
pub mod observability;
pub(crate) mod protocol_dataset;
// 限流中间件挂层（批 AL ADR-AL1）：RateLimitPolicy trait + ip/user 双层
// 中间件——trait 公开（实现侧在 rena-server，与 AuthPolicy/AclPolicy 同构）
pub mod rate_limit;
pub mod rls_guard;
// 批 AV（ADR-AV1/AV2）：OWL RL/RDFS 生产装配——update 写路径物化 hook 接线
// （请求作用域临时 session + DerivedState 侧表）+ explain 端点；消费方仅
// update_http.rs/routes.rs，同 crate 内可见（同口径）
pub(crate) mod reasoning_http;
// 批 BY（ADR-BY5）+ 批 CC：流摄入跨 crate 装配消费两阶段推理协议——
// transaction 内 prepare，commit 成功后 publish；旧一阶段符号保留迁移错误面。
pub use reasoning_http::{
    apply_reasoning_write, commit_reasoning_state, prepare_reasoning_write, PreparedReasoningState,
};
pub mod routes;
pub(crate) mod stream_resp;

#[doc(hidden)]
pub fn stream_encode_available_permits() -> usize {
    stream_resp::stream_encode_available_permits()
}

#[doc(hidden)]
pub fn debug_acquire_all_stream_permits() -> Vec<tokio::sync::OwnedSemaphorePermit> {
    stream_resp::debug_acquire_all_stream_permits()
}

#[doc(hidden)]
pub type SrlColdLoadHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[doc(hidden)]
pub fn debug_set_srl_cold_load_hook(hook: Option<SrlColdLoadHook>) {
    srl_http::debug_set_srl_cold_load_hook(hook);
}
// 批 CE（P3 #4）：SERVICE 联邦生产执行器（HttpServiceExecutor + 白名单）
pub mod scenario_http;
pub mod service_http;
// 批 CE（P2 #9）：OWL QL 查询重写装配（--reasoning owl-ql 消费）
pub mod ql_http;
pub mod sparql_bridge;
// SRL 生产桥（批 S2 T6，ADR-S2-2）：SrlFnEvaluator 装配点——引擎物化面注入
pub mod srl_bridge;
// SRL 自定义规则集 HTTP 持久化与只读快照 ProofPath 评估端点（Issue #95）
pub(crate) mod srl_http;
pub mod state;
// 审查 M-2：消费方（routes 路由注册 / 本文件装配期 normalize_root）均同 crate，
// 收窄为 crate 内可见——对外装配面只暴露 build_router(_with_config)
pub(crate) mod update_http;
// GSP handler 消费方仅 routes.rs 路由注册，同 crate 内可见（与 update_http 同口径）
pub(crate) mod gsp;
// Accept 头协商（批 AF ADR-AF1）：SELECT/ASK 四出口 + RDF 六格式 + 406，
// 消费方仅 routes.rs，同 crate 内可见（同口径）
pub(crate) mod negotiate;
// /shacl handler 消费方仅 routes.rs 路由注册，同 crate 内可见（批 H T5，同口径）；
// 依赖边 fuseki→shacl 为详设 §3.6.1 既有声明的实现补齐（rena-shacl 零改动，纯协议层消费）
pub(crate) mod shacl_http;
// 批 BZ（ADR-BZ2/BZ3/BZ4）：多版本并发升级 HTTP 面——version 坐标+pins 钉扎三动词
// （+query?version 钉扎读注入 PinnedDataset）/ ontology 版本注册表 / migration 在线
// 迁移执行器（影子物化+净编辑集+单事务终写——execute_update 逐操作自管事务取证后
// 的 ADR-BZ4 修订形态，见 spec 与台账）；消费方仅 routes.rs/auth.rs，同 crate 内可见
pub(crate) mod migration_http;
pub(crate) mod ontology_http;
pub(crate) mod version_http;
// /ui 验收台静态服务（批 I T6，ADR-I2）：include_str!/include_bytes! 内嵌零 fs，
// 消费方仅 routes.rs 路由注册，同 crate 内可见（同口径）
pub(crate) mod ui_http;

use rena_storage::Dataset;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

/// crate 内装配接口（功能详细设计 §3.6.8）：rena serve 调用。
/// 批 H T1（ADR-H1）：泛型化 D: Dataset——MemoryDataset/DiskDataset 各自单态化
/// 共存于不同 Router 实例；`Send + Sync + 'static` 为 axum State 提取硬性要求。
/// 批 H T3（ADR-H3④）：委托 build_router_with_config 传空白名单——
/// 一切本地 LOAD 拒绝（安全默认），保持 T1 签名兼容（tests/http.rs 零改动）
pub use routes::admin_dataset_name_valid;
pub use update_http::normalize_root;

pub fn build_router<D>(datasets: HashMap<String, D>) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_with_config(datasets, Vec::new())
}

/// 带配置装配（批 H T3，ADR-H3④）：load_roots = /update LOAD 本地路径白名单根。
/// 根逐条 canonicalize（解析符号链接/Windows 大小写，与请求路径比较口径一致）；
/// **canonicalize 失败（不存在/不可读）的根在装配期被丢弃、不进入白名单
/// （批 H 终审 M-1 真 fail-closed）**——ghost 根下一切 LOAD 403，与
/// 「空白名单 = 全拒」安全默认同口径；启动期 fail-fast 报错退出由
/// rena serve 负责（库内不退出，库/二进制职责分离，ADR-H3②）
pub fn build_router_with_config<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 批 I T2：开关集置空委托（既有签名/行为不变，零破坏）
    build_router_with_options(datasets, load_roots, HashSet::new())
}

/// 带选项装配（批 I T2，ADR-I1）：union_default_graphs = unionDefaultGraph
/// 数据集开关集（按数据集名命中；AppState 为 SSOT，CLI 仅透传）。
/// 集内数据集的无 GRAPH BGP 在「默认图 ∪ 全部命名图」上匹配（去重）；
/// GRAPH 子句与写语义不受开关影响
pub fn build_router_with_options<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_with_auth_options(
        datasets,
        load_roots,
        union_default_graphs,
        None,
        false,
        None,
    )
}

/// 批 AC（ADR-AC1）：全参装配（auth + dataset 配额）——CLI 消费面。
/// 批 AI（ADR-AI2）：acl 缺省 None（零破坏；ACL 装配走
/// build_router_full_with_acl）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_full_with_acl(
        datasets,
        load_roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
        max_datasets,
        None,
    )
}

/// 批 AI（ADR-AI2）：全参装配 + ACL（auth 之内生效；acl = None 与
/// build_router_full 行为逐字一致）。ACL 生效前提 = auth 同时装配（无 auth
/// 时 VerifiedUser 扩展恒缺席 → ACL 层全 403 fail-closed；CLI 装配面以
/// fail-fast 预拦截该误配）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_acl<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_full_with_gates(
        datasets,
        load_roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
        max_datasets,
        acl,
        None,
    )
}

/// 批 AL（ADR-AL1）：三门全参装配（auth + ACL + 限流；rate_limit = None
/// 与 build_router_full_with_acl 行为逐字一致）。限流挂层：ip 层在 auth
/// 之外（401 前爆破面被限）、user 层在 auth 之内（认证用户按
/// 租户+用户计量）——层位裁决详 rate_limit.rs 模块注释
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_gates<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
    rate_limit: Option<Arc<dyn rate_limit::RateLimitPolicy>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    routes::router(
        state::AppState::with_admin(
            datasets,
            load_roots
                .into_iter()
                .filter_map(update_http::normalize_root)
                .collect(),
            union_default_graphs,
            dataset_factory,
            dynamic_union_default,
            auth,
        )
        .with_max_datasets(max_datasets)
        .with_acl(acl)
        .with_rate_limit(rate_limit),
    )
}

/// 批 AO（ADR-AO1）：三门全参 + action 挂载装配（action = None 与
/// build_router_full_with_gates 行为逐字一致——既有装配面零破坏；CLI 消费面，
/// 挂载源 = `action_http::load_actions_file`）。
/// 批 AP（ADR-AP2）：委托 build_router_full_with_oag_tools（oag_tools=None
/// 行为逐字一致）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_actions<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
    rate_limit: Option<Arc<dyn rate_limit::RateLimitPolicy>>,
    action: Option<Arc<action_http::ActionMount>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_full_with_oag_tools(
        datasets,
        load_roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
        max_datasets,
        acl,
        rate_limit,
        action,
        None,
    )
}

/// 批 AP（ADR-AP2）：三门全参 + action 挂载 + OAG tools 挂载装配
///（oag_tools = None 与 build_router_full_with_actions 行为逐字一致——
/// 既有装配面零破坏；CLI 消费面，挂载源 = `oag_tools_http::
/// load_oag_tools_file`；tools 面的 Logic/Action 分派经 mount.action 引用
/// --actions-file 同源 ActionMount）
/// 批 AR（ADR-AR2）：委托 build_router_full_with_neurosym（neurosym=None
/// 行为逐字一致）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_oag_tools<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
    rate_limit: Option<Arc<dyn rate_limit::RateLimitPolicy>>,
    action: Option<Arc<action_http::ActionMount>>,
    oag_tools: Option<Arc<oag_tools_http::OagToolsMount>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_full_with_neurosym(
        datasets,
        load_roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
        max_datasets,
        acl,
        rate_limit,
        action,
        oag_tools,
        None,
    )
}

/// 批 AR（ADR-AR2/AR3）：全参 + neurosym 挂载装配（neurosym = None 与
/// build_router_full_with_oag_tools 行为逐字一致——既有装配面零破坏；
/// CLI 消费面，挂载源 = `--embedding-provider`/`--scorer-provider` 装配的
/// `neurosym_http::NeurosymMount`；Some 后 GET /$/neurosym/models 只读
/// 发现 + rena:score 查询注入可用）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_neurosym<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
    rate_limit: Option<Arc<dyn rate_limit::RateLimitPolicy>>,
    action: Option<Arc<action_http::ActionMount>>,
    oag_tools: Option<Arc<oag_tools_http::OagToolsMount>>,
    neurosym: Option<Arc<neurosym_http::NeurosymMount>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let st = state::AppState::with_admin(
        datasets,
        load_roots
            .into_iter()
            .filter_map(update_http::normalize_root)
            .collect(),
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
    )
    .with_max_datasets(max_datasets)
    .with_acl(acl)
    .with_rate_limit(rate_limit)
    .with_actions(action)
    .with_oag_tools(oag_tools)
    .with_neurosym(neurosym.clone());
    // 批 BC（ADR-BC3）：缓存探针从 mount 透传（未挂载/无缓存时零变化）
    let st = match neurosym.as_ref().and_then(|m| m.cache_probe.clone()) {
        Some(probe) => st.with_cache_probe(probe),
        None => st,
    };
    routes::router(st)
}

/// 批 AV（ADR-AV1/AV3）：全参 + 推理装配（reasoner = None 与
/// build_router_full_with_neurosym 行为逐字一致——既有装配面零破坏；CLI
/// 消费面，配置源 = `--reasoning owl-rl|rdfs`；Some 后 update 写路径经
/// 请求作用域临时 session 物化 + GET /dataset/{ds}/explain 可用）
/// 批 BW（ADR-BW4）：加 agent_perms（17→18 参，批 AV 加 reasoning 参数
/// 同款先例；None = 基线集零破坏；CLI `--agent-permissions` 装配点）
#[allow(clippy::too_many_arguments)]
pub fn build_router_full_with_reasoning<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
    max_datasets: Option<usize>,
    acl: Option<Arc<dyn auth::AclPolicy>>,
    rate_limit: Option<Arc<dyn rate_limit::RateLimitPolicy>>,
    action: Option<Arc<action_http::ActionMount>>,
    oag_tools: Option<Arc<oag_tools_http::OagToolsMount>>,
    neurosym: Option<Arc<neurosym_http::NeurosymMount>>,
    reasoner: Option<state::ReasonerConfig>,
    // 批 BI（日志规范 R4）：慢查询 WARN 阈值毫秒（0 = 关闭零行为差；
    // CLI `--slow-query-ms` 缺省 5000）
    slow_query_ms: u64,
    // 批 BJ（ADR-BJ4，工单 R3）：查询资源护栏（0/0 = 库缺省 60s/20M 行）
    max_query_ms: u64,
    max_query_records: u64,
    // 批 BW（ADR-BW4）：Agent 图粒度权限（None = 基线集零破坏）
    agent_perms: Option<Arc<rena_oag::permission::AgentPermissions>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let st = state::AppState::with_admin(
        datasets,
        load_roots
            .into_iter()
            .filter_map(update_http::normalize_root)
            .collect(),
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
    )
    .with_max_datasets(max_datasets)
    .with_acl(acl)
    .with_rate_limit(rate_limit)
    .with_actions(action)
    .with_oag_tools(oag_tools)
    .with_neurosym(neurosym.clone())
    .with_reasoner(reasoner)
    .with_slow_query_ms(slow_query_ms)
    .with_query_limits(max_query_ms, max_query_records)
    .with_agent_perms(agent_perms);
    // 批 BC（ADR-BC3）：缓存探针从 mount 透传（未挂载/无缓存时零变化）
    let st = match neurosym.as_ref().and_then(|m| m.cache_probe.clone()) {
        Some(probe) => st.with_cache_probe(probe),
        None => st,
    };
    routes::router(st)
}

/// 带认证装配（批 AB ADR-AB1）：auth = 认证策略（None = 禁用，既有部署零破坏）
pub fn build_router_with_auth_options<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_router_with_admin_options(
        datasets,
        load_roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
    )
}

/// 带动态建库装配（批 AA ADR-AA2）：dataset_factory = 运行时建库工厂
///（dbType 引擎匹配裁决在工厂内——单进程单引擎 ADR-H1；None = 动态创建
/// 禁用）；dynamic_union_default = 动态建库的 unionDefaultGraph 缺省
///（裸 WHERE 查询依赖 union 的部署形态——`--union-default-graph-dynamic`）
#[allow(clippy::too_many_arguments)]
pub fn build_router_with_admin_options<D>(
    datasets: HashMap<String, D>,
    load_roots: Vec<PathBuf>,
    union_default_graphs: HashSet<String>,
    dataset_factory: Option<state::DatasetFactory<D>>,
    dynamic_union_default: bool,
    auth: Option<Arc<dyn auth::AuthPolicy>>,
) -> axum::Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 审查 M-4：rena serve 的 resolve_load_roots 已逐根 canonicalize（启动期
    // fail-fast），此处 normalize_root 再 canonicalize 一次是**独立防线**——库级
    // build_router_with_config 可能被不经 CLI 的消费方直接调用，白名单根规范化
    // 不依赖上游已完成 canonicalize 的假设（纵深防御，幂等无额外语义代价）；
    // 批 H 终审 M-1：normalize_root 返回 Option——失败的根 filter_map 丢弃
    // （真 fail-closed，ghost 根不进入白名单）
    let roots = load_roots
        .into_iter()
        .filter_map(update_http::normalize_root)
        .collect();
    routes::router(state::AppState::with_admin(
        datasets,
        roots,
        union_default_graphs,
        dataset_factory,
        dynamic_union_default,
        auth,
    ))
}
