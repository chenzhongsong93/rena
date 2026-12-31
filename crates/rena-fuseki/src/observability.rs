//! 可观测性（批 H T6；ADR-H6 traceId 自管不引 OTel/uuid；ADR-H7 metrics facade +
//! prometheus exporter；测试设计§3.2 INT-041~046 子集；接口文档错误码表
//! 「500 + traceId」）
//!
//! - **traceId 自管**：`{进程启动种子 hex}-{序号 hex}`——种子 = SystemTime 熵 ⊕
//!   pid 经 xorshift 混合（批 G 手写 xorshift「方法论落地非依赖引入」先例，
//!   不引 uuid crate 不引 OTel SDK；OTel Collector 对接是详设 §3.6.5 的 v2 形态，
//!   v1 文本日志 span + traceId 已满足「5xx 必带 traceId」）；
//! - **请求 span**：每请求一个 tracing span（method/path/dataset/traceId），
//!   TraceLayer（tower-http）叠加 HTTP 标准 span（status/latency）；
//!   subscriber init 在 rena serve（库/二进制职责分离，build_router 不 init）；
//! - **500 响应体注入**（红线 6 兼容处置，ADR-H6）：协议层 500 体 = 纯文本 +
//!   ` traceId=xxx` 后缀（Fuseki 错误体即纯文本形态）；JSON 体（管理端点）
//!   注入 `traceId` 字段——错误码表按端点层分级落实（T8 回刷补注）；
//! - **metrics 进程级单例（评审 I-6 钉死）**：facade 宏（counter!/histogram!）
//!   只写全局 recorder——若各 build_router 各自 build_recorder() 造 handle 而仅
//!   首个安装全局，第二个 Router 的 /$/metrics 渲染的是自己那个未安装的空
//!   recorder（handle 分裂陷阱，tests/metrics.rs 同进程 4 测试各 spawn 一个
//!   Router 必踩中）。故：进程级单例 recorder + 进程级共享 handle
//!   （OnceLock<PrometheusHandle>），build_router 幂等安装
//!   （set_global_recorder 仅首次生效），AppState 只持共享 handle 克隆；
//! - **索引命中率裁剪登记**（ADR-H7 表末行）：存储层无索引命中计数接口
//!   （Graph::quads 无统计回传），批 H 不伪造——Debt 登记（T8 台账锚），
//!   本模块不设伪指标；
//! - **ds label 基数归一（双审 I-1 防 DoS）**：业务指标的 `ds` label 若直传
//!   路径段，任意客户端请求 `/dataset/<随机名>/...` 即可无限制造 Prometheus
//!   series（label 基数无界 = DoS 面）。归一规则：**dataset 已注册才用真名，
//!   未注册一律静态值 `"-"`**（与 span dataset_of 的 `"-"` 缺省口径一致）——
//!   落点见 [`ds_label_for`] 与各 record_* 辅助注释；ADR-H7「label 基数有界」
//!   论证 = 注册表 key 集合 ∪ `{"-"}`，v1 无运行时注册端点故有界。

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use rena_storage::Dataset;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::Instrument;

use crate::state::AppState;

/// Prometheus exposition Content-Type（惯例版本号）
const EXPOSITION_CONTENT_TYPE: &str = "text/plain; version=0.0.4";

/// 500 体注入时的收集上限（防御：异常超大错误体不无限缓冲；
/// 正常 500 体为短错误文本，远低于此限）
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 查询延迟直方图 bucket（秒；Prometheus 惯例指数档，1ms~10s 覆盖
/// 内存引擎微秒级到磁盘引擎大批量查询区间；不设则 exporter 退化为
/// summary 分位数形态，与 ADR-H7「延迟直方图」指标面不符）
const LATENCY_BUCKETS: &[f64] = &[
    0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// 批 AR（ADR-AR4）：neurosym 延迟直方图专用 bucket（**毫秒制**——远程
/// scorer/embedding RTT 区间 1ms~10s；全局 LATENCY_BUCKETS 为秒制，不经
/// per-metric 覆盖则毫秒值全数落入首个秒制桶，直方图退化）
const NEUROSYM_LATENCY_MS_BUCKETS: &[f64] = &[
    1.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 2500.0, 5000.0, 10000.0,
];

// ---------------------------------------------------------------------------
// traceId 生成（ADR-H6：自管，不引 uuid/OTel）
// ---------------------------------------------------------------------------

/// 进程级 traceId 序号（每请求 +1；同种子下唯一）
static TRACE_SEQ: AtomicU64 = AtomicU64::new(0);
/// 进程启动种子（OnceLock 惰性初始化一次；SystemTime 熵 ⊕ pid 经 xorshift 混合）
static TRACE_SEED: OnceLock<u64> = OnceLock::new();

/// 进程启动种子（xorshift64 混合，批 G 手写先例；非密码学用途——
/// 目标仅为跨进程/跨重启的 traceId 命名空间区分，不需要随机性证明）
fn trace_seed() -> u64 {
    *TRACE_SEED.get_or_init(|| {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let mut x = nanos ^ ((std::process::id() as u64) << 32) | 0x9E37_79B9_7F4A_7C15;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    })
}

/// 下一个 traceId（`{种子 hex}-{序号 hex}`；int043 锁此格式）
pub fn next_trace_id() -> String {
    let seq = TRACE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{seq:x}", trace_seed())
}

/// 请求扩展中携带的 traceId（中间件注入；v1 消费点 = 500 体注入 + span 字段，
/// handler 直读扩展的接线位留给 v2 OTel 对接）
#[derive(Clone, Debug)]
pub struct TraceId(pub String);

// ---------------------------------------------------------------------------
// 请求中间件（traceId + 请求 span + rena_http_requests_total 统一记账）
// ---------------------------------------------------------------------------

/// traceId 中间件（`axum::middleware::from_fn` 挂载；ADR-H6）：
/// ①生成 traceId → ②request extensions 注入 → ③每请求一个 span
/// （method/path/dataset/traceId）→ ④出口统一记 rena_http_requests_total
/// {endpoint, status_class} → ⑤5xx 响应体注入 traceId。
/// 计数/计时横切面收敛于本层 + 各 handler 的业务指标点（ADR-H7 表），
/// 不在逐 handler 散落 http_requests 计数。
pub async fn trace_id_layer(mut req: Request, next: Next) -> Response {
    let trace_id = next_trace_id();
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let dataset = dataset_of(&path);
    let endpoint = endpoint_of(&path);
    req.extensions_mut().insert(TraceId(trace_id.clone()));
    // 每请求一个 span（ADR-H6：method/path/dataset + traceId 同 span 可关联日志）
    let span = tracing::info_span!(
        "http_request",
        %method,
        %path,
        dataset,
        trace_id = %trace_id,
    );
    // 批 BI（日志规范 R1/R2，RENA-ARCH-002）：请求完成行与 5xx ERROR 均收口
    // 于本层——async 块整体 instrument，error!/info! 白捡 span 上下文
    // （method/path/dataset/trace_id 同行可 grep）
    let start = Instant::now();
    let resp = async {
        let resp = next.run(req).await;
        let status = resp.status();
        // R1 请求完成行（2026-09-03 v1.1 修订：全体降 DEBUG——业界数据库对齐，
        // MySQL general log/etcd 同款：常态逐请求零 INFO，只留「慢」〔R4 WARN〕
        // 与「错」〔5xx ERROR〕；吞吐观测走 rena_http_requests_total 指标。
        // 排障时 RUST_LOG=rena_fuseki=debug 开启 access log）；duration_ms 数值字段
        let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
        let status_code = status.as_u16();
        tracing::debug!(status = status_code, duration_ms, "request");
        if status.is_server_error() {
            inject_trace_id(resp, &trace_id).await
        } else {
            resp
        }
    }
    .instrument(span)
    .await;
    let status = resp.status();
    // ADR-H7 表第 1 行：handler 出口统一记账（中间件层，非逐 handler 散落）
    counter!(
        "rena_http_requests_total",
        "endpoint" => endpoint,
        "status_class" => status_class(status),
    )
    .increment(1);
    resp
}

/// `/dataset/{ds}/...` 路径中提取 ds（span 字段用；非 dataset 路径为 "-"，
/// 不猜测——管理端点无 dataset 维度）
fn dataset_of(path: &str) -> &str {
    path.strip_prefix("/dataset/")
        .and_then(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
}

/// 批 BI（日志规范 §4.4）：用户可控文本净化入日志——截断至 max + 换行/控制
/// 字符归一（防日志注入：伪造日志行 / 逃逸 span 字段）。pub(crate) 供
/// auth/rate_limit/routes 各拒绝点同源复用
pub(crate) fn sanitize_log_text(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(max.min(s.len()));
    for c in s.chars().take(max) {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || (c as u32) == 0x7f => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out
}

/// 请求 RemoteAddr（ConnectInfo 扩展；缺席 = None——服务构建面未接 connect
/// info）。批 BI：auth 层 401 留档复用（与限流层同源单源，rate_limit 本地
/// 副本退役）
pub(crate) fn remote_ip(req: &Request<axum::body::Body>) -> Option<std::net::IpAddr> {
    req.extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|ci| ci.0.ip())
}

/// 批 BI（日志规范 §7）：安全边界拒绝（401/403/429）纳入 requests_total
/// 记账——三层在 trace 层之外，原日志与指标双盲；本辅助在拒绝点补记
///（固定 label 无基数风险，endpoint_of 静态枚举）
pub(crate) fn record_boundary_rejection(path: &str) {
    counter!(
        "rena_http_requests_total",
        "endpoint" => endpoint_of(path),
        "status_class" => "4xx",
    )
    .increment(1);
}

/// 路径 → endpoint label（ADR-H7 rena_http_requests_total 的 endpoint 维度；
/// /sparql 与 /query 双路径同 handler 归一为 "query"，label 基数有界——
/// 静态枚举值集合，无用户输入直传，无高基数风险）
/// 批 BI：pub(crate)——安全边界拒绝点的补记（record_boundary_rejection）与
/// auth/rate_limit 层的同源复用
pub(crate) fn endpoint_of(path: &str) -> &'static str {
    if let Some(rest) = path.strip_prefix("/dataset/") {
        match rest.split('/').nth(1) {
            Some("query") | Some("sparql") => "query",
            Some("service-description") => "service-description",
            Some("update") => "update",
            Some("data") => "data",
            Some("shacl") => "shacl",
            Some("explain") => "explain",
            _ => "other",
        }
    } else {
        match path {
            "/$/health" => "health",
            // 批 I T2（ADR-I4）：/$/ping 别名独立标签登记（与 health 分流可观测）
            "/$/ping" => "ping",
            // 批 BU：集群内部 raft 消息端点——心跳级频率（tick 100ms × 组 ×
            // 对端），成功即协议常态（观测走 requests_total 指标不走日志）
            _ if path.starts_with("/cluster/internal/v7/msg/")
                || path.starts_with("/cluster/internal/msg/") =>
            {
                "raft_internal"
            }
            "/$/server" => "server",
            "/$/metrics" => "metrics",
            // 批 AR（ADR-AR2）：neurosym 管理端点独立标签（静态枚举值，无
            // 高基数风险）
            "/$/neurosym/models" => "neurosym",
            // 批 I T6（ADR-I2）：/ui 与其 assets 归一 "ui" 标签（静态枚举值，
            // 路径段不直传，无高基数风险）
            "/ui" => "ui",
            _ if path.starts_with("/$/datasets/") && path.contains("/rulesets") => "rulesets",
            _ if path.starts_with("/ui/") => "ui",
            _ => "other",
        }
    }
}

/// 状态码 → status_class label（1xx~5xx 五值，基数有界；axum 最终响应
/// 实为 2xx~5xx，1xx 信息响应不经本层——臂保留使 match 语义完备，`_` 兜底
/// 仅承接理论上的 6xx+ 非法段，如实归为 "5xx" 侧服务端异常维度）
fn status_class(status: StatusCode) -> &'static str {
    match status.as_u16() {
        100..=199 => "1xx",
        200..=299 => "2xx",
        300..=399 => "3xx",
        400..=499 => "4xx",
        _ => "5xx",
    }
}

/// 5xx 响应体注入 traceId（ADR-H6 分级落实）：
/// - 协议层（纯文本错误体，Fuseki 形态，红线 6 不套 ApiResponse）：
///   追加 ` traceId=xxx` 后缀；
/// - 管理/JSON 端点：JSON 对象注入 `traceId` 字段（解析失败回落文本后缀，
///   不伪造 JSON）；v1 管理端点（/$/health、/$/server）无可达 500 路径，
///   本分支为错误码表「500 | ApiResponse + traceId」的 JSON 形态预埋。
/// - 批 BI（日志规范 R2）：5xx 必落 ERROR——响应体文本即根因消息（截断
///   归一入 error 字段）；trace_id 显式携带（span 亦有——双保险 grep 面）。
///   本函数仅经 trace_id_layer 的 5xx 分支调用，且调用点在请求 span 内，
///   故每 5xx 恰一条 ERROR（单点收口，规范 §3.2 R2）
async fn inject_trace_id(resp: Response, trace_id: &str) -> Response {
    let (mut parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_ERROR_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            // 体收集失败（流错误/超限）：原样返回头部 + 空体——不 panic（不变量 8），
            // 该路径 v1 不可达（全部 500 体为内存短字符串）
            tracing::error!(
                trace_id = %trace_id,
                error = "5xx 响应体收集失败（流错误/超限）",
                "request failed（5xx）"
            );
            return Response::from_parts(parts, Body::empty());
        }
    };
    // media type 大小写不敏感（RFC 2045 §5.1，评审 质量 M-4）——判定前 lowercase
    // 归一，与 gsp.rs parser_for_content_type / shacl_http Accept 侧同口径
    let is_json = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    let text = String::from_utf8_lossy(&bytes);
    tracing::error!(
        trace_id = %trace_id,
        error = %sanitize_log_text(&text, 128),
        "request failed（5xx）"
    );
    let new_body = if is_json {
        match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(serde_json::Value::Object(mut m)) => {
                m.insert("traceId".to_string(), trace_id.into());
                serde_json::Value::Object(m).to_string()
            }
            _ => append_trace_id_suffix(&text, trace_id),
        }
    } else {
        append_trace_id_suffix(&text, trace_id)
    };
    // 体长已变——移除旧 Content-Length，由 Body::from(String) 的已知长度重算
    parts.headers.remove(header::CONTENT_LENGTH);
    Response::from_parts(parts, Body::from(new_body))
}

/// 纯文本错误体追加 ` traceId=xxx` 后缀（评审 质量 M-7）：空体不产前导空格
/// （`" traceId=xxx"` 形态只在已有文本后追加，空体直出 `traceId=xxx`）
fn append_trace_id_suffix(text: &str, trace_id: &str) -> String {
    if text.is_empty() {
        format!("traceId={trace_id}")
    } else {
        format!("{text} traceId={trace_id}")
    }
}

// ---------------------------------------------------------------------------
// metrics 进程级单例（评审 I-6：OnceLock<PrometheusHandle> 共享 handle）
// ---------------------------------------------------------------------------

/// 进程级共享 handle（评审 I-6 钉死形态）：facade 宏只写全局 recorder，
/// per-router 自造 handle 会渲染未安装的空 recorder（handle 分裂陷阱）——
/// 故全进程只 build_recorder 一次、只安装全局一次，所有 Router 的
/// /$/metrics 渲染这同一份 handle。
static PROMETHEUS_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

/// 取进程级共享 PrometheusHandle（幂等安装：OnceLock 初始化闭包进程内
/// 只跑一次——build_recorder + set_global_recorder 均在闭包内，天然无竞态；
/// set_global_recorder 返回 Err = 全局 recorder 已被安装，忽略即可，
/// 胜者与 OnceLock 中的 handle 是同一份）
pub fn shared_prometheus_handle() -> PrometheusHandle {
    PROMETHEUS_HANDLE
        .get_or_init(|| {
            let recorder = PrometheusBuilder::new()
                // 静态 bucket 列表非空恒合法（EmptyBucketsOrQuantiles 唯一失败分支），
                // expect 非运行时用户输入路径
                .set_buckets(LATENCY_BUCKETS)
                .expect("静态 bucket 列表恒合法")
                // 批 AR（ADR-AR4）：neurosym 毫秒制直方图 per-metric bucket 覆盖
                //（Prefix 匹配连同 _bucket/_sum/_count 派生名全量覆盖）
                .set_buckets_for_metric(
                    metrics_exporter_prometheus::Matcher::Prefix(
                        "rena_neurosym_latency".to_string(),
                    ),
                    NEUROSYM_LATENCY_MS_BUCKETS,
                )
                .expect("静态 bucket 列表恒合法")
                .build_recorder();
            let handle = recorder.handle();
            let _ = metrics::set_global_recorder(recorder); // 仅首次生效，Err 忽略
            handle
        })
        .clone()
}

/// GET /$/metrics handler：渲染进程级共享 handle（AppState 持其克隆，
/// I-6）+ Prometheus exposition Content-Type
pub async fn metrics_handler<D>(State(st): State<AppState<D>>) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    (
        [(header::CONTENT_TYPE, EXPOSITION_CONTENT_TYPE)],
        st.metrics.render(),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// 业务指标记账点（ADR-H7 表逐行；handler 侧调用）
//
// ds label 归一规则（双审 I-1，防 label 基数无界 DoS）：**dataset 已注册才用
// 真名，未注册一律静态值 "-"**（与 dataset_of 的 "-" 缺省口径一致）。落点：
// ①计数点在 dataset 查找之后的（gsp 四动词、shacl）ds 必为注册名，天然合规；
// ②计数点先于查找或跨查找外壳的（run_query、update_post）经 ds_label_for
// 归一后传入。本模块不再接受未经归一的路径段直传。
// ---------------------------------------------------------------------------

/// ds label 归一（I-1）：注册表命中 → 真名；未命中/锁中毒（fail-closed 侧）→
/// 静态值 "-"。返回借用自入参 ds 的 &str，无分配；调用点需在持有注册表
/// 读守卫之外使用（本函数自取自放守卫，返回值不依赖守卫存续）
pub fn ds_label_for<'a, D: Dataset>(st: &AppState<D>, ds: &'a str) -> &'a str
where
{
    let registered = st
        .datasets
        .read()
        .map(|m| m.contains_key(ds))
        .unwrap_or(false);
    if registered {
        ds
    } else {
        "-"
    }
}

/// 查询计数 + 延迟直方图（ADR-H7 表第 2/3 行）：form 在 parse 成功后方可知——
/// query_total 只计解析成功请求（解析失败由 rena_http_requests_total 的
/// 4xx 维度覆盖）；duration 计时全样本（含失败，「请求处理耗时」语义诚实）。
/// ds 入参须已经 ds_label_for 归一（I-1）
pub fn record_query(ds: &str, form: &'static str, elapsed: std::time::Duration) {
    counter!("rena_query_total", "ds" => ds.to_string(), "form" => form).increment(1);
    record_query_duration(ds, elapsed);
}

/// 查询延迟直方图（ADR-H7 表第 3 行；指标名/label 单源——parse 失败分支
/// 无 form 维度时亦经本辅助记账，不直写 facade 宏，评审 质量 M-5）。
/// ds 入参须已经 ds_label_for 归一（I-1）
pub fn record_query_duration(ds: &str, elapsed: std::time::Duration) {
    histogram!("rena_query_duration_seconds", "ds" => ds.to_string()).record(elapsed.as_secs_f64());
}

/// 查询延迟计时起点（run_query 入口取；与 record_query 配对——
/// 拆分原因是 form 在 parse 后才知道，而计时从入口开始）
pub fn query_timer_start() -> Instant {
    Instant::now()
}

/// 更新请求计数（ADR-H7 表第 4 行：result = ok/error 二值，基数有界）。
/// ds 入参须已经 ds_label_for 归一（I-1——计数点在 update_post 外壳，
/// 先于 impl 内 dataset 查找，故外壳先归一再传入）
pub fn record_update(ds: &str, ok: bool) {
    counter!(
        "rena_update_requests_total",
        "ds" => ds.to_string(),
        "result" => if ok { "ok" } else { "error" },
    )
    .increment(1);
}

/// GSP 操作计数（ADR-H7 表第 5 行：verb = get/put/post/delete 四值，
/// 静态枚举无高基数风险；计入口语义 = dataset 已注册的合法动词请求，
/// 成败均计——结果维度由 rena_http_requests_total 的 status_class 覆盖）。
/// ds 必为注册名：计数点在 gsp handler 的 dataset 查找之后（I-1 归一落点①，
/// 未注册请求 404 短路不到本辅助，自然不产生未注册 series）
pub fn record_gsp(ds: &str, verb: &'static str) {
    counter!("rena_gsp_operations_total", "ds" => ds.to_string(), "verb" => verb).increment(1);
}

/// SHACL 校验计数（ADR-H7 表第 6 行：conforms = true/false；
/// 只在 validate 成功后计——校验内部错误（500）无 conforms 语义，
/// 由 rena_http_requests_total 的 5xx 维度覆盖，不伪造 conforms 值）。
/// ds 必为注册名：计数点在 shacl handler 的 dataset 查找之后（I-1 核验——
/// 落点①同 gsp，无需 ds_label_for）
pub fn record_shacl(ds: &str, conforms: bool) {
    counter!(
        "rena_shacl_validations_total",
        "ds" => ds.to_string(),
        "conforms" => if conforms { "true" } else { "false" },
    )
    .increment(1);
}

/// 批 AR（ADR-AR4）：neurosym 调用指标——真实 scorer（批量）调用一次一记：
/// - `rena_neurosym_calls_total{model,kind,status}`：model = "name@version"
///   注册表键（基数有界 = 注册表大小）；kind 静态枚举 "scorer"|"embedding"
///   （v2 仅 scorer 面有查询通路——embedding kind 随 v3 查询面接入）；
///   status = ok|error；
/// - `rena_neurosym_latency_ms{model,kind}`：毫秒直方图（专用 bucket 见
///   NEUROSYM_LATENCY_MS_BUCKETS——per-metric 覆盖，全局秒制集之外）。
///
/// 调用方 = neurosym_http::wrap_with_metrics（ADR-AR4 包装层在 fuseki 侧
/// ——neurosym 不引 metrics crate，批 AQ 口径维持）
pub fn record_neurosym_call(
    model: &str,
    kind: &'static str,
    status: &'static str,
    elapsed: std::time::Duration,
) {
    counter!(
        "rena_neurosym_calls_total",
        "model" => model.to_string(),
        "kind" => kind,
        "status" => status,
    )
    .increment(1);
    histogram!(
        "rena_neurosym_latency_ms",
        "model" => model.to_string(),
        "kind" => kind,
    )
    .record(elapsed.as_secs_f64() * 1000.0);
}

/// 批 BI（日志规范 R4，RENA-ARCH-002）：慢查询判定与 WARN 落档（消费方 =
/// routes::run_query 外壳）。threshold_ms = 0 关闭（AppState 缺省；CLI
/// `--slow-query-ms` 缺省 5000）；事件在请求 span 内发出——dataset/
/// trace_id 上下文经 span 继承（规范 §4.1 归因原则）。query 文本净化
/// 截断 512 字符（§4.4——防日志注入与体量失控）
pub fn record_slow_query(
    threshold_ms: u64,
    elapsed: std::time::Duration,
    form: Option<&str>,
    query: &str,
) {
    if threshold_ms == 0 || elapsed < std::time::Duration::from_millis(threshold_ms) {
        return;
    }
    tracing::warn!(
        duration_ms = elapsed.as_secs_f64() * 1000.0,
        threshold_ms,
        form = form.unwrap_or("unknown"),
        query = %sanitize_log_text(query, 512),
        "慢查询（超阈值）"
    );
}

// ---------------------------------------------------------------------------
// 批 BI（日志规范 LOG 断言基础设施，RENA-ARCH-002）：tracing 事件捕获——
// with_default 线程局部 subscriber + 自定 MakeWriter 缓冲（无 tracing-test
// 新依赖，规范 §6.4）；消费方 = 本文件/auth.rs/rate_limit.rs 单元锁
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod test_capture {
    use std::sync::{Arc, Mutex};

    /// 捕获缓冲（fmt 输出行累积；Clone 共享底层数据）
    #[derive(Clone, Default)]
    pub(crate) struct CaptureBuf(Arc<Mutex<Vec<u8>>>);

    impl CaptureBuf {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    impl std::io::Write for CaptureBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct MakeCapture(CaptureBuf);

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for MakeCapture {
        type Writer = CaptureBuf;
        fn make_writer(&'a self) -> Self::Writer {
            self.0.clone()
        }
    }

    /// 捕获执行：with_default 作用域内（含 current_thread runtime 的
    /// block_on 未来——middleware 未来全在本线程轮询）发出的 tracing 事件
    /// 全量落缓冲，返回 (闭包返回值, 日志文本)。level 显式钉（fmt 缺省
    /// INFO——INFO 档断言「DEBUG 被滤」与 TRACE 档断言 DEBUG 行均需）
    pub(crate) fn with_capture_at<T>(level: tracing::Level, f: impl FnOnce() -> T) -> (T, String) {
        let buf = CaptureBuf::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(level)
            .with_ansi(false)
            .with_writer(MakeCapture(buf.clone()))
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        (out, buf.text())
    }

    /// TRACE 档捕获（全量事件）
    pub(crate) fn with_capture<T>(f: impl FnOnce() -> T) -> (T, String) {
        with_capture_at(tracing::Level::TRACE, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use tower::ServiceExt;

    fn req(method: &str, uri: &str) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap()
    }

    fn mini_router() -> axum::Router {
        axum::Router::new()
            .route("/dataset/ds/query", get(|| async { "ok" }))
            .route("/$/health", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn(trace_id_layer))
    }

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
    }

    /// LOG-001（规范 R1）：请求完成行——业务端点 INFO（span 上下文同行：
    /// method/path/dataset/trace_id 可 grep）；探活端点降 DEBUG（INFO 档
    /// 捕获下零输出——healthcheck 刷屏防线的行为锁）
    #[test]
    fn log001_request_line_info_and_probe_debug() {
        let rt = rt();
        // 业务端点：INFO 行 + span 上下文
        let (status, logs) = test_capture::with_capture_at(tracing::Level::DEBUG, || {
            let resp = rt
                .block_on(async { mini_router().oneshot(req("GET", "/dataset/ds/query")).await })
                .unwrap();
            resp.status()
        });
        assert_eq!(status, axum::http::StatusCode::OK);
        assert!(
            logs.contains("http_request{method=GET"),
            "span 上下文应在行内：{logs}"
        );
        assert!(logs.contains("path=/dataset/ds/query"), "{logs}");
        assert!(logs.contains("dataset=\"ds\""), "{logs}");
        assert!(logs.contains("trace_id="), "{logs}");
        // v1.1 修订：请求完成行全体 DEBUG——DEBUG 档捕获验证行存在，
        // INFO 档零输出（刷屏防线，业界 general-log-默认关 对齐）
        assert!(
            logs.contains("DEBUG"),
            "业务端点请求行应在 DEBUG 档：{logs}"
        );
        assert!(logs.contains("status=200"), "{logs}");
        assert!(logs.contains("duration_ms="), "{logs}");
        // 探活端点：INFO 档下零事件（DEBUG 被滤——不刷屏）
        let (_, logs) = test_capture::with_capture_at(tracing::Level::INFO, || {
            rt.block_on(async { mini_router().oneshot(req("GET", "/$/health")).await })
                .unwrap();
        });
        assert!(
            logs.trim().is_empty(),
            "探活端点 INFO 档应零输出（DEBUG 降档）：{logs}"
        );
        // 批 BU：集群内部 raft 消息端点同纪律——心跳级流量成功 = 协议常态
        //（INFO 档零输出；观测走 requests_total 指标。日志轰炸防线行为锁）
        let (_, logs) = test_capture::with_capture_at(tracing::Level::INFO, || {
            rt.block_on(async {
                let _ = mini_router()
                    .oneshot(req("POST", "/cluster/internal/v7/msg/default"))
                    .await;
                mini_router()
                    .oneshot(req("POST", "/cluster/internal/msg/default"))
                    .await
            })
            .unwrap();
        });
        assert!(
            logs.trim().is_empty(),
            "集群内部消息端点 INFO 档应零输出（DEBUG 降档）：{logs}"
        );
    }

    /// LOG-002（规范 R2）：5xx 必落 ERROR——根因消息（截断）+ trace_id 显式
    /// 字段 + span 上下文；响应体 traceId 注入行为回归锁（批 H 既有）
    #[test]
    fn log002_5xx_error_root_cause_and_trace_id() {
        let rt = rt();
        let app = axum::Router::new()
            .route(
                "/dataset/ds/query",
                get(|| async {
                    (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        "boom: index exploded",
                    )
                }),
            )
            .layer(axum::middleware::from_fn(trace_id_layer));
        let ((status, body), logs) = test_capture::with_capture(|| {
            rt.block_on(async {
                let resp = app.oneshot(req("GET", "/dataset/ds/query")).await.unwrap();
                let status = resp.status();
                let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
                    .await
                    .unwrap();
                (status, String::from_utf8_lossy(&body).into_owned())
            })
        });
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        assert!(logs.contains("ERROR"), "5xx 必落 ERROR：{logs}");
        assert!(
            logs.contains("error=boom: index exploded"),
            "根因消息应入 error 字段：{logs}"
        );
        assert!(logs.contains("trace_id="), "{logs}");
        assert!(logs.contains("http_request{"), "span 上下文：{logs}");
        assert!(
            logs.matches("ERROR").count() == 1,
            "每 5xx 恰一条 ERROR（单点收口）：{logs}"
        );
        assert!(body.contains("traceId="), "响应体注入回归：{body}");
    }

    /// LOG-007（规范 §4.4）：净化——截断 + 换行/控制字符归一（防日志注入）
    #[test]
    fn log007_sanitize_log_text() {
        assert_eq!(sanitize_log_text("abc", 8), "abc");
        assert_eq!(sanitize_log_text("abcdefg", 3), "abc");
        assert_eq!(sanitize_log_text("a\nb\rc\td", 16), "a\\nb\\rc\\td");
        assert_eq!(sanitize_log_text("a\u{1}b", 16), "a\\u0001b");
        assert_eq!(sanitize_log_text("中文测试", 2), "中文");
        // 多字节截断按字符不撕裂
        assert_eq!(sanitize_log_text("中x", 1), "中");
    }

    /// LOG-008（规范 R4）：慢查询判定——超阈值 WARN（含阈值/截断查询文本/
    /// duration_ms）；未超/关闭（0）零输出
    #[test]
    fn log008_slow_query_gate() {
        let query = "SELECT * WHERE { ?s ?p ?o . ?s ?q ?r . ?s ?t ?u }";
        // 超阈值 → WARN
        let (_, logs) = test_capture::with_capture(|| {
            record_slow_query(
                5000,
                std::time::Duration::from_secs(6),
                Some("select"),
                query,
            );
        });
        assert!(logs.contains("WARN"), "{logs}");
        assert!(logs.contains("慢查询（超阈值）"), "{logs}");
        assert!(logs.contains("threshold_ms=5000"), "{logs}");
        assert!(logs.contains("form=\"select\""), "{logs}");
        assert!(logs.contains("duration_ms="), "{logs}");
        assert!(
            logs.contains("SELECT * WHERE"),
            "查询文本应在（未超 512）：{logs}"
        );
        // 未超阈值 → 零输出
        let (_, logs) = test_capture::with_capture(|| {
            record_slow_query(
                5000,
                std::time::Duration::from_millis(100),
                Some("select"),
                query,
            );
        });
        assert!(logs.trim().is_empty(), "{logs}");
        // 阈值 0 = 关闭 → 零输出（任何耗时）
        let (_, logs) = test_capture::with_capture(|| {
            record_slow_query(
                0,
                std::time::Duration::from_secs(600),
                Some("select"),
                query,
            );
        });
        assert!(logs.trim().is_empty(), "{logs}");
        // 查询文本截断 512（长文本不撕裂日志体量）
        let long = "x".repeat(600);
        let (_, logs) = test_capture::with_capture(|| {
            record_slow_query(1, std::time::Duration::from_secs(2), None, &long);
        });
        assert!(logs.contains(&"x".repeat(512)), "应截断至 512：{logs:.200}");
        assert!(!logs.contains(&"x".repeat(513)), "{logs:.200}");
        assert!(
            logs.contains("form=\"unknown\""),
            "parse 失败形态 form=unknown：{logs:.200}"
        );
    }
}

/// 批 BY（ADR-BY5）：流摄入批记账——装配层（rena 流任务）每提交一批
/// 调用一次；四个指标面：
/// - `rena_stream_records_total{name}`：本批提交的合法数据 quad 条数
///   （StreamBatchStats.committed 口径——幂等 no-op 也计，bulk_insert 先例）；
/// - `rena_stream_deadletter_total{name}`：死信条数（毒消息——不阻断流）；
/// - `rena_stream_batch_commit_ms{name}`：批处理墙钟（poll→commit 全程）
///   毫秒直方图；
/// - `rena_stream_offset{name,cursor}`：游标 gauge（下一条待消费 offset）。
///   name/cursor 均配置面有界（流名白名单 + 游标键 = 源分区坐标），无高基数面。
pub fn record_stream_batch(
    name: &str,
    cursor: &str,
    stats: &rena_storage::stream::StreamBatchStats,
    batch_elapsed: std::time::Duration,
) {
    counter!("rena_stream_records_total", "name" => name.to_string())
        .increment(stats.committed as u64);
    if stats.deadlettered > 0 {
        counter!("rena_stream_deadletter_total", "name" => name.to_string())
            .increment(stats.deadlettered as u64);
    }
    histogram!("rena_stream_batch_commit_ms", "name" => name.to_string())
        .record(batch_elapsed.as_secs_f64() * 1000.0);
    gauge!(
        "rena_stream_offset",
        "name" => name.to_string(),
        "cursor" => cursor.to_string(),
    )
    .set(stats.cursor_after as f64);
}
