//! Graph Store Protocol 端点（批 H T4；接口文档 §1.3；W3C GSP R10 语义核验表锚：
//! GET=read（§5.2）/ PUT=replace（§5.3）/ DELETE=clear（§5.4）/ POST=merge（§5.5）；
//! 400/415 状态码 R10 §5.1 Status Codes 逐字（评审 M-1 章节号更正；§5.6 是 HEAD）；
//! 目标寻址 `?graph={absolute IRI}` / `?default` = §4.2 Indirect Graph Identification）
//!
//! 写动词统一走 execute_update（ADR-H4 统一写路径）：**程序化构造 Update AST**
//! （InsertData/Clear，graph URI 进数据字段，禁止拼 SPARQL 文本——注入面红线）；
//! 自动继承批 E 语义（bnode fresh/逐操作原子）与未来 PostWriteHook 推理接线位，
//! 不手写 WriteTx 双写路径（批 F C-1 接缝教训）。
//!
//! quad 格式（TriG/N-Quads/JSON-LD）载荷体内命名图名一律被 ?graph=/?default 目标覆盖
//! （以 query 参数为准，GSP §4.2 语义；Jena 同行为——评审 M-10，不静默，
//! 测试锚 gsp_quad_payload_graph_name_overridden_by_target）
//!
//! v1 登记偏差（接口文档 §1.5，T8 回刷；测试锚 int_gsp_documented_deviations 锁定）：
//! ①PUT 恒 204 不区分 201 创建（无图存在性状态，与③同源）
//! ②PUT = Clear + InsertData 两操作逐操作原子，**非单事务**（Clear 成功 Insert 失败
//!   = 图被清空的部分提交；spec 等价序列 DROP SILENT; INSERT DATA 本身亦两操作；
//!   Fuseki/Jena 为单事务——单事务需库级组合支持，v1 保持两操作 + 如实登记）
//! ③图存在性判定缺失合并登记（评审 I-5）：GET 不存在图 200-empty 而非 404 /
//!   DELETE 不存在图恒 204（DELETE=CLEAR 语义，Debt #10 DROP≈CLEAR / #11 同族；
//!   W3C GSP §5.1 总则要求图必须存在时回 404，rena 无图注册表判不了存在性）
//!
//! 大 body 防护：PUT/POST body 复用 axum DefaultBodyLimit（2MB 默认，超限 413 由
//! axum 层在进 handler 前返回）——大批量 GSP 写入「流式解析→批量写入流水线」是
//! 详设 §3.6.3 的 v2 优化，v1 全量收集如实登记（load_impl「全量读入 + Vec<Quad>
//! 全量收集」Debt #5 同类既有先例）。**口径差异注释**（评审 I-3）：T5 /shacl 已
//! 显式挂 DefaultBodyLimit::max(8MB)（ADR-H5）而本端点复用 2MB 默认，系有意——
//! shapes 上限 8MB 是有意抬高（ADR-H5 取值依据），GSP 大批量流式属 v2。
//!
//! query 参数解析口径（评审 质量 M-1 登记）：同名参数后者覆盖（last-wins，v1 口径
//! 如实登记；`?graph=a&graph=b` 以 b 为准，测试锚 gsp_duplicate_graph_param_last_wins）。

use crate::negotiate::{self, TermCapabilities};
use crate::observability;
use crate::routes::{pct_decode_query, query_error_response};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rena_rdf::parser::{
    jsonld::JsonLdParser, nquads_star::NQuadsStarParser, ntriples_star::NTriplesStarParser,
    rdfa::RdfaParser, rdfxml::RdfXmlParser, trig::TriGStarParser, turtle_star::TurtleStarParser,
    RdfFormat, RdfParser,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::ast::{
    GraphTarget, PredicatePat, QuadPat, TermPat, TriplePat, TripleTermPat, Update, UpdateOperation,
};
use rena_sparql::parser::SparqlVersionProfile;
use rena_sparql::update_atomic::{AtomicUpdateError, AtomicUpdateLimits, OverlayGraph};
use rena_storage::{Dataset, Graph, StorageError};

/// GSP 图目标：?default → 默认图；?graph={absolute IRI} → 命名图
enum GspTarget {
    Default,
    Named(NamedNode),
}

/// 批 Z gap④（GSP 成功码 Fuseki 对齐，切换试运行实证）：命名图新建 → 201 Created /
/// 已存在（并入/替换）→ 200 OK；默认图恒 200（Fuseki 6.1.0 实测口径——默认图
/// 槽位恒存在，无「新建」态）。空体 204 短路（R10）不受影响。
/// 批 BJ（ADR-BJ1，R1）：存在性判定走 Graph::graph_nonempty 快探针（O(log n)，
/// 不物化不 decode）——旧路径 `quads_in_graph(..).next()` 物化整图记录并逐条
/// decode，在 GSP POST 分片装载热路径上随库规模线性恶化（叠加未 checkpoint 的
/// 脏槽数 = O(n²)，基准装载超线性第一根因）；无快路径实现（None）
/// 回退旧物化判定（trait 缺省兼容面）。
/// 具名图存在性联合判定：兼顾命名图目录登记（保留空具名图）与实际四元组（兼容旧迁移库）
fn named_graph_exists<G: Graph>(graph: &G, target: &NamedNode) -> bool {
    if graph.named_graph_exists(target) == Some(true) {
        return true;
    }
    match graph.graph_nonempty(target) {
        Some(true) => true,
        Some(false) => {
            if graph.has_named_graph_registry() {
                false
            } else {
                graph.named_graphs().any(|name| &name == target)
            }
        }
        None => {
            graph.named_graphs().any(|name| &name == target)
                || graph
                    .quads_in_graph(target, None, None, None)
                    .next()
                    .is_some()
        }
    }
}

fn gsp_success_code<D>(dataset: &D, target: &GspTarget) -> StatusCode
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let created = match target {
        GspTarget::Default => false,
        GspTarget::Named(g) => dataset
            .default_graph()
            .map(|graph| !named_graph_exists(&graph, g))
            .unwrap_or(false), // 读面失败保守按已存在（200）——创建判定只影响成功码不影响写
    };
    if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    }
}

/// GSP 图目标解析（ADR-H4；R10 §4.2）：同现/俱缺/非绝对 IRI → 400。
/// 手解 raw query（非 serde_urlencoded）——GSP 客户端惯用裸 `?default`（无 `=`），
/// serde 形态对裸键行为不直观，手解语义显式（不猜）；未知参数忽略。
/// 解码口径（批 H 深审补丁轮② I-1 修复）：键值均走 routes.rs pct_decode_query
/// 的 **RFC 3986 query 组件语义**——`%XX` 解码保留、`+` 是字面加号**不**转空格
/// （`+`→空格是 application/x-www-form-urlencoded 媒体类型语义，不是 URI 语义；
/// `?graph=` 是 IRI 直嵌非 form 字段，Jena 同口径——旧口径复用 form 语义
/// pct_decode，`?graph=http://ex/a+b` 的数据静默落入图 `http://ex/a b`，
/// 测试锚 gsp_graph_param_plus_is_literal_not_space）
fn parse_gsp_target(raw: Option<&str>) -> Result<GspTarget, (StatusCode, String)> {
    let mut graph: Option<String> = None;
    let mut default = false;
    for pair in raw.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""), // 裸键（?default）按空值处理
        };
        match pct_decode_query(k).as_str() {
            "graph" => graph = Some(pct_decode_query(v)),
            "default" => default = true,
            _ => {} // 未知参数忽略（GSP 实现自定义扩展位，不 400）
        }
    }
    match (graph, default) {
        (Some(_), true) => Err((
            StatusCode::BAD_REQUEST,
            "?graph= 与 ?default 不可同现".to_string(),
        )),
        (None, false) => Err((
            StatusCode::BAD_REQUEST,
            "缺少图目标参数：?graph={uri} 或 ?default".to_string(),
        )),
        (None, true) => Ok(GspTarget::Default),
        (Some(g), false) => {
            if is_absolute_iri(&g) {
                Ok(GspTarget::Named(NamedNode::new(g)))
            } else {
                Err((StatusCode::BAD_REQUEST, format!("?graph= 非绝对 IRI: {g}")))
            }
        }
    }
}

/// 绝对 IRI 判定（R10 §4.2 Indirect Graph Identification，评审 M-1 更正）：
/// RFC 3987 absolute-IRI = scheme ':' ...；scheme = ALPHA *( ALPHA / DIGIT / '+' / '-' / '.' )
/// （批 H T5：pub(crate) 供 shacl_http 的 ?graph= 校验复用同一口径，ADR-H5）
/// 已知边界（评审 spec M-2 如实登记，不修行为）：本判定只校验 scheme 形态，
/// 不拒绝含 `#fragment` 的输入——RFC 3987 absolute-IRI 严格定义不允许 fragment，
/// 但 GSP 图名带 fragment 实为合法命名图（存储/查询侧均按普通 IRI 处理），
/// 误判风险为零（仅多接受一种 spec 严格意义上应 400 的输入），v1 保持宽进。
pub(crate) fn is_absolute_iri(s: &str) -> bool {
    let Some(pos) = s.find(':') else { return false };
    let scheme = &s[..pos];
    !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Content-Type → parser（RdfFormat::from_content_type 七格式分派，
/// update.rs parser_for_path 同模式；不识别 → 415，R10 §5.1 "MUST respond with 415"）。
/// 媒体类型 token 先 lowercase 归一再分派（RFC 2045 §5.1：media type 大小写不敏感，
/// `Text/Turtle` 与 `text/turtle` 等价——评审 spec M-1 修复，协议层归一不动库级
/// from_content_type，T4 库级零改动口径保持；库级归一登记 v2 候选，债务台账附注）。
/// （批 H T5：pub(crate) 供 shacl_http 的 shapes body 分派复用同一面，ADR-H5——
/// 错误消息同步去 GSP 专属措辞，两端点共用口径）
struct ContentTypeParser {
    parser: Box<dyn RdfParser>,
    version: Option<SparqlVersionProfile>,
}

pub(crate) fn parser_for_content_type(
    ct: &str,
) -> Result<Box<dyn RdfParser>, (StatusCode, String)> {
    parser_with_version_for_content_type(ct).map(|parsed| parsed.parser)
}

fn parser_with_version_for_content_type(
    ct: &str,
) -> Result<ContentTypeParser, (StatusCode, String)> {
    let parsed_ct = negotiate::parse_content_type(ct)?;
    let media_type = parsed_ct.essence.as_str();
    if media_type == "application/owl+xml" {
        return Ok(ContentTypeParser {
            parser: Box::new(OwlXmlBridge),
            version: parsed_ct.version,
        });
    }
    if media_type == "text/manchester" || media_type == "application/x-manchester" {
        return Ok(ContentTypeParser {
            parser: Box::new(ManchesterBridge),
            version: parsed_ct.version,
        });
    }
    let fmt = RdfFormat::from_content_type(media_type).ok_or_else(|| {
        (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported Content-Type: {ct}"),
        )
    })?;
    let parser: Box<dyn RdfParser> = match fmt {
        RdfFormat::NTriples => Box::new(NTriplesStarParser),
        RdfFormat::NQuads => Box::new(NQuadsStarParser),
        RdfFormat::Turtle => Box::new(TurtleStarParser),
        RdfFormat::TriG => Box::new(TriGStarParser),
        RdfFormat::JsonLd => Box::new(JsonLdParser),
        RdfFormat::YamlLd => Box::new(rena_rdf::parser::yaml_ld::YamlLdParser),
        RdfFormat::Toon => Box::new(rena_rdf::parser::yaml_ld::ToonParser),
        RdfFormat::RdfXml => Box::new(RdfXmlParser),
        RdfFormat::RdfA => Box::new(RdfaParser),
        RdfFormat::Hdt => Box::new(rena_rdf::parser::hdt::HdtParser),
        RdfFormat::Obo => Box::new(rena_rdf::parser::obo::OboParser),
        RdfFormat::GraphMl => Box::new(rena_rdf::parser::graphml::GraphMlParser),
        RdfFormat::Gexf => Box::new(rena_rdf::parser::gexf::GexfParser),
    };
    Ok(ContentTypeParser {
        parser,
        version: parsed_ct.version,
    })
}

fn parse_raw_quads_with_version(
    parser: &dyn RdfParser,
    body: &[u8],
    ct_version: Option<SparqlVersionProfile>,
) -> Result<Vec<Quad>, (StatusCode, String)> {
    let iter = parser.parse(body);
    let (lo, hi) = iter.size_hint();
    let mut out = Vec::with_capacity(hi.unwrap_or(lo));
    for res in iter {
        out.push(res.map_err(|e| (StatusCode::BAD_REQUEST, format!("RDF parse: {e}")))?);
    }
    if let Some(version) = ct_version {
        if !TermCapabilities::from_quads(&out).supports_version(version) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "RDF 内容包含与 Content-Type version={} 不兼容的三元组项或方向字面量",
                    version.as_str()
                ),
            ));
        }
    }
    Ok(out)
}

fn parse_body_with_version(
    parser: &dyn RdfParser,
    body: &[u8],
    target: &GspTarget,
    ct_version: Option<SparqlVersionProfile>,
) -> Result<Vec<Quad>, (StatusCode, String)> {
    let mut out = parse_raw_quads_with_version(parser, body, ct_version)?;
    let g = match target {
        GspTarget::Default => None,
        GspTarget::Named(nn) => Some(nn.clone()),
    };
    for q in &mut out {
        q.g = g.clone(); // 目标覆盖体内图名（见模块注释 M-10）
    }
    Ok(out)
}

/// Quad → InsertData 的 QuadPat（程序化 AST 构造，graph URI 进数据字段不拼文本）。
/// Term::Triple（quoted triple）七格式解析器均不产出（turtle_star 不在分派面），
/// 防御性映射 400 而非 500——协议层不依赖库级 Eval 报错兜底
fn quad_to_pat(q: &Quad) -> Result<QuadPat, (StatusCode, String)> {
    fn term_pat(t: &Term) -> Result<TermPat, (StatusCode, String)> {
        match t {
            Term::NamedNode(nn) => Ok(TermPat::Iri(nn.0.clone())),
            Term::BlankNode(b) => Ok(TermPat::BlankNode(b.clone())),
            Term::Literal(l) => Ok(TermPat::Literal(
                l.lexical.clone(),
                l.datatype.clone(),
                l.lang.clone(),
                l.dir,
            )),
            Term::Triple(tt) => Ok(TermPat::TripleTerm(Box::new(TripleTermPat {
                // 批 R T7：v1 裁剪（「quoted triple not supported in GSP write」）
                // 清偿——star 解析器切换后 triple term 装载面同步打通；嵌套经
                // term_pat 递归；INSERT DATA ground tt 执行面批 Q1b 已落地
                s: term_pat(&tt.s)?,
                p: TermPat::Iri(tt.p.0.clone()),
                o: term_pat(&tt.o)?,
            }))),
        }
    }
    Ok(QuadPat {
        g: q.g.as_ref().map(|nn| TermPat::Iri(nn.0.clone())),
        triple: TriplePat {
            s: term_pat(&q.s)?,
            p: PredicatePat::Iri(q.p.0.clone()),
            o: term_pat(&q.o)?,
        },
    })
}

/// GspTarget → Clear 的 GraphTarget（ast.rs GraphRefAll 枚举形态实证：Default / Graph(String)）
fn graph_target(t: &GspTarget) -> GraphTarget {
    match t {
        GspTarget::Default => GraphTarget::Default,
        GspTarget::Named(nn) => GraphTarget::Graph(nn.0.clone()),
    }
}

/// Content-Type 头提取（缺失按空串——分派 415，不猜默认格式）
fn content_type(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// 合并请求中全部 `Accept` 头（RFC 9110 §5.3 多头等价逗号拼接）
fn accept(headers: &HeaderMap) -> Option<String> {
    crate::negotiate::combined_header(headers, header::ACCEPT)
}

/// GET /dataset/{ds}/data（GSP 1.2 §5.2 read）：目标具名图不存在返 404（?default 恒存在），
/// 否则收集图内 quads（剥离 g 分量）按 Accept（含 `; version=`）六格式协商输出。
pub async fn gsp_get<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    pm: Option<axum::extract::Extension<rena_storage::rls::PrincipalMarkings>>,
) -> Result<Response, crate::routes::QueryHttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    gsp_read_guarded(
        ds,
        raw,
        st,
        headers,
        pm.map(|axum::extract::Extension(p)| p),
        false,
    )
    .await
}

/// HEAD /dataset/{ds}/data（GSP 1.2 §5.6）：复用存在性判定与 Accept 内容协商，返回同状态与头、空体。
pub async fn gsp_head<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    pm: Option<axum::extract::Extension<rena_storage::rls::PrincipalMarkings>>,
) -> Result<Response, crate::routes::QueryHttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    gsp_read_guarded(
        ds,
        raw,
        st,
        headers,
        pm.map(|axum::extract::Extension(p)| p),
        true,
    )
    .await
}

async fn gsp_read_guarded<D>(
    ds: String,
    raw: Option<String>,
    st: AppState<D>,
    headers: HeaderMap,
    principal: Option<rena_storage::rls::PrincipalMarkings>,
    head_only: bool,
) -> Result<Response, crate::routes::QueryHttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    use std::sync::atomic::{AtomicBool, Ordering};
    // `#148`（H8/H9/H10）：先核验 dataset 存在性（404 优先于 503），再向全局查询内存池准入
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    let memory_lease = st
        .global_query_memory_pool
        .try_acquire_lease()
        .map_err(crate::routes::QueryHttpError::service_unavailable)?;
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    let cancel_in = std::sync::Arc::clone(&cancel);
    let max_ms = st.max_query_ms;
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
        gsp_read_impl(
            &ds,
            dataset,
            raw.as_deref(),
            &headers,
            st.rls_port.as_deref(),
            principal.as_ref(),
            head_only,
        )
    });
    struct CancelOnDrop(std::sync::Arc<AtomicBool>);
    impl Drop for CancelOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let _cg = CancelOnDrop(cancel);
    match handle.await {
        Ok(res) => res.map_err(crate::routes::QueryHttpError::from),
        Err(e) => Err(crate::routes::QueryHttpError::from((
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("blocking 任务 join 失败: {e}"),
        ))),
    }
}

fn gsp_read_collect<G: Graph>(
    g: &G,
    target: &GspTarget,
    lease: Option<&rena_sparql::exec::guard::QueryMemoryLease>,
) -> Result<Vec<Quad>, (StatusCode, String)> {
    let iter: Box<dyn Iterator<Item = Quad> + '_> = match target {
        GspTarget::Default => g.quads(None, None, None),
        GspTarget::Named(nn) => {
            if !named_graph_exists(g, nn) {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("named graph not found: {}", nn.0),
                ));
            }
            g.quads_in_graph(nn, None, None, None)
        }
    };
    let mut quads = Vec::new();
    for q in iter {
        let stripped = Quad { g: None, ..q };
        if let Some(l) = lease {
            l.charge(rena_sparql::exec::guard::estimate_quad_bytes(&stripped))
                .map_err(|e| (StatusCode::SERVICE_UNAVAILABLE, e.to_string()))?;
        }
        quads.push(stripped);
    }
    if let Some(scan_err) = g.take_scan_error() {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, scan_err.to_string()));
    }
    Ok(quads)
}

fn gsp_read_impl<D>(
    ds: &str,
    dataset: std::sync::Arc<D>,
    raw: Option<&str>,
    headers: &HeaderMap,
    rls_port: Option<&dyn rena_storage::rls::RowSecurityFilterPort>,
    principal: Option<&rena_storage::rls::PrincipalMarkings>,
    head_only: bool,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    observability::record_gsp(ds, if head_only { "head" } else { "get" });
    let target = parse_gsp_target(raw)?;
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let lease = rena_sparql::exec::guard::current_memory_lease();
    let rls_filter = match (rls_port, principal) {
        (Some(port), Some(pm)) => {
            match port.plan_read_for_graph(&g, std::sync::Arc::as_ptr(&dataset) as usize, ds, pm) {
                Ok(rena_storage::rls::RlsReadPlan::UnrestrictedPassThrough) => None,
                Ok(rena_storage::rls::RlsReadPlan::Enforced(filter)) => Some(filter),
                Err(e) => {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("RLS policy error: {e}"),
                    ));
                }
            }
        }
        _ => None,
    };
    let quads = if let Some(filter) = rls_filter {
        if let GspTarget::Named(nn) = &target {
            if !filter.is_graph_visible(Some(nn.0.as_str())) {
                return Err((
                    StatusCode::NOT_FOUND,
                    format!("named graph not found: {}", nn.0),
                ));
            }
        }
        let filtered = rena_storage::rls::RlsFilteredGraph { inner: g, filter };
        gsp_read_collect(&filtered, &target, lease.as_deref())?
    } else {
        gsp_read_collect(&g, &target, lease.as_deref())?
    };
    let accept_encoding = crate::negotiate::combined_header(headers, header::ACCEPT_ENCODING);
    let encoding = crate::negotiate::negotiate_encoding(accept_encoding.as_deref())?;
    let accept_str = accept(headers);
    crate::routes::rdf_response_owned(quads, accept_str.as_deref(), encoding, head_only)
}

fn map_gsp_atomic_error(err: AtomicUpdateError<()>) -> (StatusCode, String) {
    match err {
        AtomicUpdateError::Query(q) => query_error_response(q),
        AtomicUpdateError::LimitExceeded(msg) => (StatusCode::PAYLOAD_TOO_LARGE, msg),
        AtomicUpdateError::Storage(StorageError::WriteConflict) => (
            StatusCode::CONFLICT,
            "GSP atomic PUT write conflict after retries".to_string(),
        ),
        AtomicUpdateError::Storage(StorageError::WriteOutcomeUncertain(msg)) => {
            (StatusCode::SERVICE_UNAVAILABLE, msg)
        }
        AtomicUpdateError::Storage(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        AtomicUpdateError::VersionConflict { .. } | AtomicUpdateError::ValidationFailed(()) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "unexpected atomic GSP state error".to_string(),
        ),
    }
}

/// PUT /dataset/{ds}/data（GSP 1.2 §5.3 replace）：单事务原子替换（CREATE SILENT + CLEAR SILENT + INSERT DATA），
/// 任何解析或写入错误整请求回滚不清空原图；新建返 201 / 已存在与默认图返 200。
pub async fn gsp_put<D>(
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
    let st2 = st.clone();
    let raw2 = raw.clone();
    let headers2 = headers.clone();
    crate::routes::run_blocking(move || gsp_put_impl(&ds, raw2.as_deref(), &st2, &headers2, body))
        .await
}

fn gsp_put_impl<D>(
    ds: &str,
    raw: Option<&str>,
    st: &AppState<D>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    observability::record_gsp(ds, "put");
    let target = parse_gsp_target(raw)?;
    reject_reserved_lo_graph(&target)?;
    let parsed_ct = parser_with_version_for_content_type(content_type(headers))?;
    let quads = parse_body_with_version(&*parsed_ct.parser, &body, &target, parsed_ct.version)?;
    let pats = quads
        .iter()
        .map(quad_to_pat)
        .collect::<Result<Vec<_>, _>>()?;
    let mut operations = Vec::new();
    if let GspTarget::Named(graph) = &target {
        operations.push(UpdateOperation::Create {
            silent: true,
            graph: graph.0.clone(),
        });
    }
    operations.extend([
        UpdateOperation::Clear {
            silent: true,
            target: graph_target(&target),
        },
        UpdateOperation::InsertData { quads: pats },
    ]);
    let upd = Update { operations };
    let code = gsp_success_code(dataset.as_ref(), &target);
    let limits = AtomicUpdateLimits {
        max_operations: 16,
        max_overlay_quads: usize::MAX,
    };
    crate::reasoning_http::execute_update_atomic_reasoning::<
        D,
        fn(&OverlayGraph<'_, D::G>) -> Result<(), ()>,
        (),
    >(st, ds, dataset.as_ref(), &upd, None, limits, None)
    .map_err(map_gsp_atomic_error)?;
    st.touch_data_version();
    Ok(code.into_response())
}

/// POST /dataset/{ds}/data（GSP §5.5 merge）：InsertData 并入。空体 → 204 短路
/// （R10 "SHOULD respond with 204"，不做 Content-Type 分派——无解析对象）。
/// 批 BJ（ADR-BJ2，R2）：执行移入阻塞线程池（装载主路径——body 解析 +
/// 单事务批量写均为同步 CPU/IO 段）。
pub async fn gsp_post<D>(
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
    let st2 = st.clone();
    let raw2 = raw.clone();
    let headers2 = headers.clone();
    crate::routes::run_blocking(move || gsp_post_impl(&ds, raw2.as_deref(), &st2, &headers2, body))
        .await
}

fn gsp_post_impl<D>(
    ds: &str,
    raw: Option<&str>,
    st: &AppState<D>,
    headers: &HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    observability::record_gsp(ds, "post");
    let target = parse_gsp_target(raw)?;
    reject_reserved_lo_graph(&target)?;
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    let parsed_ct = parser_with_version_for_content_type(content_type(headers))?;
    let target_graph = match &target {
        GspTarget::Named(graph) => Some(graph),
        GspTarget::Default => None,
    };
    let mut quads = if st.reasoner.is_none() {
        parse_raw_quads_with_version(&*parsed_ct.parser, &body, parsed_ct.version)?
    } else {
        parse_body_with_version(&*parsed_ct.parser, &body, &target, parsed_ct.version)?
    };
    let code = gsp_success_code(dataset.as_ref(), &target);
    if st.reasoner.is_none() {
        // 无推理热路径直走固定目标图批量写事务：省略 QuadPat AST 与逐条 target.g 克隆
        rena_sparql::update::freshen_quads_bnodes_in_place(&mut quads, 0);
        let create_graph = if quads.is_empty() { target_graph } else { None };
        rena_sparql::update::execute_direct_insert_quads_in_graph(
            dataset.as_ref(),
            target_graph,
            create_graph,
            &quads,
        )
        .map_err(query_error_response)?;
        dataset.maybe_checkpoint().map_err(|e| {
            query_error_response(rena_sparql::QueryError::Eval(format!(
                "WAL 阈值 checkpoint 失败: {e}"
            )))
        })?;
        st.touch_data_version();
        return Ok(code.into_response());
    }
    let pats = quads
        .iter()
        .map(quad_to_pat)
        .collect::<Result<Vec<_>, _>>()?;
    let mut operations = Vec::new();
    if pats.is_empty() {
        if let GspTarget::Named(graph) = &target {
            operations.push(UpdateOperation::Create {
                silent: true,
                graph: graph.0.clone(),
            });
        }
    }
    operations.push(UpdateOperation::InsertData { quads: pats });
    let upd = Update { operations };
    crate::reasoning_http::execute_update_reasoning(st, ds, &dataset, &upd)
        .map_err(query_error_response)?;
    st.touch_data_version();
    Ok(code.into_response())
}

/// DELETE /dataset/{ds}/data（GSP 1.2 §5.4）：目标具名图不存在返 404（?default 恒存在并清空返 204）
pub async fn gsp_delete<D>(
    Path(ds): Path<String>,
    RawQuery(raw): RawQuery,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let st2 = st.clone();
    let raw2 = raw.clone();
    crate::routes::run_blocking(move || gsp_delete_impl(&ds, raw2.as_deref(), &st2)).await
}

fn gsp_delete_impl<D>(
    ds: &str,
    raw: Option<&str>,
    st: &AppState<D>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset = st
        .dataset_arc(ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    observability::record_gsp(ds, "delete");
    let target = parse_gsp_target(raw)?;
    reject_reserved_lo_graph(&target)?;
    if let GspTarget::Named(ref nn) = target {
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if !named_graph_exists(&g, nn) {
            return Err((
                StatusCode::NOT_FOUND,
                format!("named graph not found: {}", nn.0),
            ));
        }
    }
    let operation = match target {
        GspTarget::Named(_) => UpdateOperation::Drop {
            silent: true,
            target: graph_target(&target),
        },
        GspTarget::Default => UpdateOperation::Clear {
            silent: true,
            target: graph_target(&target),
        },
    };
    let upd = Update {
        operations: vec![operation],
    };
    crate::reasoning_http::execute_update_reasoning(st, ds, &dataset, &upd)
        .map_err(query_error_response)?;
    st.touch_data_version();
    Ok(StatusCode::NO_CONTENT.into_response())
}

const LO_RESERVED_GRAPH_PREFIX: &str = "urn:rena:lo:";

fn reject_reserved_lo_graph(target: &GspTarget) -> Result<(), (StatusCode, String)> {
    if let GspTarget::Named(graph) = target {
        if graph.0.starts_with(LO_RESERVED_GRAPH_PREFIX) {
            return Err((
                StatusCode::FORBIDDEN,
                format!(
                    "forbidden mutation of reserved Living Ontology system graph: {}",
                    graph.0
                ),
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 批 CE（P2 #11）：OWL 语法桥接适配器（rena-fuseki → rena-owl 边——
// srl_bridge 先例；rena-rdf 的 RdfFormat 不扩非 RDF 格式）
// ---------------------------------------------------------------------------

/// OWL/XML → quads（rena_owl::owlxml 单源；错误映射 RdfError::Parse）
struct OwlXmlBridge;

impl rena_rdf::parser::RdfParser for OwlXmlBridge {
    fn parse<'a>(
        &self,
        reader: &'a [u8],
    ) -> Box<dyn Iterator<Item = Result<rena_rdf::term::Quad, rena_rdf::error::RdfError>> + 'a>
    {
        match rena_owl::owlxml::parse_owl_xml(reader) {
            Ok(quads) => Box::new(quads.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(rena_rdf::error::RdfError::Parse {
                line: e.line as usize,
                col: e.column as usize,
                kind: format!("OWL/XML: {e}"),
            }))),
        }
    }
    fn format(&self) -> rena_rdf::parser::RdfFormat {
        rena_rdf::parser::RdfFormat::RdfXml // 装载面归类（产物面 = RDF 图）
    }
}

/// Manchester Syntax → quads（rena_owl::manchester 单源）
struct ManchesterBridge;

impl rena_rdf::parser::RdfParser for ManchesterBridge {
    fn parse<'a>(
        &self,
        reader: &'a [u8],
    ) -> Box<dyn Iterator<Item = Result<rena_rdf::term::Quad, rena_rdf::error::RdfError>> + 'a>
    {
        match rena_owl::manchester::parse_manchester(reader) {
            Ok(quads) => Box::new(quads.into_iter().map(Ok)),
            Err(e) => Box::new(std::iter::once(Err(rena_rdf::error::RdfError::Parse {
                line: e.line as usize,
                col: e.column as usize,
                kind: format!("Manchester: {e}"),
            }))),
        }
    }
    fn format(&self) -> rena_rdf::parser::RdfFormat {
        rena_rdf::parser::RdfFormat::RdfXml
    }
}
