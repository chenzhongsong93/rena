//! Issue #95：自定义 SRL 规则集管理、RDF 系统图持久化、读穿缓存与只读快照 ProofPath 评估
//!
//! ## 存储契约（拒绝仅内存映射）
//! - 系统命名图：`urn:rena:sys:rulesets:{ds}`（与 `ontology_http.rs` `urn:rena:sys:ontology:{ds}` 同族）；
//! - 规则集主体 IRI：`urn:rena:sys:rulesets:{ds}:item:{id}`；
//! - 持久化载荷：`rdf:type srl:Ruleset`、`srl:id`、`srl:text`、`srl:description`（可选）、
//!   `srl:ruleCount`、`srl:stratumCount`、`srl:createdAt`、`srl:updatedAt`；
//! - `AppState.srl_rulesets_cache` 作为读穿编译缓存；重启恢复或冷未命中时直接从 RDF 系统图重读并分层。
//!
//! ## 端点与语义
//! - `POST /$/datasets/{ds}/rulesets`：注册规则集（重名 409；语法/良构/未支持子句 400；不可分层 422 JSON）
//! - `GET /$/datasets/{ds}/rulesets`：列出数据集下所有持久化规则集元数据
//! - `GET /$/datasets/{ds}/rulesets/{id}`：读取单条规则集详情（含 SRL 源码与元数据）
//! - `PUT /$/datasets/{ds}/rulesets/{id}`：创建或覆写规则集（保留 `createdAt`，刷新 `updatedAt`）
//! - `DELETE /$/datasets/{ds}/rulesets/{id}`：从系统命名图与缓存注销规则集（204 / 404）
//! - `POST /$/datasets/{ds}/rulesets/{id}/evaluate`：严格只读快照评估（支持 `version` 钉扎票、
//!   `graph` / `defaultGraphs`、排除 `urn:rena:sys:*` 的 `unionDefaultGraph`、按需惰性构建
//!   `EventCalculus`、有界 `eval_ruleset_with_proofs` + `build_proof_path`，绝不开启 `WriteTx`）

use crate::ontology_http::{epoch_millis, int_lit, str_lit};
use crate::routes::{query_param, run_blocking};
use crate::srl_bridge::EcAwareSrlBridge;
use crate::state::AppState;
use crate::version_http::PinnedDataset;
use axum::body::Bytes;
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_owl::ec::vocab::EC_NS;
use rena_owl::ec::EventCalculus;
use rena_owl::engine::MaterializeLimits;
use rena_owl::error::ReasonerError;
use rena_owl::srl::{
    analyze_ruleset_static, build_proof_path, check_wellformed, eval_ruleset_on_native_snapshot,
    eval_ruleset_with_proofs, parse_ruleset, stratify_ruleset, CompactDerivation, IdTriple,
    NativeSrlGraphScope, SrlGraph, SrlId, SrlIdGraph, SrlNativeEvalOptions, SrlNativeEvalResult,
    SrlProofLimits, SrlProofNode, SrlProofStore, SrlRuleSet, SrlStaticMeta, SrlTermInterner,
    SrlTriple, Stratum,
};
use rena_rdf::parser::{turtle_star::TurtleStarParser, RdfParser};
use rena_rdf::term::{
    Literal, NamedNode, Quad, Term, RDF_DIR_LANG_STRING, RDF_LANG_STRING, XSD_STRING,
};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, Graph, WriteTx};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write as _;
use std::sync::Arc;

/// 规则集注册与更新请求体上限（2 MiB）
pub(crate) const SRL_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RENA_SRL_NS: &str = "https://rena.dev/srl#";
const RENA_SYS_PREFIX: &str = "urn:rena:sys:";

fn rulesets_graph_iri(ds: &str) -> NamedNode {
    NamedNode::new(format!("urn:rena:sys:rulesets:{ds}"))
}

fn ruleset_subject_iri(ds: &str, id: &str) -> NamedNode {
    NamedNode::new(format!("urn:rena:sys:rulesets:{ds}:item:{id}"))
}

fn srl_term(local: &str) -> NamedNode {
    NamedNode::new(format!("{RENA_SRL_NS}{local}"))
}

/// 已编译的 SRL 规则集缓存项
#[derive(Debug, Clone)]
pub(crate) struct CachedSrlRuleset {
    pub id: String,
    pub srl: String,
    pub description: Option<String>,
    pub rule_count: usize,
    pub stratum_count: usize,
    pub created_at: u64,
    pub updated_at: u64,
    pub ruleset: SrlRuleSet,
    pub strata: Vec<Stratum>,
    pub static_meta: SrlStaticMeta,
}

impl CachedSrlRuleset {
    /// `#148`（M1）+ `#152`（T-03）：精确估算 SRL 缓存条目字节（源文本 + AST 规则 + strata + 静态元信息）
    pub(crate) fn estimated_bytes(&self) -> usize {
        256usize
            .saturating_add(self.id.len())
            .saturating_add(self.srl.len())
            .saturating_add(self.description.as_ref().map_or(0, |d| d.len()))
            .saturating_add(self.rule_count.saturating_mul(512))
            .saturating_add(self.stratum_count.saturating_mul(64))
            .saturating_add(
                self.static_meta
                    .referenced_predicates
                    .len()
                    .saturating_mul(64),
            )
    }
}

/// 测试钩子（H11）：在冷读编译完成、尚未回填缓存前触发，用于同步屏障复现并发 PUT/DELETE 竞态
type SrlColdLoadHook = Arc<dyn Fn(&str, &str) + Send + Sync>;

fn srl_cold_load_hook_slot() -> &'static std::sync::RwLock<Option<SrlColdLoadHook>> {
    static HOOK: std::sync::OnceLock<std::sync::RwLock<Option<SrlColdLoadHook>>> =
        std::sync::OnceLock::new();
    HOOK.get_or_init(|| std::sync::RwLock::new(None))
}

#[doc(hidden)]
pub fn debug_set_srl_cold_load_hook(hook: Option<SrlColdLoadHook>) {
    if let Ok(mut g) = srl_cold_load_hook_slot().write() {
        *g = hook;
    }
}

enum SrlCompileError {
    BadRequest(String),
    Stratification { cycle: Vec<String>, message: String },
}

impl SrlCompileError {
    fn into_response_err(self) -> Result<Response, (StatusCode, String)> {
        match self {
            Self::BadRequest(msg) => Err((StatusCode::BAD_REQUEST, msg)),
            Self::Stratification { cycle, message } => Ok((
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({
                    "error": "stratification_error",
                    "cycle": cycle,
                    "message": message,
                })),
            )
                .into_response()),
        }
    }
}

struct CompiledSrl {
    ruleset: SrlRuleSet,
    strata: Vec<Stratum>,
    rule_count: usize,
    stratum_count: usize,
}

fn compile_srl(srl: &str) -> Result<CompiledSrl, SrlCompileError> {
    if srl.trim().is_empty() {
        return Err(SrlCompileError::BadRequest("srl 字段不能为空".into()));
    }
    let ruleset = parse_ruleset(srl).map_err(|e| SrlCompileError::BadRequest(e.to_string()))?;
    if !ruleset.imports.is_empty() {
        return Err(SrlCompileError::BadRequest(format!(
            "自定义 HTTP 规则集暂不支持 IMPORTS（发现 {} 项外部依赖）",
            ruleset.imports.len()
        )));
    }
    check_wellformed(&ruleset).map_err(|e| SrlCompileError::BadRequest(e.to_string()))?;
    let strata = stratify_ruleset(&ruleset).map_err(|e| match e {
        ReasonerError::StratificationError { cycle } => {
            let message = format!("SRL 规则集不可分层（closed 边环）: {}", cycle.join(" -> "));
            SrlCompileError::Stratification { cycle, message }
        }
        other => SrlCompileError::BadRequest(other.to_string()),
    })?;
    let rule_count = ruleset.rules().count();
    let stratum_count = strata.len();
    Ok(CompiledSrl {
        ruleset,
        strata,
        rule_count,
        stratum_count,
    })
}

fn validate_ruleset_id(id: &str) -> Result<(), (StatusCode, String)> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !ok {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("规则集 id 不合法（仅允许 [A-Za-z0-9._-]{{1,128}}）：{id}"),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRulesetReq {
    id: String,
    srl: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PutRulesetReq {
    srl: String,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct EvaluateRulesetReq {
    version: Option<u64>,
    graph: Option<String>,
    default_graphs: Option<Vec<String>>,
    targets: Option<Vec<EvaluateTargetReq>>,
    max_proof_depth: Option<usize>,
    max_proof_steps: Option<usize>,
    max_rounds: Option<u32>,
    max_derived_triples: Option<u64>,
    include_proofs: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EvaluateTargetReq {
    #[serde(alias = "s")]
    subject: Value,
    #[serde(alias = "p")]
    predicate: Value,
    #[serde(alias = "o")]
    object: Value,
}

fn entry_json(entry: &CachedSrlRuleset, ds: &str, include_srl: bool) -> Value {
    let mut obj = json!({
        "dataset": ds,
        "id": entry.id,
        "description": entry.description,
        "ruleCount": entry.rule_count,
        "stratumCount": entry.stratum_count,
        "createdAt": entry.created_at,
        "updatedAt": entry.updated_at,
        "registryGraph": rulesets_graph_iri(ds).0,
    });
    if include_srl {
        obj["srl"] = json!(entry.srl);
    }
    obj
}

fn build_record_quads(ds: &str, entry: &CachedSrlRuleset) -> Vec<Quad> {
    let registry = rulesets_graph_iri(ds);
    let subj = Term::NamedNode(ruleset_subject_iri(ds, &entry.id));
    let mut quads = vec![
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: NamedNode::new(RDF_TYPE),
            o: Term::NamedNode(srl_term("Ruleset")),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("id"),
            o: str_lit(&entry.id),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("text"),
            o: str_lit(&entry.srl),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("ruleCount"),
            o: int_lit(entry.rule_count as u64),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("stratumCount"),
            o: int_lit(entry.stratum_count as u64),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("createdAt"),
            o: int_lit(entry.created_at),
        },
        Quad {
            g: Some(registry.clone()),
            s: subj.clone(),
            p: srl_term("updatedAt"),
            o: int_lit(entry.updated_at),
        },
    ];
    if let Some(ref desc) = entry.description {
        quads.push(Quad {
            g: Some(registry),
            s: subj,
            p: srl_term("description"),
            o: str_lit(desc),
        });
    }
    quads
}

struct StoredMetadata {
    id: String,
    srl: String,
    description: Option<String>,
    created_at: u64,
    updated_at: u64,
}

fn decode_stored_quads(quads: &[Quad]) -> Result<StoredMetadata, (StatusCode, String)> {
    let mut id: Option<String> = None;
    let mut srl: Option<String> = None;
    let mut description: Option<String> = None;
    let mut created_at: Option<u64> = None;
    let mut updated_at: Option<u64> = None;
    let id_p = srl_term("id");
    let text_p = srl_term("text");
    let desc_p = srl_term("description");
    let created_p = srl_term("createdAt");
    let updated_p = srl_term("updatedAt");
    for q in quads {
        if q.p == id_p {
            if let Term::Literal(l) = &q.o {
                id = Some(l.lexical.clone());
            }
        } else if q.p == text_p {
            if let Term::Literal(l) = &q.o {
                srl = Some(l.lexical.clone());
            }
        } else if q.p == desc_p {
            if let Term::Literal(l) = &q.o {
                description = Some(l.lexical.clone());
            }
        } else if q.p == created_p {
            if let Term::Literal(l) = &q.o {
                created_at = l.lexical.parse::<u64>().ok();
            }
        } else if q.p == updated_p {
            if let Term::Literal(l) = &q.o {
                updated_at = l.lexical.parse::<u64>().ok();
            }
        }
    }
    let id = id.ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "持久化规则集记录缺少 srl:id".to_string(),
        )
    })?;
    let srl = srl.ok_or_else(|| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("持久化规则集 {id} 缺少 srl:text"),
        )
    })?;
    Ok(StoredMetadata {
        id,
        srl,
        description,
        created_at: created_at.unwrap_or(0),
        updated_at: updated_at.unwrap_or(0),
    })
}

fn compile_from_metadata(
    meta: StoredMetadata,
) -> Result<Arc<CachedSrlRuleset>, (StatusCode, String)> {
    let compiled = compile_srl(&meta.srl).map_err(|e| {
        let msg = match e {
            SrlCompileError::BadRequest(m) => m,
            SrlCompileError::Stratification { message, .. } => message,
        };
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("持久化规则集 {} 重编译失败: {msg}", meta.id),
        )
    })?;
    let static_meta = analyze_ruleset_static(&compiled.ruleset);
    Ok(Arc::new(CachedSrlRuleset {
        id: meta.id,
        srl: meta.srl,
        description: meta.description,
        rule_count: compiled.rule_count,
        stratum_count: compiled.stratum_count,
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        ruleset: compiled.ruleset,
        strata: compiled.strata,
        static_meta,
    }))
}

fn load_or_get_cached<D>(
    st: &AppState<D>,
    ds: &str,
    dataset: &Arc<D>,
    id: &str,
) -> Result<Option<Arc<CachedSrlRuleset>>, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let dataset_ptr = Arc::as_ptr(dataset) as usize;
    let dataset_uid = st.dataset_uid_for(ds, dataset);
    let epoch_before = st.srl_epoch(ds, id);
    {
        let cache = st.srl_rulesets_cache.read().map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "srl cache lock poisoned".into(),
            )
        })?;
        if let Some(hit) = cache.get(&(ds.to_string(), id.to_string())) {
            if hit.dataset_ptr == dataset_ptr
                && hit.dataset_uid == dataset_uid
                && hit.epoch == epoch_before
            {
                let res = Arc::clone(&hit.ruleset);
                drop(cache);
                st.aux_cache_budget
                    .touch(&crate::aux_cache::AuxCacheKey::Srl(
                        ds.to_string(),
                        id.to_string(),
                    ));
                return Ok(Some(res));
            }
        }
    }
    let registry = rulesets_graph_iri(ds);
    let subj = Term::NamedNode(ruleset_subject_iri(ds, id));
    let g = dataset
        .default_graph()
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    let quads: Vec<Quad> = g
        .quads_in_graph(&registry, Some(&subj), None, None)
        .collect();
    if quads.is_empty() {
        return Ok(None);
    }
    let meta = decode_stored_quads(&quads)?;
    let entry = compile_from_metadata(meta)?;
    // H11 测试同步屏障：允许并发 PUT/DELETE 在冷读编译后、回填前完成提交
    if let Ok(guard) = srl_cold_load_hook_slot().read() {
        if let Some(ref hook) = *guard {
            hook(ds, id);
        }
    }
    let _ = st
        .publish_srl_cache_if_fresh(
            ds,
            id,
            dataset_ptr,
            dataset_uid,
            epoch_before,
            Arc::clone(&entry),
        )
        .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?;
    Ok(Some(entry))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RulesetContentType {
    Json,
    SparqlRl,
}

fn classify_ruleset_content_type(
    headers: &HeaderMap,
) -> Result<RulesetContentType, (StatusCode, String)> {
    let Some(raw) = headers.get(header::CONTENT_TYPE) else {
        return Ok(RulesetContentType::Json);
    };
    let ct = raw.to_str().map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "Content-Type 非有效 ASCII".to_string(),
        )
    })?;
    let essence = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match essence.as_str() {
        "application/json" => Ok(RulesetContentType::Json),
        "application/sparql-rl" => Ok(RulesetContentType::SparqlRl),
        _ => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("不支持的 Content-Type: {essence}（仅支持 application/json 或 application/sparql-rl）"),
        )),
    }
}

fn parse_create_json(body: &[u8]) -> Result<CreateRulesetReq, (StatusCode, String)> {
    serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("JSON 解析失败: {e}")))
}

fn parse_put_json(body: &[u8]) -> Result<PutRulesetReq, (StatusCode, String)> {
    serde_json::from_slice(body)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("JSON 解析失败: {e}")))
}

fn parse_create_request(
    headers: &HeaderMap,
    raw_query: Option<&str>,
    body: &[u8],
) -> Result<CreateRulesetReq, (StatusCode, String)> {
    match classify_ruleset_content_type(headers)? {
        RulesetContentType::Json => parse_create_json(body),
        RulesetContentType::SparqlRl => {
            let id = raw_query
                .and_then(|q| query_param(q, "id"))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "Content-Type: application/sparql-rl 需通过查询参数 ?id=<ruleset_id> 指定规则集 ID".to_string(),
                    )
                })?;
            let description = raw_query
                .and_then(|q| query_param(q, "description"))
                .filter(|s| !s.is_empty());
            let srl = std::str::from_utf8(body)
                .map_err(|e| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("SRL 请求体非有效 UTF-8: {e}"),
                    )
                })?
                .to_string();
            Ok(CreateRulesetReq {
                id,
                srl,
                description,
            })
        }
    }
}

fn parse_put_request(
    headers: &HeaderMap,
    raw_query: Option<&str>,
    body: &[u8],
) -> Result<PutRulesetReq, (StatusCode, String)> {
    match classify_ruleset_content_type(headers)? {
        RulesetContentType::Json => parse_put_json(body),
        RulesetContentType::SparqlRl => {
            let description = raw_query
                .and_then(|q| query_param(q, "description"))
                .filter(|s| !s.is_empty());
            let srl = std::str::from_utf8(body)
                .map_err(|e| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("SRL 请求体非有效 UTF-8: {e}"),
                    )
                })?
                .to_string();
            Ok(PutRulesetReq { srl, description })
        }
    }
}

fn write_cache_entry<D>(
    st: &AppState<D>,
    ds: &str,
    id: &str,
    dataset_ptr: usize,
    dataset_uid: u64,
    epoch: u64,
    entry: Arc<CachedSrlRuleset>,
) -> Result<(), (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    st.publish_srl_cache_if_fresh(ds, id, dataset_ptr, dataset_uid, epoch, entry)
        .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?;
    Ok(())
}

/// `POST /$/datasets/{ds}/rulesets` — 注册自定义 SRL 规则集（Write 档）。
pub async fn rulesets_post<D>(
    Path(ds): Path<String>,
    RawQuery(raw_query): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let req = parse_create_request(&headers, raw_query.as_deref(), &body)?;
    validate_ruleset_id(&req.id)?;
    let compiled = match compile_srl(&req.srl) {
        Ok(c) => c,
        Err(e) => return e.into_response_err(),
    };
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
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
        let registry = rulesets_graph_iri(&ds);
        let subj = Term::NamedNode(ruleset_subject_iri(&ds, &req.id));
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        if g.quads_in_graph(&registry, Some(&subj), None, None)
            .next()
            .is_some()
        {
            return Err((StatusCode::CONFLICT, format!("规则集已存在: {}", req.id)));
        }
        let now = epoch_millis();
        let static_meta = analyze_ruleset_static(&compiled.ruleset);
        let entry = Arc::new(CachedSrlRuleset {
            id: req.id.clone(),
            srl: req.srl,
            description: req.description,
            rule_count: compiled.rule_count,
            stratum_count: compiled.stratum_count,
            created_at: now,
            updated_at: now,
            ruleset: compiled.ruleset,
            strata: compiled.strata,
            static_meta,
        });
        let quads = build_record_quads(&ds, &entry);
        let mut tx = dataset.begin_write().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集事务开启失败: {e}"),
            )
        })?;
        for q in &quads {
            tx.insert(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("规则集写入失败: {e}"),
                )
            })?;
        }
        tx.commit().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集提交失败: {e}"),
            )
        })?;
        // H11：commit 成功即刻推进代际并失效旧缓存（位于 maybe_checkpoint 之前！）
        let new_epoch = st.bump_srl_epoch_and_invalidate(&ds, &req.id);
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let dataset_uid = st.dataset_uid_for(&ds, &dataset);
        dataset.maybe_checkpoint().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("checkpoint 失败: {e}"),
            )
        })?;
        st.touch_data_version();

        write_cache_entry(
            &st,
            &ds,
            &req.id,
            dataset_ptr,
            dataset_uid,
            new_epoch,
            Arc::clone(&entry),
        )?;
        Ok((StatusCode::CREATED, Json(entry_json(&entry, &ds, true))).into_response())
    })
    .await
}

/// `GET /$/datasets/{ds}/rulesets` — 列出持久化 SRL 规则集（Read 档）。
pub async fn rulesets_list<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let registry = rulesets_graph_iri(&ds);
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let mut by_subj: BTreeMap<Term, Vec<Quad>> = BTreeMap::new();
        for q in g.quads_in_graph(&registry, None, None, None) {
            by_subj.entry(q.s.clone()).or_default().push(q);
        }
        let rdf_type_nn = NamedNode::new(RDF_TYPE);
        let cls_term = Term::NamedNode(srl_term("Ruleset"));
        let mut entries: Vec<Arc<CachedSrlRuleset>> = Vec::new();
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let dataset_uid = st.dataset_uid_for(&ds, &dataset);
        for quads in by_subj.values() {
            if !quads.iter().any(|q| q.p == rdf_type_nn && q.o == cls_term) {
                continue;
            }
            let meta = decode_stored_quads(quads)?;
            let epoch_before = st.srl_epoch(&ds, &meta.id);
            let cached_opt = {
                let cache = st.srl_rulesets_cache.read().map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "srl cache lock poisoned".into(),
                    )
                })?;
                cache
                    .get(&(ds.clone(), meta.id.clone()))
                    .filter(|h| {
                        h.dataset_ptr == dataset_ptr
                            && h.dataset_uid == dataset_uid
                            && h.epoch == epoch_before
                    })
                    .map(|h| Arc::clone(&h.ruleset))
            };
            let entry = match cached_opt {
                Some(hit) if hit.srl == meta.srl && hit.updated_at == meta.updated_at => {
                    st.aux_cache_budget
                        .touch(&crate::aux_cache::AuxCacheKey::Srl(
                            ds.clone(),
                            meta.id.clone(),
                        ));
                    hit
                }
                _ => {
                    let compiled_entry = compile_from_metadata(meta)?;
                    write_cache_entry(
                        &st,
                        &ds,
                        &compiled_entry.id,
                        dataset_ptr,
                        dataset_uid,
                        epoch_before,
                        Arc::clone(&compiled_entry),
                    )?;
                    compiled_entry
                }
            };
            entries.push(entry);
        }
        entries.sort_by(|a, b| a.id.cmp(&b.id));
        let items: Vec<Value> = entries.iter().map(|e| entry_json(e, &ds, false)).collect();
        Ok((
            StatusCode::OK,
            Json(json!({
                "dataset": ds,
                "rulesets": items,
                "registryGraph": registry.0,
            })),
        )
            .into_response())
    })
    .await
}

/// `GET /$/datasets/{ds}/rulesets/{id}` — 读取单条规则集（Read 档，走读穿缓存）。
pub async fn ruleset_get<D>(
    Path((ds, id)): Path<(String, String)>,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    validate_ruleset_id(&id)?;
    let accept = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok());
    let wants_sparql_rl =
        crate::negotiate::negotiate_media(accept, &["application/json", "application/sparql-rl"])?
            == 1;
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let Some(entry) = load_or_get_cached(&st, &ds, &dataset, &id)? else {
            return Err((StatusCode::NOT_FOUND, format!("规则集不存在: {id}")));
        };
        if wants_sparql_rl {
            Ok((
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/sparql-rl; charset=utf-8")],
                entry.srl.clone(),
            )
                .into_response())
        } else {
            Ok((StatusCode::OK, Json(entry_json(&entry, &ds, true))).into_response())
        }
    })
    .await
}

/// `PUT /$/datasets/{ds}/rulesets/{id}` — 创建或覆写指定规则集（Write 档）。
pub async fn ruleset_put<D>(
    Path((ds, id)): Path<(String, String)>,
    RawQuery(raw_query): RawQuery,
    State(st): State<AppState<D>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    validate_ruleset_id(&id)?;
    let req = parse_put_request(&headers, raw_query.as_deref(), &body)?;
    let compiled = match compile_srl(&req.srl) {
        Ok(c) => c,
        Err(e) => return e.into_response_err(),
    };
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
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
        let registry = rulesets_graph_iri(&ds);
        let subj = Term::NamedNode(ruleset_subject_iri(&ds, &id));
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let existing_quads: Vec<Quad> = g
            .quads_in_graph(&registry, Some(&subj), None, None)
            .collect();
        let existed = !existing_quads.is_empty();
        let now = epoch_millis();
        let created_at = if existed {
            decode_stored_quads(&existing_quads)
                .map(|m| m.created_at)
                .unwrap_or(now)
        } else {
            now
        };
        let static_meta = analyze_ruleset_static(&compiled.ruleset);
        let entry = Arc::new(CachedSrlRuleset {
            id: id.clone(),
            srl: req.srl,
            description: req.description,
            rule_count: compiled.rule_count,
            stratum_count: compiled.stratum_count,
            created_at,
            updated_at: now,
            ruleset: compiled.ruleset,
            strata: compiled.strata,
            static_meta,
        });
        let new_quads = build_record_quads(&ds, &entry);
        let mut tx = dataset.begin_write().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集事务开启失败: {e}"),
            )
        })?;
        for q in &existing_quads {
            tx.remove(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("规则集旧记录清理失败: {e}"),
                )
            })?;
        }
        for q in &new_quads {
            tx.insert(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("规则集写入失败: {e}"),
                )
            })?;
        }
        tx.commit().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集提交失败: {e}"),
            )
        })?;
        // H11：commit 成功即刻推进代际并失效旧缓存（即使后续 checkpoint 失败也不会残留旧规则！）
        let new_epoch = st.bump_srl_epoch_and_invalidate(&ds, &id);
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let dataset_uid = st.dataset_uid_for(&ds, &dataset);
        dataset.maybe_checkpoint().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("checkpoint 失败: {e}"),
            )
        })?;
        st.touch_data_version();

        write_cache_entry(
            &st,
            &ds,
            &id,
            dataset_ptr,
            dataset_uid,
            new_epoch,
            Arc::clone(&entry),
        )?;
        let status = if existed {
            StatusCode::OK
        } else {
            StatusCode::CREATED
        };
        Ok((status, Json(entry_json(&entry, &ds, true))).into_response())
    })
    .await
}

/// `DELETE /$/datasets/{ds}/rulesets/{id}` — 注销规则集（Write 档）。
pub async fn ruleset_delete<D>(
    Path((ds, id)): Path<(String, String)>,
    State(st): State<AppState<D>>,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    validate_ruleset_id(&id)?;
    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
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
        let registry = rulesets_graph_iri(&ds);
        let subj = Term::NamedNode(ruleset_subject_iri(&ds, &id));
        let g = dataset
            .default_graph()
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        let existing_quads: Vec<Quad> = g
            .quads_in_graph(&registry, Some(&subj), None, None)
            .collect();
        if existing_quads.is_empty() {
            return Err((StatusCode::NOT_FOUND, format!("规则集不存在: {id}")));
        }
        let mut tx = dataset.begin_write().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集删除事务开启失败: {e}"),
            )
        })?;
        for q in &existing_quads {
            tx.remove(q).map_err(|e| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("规则集删除失败: {e}"),
                )
            })?;
        }
        tx.commit().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("规则集删除提交失败: {e}"),
            )
        })?;
        // H11：commit 成功即刻推进代际并失效旧缓存（即使后续 checkpoint 失败也不复活已删规则！）
        let _ = st.bump_srl_epoch_and_invalidate(&ds, &id);
        dataset.maybe_checkpoint().map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("checkpoint 失败: {e}"),
            )
        })?;
        st.touch_data_version();

        Ok(StatusCode::NO_CONTENT.into_response())
    })
    .await
}

/// `POST /$/datasets/{ds}/rulesets/{id}/evaluate` — 严格只读快照评估（Read 档）。
pub async fn ruleset_evaluate<D>(
    Path((ds, id)): Path<(String, String)>,
    State(st): State<AppState<D>>,
    body: Bytes,
) -> Result<Response, (StatusCode, String)>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    validate_ruleset_id(&id)?;
    let req: EvaluateRulesetReq = if body.is_empty() {
        EvaluateRulesetReq::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("evaluate JSON 解析失败: {e}"),
            )
        })?
    };
    if req.graph.is_some() && req.default_graphs.is_some() {
        return Err((
            StatusCode::BAD_REQUEST,
            "graph 与 defaultGraphs 互斥，不能同时指定".into(),
        ));
    }
    if let Some(ref g_iri) = req.graph {
        if !crate::gsp::is_absolute_iri(g_iri) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("graph 非绝对 IRI: {g_iri}"),
            ));
        }
    }
    if let Some(ref graphs) = req.default_graphs {
        if graphs.is_empty() {
            return Err((StatusCode::BAD_REQUEST, "defaultGraphs 不能为空数组".into()));
        }
        for g_iri in graphs {
            if !crate::gsp::is_absolute_iri(g_iri) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!("defaultGraphs 含非绝对 IRI: {g_iri}"),
                ));
            }
        }
    }
    let parsed_targets = match req.targets {
        Some(ref list) => {
            let mut out = Vec::with_capacity(list.len());
            for item in list {
                let s = parse_term_json(&item.subject, true)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("target subject 无效: {e}")))?;
                let p_term = parse_term_json(&item.predicate, false).map_err(|e| {
                    (
                        StatusCode::BAD_REQUEST,
                        format!("target predicate 无效: {e}"),
                    )
                })?;
                let Term::NamedNode(p) = p_term else {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "target predicate 必须为 IRI".into(),
                    ));
                };
                let o = parse_term_json(&item.object, true)
                    .map_err(|e| (StatusCode::BAD_REQUEST, format!("target object 无效: {e}")))?;
                out.push((s, p, o));
            }
            Some(out)
        }
        None => None,
    };

    run_blocking(move || {
        let dataset = st
            .dataset_arc(&ds)
            .map_err(|m| (StatusCode::INTERNAL_SERVER_ERROR, m))?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))?;
        let entry = load_or_get_cached(&st, &ds, &dataset, &id)?
            .ok_or_else(|| (StatusCode::NOT_FOUND, format!("规则集不存在: {id}")))?;

        let (graph_view, bridge_graph, snapshot_version) = match req.version {
            Some(ticket_id) => {
                let pinned = PinnedDataset::pin(dataset.as_ref(), ticket_id)?;
                let g = pinned
                    .default_graph()
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let bg = pinned
                    .default_graph()
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let snap_ver = g.snapshot_txid().or_else(|| {
                    st.pins
                        .read()
                        .ok()
                        .and_then(|m| m.get(&(ds.clone(), ticket_id)).and_then(|t| t.version))
                });
                (g, bg, snap_ver)
            }
            None => {
                let g = dataset
                    .default_graph()
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let bg = dataset
                    .default_graph()
                    .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
                let snap_ver = g.snapshot_txid().or_else(|| dataset.committed_version());
                (g, bg, snap_ver)
            }
        };

        let is_union = st
            .union_default_graphs
            .read()
            .map_err(|_| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "union_default_graphs lock poisoned".into(),
                )
            })?
            .contains(&ds);

        let mut limits = MaterializeLimits::default();
        if let Some(r) = req.max_rounds {
            limits.max_rounds = r.max(1);
        }
        if let Some(d) = req.max_derived_triples {
            limits.max_derived_triples = d;
        }
        let mut proof_limits = SrlProofLimits::default();
        if let Some(d) = req.max_proof_depth {
            proof_limits.max_proof_depth = d.clamp(1, 128);
        }
        if let Some(s) = req.max_proof_steps {
            proof_limits.max_proof_steps = s.min(100_000);
        }
        let include_proofs = req.include_proofs.unwrap_or(true);
        let max_depth = proof_limits.max_proof_depth;
        let map_srl_err = |e: ReasonerError| match e {
            ReasonerError::QuotaExceeded { .. } => {
                (StatusCode::UNPROCESSABLE_ENTITY, e.to_string())
            }
            ReasonerError::Unsupported(_) => (StatusCode::BAD_REQUEST, e.to_string()),
            other => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("SRL 求值失败: {other}"),
            ),
        };

        if !entry.static_meta.uses_ec_fn {
            let single_nn = req.graph.as_ref().map(NamedNode::new);
            let named_vec: Vec<NamedNode> = if let Some(ref graphs) = req.default_graphs {
                graphs.iter().map(NamedNode::new).collect()
            } else if req.graph.is_none() && is_union {
                let list: Vec<NamedNode> = graph_view
                    .named_graphs()
                    .filter(|ng| !ng.0.starts_with(RENA_SYS_PREFIX))
                    .collect();
                if let Some(err) = graph_view.take_scan_error() {
                    return Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string()));
                }
                list
            } else {
                Vec::new()
            };
            let scope = if let Some(ref nn) = single_nn {
                NativeSrlGraphScope::Named(nn)
            } else if req.default_graphs.is_some() {
                NativeSrlGraphScope::NamedSet(&named_vec)
            } else if is_union {
                NativeSrlGraphScope::UnionDefaultAndNamed(&named_vec)
            } else {
                NativeSrlGraphScope::Default
            };
            let use_pred_prune = matches!(
                scope,
                NativeSrlGraphScope::Default | NativeSrlGraphScope::Named(_)
            ) && entry.static_meta.supports_predicate_pruning();
            let pred_filter = use_pred_prune.then_some(&entry.static_meta.referenced_predicates);
            let targets_slice = parsed_targets.as_deref().unwrap_or(&[]);
            let native_opts = SrlNativeEvalOptions {
                scope,
                pred_filter,
                collect_proofs: include_proofs,
                targets: targets_slice,
            };
            let bridge = EcAwareSrlBridge::new(bridge_graph, None);
            let mut native_res = eval_ruleset_on_native_snapshot(
                &entry.ruleset,
                &entry.strata,
                &graph_view,
                &bridge,
                &limits,
                &proof_limits,
                &native_opts,
            )
            .map_err(map_srl_err)?;

            let total_derived = native_res.derived_indices.len();
            let est_bytes = if include_proofs {
                total_derived.saturating_mul(1024).saturating_add(512)
            } else {
                total_derived.saturating_mul(256).saturating_add(512)
            };
            let mut buf = Vec::with_capacity(est_bytes);
            buf.extend_from_slice(b"{\"dataset\":");
            push_json_str_bytes(&mut buf, &ds);
            buf.extend_from_slice(b",\"rulesetId\":");
            push_json_str_bytes(&mut buf, &id);
            buf.extend_from_slice(b",\"readOnly\":true,\"snapshotVersion\":");
            match snapshot_version {
                Some(v) => {
                    let _ = write!(buf, "{v}");
                }
                None => buf.extend_from_slice(b"null"),
            }
            let _ = write!(
                buf,
                ",\"stats\":{{\"baseTriples\":{},\"derivedTriples\":{},\"rounds\":{},\"proofRecords\":{},\"proofTruncated\":{}}},\"derived\":[",
                native_res.base_triples,
                total_derived,
                native_res.stats.rounds,
                native_res.proof_records,
                native_res.proof_truncated,
            );

            let mut term_cache: HashMap<SrlId, Vec<u8>> =
                HashMap::with_capacity(native_res.interner.len());
            let mut leaf_cache: HashMap<u32, Vec<u8>> = HashMap::new();
            let mut visiting: HashSet<u32> = HashSet::new();

            {
                let SrlNativeEvalResult {
                    ref graph,
                    ref mut interner,
                    ref proof_store,
                    ..
                } = native_res;
                for idx in 0..total_derived {
                    if idx > 0 {
                        buf.push(b',');
                    }
                    let fidx = native_res.derived_indices[idx];
                    let id_t = graph.triple(fidx);
                    buf.extend_from_slice(b"{\"subject\":");
                    write_srl_id_json_bytes(interner, id_t.s, &graph_view, &mut term_cache, &mut buf)
                        .map_err(map_srl_err)?;
                    buf.extend_from_slice(b",\"predicate\":");
                    write_srl_id_json_bytes(interner, id_t.p, &graph_view, &mut term_cache, &mut buf)
                        .map_err(map_srl_err)?;
                    buf.extend_from_slice(b",\"object\":");
                    write_srl_id_json_bytes(interner, id_t.o, &graph_view, &mut term_cache, &mut buf)
                        .map_err(map_srl_err)?;
                    buf.extend_from_slice(b",\"proof\":");
                    if include_proofs && idx < proof_limits.max_proof_steps {
                        visiting.clear();
                        write_proof_node_bytes(
                            fidx,
                            proof_store,
                            graph,
                            interner,
                            &graph_view,
                            max_depth,
                            0,
                            &mut visiting,
                            &mut term_cache,
                            &mut leaf_cache,
                            &mut buf,
                        )
                        .map_err(map_srl_err)?;
                    } else {
                        buf.extend_from_slice(b"null");
                    }
                    buf.push(b'}');
                }
            }
            buf.push(b']');

            if let Some(targets) = parsed_targets {
                buf.extend_from_slice(b",\"targets\":[");
                for (ti, t) in targets.iter().enumerate() {
                    if ti > 0 {
                        buf.push(b',');
                    }
                    let (is_derived, is_asserted, fidx_opt) = native_res
                        .check_target_status(t, &graph_view, &scope)
                        .map_err(map_srl_err)?;
                    buf.extend_from_slice(b"{\"triple\":");
                    write_triple_json_bytes(&mut buf, t);
                    let _ = write!(
                        buf,
                        ",\"derived\":{is_derived},\"asserted\":{is_asserted},\"proof\":"
                    );
                    if let Some(fidx) = fidx_opt {
                        let SrlNativeEvalResult {
                            ref graph,
                            ref mut interner,
                            ref proof_store,
                            ..
                        } = native_res;
                        visiting.clear();
                        write_proof_node_bytes(
                            fidx,
                            proof_store,
                            graph,
                            interner,
                            &graph_view,
                            max_depth,
                            0,
                            &mut visiting,
                            &mut term_cache,
                            &mut leaf_cache,
                            &mut buf,
                        )
                        .map_err(map_srl_err)?;
                    } else if is_asserted {
                        buf.extend_from_slice(b"{\"kind\":\"Asserted\",\"triple\":");
                        write_triple_json_bytes(&mut buf, t);
                        buf.push(b'}');
                    } else {
                        buf.extend_from_slice(b"{\"kind\":\"RecordMissing\",\"triple\":");
                        write_triple_json_bytes(&mut buf, t);
                        buf.push(b'}');
                    }
                    buf.push(b'}');
                }
                buf.push(b']');
            }
            buf.push(b'}');

            return Ok((
                StatusCode::OK,
                [(header::CONTENT_TYPE, "application/json")],
                buf,
            )
                .into_response());
        }

        // Fallback path when FN_NS (`uses_ec_fn == true`): scan quads and build EventCalculus context
        let mut base_srl = SrlGraph::default();
        let mut ec_quads: Vec<Quad> = Vec::new();
        let mut has_ec_preds = false;

        let mut ingest_quad = |q: Quad| {
            if q.p.0.starts_with(EC_NS) {
                has_ec_preds = true;
            }
            let triple = (q.s.clone(), q.p.clone(), q.o.clone());
            if base_srl.insert(triple) {
                ec_quads.push(Quad { g: None, ..q });
            }
        };

        if let Some(ref g_iri) = req.graph {
            let nn = NamedNode::new(g_iri);
            for q in graph_view.quads_in_graph(&nn, None, None, None) {
                ingest_quad(q);
            }
        } else if let Some(ref graphs) = req.default_graphs {
            for g_iri in graphs {
                let nn = NamedNode::new(g_iri);
                for q in graph_view.quads_in_graph(&nn, None, None, None) {
                    ingest_quad(q);
                }
            }
        } else {
            for q in graph_view.quads(None, None, None) {
                ingest_quad(q);
            }
            if is_union {
                let named: Vec<NamedNode> = graph_view
                    .named_graphs()
                    .filter(|ng| !ng.0.starts_with(RENA_SYS_PREFIX))
                    .collect();
                for ng in named {
                    for q in graph_view.quads_in_graph(&ng, None, None, None) {
                        ingest_quad(q);
                    }
                }
            }
        }
        if let Some(err) = graph_view.take_scan_error() {
            return Err((StatusCode::INTERNAL_SERVER_ERROR, err.to_string()));
        }

        let ec_opt = if has_ec_preds {
            let ec = EventCalculus::from_quads(&ec_quads).map_err(|e| {
                (
                    StatusCode::BAD_REQUEST,
                    format!("Event Calculus 上下文构建失败: {e}"),
                )
            })?;
            Some(Arc::new(ec))
        } else {
            None
        };

        let effective_proof_limits = if !include_proofs && parsed_targets.is_none() {
            SrlProofLimits {
                max_proof_depth: proof_limits.max_proof_depth,
                max_proof_steps: 0,
            }
        } else {
            proof_limits
        };

        let bridge = EcAwareSrlBridge::new(bridge_graph, ec_opt);
        let result = eval_ruleset_with_proofs(
            &entry.ruleset,
            &entry.strata,
            &base_srl,
            &bridge,
            &limits,
            &effective_proof_limits,
        )
        .map_err(map_srl_err)?;

        let derived_json: Vec<Value> = result
            .derived
            .iter()
            .enumerate()
            .map(|(idx, t)| {
                let proof = if include_proofs && idx < effective_proof_limits.max_proof_steps {
                    proof_node_to_json(&build_proof_path(
                        t,
                        &base_srl,
                        &result.derivations,
                        max_depth,
                    ))
                } else {
                    Value::Null
                };
                json!({
                    "subject": term_to_json(&t.0),
                    "predicate": term_to_json(&Term::NamedNode(t.1.clone())),
                    "object": term_to_json(&t.2),
                    "proof": proof,
                })
            })
            .collect();

        let (proof_records, proof_truncated) = if !include_proofs && parsed_targets.is_none() {
            (0usize, false)
        } else {
            (result.derivations.len(), result.proof_truncated)
        };

        let mut payload = json!({
            "dataset": ds,
            "rulesetId": id,
            "readOnly": true,
            "snapshotVersion": snapshot_version,
            "stats": {
                "baseTriples": base_srl.len(),
                "derivedTriples": result.derived.len(),
                "rounds": result.stats.rounds,
                "proofRecords": proof_records,
                "proofTruncated": proof_truncated,
            },
            "derived": derived_json,
        });

        if let Some(targets) = parsed_targets {
            let targets_json: Vec<Value> = targets
                .iter()
                .map(|t| {
                    let is_derived = result.derived.contains(t);
                    let is_asserted = base_srl.contains(t);
                    let proof = proof_node_to_json(&build_proof_path(
                        t,
                        &base_srl,
                        &result.derivations,
                        max_depth,
                    ));
                    json!({
                        "triple": triple_to_json(t),
                        "derived": is_derived,
                        "asserted": is_asserted,
                        "proof": proof,
                    })
                })
                .collect();
            payload["targets"] = Value::Array(targets_json);
        }

        Ok((StatusCode::OK, Json(payload)).into_response())
    })
    .await
}

#[inline]
fn push_json_str_bytes(buf: &mut Vec<u8>, s: &str) {
    if !s
        .as_bytes()
        .iter()
        .any(|&b| b < 0x20 || b == b'"' || b == b'\\')
    {
        buf.push(b'"');
        buf.extend_from_slice(s.as_bytes());
        buf.push(b'"');
    } else {
        let _ = serde_json::to_writer(&mut *buf, s);
    }
}

fn write_term_json_bytes(buf: &mut Vec<u8>, t: &Term) {
    match t {
        Term::NamedNode(n) => {
            buf.extend_from_slice(b"{\"type\":\"uri\",\"value\":");
            push_json_str_bytes(buf, &n.0);
            buf.push(b'}');
        }
        Term::BlankNode(b) => {
            buf.extend_from_slice(b"{\"type\":\"bnode\",\"value\":");
            push_json_str_bytes(buf, b);
            buf.push(b'}');
        }
        Term::Literal(l) => {
            buf.extend_from_slice(b"{\"type\":\"literal\",\"value\":");
            push_json_str_bytes(buf, &l.lexical);
            if let Some(lang) = &l.lang {
                buf.extend_from_slice(b",\"xml:lang\":");
                push_json_str_bytes(buf, lang);
                if let Some(dir) = &l.dir {
                    buf.extend_from_slice(b",\"its:dir\":");
                    push_json_str_bytes(buf, dir.as_str());
                    buf.extend_from_slice(b",\"datatype\":");
                    push_json_str_bytes(buf, RDF_DIR_LANG_STRING);
                } else {
                    buf.extend_from_slice(b",\"datatype\":");
                    push_json_str_bytes(buf, RDF_LANG_STRING);
                }
            } else {
                buf.extend_from_slice(b",\"datatype\":");
                push_json_str_bytes(
                    buf,
                    l.datatype
                        .as_ref()
                        .map(|d| d.0.as_str())
                        .unwrap_or(XSD_STRING),
                );
            }
            buf.push(b'}');
        }
        Term::Triple(tt) => {
            buf.extend_from_slice(b"{\"type\":\"triple\",\"subject\":");
            write_term_json_bytes(buf, tt.s());
            buf.extend_from_slice(b",\"predicate\":{\"type\":\"uri\",\"value\":");
            push_json_str_bytes(buf, &tt.p.0);
            buf.extend_from_slice(b"},\"object\":");
            write_term_json_bytes(buf, tt.o());
            buf.push(b'}');
        }
    }
}

fn write_triple_json_bytes(buf: &mut Vec<u8>, t: &SrlTriple) {
    buf.extend_from_slice(b"{\"subject\":");
    write_term_json_bytes(buf, &t.0);
    buf.extend_from_slice(b",\"predicate\":{\"type\":\"uri\",\"value\":");
    push_json_str_bytes(buf, &t.1 .0);
    buf.extend_from_slice(b"},\"object\":");
    write_term_json_bytes(buf, &t.2);
    buf.push(b'}');
}

fn write_srl_id_json_bytes(
    interner: &mut SrlTermInterner,
    id: SrlId,
    graph: &dyn Graph,
    term_cache: &mut HashMap<SrlId, Vec<u8>>,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    if let Some(cached) = term_cache.get(&id) {
        buf.extend_from_slice(cached);
        return Ok(());
    }
    let term = interner.resolve_term(id, Some(graph))?;
    let mut encoded = Vec::with_capacity(96);
    write_term_json_bytes(&mut encoded, term);
    buf.extend_from_slice(&encoded);
    term_cache.insert(id, encoded);
    Ok(())
}

fn write_id_triple_json_bytes(
    id_t: IdTriple,
    interner: &mut SrlTermInterner,
    graph: &dyn Graph,
    term_cache: &mut HashMap<SrlId, Vec<u8>>,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    buf.extend_from_slice(b"{\"subject\":");
    write_srl_id_json_bytes(interner, id_t.s, graph, term_cache, buf)?;
    buf.extend_from_slice(b",\"predicate\":");
    write_srl_id_json_bytes(interner, id_t.p, graph, term_cache, buf)?;
    buf.extend_from_slice(b",\"object\":");
    write_srl_id_json_bytes(interner, id_t.o, graph, term_cache, buf)?;
    buf.push(b'}');
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_cached_leaf_bytes(
    fact_idx: u32,
    prefix: &[u8],
    graph_store: &SrlIdGraph,
    interner: &mut SrlTermInterner,
    graph: &dyn Graph,
    term_cache: &mut HashMap<SrlId, Vec<u8>>,
    leaf_cache: &mut HashMap<u32, Vec<u8>>,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    if let Some(cached) = leaf_cache.get(&fact_idx) {
        buf.extend_from_slice(cached);
        return Ok(());
    }
    let mut leaf = Vec::with_capacity(256);
    leaf.extend_from_slice(prefix);
    write_id_triple_json_bytes(
        graph_store.triple(fact_idx),
        interner,
        graph,
        term_cache,
        &mut leaf,
    )?;
    leaf.push(b'}');
    buf.extend_from_slice(&leaf);
    leaf_cache.insert(fact_idx, leaf);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_simple_proof_bytes(
    prefix: &[u8],
    id_t: IdTriple,
    interner: &mut SrlTermInterner,
    graph: &dyn Graph,
    term_cache: &mut HashMap<SrlId, Vec<u8>>,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    buf.extend_from_slice(prefix);
    write_id_triple_json_bytes(id_t, interner, graph, term_cache, buf)?;
    buf.push(b'}');
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn write_proof_node_bytes(
    fact_idx: u32,
    proof_store: &SrlProofStore,
    graph_store: &SrlIdGraph,
    interner: &mut SrlTermInterner,
    graph: &dyn Graph,
    max_depth: usize,
    depth: usize,
    visiting: &mut HashSet<u32>,
    term_cache: &mut HashMap<SrlId, Vec<u8>>,
    leaf_cache: &mut HashMap<u32, Vec<u8>>,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    if visiting.contains(&fact_idx) {
        return write_simple_proof_bytes(
            b"{\"kind\":\"CycleRef\",\"triple\":",
            graph_store.triple(fact_idx),
            interner,
            graph,
            term_cache,
            buf,
        );
    }
    if graph_store.is_ground_idx(fact_idx) && !proof_store.contains_fact(fact_idx) {
        return write_cached_leaf_bytes(
            fact_idx,
            b"{\"kind\":\"Asserted\",\"triple\":",
            graph_store,
            interner,
            graph,
            term_cache,
            leaf_cache,
            buf,
        );
    }
    let Some(rec) = proof_store.get_fact(fact_idx) else {
        return write_simple_proof_bytes(
            b"{\"kind\":\"RecordMissing\",\"triple\":",
            graph_store.triple(fact_idx),
            interner,
            graph,
            term_cache,
            buf,
        );
    };
    if rec.is_data_block {
        return write_cached_leaf_bytes(
            fact_idx,
            b"{\"kind\":\"DataBlock\",\"triple\":",
            graph_store,
            interner,
            graph,
            term_cache,
            leaf_cache,
            buf,
        );
    }
    if depth >= max_depth {
        return write_simple_proof_bytes(
            b"{\"kind\":\"DepthTruncated\",\"triple\":",
            graph_store.triple(fact_idx),
            interner,
            graph,
            term_cache,
            buf,
        );
    }

    visiting.insert(fact_idx);
    buf.extend_from_slice(b"{\"kind\":\"Derived\",\"triple\":");
    write_id_triple_json_bytes(
        graph_store.triple(fact_idx),
        interner,
        graph,
        term_cache,
        buf,
    )?;
    buf.extend_from_slice(b",\"ruleIndex\":");
    match rec.rule_index {
        Some(ri) => {
            let _ = write!(buf, "{ri}");
        }
        None => buf.extend_from_slice(b"null"),
    }
    buf.extend_from_slice(b",\"ruleId\":");
    match rec.rule_index.and_then(|ri| proof_store.rule_id(ri)) {
        Some(rid) => push_json_str_bytes(buf, rid),
        None => buf.extend_from_slice(b"null"),
    }
    let _ = write!(
        buf,
        ",\"stratum\":{},\"round\":{},\"bindings\":{{",
        rec.stratum, rec.round
    );
    if let Some(ri) = rec.rule_index {
        let names = proof_store.rule_var_names(ri);
        for (bi, &(slot, tid)) in rec.bindings.iter().enumerate() {
            if bi > 0 {
                buf.push(b',');
            }
            let name = names.get(slot as usize).map(String::as_str).unwrap_or("");
            push_json_str_bytes(buf, name);
            buf.push(b':');
            write_srl_id_json_bytes(interner, tid, graph, term_cache, buf)?;
        }
    }
    buf.extend_from_slice(b"},\"premises\":[");
    for (pi, &p_idx) in rec.positive_premises.iter().enumerate() {
        if pi > 0 {
            buf.push(b',');
        }
        write_proof_node_bytes(
            p_idx,
            proof_store,
            graph_store,
            interner,
            graph,
            max_depth,
            depth + 1,
            visiting,
            term_cache,
            leaf_cache,
            buf,
        )?;
    }
    visiting.remove(&fact_idx);
    buf.push(b']');
    write_record_guards_json_bytes(proof_store, rec, interner, graph, buf)?;
    buf.push(b'}');
    Ok(())
}

fn write_record_guards_json_bytes(
    proof_store: &SrlProofStore,
    rec: &CompactDerivation,
    interner: &mut SrlTermInterner,
    graph: &dyn Graph,
    buf: &mut Vec<u8>,
) -> Result<(), ReasonerError> {
    if rec.negative_guards.is_empty() && rec.filter_guards.is_empty() {
        buf.extend_from_slice(b",\"negativeGuards\":[],\"filterGuards\":[]");
        return Ok(());
    }
    let (negative_guards, filter_guards) =
        proof_store.materialize_guards_for_record(rec, interner, Some(graph))?;
    buf.extend_from_slice(b",\"negativeGuards\":[");
    for (i, ng) in negative_guards.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        let _ = write!(buf, "{{\"groundOnly\":{},\"description\":", ng.ground_only);
        push_json_str_bytes(buf, &ng.description);
        buf.push(b'}');
    }
    buf.extend_from_slice(b"],\"filterGuards\":[");
    for (i, fg) in filter_guards.iter().enumerate() {
        if i > 0 {
            buf.push(b',');
        }
        buf.extend_from_slice(b"{\"kind\":");
        push_json_str_bytes(buf, &fg.kind);
        buf.extend_from_slice(b",\"expression\":");
        push_json_str_bytes(buf, &fg.expression);
        let _ = write!(buf, ",\"satisfied\":{}}}", fg.satisfied);
    }
    buf.push(b']');
    Ok(())
}

fn triple_to_json(t: &SrlTriple) -> Value {
    json!({
        "subject": term_to_json(&t.0),
        "predicate": term_to_json(&Term::NamedNode(t.1.clone())),
        "object": term_to_json(&t.2),
    })
}

fn term_to_json(t: &Term) -> Value {
    match t {
        Term::NamedNode(n) => json!({ "type": "uri", "value": n.0 }),
        Term::BlankNode(b) => json!({ "type": "bnode", "value": b }),
        Term::Literal(l) => {
            if let Some(lang) = &l.lang {
                if let Some(dir) = &l.dir {
                    json!({
                        "type": "literal",
                        "value": l.lexical,
                        "xml:lang": lang,
                        "its:dir": dir.as_str(),
                        "datatype": RDF_DIR_LANG_STRING,
                    })
                } else {
                    json!({
                        "type": "literal",
                        "value": l.lexical,
                        "xml:lang": lang,
                        "datatype": RDF_LANG_STRING,
                    })
                }
            } else {
                json!({
                    "type": "literal",
                    "value": l.lexical,
                    "datatype": l.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or(XSD_STRING),
                })
            }
        }
        Term::Triple(tt) => json!({
            "type": "triple",
            "subject": term_to_json(tt.s()),
            "predicate": term_to_json(&Term::NamedNode(tt.p.clone())),
            "object": term_to_json(tt.o()),
        }),
    }
}

fn proof_node_to_json(node: &SrlProofNode) -> Value {
    match node {
        SrlProofNode::Asserted { triple } => json!({
            "kind": "Asserted",
            "triple": triple_to_json(triple),
        }),
        SrlProofNode::DataBlock { triple } => json!({
            "kind": "DataBlock",
            "triple": triple_to_json(triple),
        }),
        SrlProofNode::Derived {
            triple,
            rule_index,
            rule_id,
            stratum,
            round,
            bindings,
            premises,
            negative_guards,
            filter_guards,
        } => {
            let mut bind_map = serde_json::Map::new();
            for (k, v) in bindings {
                bind_map.insert(k.clone(), term_to_json(v));
            }
            json!({
                "kind": "Derived",
                "triple": triple_to_json(triple),
                "ruleIndex": rule_index,
                "ruleId": rule_id,
                "stratum": stratum,
                "round": round,
                "bindings": Value::Object(bind_map),
                "premises": premises.iter().map(proof_node_to_json).collect::<Vec<_>>(),
                "negativeGuards": negative_guards.iter().map(|ng| json!({
                    "groundOnly": ng.ground_only,
                    "description": ng.description,
                })).collect::<Vec<_>>(),
                "filterGuards": filter_guards.iter().map(|fg| json!({
                    "kind": fg.kind,
                    "expression": fg.expression,
                    "satisfied": fg.satisfied,
                })).collect::<Vec<_>>(),
            })
        }
        SrlProofNode::CycleRef { triple } => json!({
            "kind": "CycleRef",
            "triple": triple_to_json(triple),
        }),
        SrlProofNode::DepthTruncated { triple } => json!({
            "kind": "DepthTruncated",
            "triple": triple_to_json(triple),
        }),
        SrlProofNode::RecordMissing { triple } => json!({
            "kind": "RecordMissing",
            "triple": triple_to_json(triple),
        }),
    }
}

fn parse_term_json(v: &Value, allow_triple: bool) -> Result<Term, String> {
    match v {
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("空字符串不能作为 RDF term".into());
            }
            if trimmed.starts_with('<')
                || trimmed.starts_with("_:")
                || trimmed.starts_with('"')
                || trimmed.starts_with("<<")
            {
                let doc = format!("<urn:rena:s> <urn:rena:p> {trimmed} .");
                let mut iter = TurtleStarParser.parse(doc.as_bytes());
                let q = iter
                    .next()
                    .ok_or_else(|| format!("无法解析 RDF term: {trimmed}"))?
                    .map_err(|e| format!("RDF term 语法错误: {e}"))?;
                if iter.next().is_some() {
                    return Err(format!("RDF term 含多余尾部 token: {trimmed}"));
                }
                if matches!(q.o, Term::Triple(_)) && !allow_triple {
                    return Err("此处不允许 quoted triple term".into());
                }
                Ok(q.o)
            } else if crate::gsp::is_absolute_iri(trimmed) {
                Ok(Term::NamedNode(NamedNode::new(trimmed.to_string())))
            } else {
                Err(format!("既非有效 N-Triples term 也非绝对 IRI: {trimmed}"))
            }
        }
        Value::Object(map) => {
            let ty = map
                .get("type")
                .or_else(|| map.get("termType"))
                .and_then(|t| t.as_str())
                .ok_or_else(|| "RDF term JSON 缺少 type/termType 字段".to_string())?;
            match ty {
                "uri" | "iri" | "NamedNode" => {
                    let iri = map
                        .get("value")
                        .and_then(|x| x.as_str())
                        .ok_or_else(|| "uri term 缺少 value 字段".to_string())?;
                    if !crate::gsp::is_absolute_iri(iri) {
                        return Err(format!("uri 非绝对 IRI: {iri}"));
                    }
                    Ok(Term::NamedNode(NamedNode::new(iri.to_string())))
                }
                "bnode" | "BlankNode" => {
                    let raw = map
                        .get("value")
                        .and_then(|x| x.as_str())
                        .ok_or_else(|| "bnode term 缺少 value 字段".to_string())?;
                    let label = raw.strip_prefix("_:").unwrap_or(raw);
                    if label.is_empty() {
                        return Err("bnode 标识不能为空".into());
                    }
                    Ok(Term::BlankNode(label.to_string()))
                }
                "literal" | "Literal" => {
                    let lex = map
                        .get("value")
                        .and_then(|x| x.as_str())
                        .ok_or_else(|| "literal term 缺少 value 字段".to_string())?;
                    let lang = map
                        .get("xml:lang")
                        .or_else(|| map.get("language"))
                        .and_then(|x| x.as_str())
                        .map(str::to_string);
                    let dir = match map
                        .get("its:dir")
                        .or_else(|| map.get("dir"))
                        .and_then(|x| x.as_str())
                    {
                        None => None,
                        Some("ltr") => Some(rena_rdf::term::BaseDir::Ltr),
                        Some("rtl") => Some(rena_rdf::term::BaseDir::Rtl),
                        Some(other) => {
                            return Err(format!("literal direction 非法: {other}（仅 ltr|rtl）"))
                        }
                    };
                    if dir.is_some() && lang.is_none() {
                        return Err("含方向标签的 literal 必须提供 xml:lang".into());
                    }
                    let datatype = if lang.is_some() {
                        None
                    } else {
                        match map.get("datatype").and_then(|x| x.as_str()) {
                            None => None,
                            Some(dt) => {
                                if !crate::gsp::is_absolute_iri(dt) {
                                    return Err(format!("literal datatype 非绝对 IRI: {dt}"));
                                }
                                Some(NamedNode::new(dt.to_string()))
                            }
                        }
                    };
                    let mut lit = Literal {
                        lexical: lex.to_string(),
                        datatype,
                        lang,
                        dir,
                    };
                    lit.canonicalize();
                    Ok(Term::Literal(lit))
                }
                "triple" | "Triple" => {
                    if !allow_triple {
                        return Err("此处不允许 triple term".into());
                    }
                    let s_val = map
                        .get("subject")
                        .or_else(|| map.get("s"))
                        .ok_or_else(|| "triple term 缺少 subject".to_string())?;
                    let p_val = map
                        .get("predicate")
                        .or_else(|| map.get("p"))
                        .ok_or_else(|| "triple term 缺少 predicate".to_string())?;
                    let o_val = map
                        .get("object")
                        .or_else(|| map.get("o"))
                        .ok_or_else(|| "triple term 缺少 object".to_string())?;
                    let s = parse_term_json(s_val, true)?;
                    let Term::NamedNode(p) = parse_term_json(p_val, false)? else {
                        return Err("triple term predicate 必须为 IRI".into());
                    };
                    let o = parse_term_json(o_val, true)?;
                    Ok(Term::Triple(Arc::new(TripleTerm::new(s, p, o))))
                }
                other => Err(format!("未知 RDF term 类型: {other}")),
            }
        }
        _ => Err("RDF term 须为字符串或 JSON 对象".into()),
    }
}
