//! /update 端点（批 H T3；接口文档 §1.2；SPARQL 1.1 Protocol §2.2 两形态）
//!
//! - 两形态分派复用 routes.rs 严格分派模式：`application/x-www-form-urlencoded` 取
//!   `update` 表单字段，其余按 `application/sparql-update` 裸体处理（不猜，详设 §3.6.6）；
//! - 成功 204 No Content（接口文档 §1.2 契约行，评审 M-11 钉死防漂移）；
//! - 错误映射（接口文档 §错误码表）：语法/Unsupported→400、dataset 不存在→404、
//!   LOAD 越白名单→403、内部→500；**优先级与 routes.rs run_query 对齐——
//!   dataset 查找（404）先于 parse_update（400）**（审查 M-1：query/update 两侧
//!   同序，「不存在 dataset + 语法错误 → 404」由 fsk_update_error_mapping ④锁定）；
//! - LOAD 白名单（ADR-H3，Debt #13 附注「协议层必须做路径白名单/根目录限制」兑现）：
//!   协议层 AST 预检 + 根目录 canonicalize 前缀校验，`..`/符号链接/file:// 变体/
//!   大小写均无逃逸；**空白名单 = 全拒（安全默认）**；
//! - 预检与 execute_update 共享同一次 parse_update 的 AST（无双重解析）；
//! - 库级 API 零改动（rena-sparql update.rs 不动——白名单纯协议层职责）；
//! - PostWriteHook：HTTP 层 v1 不接推理 hook（批 G hook 是库级接线位），
//!   走 execute_update 默认入口（内部传 noop hook）。

use crate::aux_cache::AuxCacheKey;
use crate::gsp::is_absolute_iri;
use crate::negotiate;
use crate::observability;
use crate::protocol_dataset;
use crate::reasoning_http::{
    execute_update_atomic_reasoning_with_receipt, execute_update_reasoning,
};
use crate::routes::{attach_service_desc_link, query_error_response};
use crate::state::{AppState, ShaclBaselineEntry};
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rena_rdf::term::{NamedNode, Quad};
use rena_shacl::engine::{CoreValidator, NamedGraphView, ShaclValidator};
use rena_shacl::error::ShaclError;
use rena_shacl::incremental::{
    IncrementalEvalOutcome, IncrementalShaclSession, ShaclDelta, ShapeDependencyPlan,
};
use rena_shacl::shape::ShapesGraph;
use rena_sparql::ast::{Update, UpdateOperation};
use rena_sparql::parser::{parse_update_with_version, SparqlVersionProfile};
use rena_sparql::update::apply_protocol_using;
use rena_sparql::update_atomic::{AtomicUpdateError, AtomicUpdateLimits, OverlayGraph};
use rena_storage::{Dataset, Graph, ReadOnlySnapshot, StorageError};
use std::cell::RefCell;
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::Arc;

const SHACL_MAX_DELTA_TRIPLES: usize = 2048;

struct PendingShaclPublish {
    shapes_graph_iri: String,
    target_graph_key: Option<String>,
    compiled_shapes: Arc<ShapesGraph>,
    dependency_plan: Arc<ShapeDependencyPlan>,
    next_session: Option<IncrementalShaclSession>,
}

fn map_shacl_err(e: ShaclError) -> PreCommitShaclError {
    match e {
        ShaclError::MalformedShape(_) => PreCommitShaclError::MalformedShape(e.to_string()),
        ShaclError::EvalError(_) => PreCommitShaclError::EvalError(e.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_atomic_shacl_view<S: ReadOnlySnapshot>(
    view: &S,
    compiled_shapes: &ShapesGraph,
    dependency_plan: &ShapeDependencyPlan,
    validator_engine: &CoreValidator,
    reasoner_touches_target: bool,
    shapes_modified: bool,
    baseline_opt: Option<IncrementalShaclSession>,
    delta: rena_sparql::update_atomic::OverlayGraphDelta,
) -> Result<
    (
        rena_shacl::report::ValidationReport,
        Option<IncrementalShaclSession>,
    ),
    PreCommitShaclError,
> {
    if reasoner_touches_target {
        let report = validator_engine
            .validate(view, compiled_shapes)
            .map_err(map_shacl_err)?;
        return Ok((report, None));
    }
    let delta_len = delta.removed.len().saturating_add(delta.added.len());
    if !shapes_modified && !delta.graph_dropped && delta_len <= SHACL_MAX_DELTA_TRIPLES {
        if let Some(mut sess) = baseline_opt {
            let shacl_delta = ShaclDelta {
                removed: delta.removed,
                inserted: delta.added,
            };
            let outcome = sess
                .apply_delta(view, compiled_shapes, validator_engine, &shacl_delta)
                .map_err(map_shacl_err)?;
            let report = match outcome {
                IncrementalEvalOutcome::Incremental { report, .. }
                | IncrementalEvalOutcome::FallbackFull { report, .. } => report,
            };
            return Ok((report, Some(sess)));
        }
    }
    let sess = IncrementalShaclSession::from_baseline_with_plan(
        view,
        compiled_shapes,
        dependency_plan.clone(),
        validator_engine,
    )
    .map_err(map_shacl_err)?;
    let report = sess.baseline_report().clone();
    Ok((report, Some(sess)))
}

/// 更新请求入口（POST /dataset/{ds}/update；两形态分派）。
/// 批 H T6（ADR-H7 表第 4 行）：外壳统一记账 rena_update_requests_total
/// {ds, result=ok/error}——横切面收敛外壳，impl 行为语义零改动。
/// ds label 经 ds_label_for 归一（双审 I-1：计数点在 impl 的 dataset 查找
/// 之前的外壳，未注册一律 "-"，防 label 基数无界 DoS）
pub async fn update_post<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    RawQuery(raw): RawQuery,
    body: String,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let ds_label = observability::ds_label_for(&st, &ds).to_string();
    let metric_recorded = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let result = update_post_impl(
        &ds,
        st,
        headers,
        raw,
        body,
        ds_label.clone(),
        Arc::clone(&metric_recorded),
    )
    .await;
    // 解析期错误或 blocking task join 失败由外层补记；正常执行由 task 自记，
    // 即使客户端断开导致 handler future 被 drop，提交结果仍有指标。
    if !metric_recorded.swap(true, std::sync::atomic::Ordering::AcqRel) {
        observability::record_update(&ds_label, false);
    }
    attach_service_desc_link(&ds, result)
}

/// /update 实现（T6 拆分为 metrics 记账让位——行为语义零改动）
async fn update_post_impl<D>(
    ds: &str,
    st: AppState<D>,
    headers: HeaderMap,
    raw_query: Option<String>,
    body: String,
    ds_label: String,
    metric_recorded: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let raw_ct = match headers.get(header::CONTENT_TYPE) {
        Some(v) => Some(
            v.to_str()
                .map_err(|_| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Content-Type 非有效 ASCII".to_string(),
                    )
                })?
                .to_string(),
        ),
        None => None,
    };
    let ds = ds.to_string();
    // 批 CC：同步 parse/执行/事务提交统一移入 blocking pool。RaftDataset::commit
    // 会等待 apply；旧形态占住 Tokio worker，恰好饿死本进程接收 peer HTTP
    // 消息的 runtime，导致“请求超时后才提交”的共识 I/O 自阻塞。
    crate::routes::run_blocking(move || {
        let result = (|| {
            // dataset 查找（404）先于参数与语法校验（400）——与 query 错误优先级同序
            let dataset =
                {
                    let datasets = st.datasets.read().map_err(|_| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "dataset registry lock poisoned".to_string(),
                        )
                    })?;
                    Arc::clone(datasets.get(&ds).ok_or_else(|| {
                        (StatusCode::NOT_FOUND, format!("dataset not found: {ds}"))
                    })?)
                };
            let parsed_ct = raw_ct
                .as_deref()
                .map(negotiate::parse_content_type)
                .transpose()?;
            let is_form = parsed_ct
                .as_ref()
                .is_some_and(|ct| ct.essence == "application/x-www-form-urlencoded");
            let version_profile = parsed_ct
                .and_then(|ct| ct.version)
                .unwrap_or(SparqlVersionProfile::V1_2);
            let params =
                protocol_dataset::parse_update_params(raw_query.as_deref(), &body, is_form)?;
            // 批 BZ（ADR-BZ2）：写只在当前版本；dataset 404 先于本拒。
            if params.has_version_param {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "写只在当前版本：update 不接受 version 参数（钉扎快照为只读面——\
                 POST /dataset/{ds}/pins 颁发的票仅用于 query 钉扎读）"
                        .to_string(),
                ));
            }
            let text = params.update.ok_or_else(|| {
                (
                    StatusCode::BAD_REQUEST,
                    "missing update form field".to_string(),
                )
            })?;
            let parsed_upd =
                parse_update_with_version(&text, version_profile).map_err(query_error_response)?;
            let upd = apply_protocol_using(
                &parsed_upd,
                &params.using_graph_uri,
                &params.using_named_graph_uri,
            )
            .map_err(query_error_response)?;
            check_load_whitelist(&upd, &st.load_roots)?;
            let atomic_opts = parse_atomic_headers(&headers)?;
            let version_before = dataset.committed_version();
            let outcome: Result<Response, (StatusCode, String)> = if atomic_opts.atomic {
                let dataset_ptr = Arc::as_ptr(&dataset) as usize;
                let dataset_uid = st.dataset_uid_for(&ds, &dataset);
                let pending_shacl: RefCell<Option<PendingShaclPublish>> = RefCell::new(None);
                let mut validator =
                    |overlay: &OverlayGraph<'_, D::G>| -> Result<(), PreCommitShaclError> {
                        *pending_shacl.borrow_mut() = None;
                        let Some(shapes_nn) = &atomic_opts.shapes_graph else {
                            return Ok(());
                        };
                        if let Some(err) = overlay.take_scan_error() {
                            return Err(PreCommitShaclError::EvalError(err.to_string()));
                        }
                        let target_opt = atomic_opts.shapes_target_graph.as_ref();
                        let target_key = target_opt.map(|n| n.0.clone());
                        let shapes_gen_before = overlay.base_graph_generation(Some(shapes_nn));
                        let data_gen_before = overlay.base_graph_generation(target_opt);
                        let base_ver_before = overlay.base_snapshot_txid();
                        let shapes_modified = overlay.shapes_graph_modified(shapes_nn);

                        let cached = if !shapes_modified {
                            let guard = st.shacl_incremental_cache.read().map_err(|_| {
                                PreCommitShaclError::EvalError(
                                    "shacl incremental cache lock poisoned".into(),
                                )
                            })?;
                            guard
                                .get(&(ds.clone(), shapes_nn.0.clone()))
                                .and_then(|entry| {
                                    let shapes_match = entry.dataset_uid == dataset_uid
                                        && entry.dataset_ptr == dataset_ptr
                                        && matches!(
                                            (entry.shapes_graph_generation, shapes_gen_before),
                                            (Some(a), Some(b)) if a == b
                                        );
                                    if !shapes_match {
                                        return None;
                                    }
                                    let baseline = entry.baseline.as_ref().and_then(|b| {
                                        let gen_ok = matches!(
                                            (b.data_generation, data_gen_before),
                                            (Some(a), Some(b_gen)) if a == b_gen
                                        );
                                        let ver_ok = matches!(
                                            (b.committed_version, base_ver_before),
                                            (Some(a), Some(b_ver)) if a == b_ver
                                        );
                                        if b.target_graph == target_key && gen_ok && ver_ok {
                                            Some((*b.session).clone())
                                        } else {
                                            None
                                        }
                                    });
                                    Some((
                                        Arc::clone(&entry.compiled_shapes),
                                        Arc::clone(&entry.dependency_plan),
                                        baseline,
                                    ))
                                })
                        } else {
                            None
                        };
                        if cached.is_some() {
                            st.aux_cache_budget
                                .touch(&AuxCacheKey::Shacl(ds.clone(), shapes_nn.0.clone()));
                        }

                        let (compiled_shapes, dependency_plan, baseline_opt) = match cached {
                            Some(hit) => hit,
                            None => {
                                let shapes_quads: Vec<Quad> = overlay
                                    .quads_in_graph(shapes_nn, None, None, None)
                                    .collect();
                                if let Some(err) = overlay.take_scan_error() {
                                    return Err(PreCommitShaclError::EvalError(err.to_string()));
                                }
                                if shapes_quads.is_empty() {
                                    return Err(PreCommitShaclError::EmptyShapesGraph(format!(
                                        "X-Rena-Shapes-Graph 为空或不存在: {}",
                                        shapes_nn.0
                                    )));
                                }
                                let compiled = Arc::new(
                                    ShapesGraph::from_quads(&shapes_quads)
                                        .map_err(map_shacl_err)?,
                                );
                                let plan = Arc::new(ShapeDependencyPlan::compile(&compiled));
                                (compiled, plan, None)
                            }
                        };

                        let evaluator = Arc::new(crate::sparql_bridge::FusekiSparqlBridge);
                        let validator_engine = CoreValidator::with_sparql_evaluator(evaluator);
                        let reasoner_touches_target =
                            st.reasoner.is_some() && atomic_opts.shapes_target_graph.is_none();
                        let delta = overlay.delta_for_graph(target_opt);

                        let (report, next_session) = match target_opt {
                            Some(target_nn) => {
                                let view = NamedGraphView::new(overlay, target_nn.clone());
                                eval_atomic_shacl_view(
                                    &view,
                                    &compiled_shapes,
                                    &dependency_plan,
                                    &validator_engine,
                                    reasoner_touches_target,
                                    shapes_modified,
                                    baseline_opt,
                                    delta,
                                )?
                            }
                            None => eval_atomic_shacl_view(
                                overlay,
                                &compiled_shapes,
                                &dependency_plan,
                                &validator_engine,
                                reasoner_touches_target,
                                shapes_modified,
                                baseline_opt,
                                delta,
                            )?,
                        };
                        if let Some(err) = overlay.take_scan_error() {
                            return Err(PreCommitShaclError::EvalError(err.to_string()));
                        }
                        if report.has_violation {
                            return Err(PreCommitShaclError::Violation(report.to_sparql_json()));
                        }
                        *pending_shacl.borrow_mut() = Some(PendingShaclPublish {
                            shapes_graph_iri: shapes_nn.0.clone(),
                            target_graph_key: target_key,
                            compiled_shapes,
                            dependency_plan,
                            next_session,
                        });
                        Ok(())
                    };
                match execute_update_atomic_reasoning_with_receipt(
                    &st,
                    &ds,
                    dataset.as_ref(),
                    &upd,
                    atomic_opts.expected_version,
                    AtomicUpdateLimits::default(),
                    Some(&mut validator),
                    atomic_opts.shapes_graph.as_ref(),
                    atomic_opts.shapes_target_graph.as_ref(),
                ) {
                    Ok(receipt) => {
                        if let Some(ref shapes_nn) = atomic_opts.shapes_graph {
                            let reasoner_touches_target =
                                st.reasoner.is_some() && atomic_opts.shapes_target_graph.is_none();
                            if reasoner_touches_target {
                                st.invalidate_shacl_default_graph(&ds, &shapes_nn.0);
                            } else if !receipt.noop && receipt.exact_txid.is_some() {
                                if let Some(pub_item) = pending_shacl.into_inner() {
                                    let baseline = pub_item.next_session.and_then(|sess| {
                                        match (receipt.target_gen_after, receipt.committed_version)
                                        {
                                            (Some(data_gen), Some(ver)) => {
                                                Some(ShaclBaselineEntry {
                                                    target_graph: pub_item.target_graph_key,
                                                    data_generation: Some(data_gen),
                                                    committed_version: Some(ver),
                                                    session: Arc::new(sess),
                                                })
                                            }
                                            _ => None,
                                        }
                                    });
                                    let _ = st.publish_shacl_incremental(
                                        &ds,
                                        &pub_item.shapes_graph_iri,
                                        dataset_ptr,
                                        dataset_uid,
                                        receipt.shapes_gen_after,
                                        pub_item.compiled_shapes,
                                        pub_item.dependency_plan,
                                        baseline,
                                    );
                                }
                            }
                        }
                        Ok(StatusCode::NO_CONTENT.into_response())
                    }
                    Err(e) => map_atomic_error(e),
                }
            } else {
                execute_update_reasoning(&st, &ds, dataset.as_ref(), &upd)
                    .map(|()| StatusCode::NO_CONTENT.into_response())
                    .map_err(query_error_response)
            };
            let version_after = dataset.committed_version();
            let may_have_changed = match (version_before, version_after) {
                (Some(before), Some(after)) => before != after,
                _ => !atomic_opts.atomic,
            };
            if may_have_changed {
                // 多操作 update 允许前项提交、后项失败；缓存失效不能只挂 Ok 尾部。
                st.touch_data_version();
            }
            outcome
        })();
        let ok = result.as_ref().is_ok_and(|resp| resp.status().is_success());
        observability::record_update(&ds_label, ok);
        metric_recorded.store(true, std::sync::atomic::Ordering::Release);
        result
    })
    .await
}

struct AtomicHeaders {
    atomic: bool,
    expected_version: Option<u64>,
    shapes_graph: Option<NamedNode>,
    shapes_target_graph: Option<NamedNode>,
}

enum PreCommitShaclError {
    EmptyShapesGraph(String),
    MalformedShape(String),
    EvalError(String),
    Violation(serde_json::Value),
}

fn parse_atomic_headers(headers: &HeaderMap) -> Result<AtomicHeaders, (StatusCode, String)> {
    let header_str = |name: &str| -> Result<Option<String>, (StatusCode, String)> {
        let Some(val) = headers.get(name) else {
            return Ok(None);
        };
        let s = val
            .to_str()
            .map_err(|_| (StatusCode::BAD_REQUEST, format!("{name} 头非有效 UTF-8")))?
            .trim()
            .to_string();
        if s.is_empty() {
            return Err((StatusCode::BAD_REQUEST, format!("{name} 头不能为空")));
        }
        Ok(Some(s))
    };

    let atomic = match header_str("x-rena-transaction")? {
        None => false,
        Some(v) if v.eq_ignore_ascii_case("default") => false,
        Some(v) if v.eq_ignore_ascii_case("atomic") => true,
        Some(v) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("X-Rena-Transaction 仅支持 default 或 atomic，实际: {v}"),
            ));
        }
    };

    let expected_version = match header_str("x-rena-expected-version")? {
        None => None,
        Some(v) => Some(v.parse::<u64>().map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                format!("X-Rena-Expected-Version 须为无符号整数 u64: {v}"),
            )
        })?),
    };

    let shapes_graph = match header_str("x-rena-shapes-graph")? {
        None => None,
        Some(iri) if is_absolute_iri(&iri) => Some(NamedNode::new(iri)),
        Some(iri) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("X-Rena-Shapes-Graph 须为绝对 IRI: {iri}"),
            ));
        }
    };

    let shapes_target_graph = match header_str("x-rena-shapes-target-graph")? {
        None => None,
        Some(iri) if is_absolute_iri(&iri) => Some(NamedNode::new(iri)),
        Some(iri) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("X-Rena-Shapes-Target-Graph 须为绝对 IRI: {iri}"),
            ));
        }
    };

    if !atomic
        && (expected_version.is_some() || shapes_graph.is_some() || shapes_target_graph.is_some())
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "X-Rena-Expected-Version / X-Rena-Shapes-* 仅在 X-Rena-Transaction: atomic 模式下可用"
                .to_string(),
        ));
    }

    if shapes_target_graph.is_some() && shapes_graph.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            "指定 X-Rena-Shapes-Target-Graph 时必须同时指定 X-Rena-Shapes-Graph".to_string(),
        ));
    }

    Ok(AtomicHeaders {
        atomic,
        expected_version,
        shapes_graph,
        shapes_target_graph,
    })
}

fn map_atomic_error(
    err: AtomicUpdateError<PreCommitShaclError>,
) -> Result<Response, (StatusCode, String)> {
    match err {
        AtomicUpdateError::VersionConflict { expected, actual } => {
            let body = serde_json::json!({
                "error": "version_conflict",
                "expected": expected,
                "actual": actual,
            });
            Ok((
                StatusCode::CONFLICT,
                [(header::CONTENT_TYPE, "application/json")],
                axum::Json(body),
            )
                .into_response())
        }
        AtomicUpdateError::LimitExceeded(msg) => Err((StatusCode::PAYLOAD_TOO_LARGE, msg)),
        AtomicUpdateError::ValidationFailed(PreCommitShaclError::Violation(json_report)) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            [(header::CONTENT_TYPE, "application/sparql-results+json")],
            axum::Json(json_report),
        )
            .into_response()),
        AtomicUpdateError::ValidationFailed(
            PreCommitShaclError::EmptyShapesGraph(msg) | PreCommitShaclError::MalformedShape(msg),
        ) => Err((StatusCode::BAD_REQUEST, msg)),
        AtomicUpdateError::ValidationFailed(PreCommitShaclError::EvalError(msg)) => {
            Err((StatusCode::INTERNAL_SERVER_ERROR, msg))
        }
        AtomicUpdateError::Query(q) => Err(query_error_response(q)),
        AtomicUpdateError::Storage(StorageError::WriteConflict) => Err((
            StatusCode::CONFLICT,
            "atomic update write conflict after retries".to_string(),
        )),
        AtomicUpdateError::Storage(StorageError::WriteOutcomeUncertain(msg)) => {
            Err((StatusCode::SERVICE_UNAVAILABLE, msg))
        }
        AtomicUpdateError::Storage(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

/// LOAD 白名单预检（ADR-H3①）：遍历同一次 parse_update 的 AST，收集全部
/// `Load` 操作的 source：①`file://` 前缀剥离；②含 `://` 其他 scheme → 跳过
/// （库级已处理：非 SILENT → Unsupported → 400、SILENT → no-op，Debt #13 语义保持）；
/// ③本地路径 → 白名单校验，越名单 → 403。
/// 响应体含被拒路径 + 已配置根条数提示（不泄露根全路径清单，ADR-H3③安全面）。
fn check_load_whitelist(upd: &Update, roots: &[PathBuf]) -> Result<(), (StatusCode, String)> {
    for op in &upd.operations {
        if let UpdateOperation::Load { source, .. } = op {
            let path = source.strip_prefix("file://").unwrap_or(source);
            if path.contains("://") {
                continue; // 远程 scheme：库级 Unsupported/SILENT 处理，协议层不预检
            }
            if !path_in_roots(path, roots) {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!(
                        "LOAD path outside allowed roots: {source}（已配置 {} 个根）",
                        roots.len()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// 白名单根规范化（build_router_with_config 装配期调用，ADR-H3②）：
/// canonicalize 成功（解析符号链接/Windows 大小写，与请求路径比较口径一致）
/// → 入白名单；**canonicalize 失败（不存在/不可读）的根直接丢弃、不进入
/// 白名单（批 H 终审 M-1 真 fail-closed）**——旧口径「回落 lexical 形态，
/// 匹配不到任何请求路径」经终审实证失实：path_in_roots 对不存在文件按
/// lexical 前缀比较，ghost 根下的路径实则前缀匹配放行（LOAD SILENT 实得
/// 204 no-op），并非等同全拒；丢弃后 ghost 根下一切 LOAD 403，与
/// 「空白名单 = 全拒」安全默认同口径。代价：装配期不存在的根即便事后创建
/// 也不被追认（须重启/重装配生效）——CLI 路径 resolve_load_roots 启动期
/// fail-fast 已拦截不存在根，本函数仅防御 build_router_with_config 直传
/// 场景，可接受。启动期报错退出由 rena serve 负责（库内不 panic/
/// 不退出，库/二进制职责分离）。
/// 批 H 深审补丁轮② I-3：丢弃时 tracing::warn!（含被丢弃的根路径与原因）——
/// 旧 `.ok()` 静默丢弃，运维侧「配了根却全 403」无任何线索；warn 级别（非
/// error）：库内不退出、行为本身 fail-closed 安全，但配置未生效属值得
/// 人工关注的运维事件。无 tracing-test 先例，日志输出实跑肉眼确认
pub fn normalize_root(root: PathBuf) -> Option<PathBuf> {
    match std::fs::canonicalize(&root) {
        Ok(canon) => Some(strip_verbatim_prefix(canon)),
        Err(e) => {
            tracing::warn!(
                root = %root.display(),
                error = %e,
                "LOAD 白名单根 canonicalize 失败，装配期丢弃（fail-closed：该根下一切 LOAD 403）"
            );
            None
        }
    }
}

/// 路径是否落在白名单根内（ADR-H3②算法）：
/// ①请求路径绝对化（相对路径按进程 cwd 解析，与库级 load_impl 口径一致）
///   并做 lexical 规范化（逐段消解 `.` 与 `..`，防 `..` 逃逸）；
/// ②canonicalize 成功（文件存在，同时解析符号链接与 Windows 大小写变体）
///   → canonical 形态与根比逐组件前缀；
/// ③canonicalize 失败（文件不存在）→ 按 lexical 规范化路径与根比前缀——
///   前缀不匹配即拒绝；匹配则放行，由库级 read 报错 / SILENT no-op 兜底
///   （不存在的文件 LOAD 不出数据，SILENT 语义不被预检破坏）。
///   注：白名单根本身在装配期均已 canonicalize 成功（批 H 终审 M-1 真
///   fail-closed——normalize_root 丢弃失败的根），故本分支只可能命中
///   「存在根下的不存在文件」，不存在 ghost 根放行面。
fn path_in_roots(path: &str, roots: &[PathBuf]) -> bool {
    let norm = lexical_normalize(&absolutize(path));
    let canon = std::fs::canonicalize(&norm).ok().map(strip_verbatim_prefix);
    roots.iter().any(|root| match &canon {
        Some(c) => path_starts_with(c, root),
        None => path_starts_with(&norm, root),
    })
}

/// 相对路径按进程 cwd 绝对化（库级 load_impl 同以 cwd 解析相对路径，口径对齐）；
/// cwd 获取失败退回原路径（后续比较不过即拒绝，fail-closed 不放行）
fn absolutize(path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        p
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(p),
            Err(_) => p,
        }
    }
}

/// lexical 规范化：逐段消解 `.`；`..` 弹栈（根处弹不动为止——不可逃逸到根之上；
/// 相对 `..` 多于前缀深度时出栈为空，后续前缀比较不过即拒绝，fail-closed）
fn lexical_normalize(p: &FsPath) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 逐组件前缀比较（防 `C:/allowed2` 误配 `C:/allowed` 的字符串前缀陷阱）；
/// Windows 文件系统大小写不敏感——组件比较同步大小写折叠，
/// 大小写变体既不可逃逸也不被误拒
fn path_starts_with(p: &FsPath, root: &FsPath) -> bool {
    let mut pc = p.components();
    for rc in root.components() {
        let Some(c) = pc.next() else { return false };
        let a = c.as_os_str().to_string_lossy();
        let b = rc.as_os_str().to_string_lossy();
        let eq = if cfg!(windows) {
            a.to_lowercase() == b.to_lowercase()
        } else {
            a == b
        };
        if !eq {
            return false;
        }
    }
    true
}

/// Windows canonicalize 产出 `\\?\` verbatim 前缀——剥离以便与 lexical 形态
/// 同口径逐组件比较（白名单根与请求路径两侧同函数处理，比较口径一致）
fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => p,
    }
}
