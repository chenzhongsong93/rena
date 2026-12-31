//! /shacl 端点（批 H T5；接口文档 §1.4；批 F 移交 INT-021~024 兑现；ADR-H5）
//!
//! POST /dataset/{ds}/shacl：body = shapes 图（Content-Type 经 RdfFormat 分派
//! 复用 GSP 机制，不支持 → 415；解析失败/MalformedShape → 400）；`?graph={uri}`
//! 指定被校验数据图（缺省 = 默认图；命名图经 NamedGraphView，rena-shacl 引擎
//! 库级视图逐字复用，批 F INT-019 先例）。
//!
//! 报告双形态协商 = **显式 `?format=` 优先，Accept 兜底**（ADR-H5，T5 双审查
//! I-1 定稿：实现即此序、文档侧统一口径）：turtle（sh:ValidationReport RDF，
//! text/turtle）/ json（sparql-results+json + head.conforms 扩展键，ADR-F6
//! 既有形态）。422 判定 = report.has_violation
//! （批 F 信号，无倒挂）；conforms → 200 + 报告体（INT-076~082 契约）。
//!
//! 资源防护（ADR-H5）：shapes body 上限 8MB（SHACL_MAX_SHAPES_BYTES）——
//! **路由层必须显式挂载 DefaultBodyLimit::max(8MB)**（评审 I-3：axum 0.8 默认
//! 2MiB 在进 handler 前拦截，不挂则本常量不可达、2~8MB 合法 shapes 被 413 误拒；
//! int024 正例②锁此挂载）。与 T4 GSP 复用 2MB 默认的口径差异为**有意**——
//! shapes 8MB 是有意抬高（ADR-H5 取值依据），GSP 大批量流式属 v2。
//!
//! **超时 v1 裁剪**（ADR-H5，Debt 登记 T8）：SHACL 求值为同步引擎无中途取消点
//! （CoreValidator 无 CancellationToken），无法诚实实现超时——以「body 大小
//! 限制 + max_results=10_000 截断（truncated=true 标注，批 F INT-020 库级
//! 已实查）」代理资源防护，不伪造超时。
//!
//! **v1 同步直调 validate**（评审 M-9）：handler 在注册表短读锁内 clone dataset
//! Arc 后释放锁，再取得图视图并校验；validate 仍在 Tokio worker 同步直调。
//! block_in_place 为候选，但校验规模受 8MB body + max_results 双重封顶、阻塞
//! 面有界，v1 直调 + 测试场景可接受，v2 大负载再评 block_in_place/独立线程池。

use crate::gsp::{is_absolute_iri, parser_for_content_type};
use crate::observability;
use crate::routes::query_param;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_rdf::term::{NamedNode, Quad};
use rena_shacl::engine::{CoreValidator, NamedGraphView, ShaclValidator};
use rena_shacl::error::ShaclError;
use rena_shacl::report::ValidationReport;
use rena_shacl::shape::ShapesGraph;
use rena_storage::Dataset;

/// shapes body 上限（ADR-H5：8MB；AppState 配置位 v1 常量先落，配置化随
/// rena-server 接管）。取值依据：axum 默认 2MiB 之上、详设 §3.3.3
/// max_results=10_000 防护同族——10k 报告条对应 shapes 图规模经验上界约数 MB，
/// 8MB 留两倍余量。
/// 评审 I-3：路由层须显式挂 DefaultBodyLimit::max(SHACL_MAX_SHAPES_BYTES)
/// （axum 0.8 默认 2MiB 会先于 handler 拦截，不挂则本常量不可达）；
/// 与 T4 GSP 复用 2MB 默认的口径差异为有意抬高（ADR-H5）
pub(crate) const SHACL_MAX_SHAPES_BYTES: usize = 8 * 1024 * 1024;

/// 报告形态（ADR-H5 双形态）
enum ReportFormat {
    /// sparql-results+json + head.conforms 扩展键（ADR-F6 既有形态，默认）
    Json,
    /// sh:ValidationReport RDF（text/turtle）
    Turtle,
}

/// POST /dataset/{ds}/shacl（接口文档 §1.4；错误映射：404 dataset /
/// 415 Content-Type / 400 解析·MalformedShape·graph 参数 / 413 超 8MB / 500 内部）
pub async fn shacl_post<D>(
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
    // ①dataset 查找（404）先于 handler 内一切校验——与 gsp/update_http 错误优先级
    //   同序；「handler 内」限定：路由层 DefaultBodyLimit 的 413 先于 404（见②注）
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    // ②8MB 检查（防线纵深：路由层 DefaultBodyLimit::max(8MB) 已在进 handler 前
    //   拦截超限 body 返回 413——本检查经 HTTP 不可达，防御直接 handler 调用路径；
    //   int024 的超 8MB 拒例锁定的是路由层挂载，评审 I-3）
    if body.len() > SHACL_MAX_SHAPES_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("shapes body > {} bytes", SHACL_MAX_SHAPES_BYTES),
        ));
    }
    // ③?graph= 数据图目标（缺省 = 默认图；非绝对 IRI → 400，与 GSP 同口径 ADR-H5）。
    //   解码口径（批 H 深审补丁轮② I-1 修复）：RawQuery 手解 + routes.rs
    //   query_param（RFC 3986 query 组件语义，`+` 字面加号）——旧口径经 axum
    //   Query 走 serde_urlencoded，`+`→空格：`?graph=http://ex/a+b` 静默校验
    //   图 `http://ex/a b`（空图假 conforms，校验结果失真比 GSP 写错图更危险；
    //   测试锚 int_shacl_graph_param_plus_is_literal_not_space）。同名参数
    //   last-wins，与 GSP last-wins 登记口径对齐（gsp.rs 模块注释，
    //   测试锚 gsp_duplicate_graph_param_last_wins）
    let graph = match raw.as_deref().and_then(|q| query_param(q, "graph")) {
        Some(g) if is_absolute_iri(&g) => Some(NamedNode::new(g)),
        Some(g) => return Err((StatusCode::BAD_REQUEST, format!("?graph= 非绝对 IRI: {g}"))),
        None => None,
    };
    // ③.5 ?format= 未知值快速失败（评审 质量 M-2：400 前移到 validate 之前——
    //   不解析 shapes、不跑校验即拒，参数错快速失败；negotiate 内同检查保留，
    //   防御直接调用路径）
    let format_param = raw.as_deref().and_then(|q| query_param(q, "format"));
    if let Some(f) = &format_param {
        if f != "turtle" && f != "json" {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("?format= 未知值（取 turtle|json）: {f}"),
            ));
        }
    }
    // ④Content-Type → parser（复用 gsp.rs 七格式分派面，不识别 → 415）
    let ct = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let parser = parser_for_content_type(ct)?;
    // ⑤body → quads → ShapesGraph（解析失败 400；MalformedShape 400——
    //   shapes 图 RDF 内图名（quad 格式载荷）原样保留交 from_quads，
    //   不做 GSP 式目标覆盖——shapes 文档无「目标图覆盖」语义）
    let quads = parser
        .parse(&body)
        .collect::<Result<Vec<Quad>, _>>()
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("RDF parse: {e}")))?;
    let shapes = ShapesGraph::from_quads(&quads).map_err(shacl_error_response)?;
    // ⑥数据视图 + 校验（v1 同步直调，理由见模块注释评审 M-9；
    //   NamedGraphView/&G 经 blanket impl 自动满足 ReadOnlySnapshot，
    //   批 F INT-019 库级先例逐字复用）
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    // 批 N T4（ADR-N1）：SPARQL 委托桥注入——sh:SPARQLConstraint/自定义组件
    // validator 在 /shacl 面生效（$shapesGraph 物化面见 sparql_bridge 模块注
    // 与接口文档偏差登记）
    let evaluator = std::sync::Arc::new(crate::sparql_bridge::FusekiSparqlBridge);
    let report = match &graph {
        Some(nn) => {
            let view = NamedGraphView::new(&g, nn.clone());
            CoreValidator::with_sparql_evaluator(evaluator.clone()).validate(&view, &shapes)
        }
        None => CoreValidator::with_sparql_evaluator(evaluator).validate(&g, &shapes),
    }
    .map_err(shacl_error_response)?;
    // 批 H T6（ADR-H7 表第 6 行）：conforms 计数——只在 validate 成功后记
    // （500 无 conforms 语义，不伪造；由 rena_http_requests_total 5xx 覆盖）。
    // ds 必为注册名（计数点在①dataset 查找之后，双审 I-1 归一落点①）。
    // 口径（评审 质量 M-8）：计数先于⑦形态协商——400 协商失败时该次校验
    // 亦计入 conforms 维度（计数语义 = 「执行过的校验」而非「成功响应」；
    // HTTP 路径经 ③.5 预检后协商失败不可达，此口径仅防御直接调用路径）
    observability::record_shacl(&ds, !report.has_violation);
    // ⑦形态协商（显式 ?format= 优先，Accept 兜底）+ ⑧状态码（has_violation → 422）+ 报告体
    let format = negotiate(format_param.as_deref(), &headers)?;
    let status = if report.has_violation {
        StatusCode::UNPROCESSABLE_ENTITY
    } else {
        StatusCode::OK
    };
    report_response(&report, format, status)
}

/// 报告形态协商（ADR-H5：显式 `?format=` 优先，Accept 兜底——T5 双审查 I-1
/// 定稿口径）：`?format=turtle|json` 显式参数优先（未知值 → 400，不静默猜形态——
/// 防「format=ttl 静默当 json」的接口漂移，③.5 已前置快速失败、此处防御保留）；
/// 无参数时 Accept 含 text/turtle → turtle，否则默认 json（sparql-results+json）。
/// 批 H 深审补丁轮② I-1：入参由 `&HashMap` 收窄为 `Option<&str>`——format 已由
/// RawQuery 手解（RFC 3986 语义）后传入，本函数不再触 query 字符串
fn negotiate(
    format_param: Option<&str>,
    headers: &HeaderMap,
) -> Result<ReportFormat, (StatusCode, String)> {
    match format_param {
        Some("turtle") => Ok(ReportFormat::Turtle),
        Some("json") => Ok(ReportFormat::Json),
        Some(other) => Err((
            StatusCode::BAD_REQUEST,
            format!("?format= 未知值（取 turtle|json）: {other}"),
        )),
        None => {
            let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
            match crate::negotiate::negotiate_media(
                accept,
                &["application/sparql-results+json", "text/turtle"],
            )? {
                1 => Ok(ReportFormat::Turtle),
                _ => Ok(ReportFormat::Json),
            }
        }
    }
}

/// 报告序列化响应（红线 6：W3C 原生报告体不套 ApiResponse；422 同样携带报告体）
fn report_response(
    report: &ValidationReport,
    format: ReportFormat,
    status: StatusCode,
) -> Result<Response, (StatusCode, String)> {
    match format {
        ReportFormat::Turtle => {
            let body = report
                .to_turtle()
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
            Ok((status, [(header::CONTENT_TYPE, "text/turtle")], body).into_response())
        }
        ReportFormat::Json => Ok((
            status,
            [(header::CONTENT_TYPE, "application/sparql-results+json")],
            Json(report.to_sparql_json()),
        )
            .into_response()),
    }
}

/// ShaclError → HTTP 错误映射（rena-shacl 错误契约注释原文：MalformedShape →
/// HTTP 400；EvalError → HTTP 500——协议层消费侧落实，库级零改动）
fn shacl_error_response(e: ShaclError) -> (StatusCode, String) {
    match e {
        ShaclError::MalformedShape(_) => (StatusCode::BAD_REQUEST, e.to_string()),
        ShaclError::EvalError(_) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 批 H 深审补丁轮② I-7：ShaclError::EvalError → 500 映射锁。
    /// 批 N T4 回刷：rena-shacl 起有 EvalError 真实构造点（SPARQL 委托求值/
    /// lint 拒绝 → cx.failure → validate Err），HTTP 集成层可达——端到端锁 =
    /// tests/shacl.rs int_shacl_sparql_constraint_http 的反面形态（lint 拒绝
    /// 形态 shapes → 500）已补于批 N T4（双审 A M-4/B M-3 承诺兑现）。
    /// 批 N 前旧注（批 H 时期）：「rena-shacl 全 crate 无 EvalError 构造点——
    /// HTTP 集成层不可达」随批 N 失效
    #[test]
    fn shacl_error_response_maps_eval_error_to_500() {
        let (status, body) = shacl_error_response(ShaclError::EvalError("eval boom".into()));
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            body.contains("eval boom"),
            "500 体应携带 EvalError 原文，实际: {body}"
        );
        let (status, _) = shacl_error_response(ShaclError::MalformedShape("bad shape".into()));
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
