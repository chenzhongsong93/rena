//! 批 AV（ADR-AV1/AV2）：OWL RL/RDFS 生产装配——写路径物化 hook 接线 +
//! explain 端点。批 AS ADR-AS5 归口清偿（fuseki/CLI 无 OWL RL 生产装配线的
//! 前置补齐）。
//!
//! ## 装配方案（核心裁决：请求作用域临时 session + DerivedState 侧表）
//!
//! `ReasonerSession<'d, D>` 借 `&D` 且 on_write 需 `&mut self`——无法在
//! AppState 内持久持有（自引用）。解法 = 批 X ADR-X1 DerivedState 协议的
//! 设计意图兑现：侧表持久（AppState.reasoner_states），请求先在注册表短读锁
//! 内 clone `Arc<D>`，锁外临时构造 session → restore → execute hook → export
//! 存回。Arc 保证动态摘册后在飞请求安全收尾；侧表发布前校验实例仍在册。
//!
//! 已知边界（ADR-AV1，文档化）：GSP/oag bulk-insert/action 端点写不经
//! execute_update 管线——不触发 hook，派生面滞后到下一次 update（批 W
//! synced_size 漂移哨兵强制重算自愈，ADR-W4-3 机制天然兜底）。全写面 hook
//! 统一挂载归后续批。

use crate::aux_cache::AuxCacheKey;
use crate::state::{AppState, ReasonerConfig};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rena_owl::error::ReasonerError;
use rena_owl::id_fact_store::HotIdFacts;
use rena_owl::materialization::{
    CompactDerivedState, DerivedStateDelta, MaterializeMode, ReasonerSession,
};
use rena_rdf::serializer::RdfSerializer;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::ast::Update;
use rena_sparql::update::{execute_update_with_hook, execute_update_with_hook_and_progress};
use rena_sparql::update_atomic::{
    execute_update_atomic_with_receipt, AtomicCommitReceipt, AtomicUpdateError, AtomicUpdateLimits,
    OverlayGraph,
};
use rena_sparql::QueryError;
use rena_storage::Dataset;
use std::cell::{Cell, RefCell};
use std::sync::Arc;

/// 批 AV 默认物化限额（Eager 同事务——首写全量闭包上界；比引擎 Default 宽
/// 松一档：生产装配容忍大闭包，超限 400 fail-closed 不静默）
const REASON_LIMITS: rena_owl::engine::MaterializeLimits = rena_owl::engine::MaterializeLimits {
    max_derived_triples: 10_000_000,
    max_rounds: 100_000,
    max_derivation_records: 1_000_000,
};

/// 两阶段推理提交暂存快照（O(1) 共享 `Arc<CompactDerivedState>`、`DerivedStateDelta` 与 CoW `Arc<HotIdFacts>`）
pub struct PreparedReasoningState {
    pub(crate) derived_state: Arc<CompactDerivedState>,
    pub(crate) delta: Option<DerivedStateDelta>,
    pub(crate) prev_committed_version: Option<u64>,
    pub(crate) hot_id_facts: Option<Arc<HotIdFacts>>,
}

struct WarmReasonerSnapshot {
    state: Arc<CompactDerivedState>,
    hot_id_facts: Option<Arc<HotIdFacts>>,
    same_version: bool,
    committed_version: Option<u64>,
}

/// 请求作用域临时 session 构造（热命中时 `attach_hot_state_compact` 零深拷贝恢复，版本漂移回退保守重同步）
fn build_session<'d, D: Dataset>(
    cfg: ReasonerConfig,
    ds: &'d D,
    saved: Option<WarmReasonerSnapshot>,
) -> Result<ReasonerSession<'d, D>, ReasonerError> {
    let mut session = match cfg {
        ReasonerConfig::OwlRl => ReasonerSession::new_owl_rl(
            ds,
            MaterializeMode::Eager,
            rena_owl::rule::RlConfig::default(),
            REASON_LIMITS,
        )?,
        ReasonerConfig::Rdfs => {
            ReasonerSession::new_rdfs(ds, MaterializeMode::Eager, REASON_LIMITS)?
        }
        // 批 CE（P2 #9）：EL profile 会话（前向补全物化形态）；QL profile
        // = 查询重写面——写路径物化恒等（不产派生——QL 语义在查询期重写
        // 兑现，见接口文档 profile 段；此处会话用 EL 补全集退化承载写面
        // 物化钩子零行为）
        ReasonerConfig::OwlEl => {
            ReasonerSession::new_owl_el(ds, MaterializeMode::Eager, REASON_LIMITS)?
        }
        ReasonerConfig::OwlQl => {
            ReasonerSession::new_owl_el(ds, MaterializeMode::Eager, REASON_LIMITS)?
        }
    };
    if let Some(snap) = saved {
        session.attach_hot_state_compact(snap.state, snap.hot_id_facts, snap.same_version)?;
    }
    Ok(session)
}

fn saved_reasoning_state<D: Dataset>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    cfg: ReasonerConfig,
) -> Result<Option<WarmReasonerSnapshot>, String> {
    let dataset_ptr = dataset as *const D as usize;
    let dataset_uid = st.dataset_uid_for_ptr(ds_name, dataset_ptr);
    let current_ver = dataset.committed_version();
    if let Some((state, hot)) = {
        let hot_cache = st
            .hot_reasoner_cache
            .read()
            .map_err(|_| "hot reasoner cache lock poisoned".to_string())?;
        hot_cache.get(ds_name).and_then(|entry| {
            let ver_ok =
                matches!((entry.committed_version, current_ver), (Some(a), Some(b)) if a == b);
            if entry.dataset_uid == dataset_uid
                && entry.dataset_ptr == dataset_ptr
                && entry.config == cfg
                && ver_ok
            {
                Some((
                    Arc::clone(&entry.derived_state),
                    Arc::clone(&entry.hot_id_facts),
                ))
            } else {
                None
            }
        })
    } {
        st.aux_cache_budget
            .touch(&AuxCacheKey::HotReasoner(ds_name.to_string()));
        return Ok(Some(WarmReasonerSnapshot {
            state,
            hot_id_facts: Some(hot),
            same_version: true,
            committed_version: current_ver,
        }));
    }

    let state = st
        .reasoner_states
        .read()
        .map_err(|_| "reasoner state lock poisoned".to_string())?
        .get(ds_name)
        .cloned();
    let version = st
        .reasoner_state_versions
        .read()
        .map_err(|_| "reasoner state version lock poisoned".to_string())?
        .get(ds_name)
        .copied();
    Ok(state.map(|state| {
        let same_ver = version.is_some_and(|(p, ver_opt)| {
            p == dataset_ptr && matches!((ver_opt, current_ver), (Some(a), Some(b)) if a == b)
        });
        WarmReasonerSnapshot {
            state: Arc::new(CompactDerivedState::from_derived(state)),
            hot_id_facts: None,
            same_version: same_ver,
            committed_version: current_ver,
        }
    }))
}

fn publish_reasoning_state<D: Dataset>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    cfg: ReasonerConfig,
    prepared: PreparedReasoningState,
) -> Result<(), String> {
    let dataset_ptr = dataset as *const D as usize;
    let current_ver = dataset.committed_version();
    let published_legacy = {
        let datasets = st
            .datasets
            .read()
            .map_err(|_| "dataset registry lock poisoned".to_string())?;
        if !datasets
            .get(ds_name)
            .is_some_and(|registered| std::ptr::eq(registered.as_ref(), dataset))
        {
            return Ok(());
        }
        let mut states = st
            .reasoner_states
            .write()
            .map_err(|_| "reasoner state lock poisoned".to_string())?;
        let mut versions = st
            .reasoner_state_versions
            .write()
            .map_err(|_| "reasoner state version lock poisoned".to_string())?;
        let can_patch = prepared.prev_committed_version.is_some()
            && versions.get(ds_name) == Some(&(dataset_ptr, prepared.prev_committed_version));
        let patched = if can_patch {
            if let (Some(delta), Some(existing)) =
                (prepared.delta.as_ref(), states.get_mut(ds_name))
            {
                if existing.committed_size == delta.prev_committed_size {
                    for q in &delta.removed {
                        existing.derived.remove(q);
                    }
                    for q in &delta.added {
                        existing.derived.insert(q.clone());
                    }
                    existing.committed_size = delta.committed_size;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };
        if !patched {
            states.insert(
                ds_name.to_string(),
                prepared.derived_state.to_derived_state(),
            );
        }
        versions.insert(ds_name.to_string(), (dataset_ptr, current_ver));
        true
    };
    if published_legacy {
        if let Some(hot) = prepared.hot_id_facts {
            let expected_uid = st.dataset_uid_for_ptr(ds_name, dataset_ptr);
            let _ = st.publish_hot_reasoner(
                ds_name,
                dataset,
                expected_uid,
                current_ver,
                cfg,
                prepared.derived_state,
                hot,
            )?;
        }
    }
    Ok(())
}

/// update 写路径接线（ADR-AV1 + 批 CC + `#152` 热缓存）：启用推理时，从侧表读取起到全部
/// operation commit 后发布持有同一 dataset 推理写门。逐操作回调只保存成功
/// commit 的不可变 CoW 快照；失败 operation 在 hook 内产生的临时 session 变更永不发布。
pub fn execute_update_reasoning<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    upd: &Update,
) -> Result<(), QueryError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let Some(cfg) = st.reasoner else {
        let executed = execute_update_with_hook(dataset, upd, &mut |_, _, _| Ok(()));
        let checkpoint = dataset
            .maybe_checkpoint()
            .map_err(|e| QueryError::Eval(format!("WAL 阈值 checkpoint 失败: {e}")));
        return match executed {
            Err(error) => {
                if let Err(checkpoint_error) = checkpoint {
                    tracing::warn!(error = %checkpoint_error, "Update 部分提交后 checkpoint 尾处理失败");
                }
                Err(error)
            }
            Ok(()) => checkpoint,
        };
    };
    let write_lock = st.reasoner_write_lock(ds_name).map_err(QueryError::Eval)?;
    let _write_guard = write_lock
        .lock()
        .map_err(|_| QueryError::Eval("reasoner write lock poisoned".to_string()))?;
    let saved = saved_reasoning_state(st, ds_name, dataset, cfg).map_err(QueryError::Eval)?;
    let base_committed_version = saved
        .as_ref()
        .and_then(|s| s.committed_version)
        .or_else(|| dataset.committed_version());
    let session = RefCell::new(
        build_session(cfg, dataset, saved)
            .map_err(|e| QueryError::Eval(format!("推理会话构造失败: {e}")))?,
    );
    let last_committed = RefCell::new(None::<PreparedReasoningState>);
    let hook_ran = Cell::new(false);
    let executed = execute_update_with_hook_and_progress(
        dataset,
        upd,
        &mut |tx, del, ins| {
            let result = session_on_write(&mut session.borrow_mut(), tx, del, ins)
                .map_err(|e| QueryError::Eval(format!("物化失败: {e}")));
            hook_ran.set(result.is_ok());
            result
        },
        &mut || {
            if hook_ran.replace(false) {
                let mut s = session.borrow_mut();
                let first_op = last_committed.borrow().is_none();
                let raw_delta = s.take_last_derived_delta();
                last_committed.replace(Some(PreparedReasoningState {
                    derived_state: s.export_derived_state_compact(),
                    delta: if first_op { raw_delta } else { None },
                    prev_committed_version: base_committed_version,
                    hot_id_facts: s.hot_id_facts(),
                }));
            }
        },
    );
    let checkpoint = dataset
        .maybe_checkpoint()
        .map_err(|e| QueryError::Eval(format!("WAL 阈值 checkpoint 失败: {e}")));
    let state_saved = match last_committed.into_inner() {
        Some(prepared) => {
            publish_reasoning_state(st, ds_name, dataset, cfg, prepared).map_err(QueryError::Eval)
        }
        None => Ok(()),
    };
    if let Err(error) = executed {
        if let Err(checkpoint_error) = checkpoint {
            tracing::warn!(error = %checkpoint_error, "Update 部分提交后 checkpoint 尾处理失败");
        }
        if let Err(state_error) = state_saved {
            tracing::warn!(error = %state_error, "Update 部分提交后 DerivedState 存回失败");
        }
        return Err(error);
    }
    checkpoint?;
    state_saved?;
    Ok(())
}

/// 单事务原子 SPARQL Update 推理接线（Issue #94）：
/// 仅在 `execute_update_atomic` 唯一真实 `WriteTx::commit()` 成功后发布 `DerivedState` 侧表与热缓存；
/// 任何操作失败、版本冲突或 SHACL 提交前门禁失败均零侧表发布。
pub fn execute_update_atomic_reasoning<D, V, E>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    upd: &Update,
    expected_version: Option<u64>,
    limits: AtomicUpdateLimits,
    pre_commit: Option<&mut V>,
) -> Result<(), AtomicUpdateError<E>>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
    V: FnMut(&OverlayGraph<'_, D::G>) -> Result<(), E>,
{
    execute_update_atomic_reasoning_with_receipt(
        st,
        ds_name,
        dataset,
        upd,
        expected_version,
        limits,
        pre_commit,
        None,
        None,
    )
    .map(|_| ())
}

/// 带 `AtomicCommitReceipt` 的单事务原子 Update 推理接线（供 `/update` 原子 SHACL 增量发布消费）
#[allow(clippy::too_many_arguments)]
pub fn execute_update_atomic_reasoning_with_receipt<D, V, E>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    upd: &Update,
    expected_version: Option<u64>,
    limits: AtomicUpdateLimits,
    pre_commit: Option<&mut V>,
    shapes_graph: Option<&NamedNode>,
    target_graph: Option<&NamedNode>,
) -> Result<AtomicCommitReceipt, AtomicUpdateError<E>>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
    V: FnMut(&OverlayGraph<'_, D::G>) -> Result<(), E>,
{
    let Some(cfg) = st.reasoner else {
        let receipt = execute_update_atomic_with_receipt(
            dataset,
            upd,
            expected_version,
            limits,
            pre_commit,
            &mut |_, _, _| Ok(()),
            shapes_graph,
            target_graph,
        )?;
        dataset.maybe_checkpoint().map_err(|e| {
            AtomicUpdateError::Query(QueryError::Eval(format!("WAL 阈值 checkpoint 失败: {e}")))
        })?;
        return Ok(receipt);
    };
    let write_lock = st
        .reasoner_write_lock(ds_name)
        .map_err(|e| AtomicUpdateError::Query(QueryError::Eval(e)))?;
    let _write_guard = write_lock.lock().map_err(|_| {
        AtomicUpdateError::Query(QueryError::Eval("reasoner write lock poisoned".into()))
    })?;
    let saved = saved_reasoning_state(st, ds_name, dataset, cfg)
        .map_err(|e| AtomicUpdateError::Query(QueryError::Eval(e)))?;
    let base_committed_version = saved
        .as_ref()
        .and_then(|s| s.committed_version)
        .or_else(|| dataset.committed_version());
    let session = RefCell::new(build_session(cfg, dataset, saved).map_err(|e| {
        AtomicUpdateError::Query(QueryError::Eval(format!("推理会话构造失败: {e}")))
    })?);
    let prepared = RefCell::new(None::<PreparedReasoningState>);
    let receipt = execute_update_atomic_with_receipt(
        dataset,
        upd,
        expected_version,
        limits,
        pre_commit,
        &mut |tx, del, ins| {
            session_on_write(&mut session.borrow_mut(), tx, del, ins)
                .map_err(|e| QueryError::Eval(format!("物化失败: {e}")))?;
            let mut s = session.borrow_mut();
            let first_op = prepared.borrow().is_none();
            let raw_delta = s.take_last_derived_delta();
            *prepared.borrow_mut() = Some(PreparedReasoningState {
                derived_state: s.export_derived_state_compact(),
                delta: if first_op { raw_delta } else { None },
                prev_committed_version: base_committed_version,
                hot_id_facts: s.hot_id_facts(),
            });
            Ok(())
        },
        shapes_graph,
        target_graph,
    )?;
    dataset.maybe_checkpoint().map_err(|e| {
        AtomicUpdateError::Query(QueryError::Eval(format!("WAL 阈值 checkpoint 失败: {e}")))
    })?;
    if let Some(state) = prepared.into_inner() {
        publish_reasoning_state(st, ds_name, dataset, cfg, state)
            .map_err(|e| AtomicUpdateError::Query(QueryError::Eval(e)))?;
    }
    Ok(receipt)
}

/// 批 AX + `#152`：传入未按 `q.g.is_none()` 预过滤的完整 `(del, ins)` 使 `HotIdFacts` 精确跟踪全图宇宙，
/// 同时以 `default_graph_only = true` 限制 OWL 物化语义仅作用于默认图。
fn session_on_write<D>(
    session: &mut ReasonerSession<'_, D>,
    tx: &mut dyn rena_storage::WriteTx,
    del: &[Quad],
    ins: &[Quad],
) -> Result<(), ReasonerError>
where
    D: Dataset,
{
    session.on_write_scoped(tx, del, ins, true)
}

/// 非 Update 写面的事务内 prepare 阶段。返回值只能在同一事务 commit 成功后交给
/// `commit_reasoning_state`；事务失败时必须丢弃。
pub fn prepare_reasoning_write<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    tx: &mut dyn rena_storage::WriteTx,
    del: &[Quad],
    ins: &[Quad],
) -> Result<Option<PreparedReasoningState>, String>
where
    D: Dataset,
{
    let Some(cfg) = st.reasoner else {
        return Ok(None);
    };
    let saved = saved_reasoning_state(st, ds_name, dataset, cfg)?;
    let base_committed_version = saved
        .as_ref()
        .and_then(|s| s.committed_version)
        .or_else(|| dataset.committed_version());
    let mut session = build_session(cfg, dataset, saved).map_err(|e| e.to_string())?;
    session_on_write(&mut session, tx, del, ins).map_err(|e| e.to_string())?;
    let delta = session.take_last_derived_delta();
    Ok(Some(PreparedReasoningState {
        derived_state: session.export_derived_state_compact(),
        delta,
        prev_committed_version: base_committed_version,
        hot_id_facts: session.hot_id_facts(),
    }))
}

/// 非 Update 写面的 commit 后 publish 阶段。调用方须仍持有同一 dataset 的
/// `reasoner_write_lock`，从而使 side table 对应刚提交的事务。
pub fn commit_reasoning_state<D>(
    st: &AppState<D>,
    ds_name: &str,
    dataset: &D,
    state: Option<PreparedReasoningState>,
) -> Result<(), String>
where
    D: Dataset,
{
    let Some(cfg) = st.reasoner else {
        return Ok(());
    };
    let Some(state) = state else {
        return Ok(());
    };
    publish_reasoning_state(st, ds_name, dataset, cfg, state)
}

/// 旧的一阶段入口无法观察调用方事务 commit，启用推理时必须 fail-closed。
/// 生产装配已迁两阶段 API；保留符号只为给旧调用者明确迁移错误。
pub fn apply_reasoning_write<D>(
    st: &AppState<D>,
    _ds_name: &str,
    _dataset: &D,
    _tx: &mut dyn rena_storage::WriteTx,
    _del: &[Quad],
    _ins: &[Quad],
) -> Result<(), String>
where
    D: Dataset,
{
    if st.reasoner.is_some() {
        Err(
            "apply_reasoning_write 已弃用：推理侧表须 prepare→commit→publish 两阶段提交"
                .to_string(),
        )
    } else {
        Ok(())
    }
}

/// N-Triples 形态单 term 解析（explain 参数面：IRI `<...>` / 字面量裸词法）
fn parse_term(raw: &str) -> Result<Term, String> {
    if raw.starts_with('<') && raw.ends_with('>') && raw.len() > 2 {
        return Ok(Term::NamedNode(NamedNode::new(
            raw[1..raw.len() - 1].to_string(),
        )));
    }
    // 裸词法 = 简单字面量（explain 面最小形态；typed/lang 字面量走 N-Triples
    // 全语法归后续需求驱动）
    Ok(Term::Literal(rena_rdf::term::Literal {
        lexical: raw.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    }))
}

/// GET /dataset/{ds}/explain?s=<...>&p=<...>&o=...（ADR-AV2）——派生 quad 的
/// 推理证明链（批 AS explain 端点归口）：
/// - 输出 = proof_to_quads(默认图) Turtle 序列化（derivedBy/basedOn RDF-star）；
/// - 404 = 未启用推理 / quad 非派生（NotDerived 三态文案透传 body）；
/// - 400 = 参数缺失 / SRL Unsupported。
pub async fn explain_get<D>(
    State(st): State<AppState<D>>,
    Path(ds): Path<String>,
    axum::extract::RawQuery(raw): axum::extract::RawQuery,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let Some(cfg) = st.reasoner else {
        return (
            StatusCode::NOT_FOUND,
            "reasoning disabled (--reasoning 未启用)",
        )
            .into_response();
    };
    // 参数解析（s/p/o 三键 N-Triples 形态）
    let query = raw.unwrap_or_default();
    let mut s: Option<String> = None;
    let mut p: Option<String> = None;
    let mut o: Option<String> = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let v = urldecode(v);
        match k {
            "s" => s = Some(v),
            "p" => p = Some(v),
            "o" => o = Some(v),
            _ => {}
        }
    }
    let (Some(s), Some(p), Some(o)) = (s, p, o) else {
        return (
            StatusCode::BAD_REQUEST,
            "explain 须提供 s/p/o 三参数（N-Triples 形态）",
        )
            .into_response();
    };
    let (Ok(s_term), Ok(p_term), Ok(o_term)) = (parse_term(&s), parse_term(&p), parse_term(&o))
    else {
        return (StatusCode::BAD_REQUEST, "term 解析失败").into_response();
    };
    let Term::NamedNode(p_nn) = p_term else {
        return (StatusCode::BAD_REQUEST, "p 须为 IRI").into_response();
    };
    let quad = Quad {
        g: None,
        s: s_term,
        p: p_nn,
        o: o_term,
    };
    // 临时 session + 必要的 derivation 重建均为同步 CPU/存储段；整体下沉
    // blocking pool，并与写路径共用 per-dataset 推理门，避免读旧侧表后并发提交。
    let proof_quads = match crate::routes::run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let write_lock = st
            .reasoner_write_lock(&ds)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let _write_guard = write_lock.lock().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "reasoner write lock poisoned".to_string(),
            )
        })?;
        let saved = saved_reasoning_state(&st, &ds, dataset.as_ref(), cfg)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let mut session = build_session(cfg, dataset.as_ref(), saved).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("会话构造失败: {e}"),
            )
        })?;
        let proof = match session.explain(&quad) {
            Ok(proof) => proof,
            Err(ReasonerError::NotDerived(ref message)) if message.contains("记录缺失") => {
                // Issue #95：GET /explain 全程只读——仅在请求作用域内存 session 重建证明记录，
                // 绝不开启 WriteTx 或触发任何持久化写入。
                session.rebuild_derivations_readonly().map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("只读证明重建失败: {e}"),
                    )
                })?;
                session.explain(&quad).map_err(|e| match e {
                    ReasonerError::NotDerived(message) => (StatusCode::NOT_FOUND, message),
                    ReasonerError::Unsupported(message) => (StatusCode::BAD_REQUEST, message),
                    other => (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("explain 失败: {other}"),
                    ),
                })?
            }
            Err(ReasonerError::NotDerived(message)) => {
                return Err((StatusCode::NOT_FOUND, message));
            }
            Err(ReasonerError::Unsupported(message)) => {
                return Err((StatusCode::BAD_REQUEST, message));
            }
            Err(error) => {
                return Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("explain 失败: {error}"),
                ));
            }
        };
        rena_owl::provenance::proof_to_quads(&proof, None).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("证明表达失败: {e}"),
            )
        })
    })
    .await
    {
        Ok(quads) => quads,
        Err(error) => return error.into_response(),
    };
    // Turtle 序列化（star 序列化器——证明集含 triple term 主语，批 C 全链）
    let mut buf: Vec<u8> = Vec::new();
    if let Err(e) = rena_rdf::serializer::turtle_star::TurtleStarSerializer
        .serialize(&mut proof_quads.iter().cloned(), &mut buf)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("证明序列化失败: {e}"),
        )
            .into_response();
    }
    let body = String::from_utf8_lossy(&buf).into_owned();
    (StatusCode::OK, [("content-type", "text/turtle")], body).into_response()
}

/// 极简 percent-decode（explain 参数面——`<http://...>` 的 `:`/`/` 无需解码，
/// 仅 `%XX` 与 `+`）
fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    out.push(hi << 4 | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
