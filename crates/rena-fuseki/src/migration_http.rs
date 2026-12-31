//! 批 BZ（ADR-BZ4 **修订版**）：在线迁移执行器 HTTP 面——`POST /dataset/{ds}/migration`
//! （Admin 档）：SPARQL Update 脚本 + SHACL 门 + registry current 原子翻转 + 审计。
//!
//! 设计圣经：`specs/2026-09-04-batchbz-versioned-upgrade-design/spec.md`
//! §3 ADR-BZ4（修订台账 `docs/ledger/batchBZ-versioned-upgrade.md`）。
//!
//! ## ADR-BZ4 修订（影子物化 + 净编辑集 + 单事务终写）——取证驱动的形态翻转
//!
//! spec 原管线「①begin_write → ②execute_update 脚本全量应用（事务内）→ ③SHACL 门
//! → ④翻转 → ⑤审计 → ⑥commit」**不可能兑现**，取证实锤：
//!
//! - `rena_sparql::execute_update` 逐操作自管事务（批 E 起：每操作
//!   `begin_write_backoff` 自开自提交；批 BO 版本验证+乐观重物化同形态）——
//!   调用方无法把脚本包围进外部事务；
//! - `WriteTx` trait 无读面（insert/remove/commit 三法），`eval_where` 只认
//!   `&D: Dataset`——事务内「读已写」视图不存在，多操作脚本的序依赖
//!   （op N+1 的 WHERE 须见 op N 的写入）在单事务内不可表达。
//!
//! 修订后管线（同语义可达形态）：
//!
//! 1. **影子物化**：已提交全量 quad（默认图 + 命名图——`quads()` 仅默认图，
//!    `named_graphs()` + `quads_in_graph()` 补全命名图）流式拷入 MemoryDataset
//!    影子（上限护栏 MAX_MIGRATION_SHADOW_QUADS fail-closed）；记录版本锚 v0；
//! 2. **逐操作影子执行**：InsertData/DeleteData（materialize_ground_data——
//!    bnode fresh 恰一次，在影子阶段）/DeleteWhere（materialize_delete_where_edits）
//!    /Modify（materialize_modify_edits）——三公开面均为 rena-sparql 单源
//!    （execute_operation 同消费），每操作编辑集即应用回影子（序语义精确）并
//!    聚合**净编辑集**（del/ins 对消：先删后插 net 化——pending_ins.remove 成功
//!    则不入 pending_del，反之亦然）；
//! 3. **SHACL 门**（shapesGraph 给出时）：影子命名图取 shapes → CoreValidator
//!    校验影子默认图（与 /shacl 无 graph 形态同口径；FusekiSparqlBridge 委托
//!    注入同 shacl_http）——conforms=false → 422 带违例计数，**真实库零写入**；
//! 4. **dryRun**：1~3 同管线后直返报告（编辑计数/wouldConform/scriptHash）——
//!    零副作用（比原设计「事务内 abort」更强：根本不开真实事务）；
//! 5. **单事务终写**（真实执行）：begin_write 持写门 → 版本锚复核（并发提交
//!    插队 → drop 409 精确文案，管理操作客户端重试）→ 净编辑集应用 →
//!    makeCurrent registry 翻转（current_flip_edits 单源，同 tx）→ 审计
//!    MigrationRecord（`urn:rena:sys:audit` 图，同 tx）→ commit——全有或全无。
//!
//! ## v1 边界（诚实登记，spec §6 同口径）
//!
//! - 支持 op = InsertData/DeleteData/DeleteWhere/Modify 四形；CLEAR/DROP/COPY/
//!   MOVE/ADD/LOAD → 422 Unsupported 精确文案（图管理语义无法净编辑集化）；
//! - SHACL 门校验影子**默认图**（命名图数据门 = 登记需求驱动）；
//! - 影子副本内存驻留 = 迁移规模护栏（百万级实证可行——批 BJ 装载
//!   100 万 8.2s 同量级；亿级分批断点续传归 v2）；
//! - 推理 hook 不挂（终写走裸 tx 非 execute_update——批 AX 写面 hook 之外；
//!   OWL RL 开启的 dataset 迁移后派生漂移由批 W synced_size 哨兵自愈，同
//!   ontology_http 注记口径）；
//! - dryRun 不写审计（无事务——审计在终写 tx 内）。

use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::report::ValidationReport;
use rena_shacl::shape::ShapesGraph;
use rena_sparql::ast::UpdateOperation;
use rena_sparql::exec::Bindings;
use rena_sparql::parser::parse_update_strict;
use rena_sparql::update::{
    materialize_delete_where_edits, materialize_ground_data, materialize_modify_edits,
};
use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, WriteTx};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

/// 迁移 body 上限（8MB——ontology/shacl 同口径；路由层须显式挂
/// DefaultBodyLimit::max，axum 默认 2MiB 先拦截的 I-3 先例）
pub(crate) const MIGRATION_MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// 脚本操作数上限（单事务迁移护栏——INT-238 精确文案锚）
pub(crate) const MAX_MIGRATION_OPS: usize = 1024;

/// 影子副本 quad 数上限（单事务+内存影子的诚实规模边界；百万级
/// 实证可行，亿级分批断点续传归 v2——spec §1.3-①）
pub(crate) const MAX_MIGRATION_SHADOW_QUADS: usize = 2_000_000;

/// rdf:type IRI（审计记录类型断言）
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

/// MigrationRecord 词汇 = rena: 命名空间族（rena_action::vocab::RENA_NS 单源）
fn mig(local: &str) -> NamedNode {
    NamedNode::new(format!("{}{local}", rena_action::vocab::RENA_NS))
}

/// 操作类名（422 精确文案 + 审计用）
fn op_kind(op: &UpdateOperation) -> &'static str {
    match op {
        UpdateOperation::InsertData { .. } => "InsertData",
        UpdateOperation::DeleteData { .. } => "DeleteData",
        UpdateOperation::DeleteWhere { .. } => "DeleteWhere",
        UpdateOperation::Modify { .. } => "Modify",
        UpdateOperation::Load { .. } => "Load",
        UpdateOperation::Clear { .. } => "Clear",
        UpdateOperation::Drop { .. } => "Drop",
        UpdateOperation::Create { .. } => "Create",
        UpdateOperation::Copy { .. } => "Copy",
        UpdateOperation::Move { .. } => "Move",
        UpdateOperation::Add { .. } => "Add",
    }
}

/// 脚本内容哈希（审计 scriptHash——DefaultHasher 确定性内建，非密码学用途）
fn script_hash(script: &str) -> String {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    script.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// POST /dataset/{ds}/migration——在线迁移（Admin 档）。
/// body JSON：`{script: <SPARQL Update 串>, shapesGraph?: <IRI>,
/// makeCurrent?: <已注册本体图 IRI>, dryRun?: bool, note?: <串>}`。
///
/// 错误映射：dataset 404 先于一切校验 / JSON·参数·脚本解析 400 /
/// makeCurrent 未注册 400 / 操作数或影子规模超护栏 422 / 不支持 op 形态 422 /
/// SHACL 门不过 422（违例计数带回）/ 并发写冲突或版本漂移 409 / 存储错 500。
pub async fn migration_post<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    user: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    crate::routes::run_blocking(move || migration_post_impl(ds, st, user, body)).await
}

#[allow(clippy::too_many_lines)]
fn migration_post_impl<D>(
    ds: String,
    st: AppState<D>,
    user: Option<axum::Extension<crate::auth::VerifiedUser>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    // ①dataset 查找（404）先于参数校验——错误优先级与 query/update/GSP 同序
    let dataset = st
        .dataset_arc(&ds)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
    // ②body JSON + 参数面
    let v: Value = serde_json::from_slice(&body).map_err(|e| {
        (
            StatusCode::BAD_REQUEST,
            format!("migration body 须为 JSON 对象: {e}"),
        )
    })?;
    let script = v
        .get("script")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "缺 script 字段（SPARQL Update 串，非空）".to_string(),
            )
        })?
        .to_string();
    let opt_iri = |k: &str| -> Result<Option<NamedNode>, (StatusCode, String)> {
        match v.get(k).and_then(Value::as_str) {
            None => Ok(None),
            Some(s) if crate::gsp::is_absolute_iri(s) => Ok(Some(NamedNode::new(s.to_string()))),
            Some(s) => Err((StatusCode::BAD_REQUEST, format!("{k} 非绝对 IRI: {s}"))),
        }
    };
    let shapes_graph = opt_iri("shapesGraph")?;
    let make_current = opt_iri("makeCurrent")?;
    let note = v.get("note").and_then(Value::as_str).map(str::to_string);
    let dry_run = match v.get("dryRun") {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(other) => {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("dryRun 须为布尔（收到 {other}）"),
            ))
        }
    };
    // ③脚本解析（严格 PName——批 AT parse_update_strict 口径）
    let upd = parse_update_strict(&script)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("迁移脚本解析失败: {e}")))?;
    // ④护栏一：操作数上限（INT-238 锚——精确文案）
    if upd.operations.len() > MAX_MIGRATION_OPS {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!(
                "迁移脚本操作数 {} 超上限 {MAX_MIGRATION_OPS}（v1 单事务迁移护栏——\
                 分批断点续传归 v2，见 user-guide 迁移节）",
                upd.operations.len()
            ),
        ));
    }
    // ⑤op 形态门：v1 四形（净编辑集化可表达的写操作）；图管理/LOAD 拒
    for op in &upd.operations {
        match op {
            UpdateOperation::InsertData { .. }
            | UpdateOperation::DeleteData { .. }
            | UpdateOperation::DeleteWhere { .. }
            | UpdateOperation::Modify { .. } => {}
            other => {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "迁移脚本 v1 支持面 = INSERT DATA / DELETE DATA / DELETE WHERE / \
                         DELETE-INSERT-WHERE（Modify）；不支持的操作形态: {}",
                        op_kind(other)
                    ),
                ))
            }
        }
    }
    let registry = crate::ontology_http::registry_graph_iri(&ds);
    // ⑥makeCurrent 预校验（fail-fast 在影子构建前）：目标图须已注册本体版本
    if let Some(mc) = &make_current {
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let registered = g
            .quads_in_graph(
                &registry,
                Some(&Term::NamedNode(mc.clone())),
                Some(&NamedNode::new(crate::ontology_http::OWL_VERSION_INFO)),
                None,
            )
            .next()
            .is_some();
        if !registered {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "makeCurrent 图未注册本体版本: {}——先 POST /dataset/{{ds}}/ontology/versions 注册",
                    mc.0
                ),
            ));
        }
    }
    // ⑦版本锚（批 BO committed_version——终写持门复核锚；None = 引擎无版本
    //   观测，保守跳过复核〔单线程/库级形态无并发面〕）
    let v0 = dataset.committed_version();
    // ⑧影子构建：已提交全量（默认图 quads() + named_graphs() × quads_in_graph()——
    //   Graph::quads 仅默认图视图，命名图须显式补全）流式拷入 MemoryDataset
    let shadow = MemoryDataset::new(dataset.tenant());
    {
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let tx = shadow.begin_write().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("影子库开启失败: {e}"),
            )
        })?;
        let mut tx = tx;
        let mut n = 0usize;
        let mut load = |q: &Quad, tx: &mut dyn WriteTx| -> Result<(), (StatusCode, String)> {
            n += 1;
            if n > MAX_MIGRATION_SHADOW_QUADS {
                return Err((
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!(
                        "迁移影子副本 quad 数超上限 {MAX_MIGRATION_SHADOW_QUADS}（v1 单事务\
                         迁移内存护栏——大规模分批迁移归 v2，见 user-guide 迁移节）"
                    ),
                ));
            }
            tx.insert(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("影子装载失败: {e}"),
                )
            })?;
            Ok(())
        };
        for q in g.quads(None, None, None) {
            load(&q, &mut *tx)?;
        }
        let named: Vec<NamedNode> = g.named_graphs().collect();
        for ng in &named {
            for q in g.quads_in_graph(ng, None, None, None) {
                load(&q, &mut *tx)?;
            }
        }
        tx.commit().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("影子库提交失败: {e}"),
            )
        })?;
    }
    // ⑨逐操作影子执行 + 净编辑集聚合（三公开面 rena-sparql 单源——
    //   execute_operation 同消费；bnode fresh 恰一次在本阶段）
    let mut pending_del: HashSet<Quad> = HashSet::new();
    let mut pending_ins: HashSet<Quad> = HashSet::new();
    for op in &upd.operations {
        let (del, ins) = match op {
            UpdateOperation::InsertData { quads } => (
                Vec::new(),
                materialize_ground_data(quads, true)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("INSERT DATA 物化: {e}")))?,
            ),
            UpdateOperation::DeleteData { quads } => (
                materialize_ground_data(quads, false)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("DELETE DATA 物化: {e}")))?,
                Vec::new(),
            ),
            UpdateOperation::DeleteWhere { quads } => {
                materialize_delete_where_edits(&shadow, quads)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("DELETE WHERE 物化: {e}")))?
            }
            UpdateOperation::Modify {
                with,
                delete,
                insert,
                using,
                using_named,
                where_pattern,
            } => materialize_modify_edits(
                &shadow,
                with.as_deref(),
                delete,
                insert,
                where_pattern,
                using,
                using_named,
                &Bindings::new(),
            )
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Modify 物化: {e}")))?,
            other => unreachable!("op 形态门已拒: {}", op_kind(other)),
        };
        // 影子即应用（op N+1 的 WHERE 见 op N 写入——逐操作顺序语义精确）
        if !del.is_empty() || !ins.is_empty() {
            let mut tx = shadow.begin_write().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("影子写开启失败: {e}"),
                )
            })?;
            for q in &del {
                tx.remove(q).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("影子写失败: {e}"),
                    )
                })?;
            }
            for q in &ins {
                tx.insert(q).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("影子写失败: {e}"),
                    )
                })?;
            }
            tx.commit().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("影子写提交失败: {e}"),
                )
            })?;
        }
        // 净编辑集对消聚合（先删后插 net 化——删一个前操作插入的 quad = 双方
        // 抵消；插入一个前操作删除的 quad = 双方抵消；终写幂等由 insert/remove
        // 返回值语义兜底）
        for q in del {
            if !pending_ins.remove(&q) {
                pending_del.insert(q);
            }
        }
        for q in ins {
            if !pending_del.remove(&q) {
                pending_ins.insert(q);
            }
        }
    }
    // ⑩SHACL 门（shapesGraph 给出时——影子命名图取 shapes，校验影子默认图，
    //   与 /shacl 无 graph 形态同口径；conforms=false → 422 真实库零写入）
    let gate: Option<ValidationReport> = match &shapes_graph {
        None => None,
        Some(sg_nn) => {
            let g = shadow.default_graph().map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("影子读视图失败: {e}"),
                )
            })?;
            let shapes_quads: Vec<Quad> = g.quads_in_graph(sg_nn, None, None, None).collect();
            if shapes_quads.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("shapesGraph 为空或不存在: {}", sg_nn.0),
                ));
            }
            let shapes = ShapesGraph::from_quads(&shapes_quads)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("shapes 图解析失败: {e}")))?;
            let evaluator = std::sync::Arc::new(crate::sparql_bridge::FusekiSparqlBridge);
            let report = CoreValidator::with_sparql_evaluator(evaluator)
                .validate(&g, &shapes)
                .map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("SHACL 门校验执行失败: {e}"),
                    )
                })?;
            Some(report)
        }
    };
    if let Some(report) = &gate {
        if !report.conforms {
            let focuses: Vec<Value> = report
                .results
                .iter()
                .take(5)
                .map(|r| json!(crate::agent_http::term_to_nt(&r.focus_node)))
                .collect();
            return Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "migrated": false,
                    "conforms": false,
                    "violationCount": report.results.len(),
                    "truncated": report.truncated,
                    "focusNodes": focuses,
                    "scriptHash": script_hash(&script),
                    "note": "SHACL 门不过——真实库零写入（影子物化管线，ADR-BZ4 修订）",
                })),
            )
                .into_response());
        }
    }
    let hash = script_hash(&script);
    // ⑪dryRun：同管线直返——零副作用（不开真实事务）
    if dry_run {
        return Ok(Json(json!({
            "dryRun": true,
            "migrated": false,
            "scriptHash": hash,
            "deleteCount": pending_del.len(),
            "insertCount": pending_ins.len(),
            "conforms": gate.as_ref().map(|r| r.conforms),
            "operationCount": upd.operations.len(),
        }))
        .into_response());
    }
    // ⑫单事务终写：推理门（启用时）→ 存储写门 → 版本锚复核 → 净编辑集 →
    // registry 翻转 → 审计 → commit → DerivedState 发布。
    let reasoning_lock = if st.reasoner.is_some() {
        Some(
            st.reasoner_write_lock(&ds)
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?,
        )
    } else {
        None
    };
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
    let mut tx = match dataset.begin_write() {
        Ok(tx) => tx,
        Err(StorageError::WriteConflict) => {
            return Err((
                StatusCode::CONFLICT,
                "迁移终写遇并发写冲突（单写者门占用）——迁移为低频管理操作，请重试".to_string(),
            ))
        }
        Err(e) => {
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("迁移事务开启失败: {e}"),
            ))
        }
    };
    if let (Some(a), Some(b)) = (v0, dataset.committed_version()) {
        if a != b {
            drop(tx);
            return Err((
                StatusCode::CONFLICT,
                format!(
                    "迁移期间有并发提交插队（版本锚 {a}→{b}）——编辑集基于过期影子，\
                     已放弃零写入；请重试（版本漂移防线，批 BO 同型）"
                ),
            ));
        }
    }
    for q in &pending_del {
        tx.remove(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("迁移编辑应用失败: {e}"),
            )
        })?;
    }
    for q in &pending_ins {
        tx.insert(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("迁移编辑应用失败: {e}"),
            )
        })?;
    }
    // registry current 翻转（makeCurrent 给出时；current_flip_edits 单源——
    // 持写门读 registry，批 AV 事务内读图先例）+ fromVersion（审计锚 = 翻转前
    // current）
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let status_p = crate::ontology_http::rena_ont("ontologyStatus");
    let current_ind = Term::NamedNode(crate::ontology_http::rena_ont("current"));
    let from_version: Option<Term> = g
        .quads_in_graph(&registry, None, Some(&status_p), Some(&current_ind))
        .map(|q| q.s)
        .next();
    let mut previous_current: Vec<Term> = Vec::new();
    if let Some(mc) = &make_current {
        let (flip_rm, flip_ins, prev) =
            crate::ontology_http::current_flip_edits(&g, &registry, &Term::NamedNode(mc.clone()));
        for q in &flip_rm {
            tx.remove(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("registry 翻转失败: {e}"),
                )
            })?;
        }
        for q in &flip_ins {
            tx.insert(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("registry 翻转失败: {e}"),
                )
            })?;
        }
        previous_current = prev;
    }
    // 审计 MigrationRecord（urn:rena:sys:audit 图——rena_action::vocab::AUDIT_GRAPH
    // 单源；与批 AN action 审计同图不同记录型）
    let at_ms = crate::ontology_http::epoch_millis();
    let rec = NamedNode::new(format!("urn:rena:migration:{ds}:{at_ms}:{hash}"));
    let audit_g = Some(NamedNode::new(rena_action::vocab::AUDIT_GRAPH));
    let mut audit = vec![
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: NamedNode::new(RDF_TYPE),
            o: Term::NamedNode(mig("MigrationRecord")),
        },
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("scriptHash"),
            o: crate::ontology_http::str_lit(&hash),
        },
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("at"),
            o: crate::ontology_http::int_lit(at_ms),
        },
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("outcome"),
            o: crate::ontology_http::str_lit("committed"),
        },
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("deleteCount"),
            o: crate::ontology_http::int_lit(pending_del.len() as u64),
        },
        Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("insertCount"),
            o: crate::ontology_http::int_lit(pending_ins.len() as u64),
        },
    ];
    if let Some(fv) = &from_version {
        audit.push(Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("fromVersion"),
            o: fv.clone(),
        });
    }
    if let Some(mc) = &make_current {
        audit.push(Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("toVersion"),
            o: Term::NamedNode(mc.clone()),
        });
    }
    if let Some(u) = &user {
        let uname = &u.0.user;
        if !uname.is_empty() {
            audit.push(Quad {
                g: audit_g.clone(),
                s: Term::NamedNode(rec.clone()),
                p: mig("by"),
                o: crate::ontology_http::str_lit(uname),
            });
        }
    }
    if let Some(n) = &note {
        audit.push(Quad {
            g: audit_g.clone(),
            s: Term::NamedNode(rec.clone()),
            p: mig("note"),
            o: crate::ontology_http::str_lit(n),
        });
    }
    for q in &audit {
        tx.insert(q).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("审计写入失败: {e}"),
            )
        })?;
    }
    let reasoning_del: Vec<Quad> = pending_del.iter().cloned().collect();
    let reasoning_ins: Vec<Quad> = pending_ins.iter().cloned().collect();
    let prepared = crate::reasoning_http::prepare_reasoning_write(
        &st,
        &ds,
        dataset.as_ref(),
        tx.as_mut(),
        &reasoning_del,
        &reasoning_ins,
    )
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("迁移物化失败: {e}"),
        )
    })?;
    tx.commit().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("迁移提交失败: {e}"),
        )
    })?;
    crate::reasoning_http::commit_reasoning_state(&st, &ds, dataset.as_ref(), prepared).map_err(
        |e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("迁移 DerivedState 发布失败: {e}"),
            )
        },
    )?;
    // 批 BP 写 handler 尾部口径：WAL 阈值 checkpoint + 统计世代 touch
    dataset.maybe_checkpoint().map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("WAL 阈值 checkpoint 失败: {e}"),
        )
    })?;
    st.touch_data_version();
    let prev: Vec<Value> = previous_current
        .iter()
        .map(|t| match t {
            Term::NamedNode(n) => json!(n.0),
            other => json!(crate::agent_http::term_to_nt(other)),
        })
        .collect();
    Ok(Json(json!({
        "migrated": true,
        "scriptHash": hash,
        "deleteCount": pending_del.len(),
        "insertCount": pending_ins.len(),
        "conforms": gate.as_ref().map(|r| r.conforms),
        "fromVersion": from_version.as_ref().map(|t| match t {
            Term::NamedNode(n) => json!(n.0),
            other => json!(crate::agent_http::term_to_nt(other)),
        }),
        "current": make_current.as_ref().map(|mc| json!(mc.0)),
        "previousCurrent": prev,
        "auditRecord": rec.0,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    //! 批 BZ 单元：词汇/护栏常量/哈希纯函数面（HTTP 行为锁在 tests/int_bz_version.rs）

    use super::*;

    #[test]
    fn bz_migration_vocab_family() {
        assert_eq!(
            mig("MigrationRecord").0,
            "https://rena.dev/ns/MigrationRecord"
        );
        assert_eq!(rena_action::vocab::AUDIT_GRAPH, "urn:rena:sys:audit");
    }

    #[test]
    fn bz_script_hash_deterministic_hex16() {
        let h1 = script_hash("INSERT DATA { <a> <b> <c> }");
        let h2 = script_hash("INSERT DATA { <a> <b> <c> }");
        assert_eq!(h1, h2, "同脚本同哈希（审计对拍锚）");
        assert_eq!(h1.len(), 16, "hex16 形态：{h1}");
        assert_ne!(
            script_hash("INSERT DATA { <a> <b> <d> }"),
            h1,
            "异脚本异哈希"
        );
    }

    #[test]
    fn bz_guardrail_constants_pinned() {
        assert_eq!(MAX_MIGRATION_OPS, 1024);
        assert_eq!(MAX_MIGRATION_SHADOW_QUADS, 2_000_000);
        assert_eq!(MIGRATION_MAX_BODY_BYTES, 8 * 1024 * 1024);
    }
}
