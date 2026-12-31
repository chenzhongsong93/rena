//! 端点 → handler 映射（功能详细设计 §3.6.8；接口文档 §1.1 / §错误码）
//!
//! - `POST|GET /dataset/{ds}/query` 与 `POST|GET /dataset/{ds}/sparql`：Fuseki 双路径，同 handler 行为一致；
//! - `POST /dataset/{ds}/update`（批 H T3）：SPARQL 1.1 Protocol §2.2 两形态分派 +
//!   LOAD 路径白名单预检（ADR-H3，handler 在 update_http.rs，成功 204 No Content）；
//! - `GET|PUT|POST|DELETE /dataset/{ds}/data`（批 H T4）：GSP 四动词（handler 在 gsp.rs）；
//! - `POST /dataset/{ds}/shacl`（批 H T5）：SHACL 校验端点，报告双形态 + 422 映射 +
//!   8MB body 上限显式挂载（ADR-H5，handler 在 shacl_http.rs）；
//! - `GET /$/metrics`（批 H T6）：Prometheus exposition 可刮（ADR-H7，
//!   handler 在 observability.rs，渲染进程级共享 handle——评审 I-6）；
//! - `GET /$/ping`（批 I T2，ADR-I4）：`/$/health` 别名，同 handler 同响应体；
//!   query handler 按 AppState.union_default_graphs 开关集组 `ExecConfig`
//!   传统一执行入口（ADR-I1，开关注入在执行器装配层 exec/mod.rs 唯一
//!   ExecCtx 构造点；无 update 分派改动，评审 I-4）；
//! - 横切层（批 H T6，ADR-H6）：traceId 中间件（每请求 span + 500 体 traceId 注入 +
//!   rena_http_requests_total 统一记账）+ tower-http TraceLayer（HTTP 标准 span）；
//! - POST Content-Type 严格分派：`application/x-www-form-urlencoded` 取 `query` 表单字段，其余按
//!   `application/sparql-query` 裸体处理（功能详细设计 §3.6.6，不猜）；
//! - GET、raw POST URL 与 form POST 的协议选图参数共用严格解码：重复
//!   default-graph-uri/named-graph-uri 组成图集合，完整覆盖 FROM/FROM NAMED；
//!   未指定一侧为空，显式范围优先于 unionDefaultGraph，非法 IRI/参数冲突 400；
//! - 响应按 Accept 协商（批 AF ADR-AF1）：SELECT/ASK 四出口
//!   `application/sparql-results+json`（缺省）/ srx / CSV / TSV（批 AF ADR-AF2），
//!   CONSTRUCT/DESCRIBE 与 GSP GET 六格式 Turtle（缺省）/N-Triples/RDF-XML/
//!   JSON-LD/TriG/N-Quads；无可接受类型 → 406（W3C 原生，不套 ApiResponse，红线 6）；
//! - 批 D T7（ADR-D11）：按 QueryForm 路由——ASK→boolean；CONSTRUCT/DESCRIBE→
//!   RdfSerializer（协商六格式，批 AF 前 Turtle/NT 两格式）；
//! - 批 H T2（ADR-H2，Debt #8 清偿）：SELECT 切 Algebra 管线全量能力
//!   （parse_query + translate + execute_query），变量谓语/Property Path 不再 400；
//!   P0 冻结路径（parse_select + execute_select）crate 内保留不删，HTTP 层不再调用；
//! - 错误码映射（接口文档 §错误码表）：Parse/Unsupported→400、dataset 不存在→404、
//!   /update LOAD 越白名单→403（批 H T3）、内部→500。

use crate::action_http;
use crate::gsp;
use crate::oag_tools_http;
use crate::observability;
use crate::protocol_dataset::QueryOptions;
use crate::shacl_http;
use crate::state::AppState;
use crate::ui_http;
use crate::update_http;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use rena_sparql::algebra::Algebra;
use rena_sparql::algebra::{self};
use rena_sparql::ast::QueryForm;
use rena_sparql::error::QueryError;
use rena_sparql::exec::{execute_query_with_config, Bindings, ExecConfig, QueryResult};
use rena_sparql::parser::{parse_query_with_version, SparqlVersionProfile};
use rena_storage::{Dataset, DatasetRegistryError};
use serde_json::{json, Value};
#[cfg(test)]
use std::collections::HashMap;
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;

use crate::negotiate::{
    self, EncodingDecision, NegotiatedRdf, RdfOut, ResultOut, TermCapabilities,
};
use crate::stream_resp;
use rena_sparql::results::{
    to_ask_csv, to_ask_json_string_compact, to_ask_json_string_pretty, to_ask_tsv, to_ask_xml,
    SelectTextFormat,
};
use rena_sparql::results_bin::encode_ask_bin;

/// W3C SPARQL Results JSON Content-Type
const SPARQL_RESULTS_JSON: &str = "application/sparql-results+json";
/// #153 Rena 专属紧凑 JSON 与 RSRB v1 列式二进制结果通道（须显式 Accept 请求）
const SPARQL_RESULTS_JSON_VND: &str = "application/vnd.rena.sparql-results+json";
const SPARQL_RESULTS_BIN: &str = "application/vnd.rena.sparql-results+bin";
/// 批 AF（ADR-AF2）：SPARQL Results XML / CSV / TSV 出口 Content-Type
///（CSV/TSV 带 charset=utf-8——两格式规范均钉 UTF-8，Jena 同形）
const SPARQL_RESULTS_XML: &str = "application/sparql-results+xml";
const CSV: &str = "text/csv; charset=utf-8";
const TSV: &str = "text/tab-separated-values; charset=utf-8";
/// RDF 序列化出口 Content-Type（批 AF 六格式；Turtle = 缺省）
const TURTLE: &str = "text/turtle";
const N_TRIPLES: &str = "application/n-triples";
const RDF_XML: &str = "application/rdf+xml";
const JSON_LD: &str = "application/ld+json";
const TRIG: &str = "application/trig";
const N_QUADS: &str = "application/n-quads";

/// 路由表（批 H T1 泛型化 ADR-H1：泛型 handler 经 turbofish 单态化注册，
/// `Send + Sync + 'static` 为 axum State/handler 提取硬性要求）
pub fn router<D>(state: AppState<D>) -> Router
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // 批 AB（ADR-AB1）：auth 策略先取出（state 随后 move 进 with_state）；
    // 批 AI（ADR-AI2）：acl 同理；批 AL（ADR-AL1）：限流策略同理
    let state_auth = state.auth.clone();
    let state_acl = state.acl.clone();
    let state_rate = state.rate_limit.clone();
    let state_rls = state.clone();
    let app = Router::new()
        .route(
            "/dataset/{ds}/query",
            get(query_get::<D>).post(query_post::<D>),
        )
        .route(
            "/dataset/{ds}/sparql",
            get(query_get::<D>).post(query_post::<D>),
        )
        .route(
            "/dataset/{ds}/service-description",
            get(crate::service_desc::service_description_get::<D>),
        )
        .route("/dataset/{ds}/update", post(update_http::update_post::<D>))
        .route(
            "/dataset/{ds}/export",
            get(crate::dataset_export::export_get::<D>),
        )
        // 批 AV（ADR-AV2）：推理证明链端点（未启用 --reasoning 时 404）
        .route(
            "/dataset/{ds}/explain",
            get(crate::reasoning_http::explain_get::<D>),
        )
        // 批 BS（ADR-BS4）：EC 区间列举端点——JSON 区间数组（区间实体三元组
        // 通道的查询面；s/p/v 可选过滤 + graph 可选缺省默认图）
        .route(
            "/dataset/{ds}/ec/intervals",
            get(crate::ec_http::ec_intervals_get::<D>),
        )
        // 批 H T4（ADR-H4）：GSP 四动词；body 复用 axum 2MB 默认上限
        // （与 T5 /shacl 8MB 有意抬高的口径差异见 gsp.rs 模块注释，评审 I-3）
        .route(
            "/dataset/{ds}/data",
            get(gsp::gsp_get::<D>)
                .head(gsp::gsp_head::<D>)
                .put(gsp::gsp_put::<D>)
                .post(gsp::gsp_post::<D>)
                .delete(gsp::gsp_delete::<D>),
        )
        .route_layer(axum::extract::DefaultBodyLimit::max(
            state.gsp_body_limit.unwrap_or(2 * 1024 * 1024),
        ))
        // 批 H T5（ADR-H5）：/shacl 端点；**8MB 上限显式挂载**——axum 0.8
        // DefaultBodyLimit 默认 2MiB 在进 handler 前拦截，不挂则 handler 内
        // 8MB 检查不可达、2~8MB 合法 shapes 被 413 误拒（评审 I-3）；
        // 与 T4 GSP 复用 2MB 默认的口径差异为有意抬高（shapes 8MB，ADR-H5
        // 取值依据），int024 正例②锁此挂载
        .route(
            "/dataset/{ds}/shacl",
            post(shacl_http::shacl_post::<D>).route_layer(axum::extract::DefaultBodyLimit::max(
                shacl_http::SHACL_MAX_SHAPES_BYTES,
            )),
        )
        // 批 AO（ADR-AO1）：action 端点——GET 列表 / POST 全 IRI 形态
        //（?actionType={全 IRI}，本地名歧义回退面）+ POST 短路径
        //（/{local}，IRI 本地名唯一解析）；未挂载（无 --actions-file）→ 404
        .route(
            "/dataset/{ds}/action",
            get(action_http::action_list::<D>).post(action_http::action_submit_full::<D>),
        )
        // 批 CE（P3 #11 回拉）：revert/batch 端点（action_http.rs 内 handler
        // 静态路由先于 {local} 通配——axum 路由优先级字面量段胜出）
        .route(
            "/dataset/{ds}/action/revert",
            post(action_http::action_revert::<D>),
        )
        // 批 CE（P3 #11 回拉）：scenario CoW 假设分析端点族
        //（创建/删除/三方合并回主图；叠加读走 /ec/intervals?scenario=）
        .merge(
            Router::new()
                .route(
                    "/dataset/{ds}/scenario",
                    post(crate::scenario_http::scenario_create::<D>)
                        .get(crate::scenario_http::scenario_get::<D>)
                        .delete(crate::scenario_http::scenario_delete::<D>),
                )
                .route(
                    "/dataset/{ds}/scenario/merge",
                    post(crate::scenario_http::scenario_merge::<D>),
                )
                .route(
                    "/dataset/{ds}/scenario/list",
                    get(crate::scenario_http::list_scenarios::<D>),
                )
                .route(
                    "/dataset/{ds}/scenario/detail",
                    get(crate::scenario_http::scenario_detail::<D>),
                )
                .route(
                    "/dataset/{ds}/scenario/preview",
                    get(crate::scenario_http::scenario_preview::<D>),
                )
                .route(
                    "/dataset/{ds}/scenario/patch",
                    post(crate::scenario_http::scenario_patch::<D>)
                        .layer(axum::extract::DefaultBodyLimit::max(1024 * 1024)),
                )
                .route_layer(axum::middleware::from_fn(
                    crate::deprecation::legacy_scenario_deprecation_middleware,
                )),
        )
        .route(
            "/dataset/{ds}/action/batch",
            post(action_http::action_batch::<D>),
        )
        .route(
            "/dataset/{ds}/action/{local}",
            post(action_http::action_submit_local::<D>),
        )
        // 批 AO（ADR-AO3）：OAG bulk-insert 批量写入端点——恒可用（不依赖
        // --actions-file）；body 上限 32MB 显式挂载（MAX_EDIT_SET 100k ×
        // ~200B Turtle 词法 + 余量，shacl 8MB 先例同 DefaultBodyLimit 挂载法）
        .route(
            "/dataset/{ds}/oag/bulk-insert",
            post(action_http::oag_bulk_insert::<D>).route_layer(
                axum::extract::DefaultBodyLimit::max(action_http::BULK_MAX_BODY_BYTES),
            ),
        )
        // 批 AP（ADR-AP2）：OAG tools 端点——GET 发现（JSON 列表）+ POST
        // 调用（三层分派：data=SPARQL 模板/logic=函数检查/action=委托管线）；
        // 未挂载（无 --oag-tools-file）→ 404；bulk-insert 语义不变
        .route(
            "/dataset/{ds}/oag/tools",
            get(oag_tools_http::oag_tools_list::<D>),
        )
        .route(
            "/dataset/{ds}/oag/tools/{name}",
            post(oag_tools_http::oag_tool_call::<D>),
        )
        // 批 BX2（ADR-BX2-3/BX2-6-1）：MCP 端点 rmcp 官方 SDK 挂载——
        // POST + GET/DELETE 同 handler 转发 per-dataset StreamableHttpService
        //（SDK 按协商协议形态处理：POST 工具面/SSE 流/会话关闭；dataset
        // 前缀隔离，auth classify Read 档维持批 BX 原档；批 BX 手搓
        // JSON-RPC 面 mcp_http.rs 作废删除）
        .merge(
            Router::new()
                .route(
                    "/dataset/{ds}/mcp",
                    post(crate::mcp_rmcp::mcp_handler::<D>)
                        .get(crate::mcp_rmcp::mcp_handler::<D>)
                        .delete(crate::mcp_rmcp::mcp_handler::<D>),
                )
                .route_layer(axum::middleware::from_fn(
                    crate::deprecation::legacy_mcp_deprecation_middleware,
                )),
        )
        // 批 BW（ADR-BW6）：Agent-KG 协同端点族（**批 BW2 收缩为 9 条**——
        // ADR-BW2-3：语义端面 POST memory/append + memory/recall 移除
        // 〔turn 模型/recall 策略 = 语义，迁 rena-agent-sdk 库层面；HTTP
        // 端面在 = 承诺在，薄解读不成立〕）——会话生命周期（open/meta/
        // refresh/close）+ 机制原语（context/draft）+ promote 两段写
        //（submit/列表/review）。业务单源 rena-oag memory.rs
        //（会话表在 AppState.agent_sessions 恒装配；权限 agent_perms 可选）
        .route(
            "/dataset/{ds}/agent/sessions",
            post(crate::agent_http::session_open::<D>),
        )
        .route(
            "/dataset/{ds}/agent/sessions/{sid}",
            get(crate::agent_http::session_get::<D>).delete(crate::agent_http::session_close::<D>),
        )
        .route(
            "/dataset/{ds}/agent/sessions/{sid}/refresh",
            post(crate::agent_http::session_refresh::<D>),
        )
        .route(
            "/dataset/{ds}/agent/memory/context",
            get(crate::agent_http::memory_context::<D>),
        )
        .route(
            "/dataset/{ds}/agent/memory/draft",
            post(crate::agent_http::memory_draft::<D>),
        )
        .route(
            "/dataset/{ds}/agent/promote",
            post(crate::agent_http::promote_submit::<D>),
        )
        .route(
            "/dataset/{ds}/agent/proposals",
            get(crate::agent_http::proposals_list::<D>),
        )
        .route(
            "/dataset/{ds}/agent/proposals/{pid}/review",
            post(crate::agent_http::proposal_review::<D>),
        )
        // 批 BX（ADR-BX2）：WebSocket streaming——单跳邻域低延迟路径
        //（二进制帧协议 + neighborhood_bfs 单源；upgrade 请求经 auth/ACL
        // 层 GET → Read 档）
        .route(
            "/dataset/{ds}/agent/stream",
            get(crate::ws_http::agent_stream::<D>),
        )
        // 批 BZ（ADR-BZ5）：会话跨重启 resume——重钉当前快照 + drift 报告
        //（只读持久面，Read 档；handler 在 agent_http.rs 会话族）
        .route(
            "/dataset/{ds}/agent/sessions/{sid}/resume",
            post(crate::agent_http::session_resume::<D>),
        )
        // 批 BZ（ADR-BZ1/BZ2）：显式版本读面——版本坐标 + 快照钉扎三动词
        //（全 Read 档：钉扎注册表 = 读面管理；`?version=<ticketId>` 钉扎读
        // 在 query handler 参数面；MemoryDataset → 400 诚实降级）
        .route(
            "/dataset/{ds}/version",
            get(crate::version_http::version_get::<D>),
        )
        .route(
            "/dataset/{ds}/pins",
            get(crate::version_http::pins_list::<D>).post(crate::version_http::pin_post::<D>),
        )
        .route(
            "/dataset/{ds}/pins/{id}",
            delete(crate::version_http::pin_delete::<D>),
        )
        // 批 BZ（ADR-BZ3）：本体版本注册表——POST 注册（Write 档；GSP 七格式
        // 分派装载 + registry 单事务 + current 翻转；8MB 上限 shacl 同口径
        // 显式挂载，axum 默认 2MiB 先拦截的 I-3 先例）+ GET 列表（Read 档）
        .route(
            "/dataset/{ds}/ontology/versions",
            get(crate::ontology_http::ontology_list::<D>)
                .post(crate::ontology_http::ontology_post::<D>)
                .route_layer(axum::extract::DefaultBodyLimit::max(
                    crate::ontology_http::ONTOLOGY_MAX_BODY_BYTES,
                )),
        )
        // 批 BZ（ADR-BZ4 修订）：在线迁移执行器——Admin 档；影子物化 + 净编辑集 +
        // 单事务终写（dryRun/SHACL 门/原子翻转/审计；8MB body 上限同族口径）
        .route(
            "/dataset/{ds}/migration",
            post(crate::migration_http::migration_post::<D>).route_layer(
                axum::extract::DefaultBodyLimit::max(
                    crate::migration_http::MIGRATION_MAX_BODY_BYTES,
                ),
            ),
        )
        .route("/$/datasets/{ds}/compact", post(admin_compact_dataset::<D>))
        // 批 BV（ADR-BV5）：在线备份端点（Admin 档）——query to=<文件名> 仅
        // 文件名（白名单），落 --backup-dir 目录内；未配 --backup-dir → 503
        // 明确；集群形态非 leader → 409（NotLeader 文案带 hint）
        .route("/$/datasets/{ds}/backup", post(admin_backup_dataset::<D>))
        // Issue #95：自定义 SRL 规则集持久化 CRUD 与只读快照 ProofPath 评估
        .route(
            "/$/datasets/{ds}/rulesets",
            get(crate::srl_http::rulesets_list::<D>)
                .post(crate::srl_http::rulesets_post::<D>)
                .route_layer(axum::extract::DefaultBodyLimit::max(
                    crate::srl_http::SRL_MAX_BODY_BYTES,
                )),
        )
        .route(
            "/$/datasets/{ds}/rulesets/{id}",
            get(crate::srl_http::ruleset_get::<D>)
                .put(crate::srl_http::ruleset_put::<D>)
                .delete(crate::srl_http::ruleset_delete::<D>)
                .route_layer(axum::extract::DefaultBodyLimit::max(
                    crate::srl_http::SRL_MAX_BODY_BYTES,
                )),
        )
        .route(
            "/$/datasets/{ds}/rulesets/{id}/evaluate",
            post(crate::srl_http::ruleset_evaluate::<D>),
        )
        // 批 BU（ADR-BU6）：集群面——raft 消息注入（secret 校验在 sink 实现）
        // + /$/cluster/status（Admin 档观测）+ /$/cluster/members（批 BU T4
        // 成员变更——Admin 档，body {"action","nodeId"[,"dataset"]}）；未挂载
        //（单机）→ sink None → 404
        .route(
            crate::cluster_http::INTERNAL_MSG_ROUTE_TEMPLATE,
            post(crate::cluster_http::post_internal_msg::<D>),
        )
        .route(
            crate::cluster_http::LEGACY_INTERNAL_MSG_ROUTE_TEMPLATE,
            post(crate::cluster_http::post_legacy_internal_msg_conflict::<D>),
        )
        .route(
            "/$/cluster/status",
            get(crate::cluster_http::get_cluster_status::<D>),
        )
        .route(
            "/$/cluster/members",
            post(crate::cluster_http::post_cluster_members::<D>),
        )
        .route("/$/health", get(health))
        // 批 BJ（ADR-BJ5，工单 R4）：就绪探针——语义区分「进程活」与「数据
        // 就绪」：/$/health = HTTP 栈活（探活）；/$/ready = 数据面可服务
        //（全部已注册 dataset 完成装载——启动序 M-2 保证 bind 晚于装载完成，
        // 故服务期恒 ready；重启窗口内连接拒绝即未就绪的诚实信号，监控
        // 「健康绿但业务全超时」的遮蔽面消除〔工单 R4③〕）
        .route("/$/ready", get(ready_check::<D>))
        // 批 Z gap②：dataset 前缀口径 ping 别名——baseURL 含路径段约定
        //（E2E-011/G-6）下客户端 base=/dataset，首选探活 {base}/$/ping 落此路径；
        // 无别名则恒走客户端回退查询（功能可用但多一跳）
        .route("/dataset/$/ping", get(health))
        // 批 I T2（ADR-I4）：/$/ping 为 /$/health 别名——同 handler 同响应体
        // {"status":"ok"}；指标标签经 observability::endpoint_of 登记为 ping
        .route("/$/ping", get(health))
        .route("/$/server", get(server_info::<D>))
        // 批 AA（ADR-AA1）：dataset 管理 API——双拼写（根级 + /dataset/$/datasets
        // 别名，批 Z gap② ping 同形：baseURL 含路径段口径下客户端
        // create_fuseki_dataset 的真实调用落 /dataset/$/datasets）
        .route(
            "/$/datasets",
            get(admin_list_datasets::<D>)
                .post(admin_create_dataset::<D>)
                .delete(admin_delete_dataset::<D>),
        )
        .route(
            "/dataset/$/datasets",
            get(admin_list_datasets::<D>)
                .post(admin_create_dataset::<D>)
                .delete(admin_delete_dataset::<D>),
        )
        // 批 H T6（ADR-H7）：/$/metrics Prometheus exposition 可刮
        .route("/$/metrics", get(observability::metrics_handler::<D>))
        // 批 AR（ADR-AR2）：neurosym 管理端点——GET /$/neurosym/models
        // 只读发现（name/version/kind/endpoint/dim/max_batch/timeout_ms +
        // key redacted|unset——key 本体永不上端点）；**运行期注册不做**
        //（裁决：仅启动配置〔CLI --embedding-provider/--scorer-provider〕+
        // 端点只读，与 ActionType「装载即注册」v2 口径一致——运行期动态注册
        // 的鉴权/审计/事务语义归 v3，ADR-AR2 台账在册）。ACL：Admin 档
        //（auth.rs classify——与 /$/server、/$/metrics 同服务级信息面）
        .route("/$/neurosym/models", get(neurosym_models::<D>))
        // 批 I T6（ADR-I2）：/ui 可视化验收台——include_str! 内嵌静态服务，
        // assets allowlist 精确匹配（穿越按构造不可能，ui_http.rs 模块注释）；
        // 零新增数据 API，四面板消费既有端点
        .route("/ui", get(ui_http::ui_index))
        .route("/ui/", get(ui_http::ui_index))
        .route("/$/ui/context", get(crate::ui_context::context::<D>))
        .route("/ui/assets/{*path}", get(ui_http::ui_asset))
        .with_state(state)
        // 批 H T6（ADR-H6）：横切层——TraceLayer（HTTP 标准 span：method/uri/
        // status/latency）在内，traceId 中间件（每请求 span + 500 体 traceId
        // 注入 + rena_http_requests_total 统一记账）在外；axum layer 后挂先执行，
        // 故 trace_id_layer 为全链最外层（span 包住整个请求处理）。
        // 批 AB（ADR-AB1）：auth 条件挂层在 trace 之外（401 快速失败不产业务
        // span——未认证请求最小信息面）；禁用态零层零行为变化
        .layer(axum::middleware::from_fn(
            crate::ui_security::same_origin_guard,
        ))
        .layer(TraceLayer::new_for_http())
        .layer(axum::middleware::from_fn(observability::trace_id_layer))
        .layer(axum::middleware::from_fn_with_state(
            state_rls,
            crate::rls_guard::fuseki_rls_guard_middleware::<D>,
        ));
    // 批 AB（ADR-AB1）：auth 条件挂层在 trace 之外（401 快速失败不产业务
    // span——未认证请求最小信息面）；禁用态零层零行为变化。
    // 批 AI（ADR-AI2）：ACL 层在 auth 之内（请求链 CORS → auth → ACL →
    // trace → handler——认证先行、授权次之；ACL 403 已过认证故不属最小
    // 信息面豁免）。axum 后 .layer 更外层：先挂 acl 再挂 auth。
    // 批 AL（ADR-AL1）：请求链全貌 = CORS → ip 限流 → auth → user 限流 →
    // ACL → trace → handler——user 限流层在 auth 之内/ACL 之外（认证用户
    // 先按租户+用户计量再做授权裁剪），ip 限流层在 auth 之外（401 前爆破面
    // 被限）。axum 后 .layer 更外层：user 层先挂、auth 层次挂、ip 层再挂
    let app = match state_acl {
        Some(acl) => app.layer(axum::middleware::from_fn_with_state(
            acl,
            crate::auth::acl_middleware,
        )),
        None => app,
    };
    let app = match state_rate.clone() {
        Some(p) => app.layer(axum::middleware::from_fn_with_state(
            p,
            crate::rate_limit::user_rate_limit_middleware,
        )),
        None => app,
    };
    let app = match state_auth {
        Some(policy) => app.layer(axum::middleware::from_fn_with_state(
            policy,
            crate::auth::auth_middleware,
        )),
        None => app,
    };
    let app = match state_rate {
        Some(p) => app.layer(axum::middleware::from_fn_with_state(
            p,
            crate::rate_limit::ip_rate_limit_middleware,
        )),
        None => app,
    };
    // 批 AF（ADR-AF3）：CORS always-on 宽放行——浏览器端 SPARQL 客户端
    //（Yasgui/Communica web 等）直连可达。挂**最外层**（auth 之外）：预检
    // OPTIONS 不携带凭证，若在 auth 内会被 401 拦死（预检永远失败）。
    // 批 AL（ADR-AL1）注记：限流层在 CORS 之内——预检由 CorsLayer 直接
    // 短路应答，结构性不进限流（「预检不被限流饿死」由层位保证）；429
    // 响应经 CORS 层补跨域头（浏览器客户端可读）。
    // Any origin + 显式方法/头清单（CONTENT_TYPE/ACCEPT/AUTHORIZATION——
    // basic auth 浏览器形态）；无凭证面（无 cookie），`*` origin 与
    // Authorization 头请求兼容；非浏览器客户端零影响（无 Origin 即零附加头）
    app.layer(
        CorsLayer::new()
            .allow_origin(Any)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::HEAD,
                axum::http::Method::POST,
                axum::http::Method::PUT,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([
                header::CONTENT_TYPE,
                header::ACCEPT,
                header::ACCEPT_ENCODING,
                header::AUTHORIZATION,
                header::ORIGIN,
                header::HeaderName::from_static("x-rena-transaction"),
                header::HeaderName::from_static("x-rena-expected-version"),
                header::HeaderName::from_static("x-rena-shapes-graph"),
                header::HeaderName::from_static("x-rena-shapes-target-graph"),
            ])
            .expose_headers([
                header::CONTENT_ENCODING,
                header::VARY,
                header::CONTENT_TYPE,
                header::RETRY_AFTER,
            ]),
    )
}

async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// 批 BJ（ADR-BJ5，工单 R4）：/$/ready——dataset 逐一装载确认（读注册表
/// + default_graph 可达性探测；失败即 503 + 缺席名单，不给假绿）
async fn ready_check<D>(State(st): State<AppState<D>>) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let datasets: Vec<(String, Arc<D>)> = match st.datasets.read() {
        Ok(registry) => registry
            .iter()
            .map(|(name, dataset)| (name.clone(), Arc::clone(dataset)))
            .collect(),
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "dataset registry lock poisoned",
            )
                .into_response()
        }
    };
    let mut not_ready: Vec<String> = Vec::new();
    for (name, dataset) in &datasets {
        if dataset.default_graph().is_err() {
            not_ready.push(name.clone());
        }
    }
    if not_ready.is_empty() {
        Json(json!({ "ready": true, "datasets": datasets.len() })).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ready": false, "not_ready": not_ready })),
        )
            .into_response()
    }
}

/// 批 AA（ADR-AA1）：dbName 白名单——路径段安全（与 {ds} 路由空间一致，
/// 拒 `/`、`..` 等：动态 disk dataset 子目录名同源此名，白名单即防穿越面）
pub fn admin_dataset_name_valid(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 128 {
        return false;
    }
    b[0].is_ascii_alphanumeric()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

/// 批 AA（ADR-AA1）：POST /$/datasets——动态建库。客户端契约（Fuseki 兼容
/// create_fuseki_dataset 钉版）：`POST {base}/$/datasets?dbName=X&dbType=rena-disk`
/// 携 basic auth，判 HTTP 2xx。auth 口径：basic 头忽略（批 Z gap③ P2 登记）。
/// 批 BQ 起 dbType 取值 = rena 自有引擎名（rena-mem|rena-disk），弃 Fuseki
/// 借词 mem|tdb2（旧值直接 400，不做兼容别名——用户裁决：引擎名即自有品牌，
/// 未来新架构按 rena-disk2/rena-col 顺延）。
/// 校验链 fail-closed：缺参/非法名/未知 dbType → 400；已存在 → 409；
/// dbType 不匹配进程引擎 → 400（工厂裁决，单进程单引擎 ADR-H1 不静默错语义）；
/// 未装配工厂（如测试默认 AppState）→ 400。成功 200 + {"name","dbType"}。
fn registry_err_response(err: DatasetRegistryError) -> Response {
    match err {
        DatasetRegistryError::InvalidName(m)
        | DatasetRegistryError::InvalidEngine(m)
        | DatasetRegistryError::InvalidArgument(m) => admin_err(StatusCode::BAD_REQUEST, &m),
        DatasetRegistryError::NoFactory(_) => admin_err(
            StatusCode::BAD_REQUEST,
            "动态 dataset 创建未装配（serve 工厂缺失）",
        ),
        DatasetRegistryError::AlreadyExists(ds) => {
            admin_err(StatusCode::CONFLICT, &format!("dataset 已存在：{ds}"))
        }
        DatasetRegistryError::Retiring(ds) => admin_err(
            StatusCode::CONFLICT,
            &format!("dataset 正在退役（在飞请求尚未结束）：{ds}"),
        ),
        DatasetRegistryError::Conflict(ds) => admin_err(
            StatusCode::CONFLICT,
            &format!("dataset 实例已变化，请重试删除：{ds}"),
        ),
        DatasetRegistryError::NotLeader(e) => {
            admin_err(StatusCode::CONFLICT, &format!("备份失败：{e}"))
        }
        DatasetRegistryError::QuotaExceeded { max, current } => admin_err(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("dataset 数量配额超限：{max}（当前 {current}）"),
        ),
        DatasetRegistryError::NotFound(ds) => {
            admin_err(StatusCode::NOT_FOUND, &format!("dataset 不存在：{ds}"))
        }
        DatasetRegistryError::BackupNotConfigured(_) => admin_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "备份未配置（serve --backup-dir <PATH>）",
        ),
        DatasetRegistryError::Unsupported(e) => {
            admin_err(StatusCode::INTERNAL_SERVER_ERROR, &format!("备份失败：{e}"))
        }
        DatasetRegistryError::Internal(e) => admin_err(StatusCode::INTERNAL_SERVER_ERROR, &e),
    }
}

/// 批 AA（ADR-AA1）：POST /$/datasets——动态建库（托管至共享 `DatasetRegistry`）。
async fn admin_create_dataset<D>(
    State(st): State<AppState<D>>,
    RawQuery(raw): RawQuery,
    vu: Option<axum::extract::Extension<crate::auth::VerifiedUser>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw = raw.unwrap_or_default();
    let Some(name) = query_param(&raw, "dbName") else {
        return admin_err(StatusCode::BAD_REQUEST, "缺 dbName 参数");
    };
    let Some(db_type) = query_param(&raw, "dbType") else {
        return admin_err(
            StatusCode::BAD_REQUEST,
            "缺 dbType 参数（rena-mem|rena-disk）",
        );
    };
    if !admin_dataset_name_valid(&name) {
        return admin_err(
            StatusCode::BAD_REQUEST,
            &format!("dbName 非法（白名单 ^[A-Za-z0-9][A-Za-z0-9_-]{{0,127}}$）：{name}"),
        );
    }
    if db_type != "rena-mem" && db_type != "rena-disk" {
        return admin_err(
            StatusCode::BAD_REQUEST,
            &format!("dbType 未知（仅 rena-mem|rena-disk）：{db_type}"),
        );
    }
    let union_wanted = match query_param(&raw, "unionDefaultGraph").as_deref() {
        None => st.registry.dynamic_union_default(),
        Some("true") => true,
        Some("false") => false,
        Some(v) => {
            return admin_err(
                StatusCode::BAD_REQUEST,
                &format!("unionDefaultGraph 非法（仅 true|false）：{v}"),
            )
        }
    };
    let registry = Arc::clone(&st.registry);
    let name_req = name.clone();
    let db_type_req = db_type.clone();
    let created = match tokio::task::spawn_blocking(move || {
        registry.create(&name_req, Some(&db_type_req), Some(union_wanted))
    })
    .await
    {
        Ok(Ok(info)) => info,
        Ok(Err(e)) => return registry_err_response(e),
        Err(e) => return admin_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    };
    tracing::info!(
        ds = %created.name,
        db_type = %db_type,
        union_default_graph = created.union_default_graph,
        user = %vu
            .as_ref()
            .map(|v| observability::sanitize_log_text(&v.user, 128))
            .unwrap_or_else(|| "-".to_string()),
        "动态建库（admin API）"
    );
    (
        [(header::CONTENT_TYPE, "application/json")],
        Json(json!({ "name": created.name, "dbType": db_type })),
    )
        .into_response()
}

/// 批 AC（ADR-AC1）：DELETE /$/datasets?dbName=X——摘除 dataset 注册（托管至共享 `DatasetRegistry`）。
async fn admin_delete_dataset<D>(
    State(st): State<AppState<D>>,
    RawQuery(raw): RawQuery,
    vu: Option<axum::extract::Extension<crate::auth::VerifiedUser>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw = raw.unwrap_or_default();
    let Some(name) = query_param(&raw, "dbName") else {
        return admin_err(StatusCode::BAD_REQUEST, "缺 dbName 参数");
    };
    if !admin_dataset_name_valid(&name) {
        return admin_err(StatusCode::BAD_REQUEST, &format!("dbName 非法：{name}"));
    }
    let registry = Arc::clone(&st.registry);
    let name_req = name.clone();
    match tokio::task::spawn_blocking(move || registry.delete(&name_req)).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return registry_err_response(e),
        Err(e) => return admin_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
    tracing::info!(
        ds = %name,
        user = %vu
            .as_ref()
            .map(|v| observability::sanitize_log_text(&v.user, 128))
            .unwrap_or_else(|| "-".to_string()),
        "动态删库（admin API）"
    );
    (
        [(header::CONTENT_TYPE, "application/json")],
        Json(json!({ "deleted": name })),
    )
        .into_response()
}

/// 批 AA（ADR-AA1）：GET /$/datasets——列出已注册 dataset（托管至共享 `DatasetRegistry`）。
async fn admin_list_datasets<D>(State(st): State<AppState<D>>) -> Json<Value>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let names: Vec<String> = st.registry.list().into_iter().map(|i| i.name).collect();
    Json(json!({ "datasets": names }))
}

fn admin_err(code: StatusCode, msg: &str) -> Response {
    (code, msg.to_string()).into_response()
}

/// 批 BJ（ADR-BJ5，工单 R5）：POST /$/datasets/{ds}/compact——主动整理（托管至共享 `DatasetRegistry`）。
async fn admin_compact_dataset<D>(
    State(st): State<AppState<D>>,
    Path(ds): Path<String>,
    vu: Option<axum::extract::Extension<crate::auth::VerifiedUser>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let registry = Arc::clone(&st.registry);
    let ds_req = ds.clone();
    match tokio::task::spawn_blocking(move || registry.compact(&ds_req)).await {
        Ok(Ok(out)) => {
            tracing::info!(
                ds = %out.dataset,
                user = %vu
                    .as_ref()
                    .map(|v| observability::sanitize_log_text(&v.user, 128))
                    .unwrap_or_else(|| "-".to_string()),
                "dataset compact 完成（admin API）"
            );
            (
                [(header::CONTENT_TYPE, "application/json")],
                Json(json!({ "compacted": out.dataset })),
            )
                .into_response()
        }
        Ok(Err(e @ DatasetRegistryError::NotFound(_))) => registry_err_response(e),
        Ok(Err(e)) => admin_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("compact 失败：{e}"),
        ),
        Err(e) => admin_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// 批 BV（ADR-BV5）：备份文件名白名单。
fn backup_filename_valid(name: &str) -> bool {
    rena_storage::is_valid_backup_filename(name)
}

/// 批 BV（ADR-BV5）：POST /$/datasets/{ds}/backup?to=<文件名>——在线备份（托管至共享 `DatasetRegistry`）。
async fn admin_backup_dataset<D>(
    State(st): State<AppState<D>>,
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    vu: Option<axum::extract::Extension<crate::auth::VerifiedUser>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    if st.registry.backup_dir().is_none() {
        return admin_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "备份未配置（serve --backup-dir <PATH>）",
        );
    }
    let raw = raw.unwrap_or_default();
    let Some(to) = query_param(&raw, "to") else {
        return admin_err(
            StatusCode::BAD_REQUEST,
            "缺 to 参数（备份文件名，如 backup-20260903.rnbk）",
        );
    };
    if !backup_filename_valid(&to) {
        return admin_err(
            StatusCode::BAD_REQUEST,
            &format!("to 非法（白名单 [A-Za-z0-9._-]、仅文件名、长度 ≤128）：{to}"),
        );
    }
    let registry = Arc::clone(&st.registry);
    let ds_req = ds.clone();
    let to_req = to.clone();
    match tokio::task::spawn_blocking(move || registry.backup(&ds_req, Some(&to_req))).await {
        Ok(Ok(out)) => {
            tracing::info!(
                ds = %out.dataset,
                file = %out.file,
                max_txid = out.max_txid,
                user = %vu
                    .as_ref()
                    .map(|v| observability::sanitize_log_text(&v.user, 128))
                    .unwrap_or_else(|| "-".to_string()),
                "dataset 备份完成（admin API）"
            );
            (
                [(header::CONTENT_TYPE, "application/json")],
                Json(json!({ "dataset": out.dataset, "file": out.file, "maxTxid": out.max_txid })),
            )
                .into_response()
        }
        Ok(Err(e)) => registry_err_response(e),
        Err(e) => admin_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// 批 AR（ADR-AR2）：GET /$/neurosym/models——已注册模型只读列表
///（embedding provider + scorer 合并，model_id 序稳定）。未挂载 → 404
///（零破坏默认——不静默回空列表：无 provider 与挂载面禁用是两个可区分
/// 的运维状态）。
/// **key redaction**：仅 "redacted"|"unset" 布尔状态（mount.key_configured）
/// ——key 本体永不进响应（不变量 7：secret 不进日志/文档/端点）
async fn neurosym_models<D>(State(st): State<AppState<D>>) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let Some(mount) = &st.neurosym else {
        return (
            StatusCode::NOT_FOUND,
            "neurosym 未挂载（--embedding-provider / --scorer-provider）",
        )
            .into_response();
    };
    let key_of = |id: &str| {
        if mount.key_configured.contains(id) {
            "redacted"
        } else {
            "unset"
        }
    };
    let to_json = |(id, e): (String, rena_neurosym::registry::ModelEntry)| {
        json!({
            "name": e.name,
            "version": e.version,
            "model_id": id,
            "kind": e.kind.as_str(),
            "endpoint": e.endpoint,
            "key": key_of(&id),
            "dim": e.dim,
            "max_batch": e.max_batch,
            "timeout_ms": e.timeout_ms,
        })
    };
    let mut models: Vec<Value> = mount
        .registry
        .list_providers()
        .into_iter()
        .map(to_json)
        .collect();
    models.extend(mount.registry.list_scorers().into_iter().map(to_json));
    models.sort_by_key(|m| m["model_id"].as_str().unwrap_or_default().to_string());
    Json(json!({ "models": models })).into_response()
}

async fn server_info<D>(State(st): State<AppState<D>>) -> Json<Value>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let datasets: Vec<String> = st
        .datasets
        .read()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Json(json!({
        "name": "rena-fuseki",
        "version": env!("CARGO_PKG_VERSION"),
        "datasets": datasets,
    }))
}

/// `#148`（H10）：支持携带 `Retry-After` 等响应头的查询错误通道（替代会丢弃自定义头的 `(StatusCode, String)`）
pub(crate) struct QueryHttpError {
    pub(crate) status: StatusCode,
    pub(crate) body: String,
    pub(crate) retry_after_secs: Option<u32>,
}

impl QueryHttpError {
    pub(crate) fn service_unavailable(body: String) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            body,
            retry_after_secs: Some(1),
        }
    }
}

impl From<(StatusCode, String)> for QueryHttpError {
    fn from((status, body): (StatusCode, String)) -> Self {
        let retry_after_secs = (status == StatusCode::SERVICE_UNAVAILABLE).then_some(1);
        Self {
            status,
            body,
            retry_after_secs,
        }
    }
}

impl IntoResponse for QueryHttpError {
    fn into_response(self) -> Response {
        let mut resp = (self.status, self.body).into_response();
        if let Some(secs) = self.retry_after_secs {
            if let Ok(val) = header::HeaderValue::from_str(&secs.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
        }
        resp
    }
}

pub(crate) fn attach_service_desc_link(
    ds: &str,
    result: Result<Response, (StatusCode, String)>,
) -> Response {
    let mut resp = match result {
        Ok(r) => r,
        Err(e) => QueryHttpError::from(e).into_response(),
    };
    let link = format!("</dataset/{ds}/service-description>; rel=\"service-desc\"");
    if let Ok(val) = header::HeaderValue::from_str(&link) {
        resp.headers_mut().insert(header::LINK, val);
    }
    resp
}

async fn query_get<D>(
    method: axum::http::Method,
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    pm: Option<axum::extract::Extension<rena_storage::rls::PrincipalMarkings>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let head_only = method == axum::http::Method::HEAD;
    let result = if !crate::protocol_dataset::has_query_param(raw.as_deref()) {
        crate::service_desc::service_description_response(st, ds.clone(), headers).await
    } else {
        match crate::protocol_dataset::parse(raw.as_deref(), None, false) {
            Ok(request) => {
                let accept = accept_header(&headers);
                let accept_encoding = accept_encoding_header(&headers);
                run_query_guarded(
                    st,
                    ds.clone(),
                    request.query,
                    accept,
                    accept_encoding,
                    head_only,
                    request.options,
                    pm.map(|axum::extract::Extension(p)| p),
                )
                .await
            }
            Err(e) => Err(e),
        }
    };
    attach_service_desc_link(&ds, result)
}

/// 批 BZ（ADR-BZ2）：version 参数解析——钉扎票 id（u64）精确文案 400
pub(crate) fn parse_version_param(v: &str) -> Result<u64, (StatusCode, String)> {
    v.parse::<u64>().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            format!("version 参数须为钉扎票 id（u64，由 POST /dataset/{{ds}}/pins 颁发）：{v}"),
        )
    })
}

async fn query_post<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    pm: Option<axum::extract::Extension<rena_storage::rls::PrincipalMarkings>>,
    body: String,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let result = match headers
        .get(header::CONTENT_TYPE)
        .map(|v| {
            v.to_str()
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Content-Type 非有效 ASCII".to_string(),
                    )
                })
                .and_then(negotiate::parse_content_type)
        })
        .transpose()
    {
        Ok(parsed_ct) => {
            let is_form = parsed_ct
                .as_ref()
                .is_some_and(|ct| ct.essence == "application/x-www-form-urlencoded");
            let ct_version = parsed_ct.and_then(|ct| ct.version);
            match crate::protocol_dataset::parse(raw.as_deref(), Some(&body), is_form) {
                Ok(mut request) => {
                    request.options.ct_version = ct_version;
                    let accept = accept_header(&headers);
                    let accept_encoding = accept_encoding_header(&headers);
                    run_query_guarded(
                        st,
                        ds.clone(),
                        request.query,
                        accept,
                        accept_encoding,
                        false,
                        request.options,
                        pm.map(|axum::extract::Extension(p)| p),
                    )
                    .await
                }
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    attach_service_desc_link(&ds, result)
}

/// 批 BJ（ADR-BJ2，R2）：CPU 密集请求执行移入阻塞线程池。查询执行是纯
/// CPU 同步代码，旧形态直接跑在 tokio worker 线程上：重查询占死 worker
/// 饿死同线程的 I/O 轮询（accept/keep-alive 延迟），且 worker 数 = 核数、
/// CPU 任务不让出——多并发无法获得超出 worker 数的执行并行度。
/// spawn_blocking 专用阻塞池（缺省上限 512 线程）承载查询/update/GSP 执行，
/// runtime 恢复响应。
pub(crate) async fn run_blocking<F, T>(f: F) -> Result<T, (StatusCode, String)>
where
    F: FnOnce() -> Result<T, (StatusCode, String)> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(f).await {
        Ok(out) => out,
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("blocking 任务 join 失败: {e}"),
        )),
    }
}

/// 批 BJ（ADR-BJ4，工单 R3）：查询带护栏执行——spawn_blocking 线程上设置
/// 线程局部 QueryGuard（墙钟/取消/行配额三检，ExecCtx::row_checkpoint 每
/// 1024 物化行硬检——含 count-all 纯扫型），异步侧挂 CancelOnDrop 守卫：
/// handler future 被提前 drop（hyper 连接断开清理请求任务）→ cancel 置位 →
/// 阻塞任务下一个检查点终止，CPU/内存随之中止（工单 R3③ 的「无残留爬升」）。
/// 注：axum/hyper 对「请求体已读完 + 响应未产出」的断连不保证 drop
/// handler future——该场景由墙钟兜底（上限内必终止）；两者叠加覆盖全部
/// 断连窗口（ADR-BJ4 详注）。
#[allow(clippy::too_many_arguments)]
async fn run_query_guarded<D>(
    st: AppState<D>,
    ds: String,
    sparql: String,
    accept: Option<String>,
    accept_encoding: Option<String>,
    head_only: bool,
    options: QueryOptions,
    principal: Option<rena_storage::rls::PrincipalMarkings>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    // `#148`（H10）：在 spawn_blocking 排队与全局内存池准入之前，先核验目标库存在性并锁定同一 Arc<D>，
    // 保证满池下 OPTIONS -> 401 -> 403 -> 404 严格优先于 503！
    // 同时对提前返回的未注册/异常库查错路径保留 `ds="-"` 查询耗时直方图记账（int045）。
    let guard_start = observability::query_timer_start();
    let dataset = match st.dataset_arc(&ds) {
        Ok(Some(d)) => d,
        Ok(None) => {
            observability::record_query_duration("-", guard_start.elapsed());
            return Err((StatusCode::NOT_FOUND, format!("dataset not found: {ds}")));
        }
        Err(m) => {
            observability::record_query_duration("-", guard_start.elapsed());
            return Err((StatusCode::INTERNAL_SERVER_ERROR, m));
        }
    };
    // 非阻塞全局查询内存池准入：满池立即 503（由 attach_service_desc_link 附带 Retry-After: 1），不进排队也不构建 stats
    let memory_lease = st
        .global_query_memory_pool
        .try_acquire_lease()
        .map_err(|msg| (StatusCode::SERVICE_UNAVAILABLE, msg))?;

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_in = Arc::clone(&cancel);
    let max_ms = st.max_query_ms;
    // 批 BP：有效行配额 = 行配额与内存配额（估算换算）取 min（0=全关）
    let max_records = st.effective_max_query_records();
    let handle = tokio::task::spawn_blocking(move || {
        let timeout_ms = if max_ms > 0 {
            max_ms
        } else {
            rena_sparql::exec::physical::MAX_EXEC_WALLCLOCK.as_millis() as u64
        };
        let deadline = rena_sparql::exec::physical::WallInstant::now()
            + std::time::Duration::from_millis(timeout_ms);
        let max_records = if max_records > 0 {
            max_records
        } else {
            rena_sparql::exec::guard::DEFAULT_MAX_QUERY_RECORDS
        };
        let _guard =
            rena_sparql::exec::guard::set_query_guard(rena_sparql::exec::guard::QueryGuard {
                deadline,
                timeout_ms,
                cancel: Some(cancel_in),
                max_records,
                memory_lease,
            });
        run_query_with_dataset(
            &ds,
            dataset,
            &sparql,
            &st,
            accept.as_deref(),
            accept_encoding.as_deref(),
            head_only,
            options,
            principal.as_ref(),
        )
    });
    struct CancelOnDrop {
        cancel: Arc<AtomicBool>,
        armed: bool,
    }
    impl CancelOnDrop {
        fn disarm(&mut self) {
            self.armed = false;
        }
    }
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            if self.armed {
                self.cancel.store(true, Ordering::Relaxed);
            }
        }
    }
    let mut cg = CancelOnDrop {
        cancel,
        armed: true,
    };
    match handle.await {
        Ok(Ok(resp)) => {
            cg.disarm();
            Ok(resp)
        }
        Ok(Err(err)) => Err(err),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("query 任务 join 失败: {e}"),
        )),
    }
}

/// 合并请求中全部 `Accept` 头（RFC 9110 §5.3 多头等价逗号拼接）
fn accept_header(headers: &HeaderMap) -> Option<String> {
    negotiate::combined_header(headers, header::ACCEPT)
}

/// 合并请求中全部 `Accept-Encoding` 头（RFC 9110 §5.3 多头等价逗号拼接）
fn accept_encoding_header(headers: &HeaderMap) -> Option<String> {
    negotiate::combined_header(headers, header::ACCEPT_ENCODING)
}

/// 查询执行主体（泛型 D：execute_query 泛型实参自动推导，D: Dataset 满足）。
/// 批 H T6（ADR-H7 表第 2/3 行）：外壳统一计时——延迟直方图计全样本
/// （含解析/执行失败，「请求处理耗时」语义诚实）；query_total 在 impl 内
/// parse 成功后记账（form label 此时方可知，不伪造未知 form）。
/// ds label 经 ds_label_for 归一（双审 I-1：未注册一律 "-"，防任意客户端
/// 以随机 dataset 名制造无界 Prometheus series）
#[allow(clippy::too_many_arguments)]
fn run_query_with_dataset<D>(
    ds: &str,
    dataset: Arc<D>,
    sparql: &str,
    st: &AppState<D>,
    accept: Option<&str>,
    accept_encoding: Option<&str>,
    head_only: bool,
    options: QueryOptions,
    principal: Option<&rena_storage::rls::PrincipalMarkings>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let start = observability::query_timer_start();
    let mut telemetry_handed_off = false;
    let (res, form_opt, ds_registered) = run_query_for_dataset(
        ds,
        dataset,
        sparql,
        st,
        accept,
        accept_encoding,
        head_only,
        options,
        principal,
        Some((start, &mut telemetry_handed_off)),
    );
    if !telemetry_handed_off {
        let ds_label = if ds_registered { ds } else { "-" };
        let elapsed = start.elapsed();
        observability::record_slow_query(st.slow_query_ms, elapsed, form_opt, sparql);
        if let Some(form) = form_opt {
            observability::record_query(ds_label, form, elapsed);
        } else {
            observability::record_query_duration(ds_label, elapsed);
        }
    }
    res
}

#[inline]
fn accept_has_version_param(accept: Option<&str>) -> bool {
    accept.is_some_and(|a| {
        a.as_bytes()
            .windows(7)
            .any(|w| w.eq_ignore_ascii_case(b"version"))
    })
}

fn take_handed_off_telemetry(
    stream_telemetry: &mut Option<stream_resp::QueryTelemetryGuard>,
    handed_off_flag: Option<&mut bool>,
) {
    match stream_telemetry.take() {
        Some(mut g) => g.disarm(),
        None => {
            if let Some(flag) = handed_off_flag {
                *flag = true;
            }
        }
    }
}

fn version_profile_tag(v: Option<SparqlVersionProfile>) -> u8 {
    match v {
        None => 0,
        Some(SparqlVersionProfile::V1_1) => 1,
        Some(SparqlVersionProfile::V1_2Basic) => 2,
        Some(SparqlVersionProfile::V1_2) => 3,
    }
}

fn format_select_or_ask_result(
    res: QueryResult,
    vars: &[String],
    accept: Option<&str>,
    encoding: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    match res {
        QueryResult::Select(rows) => {
            let pre_out =
                negotiate::negotiate_result_for_caps(accept, TermCapabilities::default())?.0;
            let out = if accept_has_version_param(accept) {
                negotiate::negotiate_result_for_caps(
                    accept,
                    TermCapabilities::from_bindings(&rows),
                )?
                .0
            } else {
                pre_out
            };
            select_response(&out, vars.to_vec(), rows, encoding, head_only)
        }
        QueryResult::Ask(b) => {
            let out = negotiate::negotiate_result(accept)?;
            ask_response(&out, b, encoding, head_only)
        }
        _ => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "compiled plan produced unexpected form".to_string(),
        )),
    }
}

fn exec_compiled_and_respond<D>(
    dataset: &D,
    plan: &rena_sparql::exec::CompiledSelectAskPlan,
    accept: Option<&str>,
    encoding: EncodingDecision,
    head_only: bool,
    cfg: &ExecConfig,
    telemetry: &mut Option<stream_resp::QueryTelemetryGuard>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset,
    D::G: Send + Sync + 'static,
{
    if plan.is_ask {
        negotiate::negotiate_result(accept)?;
    } else {
        let (out, _) = negotiate::negotiate_result_for_caps(accept, TermCapabilities::default())?;
        if !plan.needs_hnsw && !accept_has_version_param(accept) {
            let g = dataset
                .default_graph()
                .map_err(|e| query_error_response(QueryError::from_storage(e)))?;
            let stream = rena_sparql::exec::open_compiled_select_stream(g, plan, cfg)
                .map_err(query_error_response)?;
            return select_stream_response(&out, stream, encoding, head_only, telemetry);
        }
    }
    let res = rena_sparql::exec::execute_compiled_select_ask(dataset, plan, cfg)
        .map_err(query_error_response)?;
    format_select_or_ask_result(res, &plan.vars, accept, encoding, head_only)
}

#[cfg_attr(not(test), allow(dead_code))]
fn run_query_impl<D>(
    ds: &str,
    sparql: &str,
    st: &AppState<D>,
    accept: Option<&str>,
    accept_encoding: Option<&str>,
    head_only: bool,
    options: QueryOptions,
) -> (
    Result<Response, (StatusCode, String)>,
    Option<&'static str>,
    bool,
)
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = match st.dataset_arc(ds) {
        Ok(Some(dataset)) => dataset,
        Ok(None) => {
            return (
                Err((StatusCode::NOT_FOUND, format!("dataset not found: {ds}"))),
                None,
                false,
            )
        }
        Err(message) => {
            return (
                Err((StatusCode::INTERNAL_SERVER_ERROR, message)),
                None,
                false,
            )
        }
    };
    run_query_for_dataset(
        ds,
        dataset,
        sparql,
        st,
        accept,
        accept_encoding,
        head_only,
        options,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_query_for_dataset<D>(
    ds: &str,
    dataset: Arc<D>,
    sparql: &str,
    st: &AppState<D>,
    accept: Option<&str>,
    accept_encoding: Option<&str>,
    head_only: bool,
    options: QueryOptions,
    principal: Option<&rena_storage::rls::PrincipalMarkings>,
    telemetry_ctx: Option<(std::time::Instant, &mut bool)>,
) -> (
    Result<Response, (StatusCode, String)>,
    Option<&'static str>,
    bool,
)
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let rls_filter: Option<Arc<dyn rena_storage::rls::CompiledSnapshotFilter>> =
        match (st.rls_port.as_ref(), principal) {
            (Some(port), Some(pm)) => match dataset.default_graph() {
                Ok(g) => match port.plan_read_for_graph(&g, Arc::as_ptr(&dataset) as usize, ds, pm)
                {
                    Ok(rena_storage::rls::RlsReadPlan::UnrestrictedPassThrough) => None,
                    Ok(rena_storage::rls::RlsReadPlan::Enforced(filter)) => Some(filter),
                    Err(e) => {
                        return (
                            Err((
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("RLS policy error: {e}"),
                            )),
                            None,
                            true,
                        );
                    }
                },
                Err(e) => {
                    return (
                        Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                        None,
                        true,
                    )
                }
            },
            _ => None,
        };
    let QueryOptions {
        explain,
        analyze,
        version,
        ct_version,
        dataset: protocol_dataset,
    } = options;
    let encoding = if !explain && !analyze {
        match negotiate::negotiate_encoding(accept_encoding) {
            Ok(dec) => dec,
            Err(e) => return (Err(e), None, true),
        }
    } else {
        EncodingDecision::default()
    };
    let can_cache_plan = rls_filter.is_none()
        && !explain
        && !analyze
        && version.is_none()
        && st.reasoner != Some(crate::state::ReasonerConfig::OwlQl);
    let union_default = st
        .union_default_graphs
        .read()
        .map(|u| u.contains(ds))
        .unwrap_or(false);
    let (stats_arc, stats_version) = st.resolve_stats_versioned_for(ds, &dataset);
    let plan_key = if can_cache_plan {
        let acc_v = if ct_version.is_none() {
            negotiate::accept_query_version(accept)
        } else {
            None
        };
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let stats_ptr = Arc::as_ptr(&stats_arc) as usize;
        let ct_tag = version_profile_tag(ct_version);
        let acc_tag = version_profile_tag(acc_v);
        if let Some(plan) = st.plan_cache_get_ref(
            ds,
            dataset_ptr,
            stats_ptr,
            stats_version,
            union_default,
            ct_tag,
            acc_tag,
            protocol_dataset.as_ref(),
            sparql,
        ) {
            let query_state = if plan.needs_hnsw || plan.needs_custom_fn {
                Some(std::sync::Arc::new(st.for_query(ds, Arc::clone(&dataset))))
            } else {
                None
            };
            let custom_fn = if plan.needs_custom_fn {
                query_state.as_ref().map(|qs| {
                    std::sync::Arc::new(crate::ec_http::EcFnResolver {
                        state: std::sync::Arc::clone(qs),
                        ds: ds.to_string(),
                    })
                        as std::sync::Arc<dyn rena_sparql::exec::CustomFnResolver + Send + Sync>
                })
            } else {
                None
            };
            let embedding_index = if plan.needs_hnsw {
                query_state.as_ref().map(|qs| {
                    let hnsw_state = std::sync::Arc::clone(qs);
                    let hnsw_ds = ds.to_string();
                    std::sync::Arc::new(
                        move |g: &rena_sparql::algebra::GraphName, field: &str, dim: usize| {
                            hnsw_state.resolve_hnsw(&hnsw_ds, g, field, dim)
                        },
                    )
                        as std::sync::Arc<rena_sparql::exec::physical::HnswIndexProvider>
                })
            } else {
                None
            };
            let cfg = ExecConfig {
                union_default,
                prebound: None,
                custom_fn,
                embedding_index,
                score_registry: if plan.needs_score {
                    st.score_registry.clone()
                } else {
                    None
                },
                stats: None,
                score_stats_sink: None,
                score_cache_probe: if plan.needs_score {
                    st.score_cache_probe.clone()
                } else {
                    None
                },
                service_executor: if plan.needs_service {
                    st.service_executor.clone()
                } else {
                    None
                },
                disable_wcoj: false,
            };
            let form: &'static str = if plan.is_ask { "ask" } else { "select" };
            let (mut stream_telemetry, handed_flag) = match (plan.is_ask, telemetry_ctx) {
                (false, Some((start, handed))) => (
                    Some(stream_resp::QueryTelemetryGuard::new(
                        ds.to_string(),
                        form,
                        sparql.to_string(),
                        st.slow_query_ms,
                        start,
                    )),
                    Some(handed),
                ),
                _ => (None, None),
            };
            let resp = exec_compiled_and_respond(
                dataset.as_ref(),
                &plan,
                accept,
                encoding,
                head_only,
                &cfg,
                &mut stream_telemetry,
            );
            take_handed_off_telemetry(&mut stream_telemetry, handed_flag);
            return (resp, Some(form), true);
        }
        Some(crate::state::PlanCacheKey {
            ds: ds.to_string(),
            dataset_ptr,
            stats_ptr,
            stats_version,
            union_default,
            ct_version_tag: ct_tag,
            accept_version_tag: acc_tag,
            protocol_dataset_key: protocol_dataset
                .as_ref()
                .map(|d| (d.default.clone(), d.named.clone())),
            rls_fingerprint: None,
            sparql: sparql.to_string(),
        })
    } else {
        None
    };
    let query_state = std::sync::Arc::new(st.for_query(ds, Arc::clone(&dataset)));
    let mut cfg = build_exec_config_with_stats_arc(
        std::sync::Arc::clone(&query_state),
        ds,
        union_default,
        std::sync::Arc::clone(&stats_arc),
    );
    if rls_filter.is_some() {
        cfg.stats = None;
        cfg.embedding_index = None;
        cfg.custom_fn = None;
    }

    let parse_profile = ct_version.unwrap_or(SparqlVersionProfile::V1_2);
    let mut q = match parse_query_with_version(sparql, parse_profile) {
        Ok(q) => q,
        Err(e) => return (Err(query_error_response(e)), None, true),
    };
    if ct_version.is_none() && matches!(q.form, QueryForm::Select { .. } | QueryForm::Ask) {
        if let Some(acc_profile) = negotiate::accept_query_version(accept) {
            if acc_profile != SparqlVersionProfile::V1_2 {
                q = match parse_query_with_version(sparql, acc_profile) {
                    Ok(q) => q,
                    Err(e) => return (Err(query_error_response(e)), None, true),
                };
            }
        }
    }
    if let Some(dataset_override) = protocol_dataset {
        // Protocol selection is the complete dataset, overriding both FROM lists.
        // The omitted default/named side stays empty even when union is enabled.
        q.dataset = dataset_override;
    }
    // ADR-H7 form label（select/ask/construct/describe 四值静态枚举，基数有界）
    let form: &'static str = match &q.form {
        QueryForm::Select { .. } => "select",
        QueryForm::Ask => "ask",
        QueryForm::Construct { .. } => "construct",
        QueryForm::Describe { .. } => "describe",
    };

    let (mut stream_telemetry, handed_flag) = match (form, telemetry_ctx) {
        ("select", Some((start, handed))) if !explain && !analyze => (
            Some(stream_resp::QueryTelemetryGuard::new(
                ds.to_string(),
                form,
                sparql.to_string(),
                st.slow_query_ms,
                start,
            )),
            Some(handed),
        ),
        _ => (None, None),
    };

    if let Some(key) = plan_key {
        if matches!(q.form, QueryForm::Select { .. } | QueryForm::Ask) {
            match rena_sparql::exec::compile_select_ask_plan(&q, &cfg) {
                Ok(Some(plan)) => {
                    let plan = Arc::new(plan);
                    st.plan_cache_insert(key, Arc::clone(&plan));
                    let resp = exec_compiled_and_respond(
                        dataset.as_ref(),
                        &plan,
                        accept,
                        encoding,
                        head_only,
                        &cfg,
                        &mut stream_telemetry,
                    );
                    take_handed_off_telemetry(&mut stream_telemetry, handed_flag);
                    return (resp, Some(form), true);
                }
                Ok(None) => {}
                Err(e) => {
                    take_handed_off_telemetry(&mut stream_telemetry, None);
                    return (Err(query_error_response(e)), Some(form), true);
                }
            }
        }
    }

    if st.reasoner == Some(crate::state::ReasonerConfig::OwlQl) {
        let alg0 = match algebra::translate(&q) {
            Ok(a) => a,
            Err(e) => {
                take_handed_off_telemetry(&mut stream_telemetry, None);
                return (Err(query_error_response(e)), None, true);
            }
        };
        let tbox: Vec<rena_rdf::term::Quad> = if let Some(ref f) = rls_filter {
            let filtered = rena_storage::rls::RlsFilteredDataset {
                inner: dataset.as_ref(),
                filter: Arc::clone(f),
            };
            match filtered.default_graph() {
                Ok(g) => {
                    let quads: Vec<rena_rdf::term::Quad> =
                        rena_storage::Graph::quads(&g, None, None, None).collect();
                    if let Some(err) = rena_storage::Graph::take_scan_error(&g) {
                        take_handed_off_telemetry(&mut stream_telemetry, None);
                        return (
                            Err((
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("storage scan error: {err}"),
                            )),
                            None,
                            true,
                        );
                    }
                    quads
                }
                Err(e) => {
                    take_handed_off_telemetry(&mut stream_telemetry, None);
                    return (
                        Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                        None,
                        true,
                    );
                }
            }
        } else {
            match dataset.default_graph() {
                Ok(g) => {
                    let quads: Vec<rena_rdf::term::Quad> =
                        rena_storage::Graph::quads(&g, None, None, None).collect();
                    if let Some(err) = rena_storage::Graph::take_scan_error(&g) {
                        take_handed_off_telemetry(&mut stream_telemetry, None);
                        return (
                            Err((
                                StatusCode::INTERNAL_SERVER_ERROR,
                                format!("storage scan error: {err}"),
                            )),
                            None,
                            true,
                        );
                    }
                    quads
                }
                Err(e) => {
                    take_handed_off_telemetry(&mut stream_telemetry, None);
                    return (
                        Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
                        None,
                        true,
                    );
                }
            }
        };
        let alg = crate::ql_http::ql_rewrite_algebra(&alg0, &tbox);
        let (out, f) = if let Some(ref flt) = rls_filter {
            let filtered = rena_storage::rls::RlsFilteredDataset {
                inner: dataset.as_ref(),
                filter: Arc::clone(flt),
            };
            run_query_post_parse(
                &q,
                Some(&alg),
                &filtered,
                accept,
                encoding,
                head_only,
                &cfg,
                explain,
                analyze,
                form,
                &mut stream_telemetry,
            )
        } else {
            run_query_post_parse(
                &q,
                Some(&alg),
                dataset.as_ref(),
                accept,
                encoding,
                head_only,
                &cfg,
                explain,
                analyze,
                form,
                &mut stream_telemetry,
            )
        };
        take_handed_off_telemetry(&mut stream_telemetry, handed_flag);
        return (out, f, true);
    }
    match version {
        None => {
            let (out, f) = if let Some(ref flt) = rls_filter {
                let filtered = rena_storage::rls::RlsFilteredDataset {
                    inner: dataset.as_ref(),
                    filter: Arc::clone(flt),
                };
                run_query_post_parse(
                    &q,
                    None,
                    &filtered,
                    accept,
                    encoding,
                    head_only,
                    &cfg,
                    explain,
                    analyze,
                    form,
                    &mut stream_telemetry,
                )
            } else {
                run_query_post_parse(
                    &q,
                    None,
                    dataset.as_ref(),
                    accept,
                    encoding,
                    head_only,
                    &cfg,
                    explain,
                    analyze,
                    form,
                    &mut stream_telemetry,
                )
            };
            take_handed_off_telemetry(&mut stream_telemetry, handed_flag);
            (out, f, true)
        }
        Some(tid) => {
            let pinned = match crate::version_http::PinnedDataset::pin(dataset.as_ref(), tid) {
                Ok(p) => p,
                Err(e) => {
                    take_handed_off_telemetry(&mut stream_telemetry, None);
                    return (Err(e), None, true);
                }
            };
            cfg.embedding_index = None;
            cfg.custom_fn = None;
            let (out, f) = if let Some(ref flt) = rls_filter {
                let filtered = rena_storage::rls::RlsFilteredDataset {
                    inner: &pinned,
                    filter: Arc::clone(flt),
                };
                run_query_post_parse(
                    &q,
                    None,
                    &filtered,
                    accept,
                    encoding,
                    head_only,
                    &cfg,
                    explain,
                    analyze,
                    form,
                    &mut stream_telemetry,
                )
            } else {
                run_query_post_parse(
                    &q,
                    None,
                    &pinned,
                    accept,
                    encoding,
                    head_only,
                    &cfg,
                    explain,
                    analyze,
                    form,
                    &mut stream_telemetry,
                )
            };
            take_handed_off_telemetry(&mut stream_telemetry, handed_flag);
            match out {
                Err((_, ref msg)) if msg.contains("pinned snapshot ticket not found") => (
                    Err((StatusCode::GONE, crate::version_http::gone_message(tid))),
                    f,
                    true,
                ),
                other => (other, f, true),
            }
        }
    }
}

/// 解析后执行段（批 BZ 抽取——普通/钉扎两臂共用：explain 计划面 +
/// 按 form 分派执行；泛型 D2 使 PinnedDataset 包装器与真实 dataset
/// 同一装配逻辑零双份）
#[allow(clippy::too_many_arguments)] // 批 CE：alg_pre 通道（QL 重写预翻译代数）——签名演化机械超阈，重构参数包不抵收益（仓内先例 executor.rs:311）
fn run_query_post_parse<D2>(
    q: &rena_sparql::ast::Query,
    alg_pre: Option<&Algebra>,
    dataset: &D2,
    accept: Option<&str>,
    encoding: EncodingDecision,
    head_only: bool,
    cfg: &ExecConfig,
    explain: bool,
    analyze: bool,
    form: &'static str,
    telemetry: &mut Option<stream_resp::QueryTelemetryGuard>,
) -> (Result<Response, (StatusCode, String)>, Option<&'static str>)
where
    D2: Dataset,
    D2::G: Send + Sync + 'static,
{
    // 批 BA（ADR-BA3）：?explain=true → 计划 JSON（不执行——静态计划树，
    // optimize→plan→rewrite 双 pass 后形态；EXPLAIN ANALYZE 运行时面归后续）
    if explain {
        let alg_buf;
        let alg = match alg_pre {
            Some(a) => a,
            None => {
                alg_buf = match rena_sparql::algebra::translate(q) {
                    Ok(a) => a,
                    Err(e) => return (Err(query_error_response(e)), None),
                };
                &alg_buf
            }
        };
        // 批 BB（ADR-BB3）：analyze=true → 执行收集运行时统计（计划+score_calls）
        if analyze {
            return match rena_sparql::exec::explain_analyze(dataset, alg, cfg) {
                Ok(json) => (
                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(axum::body::Body::from(json))
                        .unwrap()),
                    Some(form),
                ),
                Err(e) => (Err(query_error_response(e)), Some(form)),
            };
        }
        return match rena_sparql::exec::explain_plan(dataset, alg, cfg) {
            Ok(json) => (
                Ok(Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(axum::body::Body::from(json))
                    .unwrap()),
                Some(form),
            ),
            Err(e) => (Err(query_error_response(e)), Some(form)),
        };
    }
    let result = run_query_dispatch(
        q, alg_pre, dataset, accept, encoding, head_only, cfg, telemetry,
    );
    (result, Some(form))
}

/// 批 AP（ADR-AP2）：ExecConfig 组装单源（union 开关点检 + HNSW 缓存注入
/// ——原 run_query_impl 内联段抽出，行为逐字不变；消费方 = 查询主路径 +
/// OAG tools DataTool 调用）。D 加 'static——ExecConfig 注入闭包
/// （Arc<dyn Fn> 缺省 'static）捕获 AppState<D> 的编译期要求。
/// 批 BS（ADR-BS3）：custom_fn 注入 EcFnResolver（rena:holdsAt/
/// happenedBefore/intervalOverlap 三函数——resolver 仅对三函数 knows，
/// 其余 IRI 维持 UnknownFunction 静态拒绝；无 EC 数据时索引构建为空集，
/// 普通查询路径零行为变化，INT-200 锁）。Send + Sync 为
/// `dyn CustomFnResolver + Send + Sync` trait 对象的 upcast 要求
pub(crate) fn build_exec_config<D>(st: &AppState<D>, ds: &str) -> ExecConfig
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    build_exec_config_arc(std::sync::Arc::new(st.clone()), ds)
}

pub(crate) fn build_exec_config_arc<D>(st: std::sync::Arc<AppState<D>>, ds: &str) -> ExecConfig
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let union_default = st
        .union_default_graphs
        .read()
        .map(|u| u.contains(ds))
        .unwrap_or(false);
    let stats = st.resolve_stats(ds);
    build_exec_config_with_stats_arc(st, ds, union_default, stats)
}

fn build_exec_config_with_stats_arc<D>(
    st: std::sync::Arc<AppState<D>>,
    ds: &str,
    union_default: bool,
    stats: std::sync::Arc<rena_sparql::optimize::MemStatsProvider>,
) -> ExecConfig
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let hnsw_state = std::sync::Arc::clone(&st);
    let hnsw_ds = ds.to_string();
    let ec_ds = ds.to_string();
    ExecConfig {
        union_default,
        prebound: None,
        custom_fn: Some(std::sync::Arc::new(crate::ec_http::EcFnResolver {
            state: std::sync::Arc::clone(&st),
            ds: ec_ds,
        })),
        embedding_index: Some(std::sync::Arc::new(
            move |g: &rena_sparql::algebra::GraphName, field: &str, dim: usize| {
                hnsw_state.resolve_hnsw(&hnsw_ds, g, field, dim)
            },
        )),
        score_registry: st.score_registry.clone(),
        stats: Some(stats),
        score_stats_sink: None,
        score_cache_probe: st.score_cache_probe.clone(),
        service_executor: st.service_executor.clone(),
        disable_wcoj: false,
    }
}

/// 按 QueryForm 分派执行 + 序列化（run_query_impl 的尾部，T6 拆分为 metrics
/// 记账让位——行为语义零改动；批 I T2：执行统一走 `execute_query_with_config`
/// 入口，`cfg` 由调用方按数据集开关集组好传入）。
/// 批 AF（ADR-AF1）：Accept 协商前置到执行前——406 fail-fast 不空跑重查询；
/// SELECT/ASK 走结果四出口面，CONSTRUCT/DESCRIBE 走 RDF 六格式面
#[allow(clippy::too_many_arguments)]
fn run_query_dispatch<D>(
    q: &rena_sparql::ast::Query,
    alg_pre: Option<&Algebra>,
    dataset: &D,
    accept: Option<&str>,
    encoding: EncodingDecision,
    head_only: bool,
    cfg: &ExecConfig,
    telemetry: &mut Option<stream_resp::QueryTelemetryGuard>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset,
    D::G: Send + Sync + 'static,
{
    // 批 CE（P2 #9 QL）：alg_pre = 预翻译（+重写）代数——None = 本函数翻译
    //（现状路径）；Some = 调用方已翻译（QL 重写面——翻译与重写同一份代数，
    // 不二次翻译丢重写）
    match &q.form {
        QueryForm::Select { .. } => {
            let (pre_out, _) =
                negotiate::negotiate_result_for_caps(accept, TermCapabilities::default())?;
            let vars = q.select_projection_vars().ok_or_else(|| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "select form must yield projection vars".to_string(),
                )
            })?;
            let alg_owned;
            let alg = match alg_pre {
                Some(a) => a,
                None => {
                    alg_owned = algebra::translate(q).map_err(query_error_response)?;
                    &alg_owned
                }
            };
            if !accept_has_version_param(accept) {
                let g = dataset
                    .default_graph()
                    .map_err(|e| query_error_response(QueryError::from_storage(e)))?;
                if let Some(stream) =
                    rena_sparql::exec::open_algebra_select_stream(g, alg, vars.clone(), cfg)
                        .map_err(query_error_response)?
                {
                    return select_stream_response(
                        &pre_out, stream, encoding, head_only, telemetry,
                    );
                }
            }
            match execute_query_with_config(dataset, alg, cfg).map_err(query_error_response)? {
                QueryResult::Select(rows) => {
                    // 仅当 Accept 显式携带 version= 参数时才扫描结果集能力，避免对 15k+ 行做无谓全扫
                    let out = if accept_has_version_param(accept) {
                        negotiate::negotiate_result_for_caps(
                            accept,
                            TermCapabilities::from_bindings(&rows),
                        )?
                        .0
                    } else {
                        pre_out
                    };
                    select_response(&out, vars, rows, encoding, head_only)
                }
                _ => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "select form must yield Select result".to_string(),
                )),
            }
        }
        QueryForm::Ask => {
            let out = negotiate::negotiate_result(accept)?;
            let alg_owned;
            let alg = match alg_pre {
                Some(a) => a,
                None => {
                    alg_owned = algebra::translate(q).map_err(query_error_response)?;
                    &alg_owned
                }
            };
            match execute_query_with_config(dataset, alg, cfg).map_err(query_error_response)? {
                QueryResult::Ask(b) => ask_response(&out, b, encoding, head_only),
                _ => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "ask form must yield Ask result".to_string(),
                )),
            }
        }
        QueryForm::Construct { .. } | QueryForm::Describe { .. } => {
            let _ = negotiate::negotiate_rdf_for_caps(accept, TermCapabilities::default())?;
            let alg_owned;
            let alg = match alg_pre {
                Some(a) => a,
                None => {
                    alg_owned = algebra::translate(q).map_err(query_error_response)?;
                    &alg_owned
                }
            };
            match execute_query_with_config(dataset, alg, cfg).map_err(query_error_response)? {
                QueryResult::Construct(quads) | QueryResult::Describe(quads) => {
                    rdf_response_owned(quads, accept, encoding, head_only)
                }
                _ => Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "construct/describe form must yield RDF result".to_string(),
                )),
            }
        }
    }
}

/// SELECT 结果 → 协商出口响应（#153：1024 B 前缀预探测 + 受控 spawn_blocking 有界流式响应，覆盖全部 7 出口）
fn result_out_spec(out: &ResultOut) -> (&'static str, Option<SelectTextFormat>) {
    match out {
        ResultOut::Json => (SPARQL_RESULTS_JSON, Some(SelectTextFormat::JsonPretty)),
        ResultOut::JsonCompact => (SPARQL_RESULTS_JSON, Some(SelectTextFormat::JsonCompact)),
        ResultOut::Xml => (SPARQL_RESULTS_XML, Some(SelectTextFormat::Xml)),
        ResultOut::Csv => (CSV, Some(SelectTextFormat::Csv)),
        ResultOut::Tsv => (TSV, Some(SelectTextFormat::Tsv)),
        ResultOut::JsonCompactVnd => (SPARQL_RESULTS_JSON_VND, Some(SelectTextFormat::JsonCompact)),
        ResultOut::Binary => (SPARQL_RESULTS_BIN, None),
    }
}

fn select_response(
    out: &ResultOut,
    vars: Vec<String>,
    rows: Vec<Bindings>,
    encoding: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    match result_out_spec(out) {
        (content_type, Some(fmt)) => stream_resp::build_select_text_response(
            content_type,
            fmt,
            vars,
            rows,
            encoding,
            head_only,
        ),
        (content_type, None) => {
            stream_resp::build_select_bin_response(content_type, vars, rows, encoding, head_only)
        }
    }
}

fn select_stream_response<G>(
    out: &ResultOut,
    stream: rena_sparql::exec::SelectRowStream<G>,
    encoding: EncodingDecision,
    head_only: bool,
    telemetry: &mut Option<stream_resp::QueryTelemetryGuard>,
) -> Result<Response, (StatusCode, String)>
where
    G: rena_storage::Graph + Send + Sync + 'static,
{
    match result_out_spec(out) {
        (content_type, Some(fmt)) => stream_resp::build_select_text_stream_response(
            content_type,
            fmt,
            stream,
            encoding,
            head_only,
            telemetry,
            query_error_response,
        ),
        (content_type, None) => stream_resp::build_select_bin_stream_response(
            content_type,
            stream,
            encoding,
            head_only,
            telemetry,
            query_error_response,
        ),
    }
}

/// ASK 结果 → 协商出口响应（同批 AF + #153 全部 7 出口，经 build_buffer_response 处理压缩与 HEAD）
fn ask_response(
    out: &ResultOut,
    b: bool,
    encoding: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let (content_type, raw) = match out {
        ResultOut::Json => (
            SPARQL_RESULTS_JSON,
            to_ask_json_string_pretty(b).into_bytes(),
        ),
        ResultOut::JsonCompact => (
            SPARQL_RESULTS_JSON,
            to_ask_json_string_compact(b).into_bytes(),
        ),
        ResultOut::Xml => (SPARQL_RESULTS_XML, to_ask_xml(b).into_bytes()),
        ResultOut::Csv => (CSV, to_ask_csv(b).into_bytes()),
        ResultOut::Tsv => (TSV, to_ask_tsv(b).into_bytes()),
        ResultOut::JsonCompactVnd => (
            SPARQL_RESULTS_JSON_VND,
            to_ask_json_string_compact(b).into_bytes(),
        ),
        ResultOut::Binary => (SPARQL_RESULTS_BIN, encode_ask_bin(b)),
    };
    stream_resp::build_buffer_response(content_type, raw, encoding, head_only)
}

/// Service Description 专用 RDF 响应（M1：无参 Service Description 保持现行行为不变）
pub(crate) fn rdf_response(
    quads: &[rena_rdf::Quad],
    accept: Option<&str>,
) -> Result<Response, (StatusCode, String)> {
    let sanitized = crate::bnode_sanitize::sanitize_quads_if_needed(quads)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let negotiated = negotiate::negotiate_rdf_for_caps(
        accept,
        TermCapabilities::from_quads(sanitized.as_ref()),
    )?;
    let (content_type, serializer): (&'static str, &dyn rena_rdf::serializer::RdfSerializer) =
        match negotiated.out {
            RdfOut::Turtle => (
                TURTLE,
                &rena_rdf::serializer::turtle_star::TurtleStarSerializer,
            ),
            RdfOut::NTriples => (
                N_TRIPLES,
                &rena_rdf::serializer::ntriples_star::NTriplesStarSerializer,
            ),
            RdfOut::RdfXml => (RDF_XML, &rena_rdf::serializer::rdfxml::RdfXmlSerializer),
            RdfOut::JsonLd => (JSON_LD, &rena_rdf::serializer::jsonld::JsonLdSerializer),
            RdfOut::TriG => (TRIG, &rena_rdf::serializer::trig_star::TriGStarSerializer),
            RdfOut::NQuads => (
                N_QUADS,
                &rena_rdf::serializer::nquads_star::NQuadsStarSerializer,
            ),
        };
    let mut buf = Vec::new();
    serializer
        .serialize(&mut sanitized.iter().cloned(), &mut buf)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let mut resp = Response::new(axum::body::Body::from(buf));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static(content_type),
    );
    resp.headers_mut()
        .insert(header::VARY, header::HeaderValue::from_static("Accept"));
    Ok(resp)
}

/// CONSTRUCT/DESCRIBE / GSP GET 结果 → RDF 序列化响应（#153 按所有权接入有界流式与压缩管线）
pub(crate) fn rdf_response_owned(
    quads: Vec<rena_rdf::Quad>,
    accept: Option<&str>,
    encoding: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let sanitized = crate::bnode_sanitize::sanitize_quads_if_needed(&quads)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let negotiated = negotiate::negotiate_rdf_for_caps(
        accept,
        TermCapabilities::from_quads(sanitized.as_ref()),
    )?;
    let owned_quads = match sanitized {
        std::borrow::Cow::Borrowed(_) => quads,
        std::borrow::Cow::Owned(v) => v,
    };
    rdf_response_out(owned_quads, negotiated, encoding, head_only)
}

/// RDF 出口响应（协商与版本/项能力门控已完成；接入 RDF 1.2 六格式流式/压缩出口）
fn rdf_response_out(
    quads: Vec<rena_rdf::Quad>,
    negotiated: NegotiatedRdf,
    encoding: EncodingDecision,
    head_only: bool,
) -> Result<Response, (StatusCode, String)> {
    let content_type: &'static str = match negotiated.out {
        RdfOut::Turtle => TURTLE,
        RdfOut::NTriples => N_TRIPLES,
        RdfOut::RdfXml => RDF_XML,
        RdfOut::JsonLd => JSON_LD,
        RdfOut::TriG => TRIG,
        RdfOut::NQuads => N_QUADS,
    };
    stream_resp::build_rdf_response_owned(quads, negotiated, content_type, encoding, head_only)
}

/// 错误码映射（接口文档 §错误码表）：语法/Unsupported/未知函数（静态性错误）→400；
/// 内部（Eval 运行时求值错误）→500（SPARQL 协议口径：静态性错误 400、
/// 求值错误 500；对齐 Jena/ARQ——批 J T1 评审修复 B-M-2/A-M-1，
/// 旧实现把未知函数归 Eval → 500）
/// （批 H T3：pub(crate) 供 update_http 复用同一映射——远程 LOAD 非 SILENT 的
/// 库级 Unsupported → 400 同此路径）
pub(crate) fn query_error_response(e: QueryError) -> (StatusCode, String) {
    match e {
        // 批 K T2：ResourceLimit（单查询超预算/超时/取消）同 400 族
        QueryError::Parse(_)
        | QueryError::Unsupported(_)
        | QueryError::UnknownFunction(_)
        | QueryError::ResourceLimit(_) => (StatusCode::BAD_REQUEST, e.to_string()),
        // `#148`（H10）：进程级全局查询内存池耗尽 → 503（QueryHttpError 自动附加 Retry-After: 1）
        // `#151`（V6-B06）：集群写结果不确定 → 503 Service Unavailable
        QueryError::GlobalMemoryExhausted(_) | QueryError::WriteOutcomeUncertain(_) => {
            (StatusCode::SERVICE_UNAVAILABLE, e.to_string())
        }
        // `#148`（H5）：存储冷读介质损坏 / 运行时求值错误 → 500
        QueryError::Eval(_) | QueryError::Storage(_) => {
            (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
    }
}

/// raw query 取参（批 H 深审补丁轮② I-1，shacl_http / srl_http 消费）：手解 `a=1&b=2`，
/// 键值均按 RFC 3986 query 组件语义解码（pct_decode_query——`+` 保留字面加号，
/// 不继承 form-urlencoded 的 `+`→空格惯例）；裸键（无 `=`）按空值处理；
/// 同名参数 last-wins（与 GSP parse_gsp_target 登记口径一致）；未知参数忽略
pub(crate) fn query_param(raw: &str, key: &str) -> Option<String> {
    let mut found = None;
    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if pct_decode_query(k) == key {
            found = Some(pct_decode_query(v));
        }
    }
    found
}

/// RFC 3986 query 组件百分号解码（批 H 深审补丁轮② I-1）：`%XX`→字节，
/// **`+` 保留字面加号**——query 组件不继承 form-urlencoded 的 `+`→空格惯例。
pub(crate) fn pct_decode_query(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let decoded = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok());
            match decoded {
                Some(b) => {
                    out.push(b);
                    i += 3;
                }
                None => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod final_review_tests {
    use super::*;
    use rena_storage::memory::{MemoryGraph, MemoryTx};
    use rena_storage::{MemoryDataset, StorageError, TenantId};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Barrier};

    struct BlockingDataset {
        inner: MemoryDataset,
        block_once: AtomicBool,
        entered: Arc<Barrier>,
        release: Arc<Barrier>,
    }

    impl Dataset for BlockingDataset {
        type G = MemoryGraph;
        type Tx = MemoryTx;

        fn tenant(&self) -> TenantId {
            self.inner.tenant()
        }

        fn default_graph(&self) -> Result<Self::G, StorageError> {
            if self.block_once.swap(false, Ordering::SeqCst) {
                self.entered.wait();
                self.release.wait();
            }
            self.inner.default_graph()
        }

        fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
            self.inner.begin_write()
        }

        fn committed_version(&self) -> Option<u64> {
            self.inner.committed_version()
        }
    }

    // 覆盖:终审阻断 #1/#7——查询开始后阻塞在存储读视图，注册表写锁仍可立即取得。
    #[test]
    fn run_query_clones_dataset_before_long_execution() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let dataset = BlockingDataset {
            inner: MemoryDataset::new(1),
            block_once: AtomicBool::new(true),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        };
        let mut datasets = HashMap::new();
        datasets.insert("default".to_string(), dataset);
        let state = AppState::new(datasets, Vec::new());
        let query_state = state.clone();
        let worker = std::thread::spawn(move || {
            run_query_impl(
                "default",
                "ASK { ?s ?p ?o }",
                &query_state,
                None,
                None,
                false,
                QueryOptions::default(),
            )
            .0
            .is_ok()
        });

        entered.wait();
        let registry_writable = state.datasets.try_write().is_ok();
        release.wait();
        let query_ok = worker.join().expect("query thread");
        assert!(
            registry_writable,
            "run_query_impl 不得在 default_graph/统计收集期间持注册表读锁"
        );
        assert!(query_ok);
    }
}
