//! Scenario CoW: E=(fork−deletions)∪additions feeds GET, EC and merge.
//! Registry locks never cover storage IO. Each entry owns its dataset
//! incarnation and pin; an RAII CAS permit serializes its operations.

use crate::auth::VerifiedUser;
use crate::state::AppState;
use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use rena_action::scenario::{
    effective_scenario_checked, scenario_diff_checked, three_way_merge_checked, MergePlan,
};
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::TripleTerm;
use rena_storage::{Dataset, Graph, StorageError, WriteTx};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type HttpError = (StatusCode, String);
const MAX_INPUT_QUADS: usize = 1_000_000;
const MAX_INPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_COMMITTED_ACK_BYTES: usize = 64 * 1024;
const MAX_REPLANS: usize = 64;
const WRITE_ATTEMPTS: usize = 200;
const BACKOFF: Duration = Duration::from_millis(10);
const SERIALIZE_CHECK_INTERVAL: usize = 1024;
const DEFAULT_PAGE_LIMIT: usize = 50;
const MAX_PAGE_LIMIT: usize = 200;
const MAX_TERM_DEPTH: usize = 128;
const ACTIVE: u8 = 0;
const MERGED: u8 = 1;
const DELETED: u8 = 2;
const LEGACY_SD_MODEL_REVISION_GRAPH_PREFIX: &str = "urn:rena:sd:model-revision:";
const LEGACY_SD_MODEL_CATALOG_GRAPH_PREFIX: &str = "urn:rena:sd:catalog:";

fn is_legacy_managed_sd_graph(graph: &str) -> bool {
    graph.starts_with(LEGACY_SD_MODEL_REVISION_GRAPH_PREFIX)
        || graph.starts_with(LEGACY_SD_MODEL_CATALOG_GRAPH_PREFIX)
}

fn internal(e: impl std::fmt::Display) -> HttpError {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}

/// Strong dataset capture prevents incarnation address reuse while a pin lives.
struct ScenarioLife {
    pin_ticket: u64,
    busy: AtomicBool,
    status: AtomicU8,
    released: AtomicBool,
    release_pin: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
}
impl ScenarioLife {
    fn release(&self) -> Result<(), String> {
        if !self.released.swap(true, Ordering::SeqCst) {
            (self.release_pin)()?;
        }
        Ok(())
    }
}
impl Drop for ScenarioLife {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::warn!(pin_ticket = self.pin_ticket, error = %crate::observability::sanitize_log_text(&error, 512), "scenario pin cleanup failed");
        }
    }
}

/// Fork metadata and operation state shared by registry clones.
#[derive(Clone)]
pub struct ScenarioEntry {
    pub pin_ticket: u64,
    pub fork_txid: u64,
    pub base_graph: Option<NamedNode>,
    pub delete_graph: NamedNode,
    pub created_at: u64,
    pub owner: Option<ScenarioOwner>,
    registration: [u8; 32],
    incarnation: usize,
    life: Arc<ScenarioLife>,
}

#[derive(Clone, Debug)]
pub struct ScenarioOwner {
    pub tenant: String,
    pub user: String,
}
impl std::fmt::Debug for ScenarioEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScenarioEntry")
            .field("pin_ticket", &self.pin_ticket)
            .field("fork_txid", &self.fork_txid)
            .field("base_graph", &self.base_graph)
            .field("delete_graph", &self.delete_graph)
            .field("created_at", &self.created_at)
            .field("owner", &self.owner)
            .finish_non_exhaustive()
    }
}
pub type ScenarioRegistry = Arc<RwLock<HashMap<(String, String), ScenarioEntry>>>;
pub fn new_registry() -> ScenarioRegistry {
    Arc::new(RwLock::new(HashMap::new()))
}

/// Detach under the table lock; invalidate and drop outside it. In-flight
/// references retain their old dataset and pin until the operation finishes.
pub(crate) fn clear_dataset_scenarios(registry: &ScenarioRegistry, ds: &str) -> Result<(), String> {
    let removed = {
        let mut entries = registry
            .write()
            .map_err(|_| "scenario registry lock poisoned")?;
        let keys: Vec<_> = entries
            .keys()
            .filter(|(name, _)| name == ds)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| entries.remove(&key))
            .collect::<Vec<_>>()
    };
    for entry in &removed {
        entry.life.status.store(DELETED, Ordering::SeqCst);
    }
    drop(removed);
    Ok(())
}

struct OperationPermit(Arc<ScenarioLife>);
impl Drop for OperationPermit {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::SeqCst);
    }
}
fn operation(entry: &ScenarioEntry) -> Result<OperationPermit, HttpError> {
    for _ in 0..WRITE_ATTEMPTS {
        checkpoint()?;
        if entry
            .life
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Ok(OperationPermit(entry.life.clone()));
        }
        std::thread::sleep(BACKOFF);
    }
    Err((
        StatusCode::CONFLICT,
        "scenario operation busy; retry".into(),
    ))
}

fn lifecycle_permit(
    lock: &tokio::sync::Mutex<()>,
) -> Result<tokio::sync::MutexGuard<'_, ()>, HttpError> {
    for _ in 0..WRITE_ATTEMPTS {
        checkpoint()?;
        if let Ok(permit) = lock.try_lock() {
            return Ok(permit);
        }
        std::thread::sleep(BACKOFF);
    }
    Err((
        StatusCode::CONFLICT,
        "dataset lifecycle operation busy; refresh and retry".into(),
    ))
}

#[derive(Clone)]
struct ExecutionGuard {
    cancel: Arc<AtomicBool>,
    deadline: Instant,
    committed_ack: bool,
    #[cfg(test)]
    expire_after_commit: bool,
}
thread_local! { static EXECUTION: RefCell<Option<ExecutionGuard>> = const { RefCell::new(None) }; }
struct ExecutionReset;
impl Drop for ExecutionReset {
    fn drop(&mut self) {
        EXECUTION.with(|slot| *slot.borrow_mut() = None);
    }
}
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
pub(crate) fn checkpoint() -> Result<(), HttpError> {
    EXECUTION.with(|slot| {
        if let Some(guard) = slot.borrow().as_ref() {
            if guard.committed_ack {
                return Ok(());
            }
            if guard.cancel.load(Ordering::SeqCst) || Instant::now() >= guard.deadline {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "scenario execution cancelled or timed out".into(),
                ));
            }
        }
        Ok(())
    })
}

/// Only the bounded acknowledgement remains after a confirmed transaction.
/// Late cancellation must not rewrite that fact into an uncommitted failure.
fn committed_acknowledgement() {
    EXECUTION.with(|slot| {
        if let Some(guard) = slot.borrow_mut().as_mut() {
            guard.committed_ack = true;
        }
    });
}
fn response_byte_limit() -> usize {
    EXECUTION.with(|slot| {
        if slot
            .borrow()
            .as_ref()
            .is_some_and(|guard| guard.committed_ack)
        {
            MAX_COMMITTED_ACK_BYTES
        } else {
            MAX_RESPONSE_BYTES
        }
    })
}

/// Shared blocking/cancellation entry for scenario and EC materialization.
pub(crate) async fn run_scenario_blocking<F, T>(max_ms: u64, f: F) -> Result<T, HttpError>
where
    F: FnOnce() -> Result<T, HttpError> + Send + 'static,
    T: Send + 'static,
{
    let cancel = Arc::new(AtomicBool::new(false));
    let _cancel = CancelOnDrop(cancel.clone());
    let timeout_ms = if max_ms == 0 { 60_000 } else { max_ms };
    crate::routes::run_blocking(move || {
        EXECUTION.with(|slot| {
            *slot.borrow_mut() = Some(ExecutionGuard {
                cancel: cancel.clone(),
                deadline: Instant::now() + Duration::from_millis(timeout_ms),
                committed_ack: false,
                #[cfg(test)]
                expire_after_commit: false,
            })
        });
        let _reset = ExecutionReset;
        let _guard =
            rena_sparql::exec::guard::set_query_guard(rena_sparql::exec::guard::QueryGuard {
                deadline: rena_sparql::exec::physical::WallInstant::now()
                    + Duration::from_millis(timeout_ms),
                timeout_ms,
                cancel: Some(cancel),
                max_records: MAX_INPUT_QUADS as u64,
                memory_lease: None,
            });
        checkpoint()?;
        let result = f()?;
        checkpoint()?;
        Ok(result)
    })
    .await
}

fn iri(value: &str) -> Result<NamedNode, HttpError> {
    if !crate::gsp::is_absolute_iri(value)
        || value
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "<>\"{}|^`\\".contains(c))
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "scenario graph must be an absolute IRI".into(),
        ));
    }
    for (i, byte) in value.bytes().enumerate() {
        if byte == b'%'
            && !value
                .as_bytes()
                .get(i + 1..i + 3)
                .is_some_and(|s| s.iter().all(u8::is_ascii_hexdigit))
        {
            return Err((StatusCode::BAD_REQUEST, "invalid IRI percent escape".into()));
        }
    }
    Ok(NamedNode::new(value))
}
fn name_param(params: &HashMap<String, String>) -> Result<String, HttpError> {
    let name = params
        .get("name")
        .ok_or((StatusCode::BAD_REQUEST, "missing name".into()))?;
    iri(name)?;
    Ok(name.clone())
}
fn deletion_graph(name: &str) -> NamedNode {
    use std::fmt::Write;
    let mut out = String::from("urn:rena:scenario:deletions:");
    for b in name.bytes() {
        write!(out, "{b:02x}").expect("writing to String");
    }
    NamedNode::new(out)
}
fn dataset<D>(st: &AppState<D>, ds: &str) -> Result<Arc<D>, HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    st.dataset_arc(ds)
        .map_err(internal)?
        .ok_or((StatusCode::NOT_FOUND, format!("dataset not found: {ds}")))
}
fn entry(st: &ScenarioRegistry, ds: &str, name: &str) -> Result<ScenarioEntry, HttpError> {
    st.read()
        .map_err(|_| internal("scenario registry lock poisoned"))?
        .get(&(ds.into(), name.into()))
        .cloned()
        .ok_or((StatusCode::NOT_FOUND, format!("scenario not found: {name}")))
}
fn validate_entry<D>(
    st: &AppState<D>,
    ds: &str,
    data: &Arc<D>,
    entry: &ScenarioEntry,
) -> Result<(), HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    if entry.life.status.load(Ordering::SeqCst) == DELETED
        || entry.incarnation != Arc::as_ptr(data) as usize
        || !st
            .dataset_arc(ds)
            .map_err(internal)?
            .is_some_and(|current| Arc::ptr_eq(&current, data))
    {
        return Err((
            StatusCode::NOT_FOUND,
            "scenario dataset incarnation was removed".into(),
        ));
    }
    checkpoint()
}
async fn run_json_blocking<F>(max_ms: u64, f: F) -> Response
where
    F: FnOnce() -> Result<(StatusCode, Value), HttpError> + Send + 'static,
{
    match run_scenario_blocking(max_ms, move || {
        let (code, value) = f()?;
        let bytes = serialize_json_checked(&value, &mut checkpoint)?;
        Ok((
            code,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            bytes,
        )
            .into_response())
    })
    .await
    {
        Ok(response) => response,
        Err((code, error)) => (code, Json(json!({"error":error}))).into_response(),
    }
}

/// Legacy `/dataset/{ds}/scenario*` entrypoint (DEPRECATED under WP-P3-2 / `#135`; use `/v1/api/lo/v1/datasets/{ds}/refs`, while preserving `#64` / `#95` behavior until removal).
pub async fn scenario_create<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    user: Option<Extension<VerifiedUser>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let owner = user.map(|Extension(user)| ScenarioOwner {
        tenant: user.tenant,
        user: user.user,
    });
    run_json_blocking(st.max_query_ms, move || {
        create_with_owner(&st, &ds, &params, owner)
    })
    .await
}

#[cfg(test)]
fn create<D>(
    st: &AppState<D>,
    ds: &str,
    params: &HashMap<String, String>,
) -> Result<(StatusCode, Value), HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    create_with_owner(st, ds, params, None)
}

fn create_with_owner<D>(
    st: &AppState<D>,
    ds: &str,
    params: &HashMap<String, String>,
    owner: Option<ScenarioOwner>,
) -> Result<(StatusCode, Value), HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let name = name_param(params)?;
    let base_graph = params.get("baseGraph").map(|s| iri(s)).transpose()?;
    let delete_graph = params
        .get("deleteGraph")
        .map(|s| iri(s))
        .transpose()?
        .unwrap_or_else(|| deletion_graph(&name));
    reject_managed_patch_graphs(&name, &delete_graph)?;
    let mut registration = [0u8; 32];
    getrandom::getrandom(&mut registration)
        .map_err(|_| internal("scenario registration entropy unavailable"))?;
    if delete_graph.0 == name
        || base_graph
            .as_ref()
            .is_some_and(|g| g.0 == name || *g == delete_graph)
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "base, addition and deletion graphs must differ".into(),
        ));
    }
    let data = dataset(st, ds)?;
    let key = (ds.to_string(), name.clone());
    if st
        .scenarios
        .read()
        .map_err(|_| internal("scenario registry lock poisoned"))?
        .contains_key(&key)
    {
        return Err((StatusCode::CONFLICT, "scenario already registered".into()));
    }
    let ticket = data.pin_snapshot().map_err(|e| match e {
        StorageError::Unsupported => (
            StatusCode::NOT_IMPLEMENTED,
            "snapshot pinning unsupported".into(),
        ),
        other => internal(other),
    })?;
    let pin_owner = data.clone();
    let id = ticket.id;
    let life = Arc::new(ScenarioLife {
        pin_ticket: id,
        busy: AtomicBool::new(false),
        status: AtomicU8::new(ACTIVE),
        released: AtomicBool::new(false),
        release_pin: Box::new(move || pin_owner.release_pinned(id).map_err(|e| e.to_string())),
    });
    let fork_txid = ticket.version.ok_or((
        StatusCode::NOT_IMPLEMENTED,
        "snapshot version unavailable".into(),
    ))?;
    let pinned = data
        .read_pinned(id)
        .map_err(|e| (StatusCode::GONE, e.to_string()))?;
    if pinned.snapshot_txid() != Some(fork_txid) {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "snapshot coordinate unavailable or inconsistent".into(),
        ));
    }
    if pinned
        .quads_in_graph(&NamedNode::new(&name), None, None, None)
        .next()
        .is_some()
        || pinned
            .quads_in_graph(&delete_graph, None, None, None)
            .next()
            .is_some()
    {
        return Err((
            StatusCode::CONFLICT,
            "addition and deletion graphs must be empty".into(),
        ));
    }
    let record = ScenarioEntry {
        registration,
        pin_ticket: id,
        fork_txid,
        base_graph,
        delete_graph,
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(internal)?
            .as_millis()
            .try_into()
            .map_err(|_| internal("system time exceeds u64 milliseconds"))?,
        owner,
        incarnation: Arc::as_ptr(&data) as usize,
        life,
    };
    let reply = json!({"dataset":ds,"scenario":name,"baseGraph":record.base_graph.as_ref().map(|g| &g.0),"deleteGraph":record.delete_graph.0,"forkTxid":fork_txid,"pinTicket":id});
    checkpoint()?;
    let datasets = st
        .datasets
        .read()
        .map_err(|_| internal("dataset registry lock poisoned"))?;
    if !datasets
        .get(ds)
        .is_some_and(|current| Arc::ptr_eq(current, &data))
    {
        return Err((StatusCode::NOT_FOUND, "dataset incarnation removed".into()));
    }
    let mut registry = st
        .scenarios
        .write()
        .map_err(|_| internal("scenario registry lock poisoned"))?;
    if registry.contains_key(&key) {
        return Err((StatusCode::CONFLICT, "scenario already registered".into()));
    }
    registry.insert(key, record);
    Ok((StatusCode::CREATED, reply))
}

pub async fn scenario_delete<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_json_blocking(st.max_query_ms, move || {
        let name = name_param(&params)?;
        let data = dataset(&st, &ds)?;
        let record = entry(&st.scenarios, &ds, &name)?;
        let _permit = operation(&record)?;
        validate_entry(&st, &ds, &data, &record)?;
        let removed = {
            let mut registry = st.scenarios.write().map_err(|_| internal("scenario registry lock poisoned"))?;
            let key = (ds.clone(), name.clone());
            if !registry.get(&key).is_some_and(|current| Arc::ptr_eq(&current.life, &record.life)) {
                return Err((StatusCode::NOT_FOUND, "scenario registration was replaced".into()));
            }
            registry.remove(&key)
        };
        record.life.status.store(DELETED, Ordering::SeqCst);
        record.life.release().map_err(|e| (StatusCode::GONE, e))?;
        drop(removed);
        Ok((StatusCode::OK, json!({"dataset":ds,"scenario":name,"released":true,"graphsPreserved":true,"deleteGraph":record.delete_graph.0})))
    }).await
}

fn collect_base(
    graph: &dyn Graph,
    name: &Option<NamedNode>,
    count: &mut usize,
) -> Result<Vec<Quad>, HttpError> {
    match name {
        Some(g) => collect_bounded(graph.quads_in_graph(g, None, None, None), name, count),
        None => collect_checked(
            graph.quads(None, None, None),
            name,
            count,
            true,
            &mut checkpoint,
        ),
    }
}
fn collect_bounded(
    iter: impl Iterator<Item = Quad>,
    graph: &Option<NamedNode>,
    count: &mut usize,
) -> Result<Vec<Quad>, HttpError> {
    collect_checked(iter, graph, count, false, &mut checkpoint)
}
fn collect_checked(
    iter: impl Iterator<Item = Quad>,
    graph: &Option<NamedNode>,
    count: &mut usize,
    only_default: bool,
    check: &mut impl FnMut() -> Result<(), HttpError>,
) -> Result<Vec<Quad>, HttpError> {
    let mut byte_count = 0usize;
    let mut out = Vec::new();
    for (scanned, mut q) in iter.enumerate() {
        if scanned % 1024 == 0 {
            check()?;
        }
        if only_default && q.g.is_some() {
            continue;
        }
        if *count >= MAX_INPUT_QUADS {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario input exceeds 1000000 quads".into(),
            ));
        }
        byte_count = byte_count.saturating_add(quad_size(&q));
        if byte_count > MAX_INPUT_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario graph input exceeds 8 MiB".into(),
            ));
        }
        *count += 1;
        q.g = graph.clone();
        out.push(q);
    }
    check()?;
    Ok(out)
}
fn quad_size(quad: &Quad) -> usize {
    let mut size = 128usize
        .saturating_add(quad.p.0.len())
        .saturating_add(quad.g.as_ref().map_or(0, |g| g.0.len()));
    let mut stack = vec![&quad.s, &quad.o];
    while let Some(term) = stack.pop() {
        size = size.saturating_add(64);
        match term {
            Term::NamedNode(n) => size = size.saturating_add(n.0.len()),
            Term::BlankNode(n) => size = size.saturating_add(n.len()),
            Term::Literal(l) => {
                size = size
                    .saturating_add(l.lexical.len())
                    .saturating_add(l.lang.as_ref().map_or(0, String::len))
                    .saturating_add(l.datatype.as_ref().map_or(0, |d| d.0.len()))
            }
            Term::Triple(t) => {
                size = size.saturating_add(t.p.0.len());
                stack.push(t.s());
                stack.push(t.o());
            }
        }
        if size > MAX_INPUT_BYTES {
            break;
        }
    }
    size
}

struct ScenarioView {
    fork: Vec<Quad>,
    adds: Vec<Quad>,
    deletes: Vec<Quad>,
    effective: Vec<Quad>,
}
fn materialize(
    data: &impl Dataset,
    record: &ScenarioEntry,
    name: &str,
    now: &dyn Graph,
) -> Result<ScenarioView, HttpError> {
    let pinned = data
        .read_pinned(record.pin_ticket)
        .map_err(|e| (StatusCode::GONE, e.to_string()))?;
    let mut count = 0;
    let fork = collect_base(&pinned, &record.base_graph, &mut count)?;
    let adds = collect_bounded(
        now.quads_in_graph(&NamedNode::new(name), None, None, None),
        &record.base_graph,
        &mut count,
    )?;
    let deletes = collect_bounded(
        now.quads_in_graph(&record.delete_graph, None, None, None),
        &record.base_graph,
        &mut count,
    )?;
    let effective = effective_scenario_checked(&fork, &adds, &deletes, &mut checkpoint)?;
    checkpoint()?;
    Ok(ScenarioView {
        fork,
        adds,
        deletes,
        effective,
    })
}

struct OperationalView {
    fork: Vec<Quad>,
    current: Vec<Quad>,
    adds: Vec<Quad>,
    deletes: Vec<Quad>,
    effective: Vec<Quad>,
    version: u64,
}

fn operational_view<D: Dataset>(
    data: &D,
    record: &ScenarioEntry,
    name: &str,
) -> Result<OperationalView, HttpError> {
    let now = data.default_graph().map_err(internal)?;
    let version = now.snapshot_txid().ok_or((
        StatusCode::NOT_IMPLEMENTED,
        "snapshot version unavailable".into(),
    ))?;
    let view = materialize(data, record, name, &now)?;
    let mut count = view.fork.len() + view.adds.len() + view.deletes.len();
    let current = collect_base(&now, &record.base_graph, &mut count)?;
    Ok(OperationalView {
        fork: view.fork,
        current,
        adds: view.adds,
        deletes: view.deletes,
        effective: view.effective,
        version,
    })
}

/// The same effective state feeds both Turtle GET and the EC index.
pub fn scenario_overlay_quads<D>(
    st: &AppState<D>,
    ds: &str,
    name: &str,
) -> Result<Vec<Quad>, HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    iri(name)?;
    let data = dataset(st, ds)?;
    let record = entry(&st.scenarios, ds, name)?;
    let _permit = operation(&record)?;
    validate_entry(st, ds, &data, &record)?;
    let now = data.default_graph().map_err(internal)?;
    let view = materialize(data.as_ref(), &record, name, &now)?;
    validate_entry(st, ds, &data, &record)?;
    Ok(view.effective)
}
pub async fn scenario_get<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    match run_scenario_blocking(st.max_query_ms, move || {
        let name = name_param(&params)?;
        let quads = scenario_overlay_quads(&st, &ds, &name)?;
        let bytes = serialize_turtle_checked(&quads, &mut checkpoint)?;
        Ok((
            [(
                axum::http::header::CONTENT_TYPE,
                "text/turtle; charset=utf-8",
            )],
            bytes,
        )
            .into_response())
    })
    .await
    {
        Ok(response) => response,
        Err((code, error)) => (code, Json(json!({"error":error}))).into_response(),
    }
}

fn status_name(status: u8) -> &'static str {
    match status {
        ACTIVE => "Active",
        MERGED => "Merged",
        DELETED => "Deleted",
        _ => "Unknown",
    }
}

fn page_limit(params: &HashMap<String, String>) -> Result<usize, HttpError> {
    let limit = params
        .get("limit")
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| (StatusCode::BAD_REQUEST, "limit must be an integer".into()))?
        .unwrap_or(DEFAULT_PAGE_LIMIT);
    if !(1..=MAX_PAGE_LIMIT).contains(&limit) {
        return Err((
            StatusCode::BAD_REQUEST,
            "limit must be between 1 and 200".into(),
        ));
    }
    Ok(limit)
}

fn page_offset(params: &HashMap<String, String>) -> Result<usize, HttpError> {
    params
        .get("offset")
        .map(|value| value.parse::<usize>())
        .transpose()
        .map_err(|_| (StatusCode::BAD_REQUEST, "offset must be an integer".into()))
        .map(Option::unwrap_or_default)
}

fn error_code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::GONE => "gone",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "limit_exceeded",
        StatusCode::NOT_IMPLEMENTED => "unsupported",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ => "internal",
    }
}

async fn run_operational_json<F>(max_ms: u64, f: F) -> Response
where
    F: FnOnce() -> Result<Value, HttpError> + Send + 'static,
{
    match run_scenario_blocking(max_ms, move || {
        let value = f()?;
        let bytes = serialize_json_checked(&value, &mut checkpoint)?;
        Ok((
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            bytes,
        )
            .into_response())
    })
    .await
    {
        Ok(response) => response,
        Err((status, message)) => (
            status,
            Json(json!({"error":{"code":error_code(status),"message":message}})),
        )
            .into_response(),
    }
}

fn owner_json(owner: &Option<ScenarioOwner>) -> Value {
    owner
        .as_ref()
        .map(|owner| json!({"tenant":owner.tenant,"user":owner.user}))
        .unwrap_or(Value::Null)
}

fn summary_json(name: &str, record: &ScenarioEntry) -> Value {
    json!({
        "name":name,
        "baseGraph":record.base_graph.as_ref().map(|graph| graph.0.as_str()),
        "deleteGraph":record.delete_graph.0,
        "forkTxid":record.fork_txid.to_string(),
        "status":status_name(record.life.status.load(Ordering::SeqCst)),
        "createdAt":record.created_at,
        "owner":owner_json(&record.owner),
        "processScoped":true
    })
}

pub async fn list_scenarios<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_operational_json(st.max_query_ms, move || {
        let limit = page_limit(&params)?;
        let cursor = params.get("cursor").map(String::as_str);
        let data = dataset(&st, &ds)?;
        let mut entries = st
            .scenarios
            .read()
            .map_err(|_| internal("scenario registry lock poisoned"))?
            .iter()
            .filter(|((dataset_name, name), record)| {
                dataset_name == &ds
                    && record.incarnation == Arc::as_ptr(&data) as usize
                    && record.life.status.load(Ordering::SeqCst) != DELETED
                    && cursor.is_none_or(|cursor| name.as_str() > cursor)
            })
            .map(|((_, name), record)| (name.clone(), record.clone()))
            .collect::<Vec<_>>();
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        checkpoint()?;
        let has_more = entries.len() > limit;
        entries.truncate(limit);
        let next_cursor = has_more
            .then(|| entries.last().map(|entry| entry.0.clone()))
            .flatten();
        let items = entries
            .iter()
            .map(|(name, record)| summary_json(name, record))
            .collect::<Vec<_>>();
        Ok(json!({"items":items,"nextCursor":next_cursor}))
    })
    .await
}

pub async fn scenario_detail<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_operational_json(st.max_query_ms, move || {
        let name = name_param(&params)?;
        let data = dataset(&st, &ds)?;
        let record = entry(&st.scenarios, &ds, &name)?;
        let _permit = operation(&record)?;
        validate_entry(&st, &ds, &data, &record)?;
        let view = operational_view(data.as_ref(), &record, &name)?;
        validate_entry(&st, &ds, &data, &record)?;
        let status = record.life.status.load(Ordering::SeqCst);
        let mut value = summary_json(&name, &record);
        let object = value
            .as_object_mut()
            .expect("scenario summary is an object");
        object.insert("addCount".into(), json!(view.adds.len()));
        object.insert("deleteCount".into(), json!(view.deletes.len()));
        object.insert("version".into(), json!(view.version.to_string()));
        object.insert(
            "previewDigest".into(),
            json!(scenario_digest(&name, &record, &view, status)?),
        );
        Ok(value)
    })
    .await
}

pub async fn scenario_preview<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_operational_json(st.max_query_ms, move || {
        let name = name_param(&params)?;
        let limit = page_limit(&params)?;
        let offset = page_offset(&params)?;
        let data = dataset(&st, &ds)?;
        let record = entry(&st.scenarios, &ds, &name)?;
        let _permit = operation(&record)?;
        validate_entry(&st, &ds, &data, &record)?;
        let view = operational_view(data.as_ref(), &record, &name)?;
        validate_entry(&st, &ds, &data, &record)?;
        let status = record.life.status.load(Ordering::SeqCst);
        let preview_digest = scenario_digest(&name, &record, &view, status)?;
        let conflicts = match plan_merge(&view.fork, &view.current, &view.effective)? {
            Ok(_) => Vec::new(),
            Err(body) => body
                .get("conflicts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        };
        let branch_diff = scenario_diff_checked(&view.fork, &view.effective, &mut checkpoint)?;
        let total_adds = branch_diff.adds.len();
        let total_deletes = branch_diff.dels.len();
        let adds = sorted_triple_page(&branch_diff.adds,offset,limit)?;
        let deletes = sorted_triple_page(&branch_diff.dels,offset,limit)?;
        let total_conflicts = conflicts.len();
        let conflicts = page_values(conflicts, offset, limit);
        let consumed = offset.saturating_add(limit);
        let next_offset =
            (total_adds > consumed || total_deletes > consumed || total_conflicts > consumed)
                .then_some(consumed);
        Ok(json!({
            "name":name,
            "baseGraph":record.base_graph.as_ref().map(|graph| graph.0.as_str()),
            "forkTxid":record.fork_txid.to_string(),
            "version":view.version.to_string(),
            "previewDigest":preview_digest,
            "adds":adds,
            "deletes":deletes,
            "conflicts":conflicts,
            "totalAdds":total_adds,
            "totalDeletes":total_deletes,
            "totalConflicts":total_conflicts,
            "nextOffset":next_offset,
            "mergeable":status == ACTIVE && total_conflicts == 0 && !record.base_graph.as_ref().is_some_and(|g| is_legacy_managed_sd_graph(&g.0)),
            "mergeBlockedReason":record.base_graph.as_ref().filter(|g| is_legacy_managed_sd_graph(&g.0)).map(|_| "ManagedModelGraph")
        }))
    })
    .await
}

fn page_values(mut values: Vec<Value>, offset: usize, limit: usize) -> Vec<Value> {
    if offset >= values.len() {
        return Vec::new();
    }
    let end = values.len().min(offset.saturating_add(limit));
    values.drain(offset..end).collect()
}

fn sorted_triple_page(
    quads: &[Quad],
    offset: usize,
    limit: usize,
) -> Result<Vec<Value>, HttpError> {
    let mut heap = std::collections::BinaryHeap::new();
    let mut total_bytes = 0usize;
    for (index, quad) in quads.iter().enumerate() {
        if index % 1024 == 0 {
            checkpoint()?;
        }
        let bytes = serialize_json_checked(&triple_json(quad)?, &mut checkpoint)?;
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_INPUT_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario diff encoding exceeds 8 MiB".into(),
            ));
        }
        heap.push(std::cmp::Reverse(bytes));
    }
    let mut output = Vec::new();
    for index in 0..offset.saturating_add(limit).min(heap.len()) {
        if index % 1024 == 0 {
            checkpoint()?;
        }
        let Some(std::cmp::Reverse(bytes)) = heap.pop() else {
            break;
        };
        if index >= offset {
            output.push(serde_json::from_slice(&bytes).map_err(internal)?);
        }
    }
    checkpoint()?;
    Ok(output)
}

fn scenario_digest(
    name: &str,
    record: &ScenarioEntry,
    view: &OperationalView,
    status: u8,
) -> Result<String, HttpError> {
    let mut digest = Sha256::new();
    digest.update(b"rena-scenario-preview-v1\0");
    for field in [
        name,
        record
            .base_graph
            .as_ref()
            .map_or("", |graph| graph.0.as_str()),
        record.delete_graph.0.as_str(),
        status_name(status),
    ] {
        digest.update((field.len() as u64).to_be_bytes());
        digest.update(field.as_bytes());
    }
    digest.update(record.registration);
    digest.update(record.fork_txid.to_be_bytes());
    digest.update(view.version.to_be_bytes());
    digest_quads(&mut digest, b"fork", &view.fork)?;
    digest_quads(&mut digest, b"current", &view.current)?;
    digest_quads(&mut digest, b"adds", &view.adds)?;
    digest_quads(&mut digest, b"deletes", &view.deletes)?;
    Ok(digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn digest_quads(digest: &mut Sha256, label: &[u8], quads: &[Quad]) -> Result<(), HttpError> {
    use rena_rdf::serializer::canonical::write_quads_canonical;
    let mut rows = std::collections::BinaryHeap::new();
    let mut total_bytes = 0usize;
    for (index, quad) in quads.iter().enumerate() {
        if index % 1024 == 0 {
            checkpoint()?;
        }
        let mut check = checkpoint;
        let mut writer = CheckedWriter {
            bytes: Vec::new(),
            calls: 0,
            check: &mut check,
            stopped: None,
        };
        let result = write_quads_canonical(std::iter::once(quad), &mut writer);
        if let Some(error) = writer.stopped {
            return Err(error);
        }
        result.map_err(internal)?;
        total_bytes = total_bytes.saturating_add(writer.bytes.len());
        if total_bytes > MAX_INPUT_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario digest encoding exceeds 8 MiB".into(),
            ));
        }
        rows.push(std::cmp::Reverse(writer.bytes));
    }
    digest.update((label.len() as u64).to_be_bytes());
    digest.update(label);
    digest.update((rows.len() as u64).to_be_bytes());
    let mut count = 0;
    while let Some(std::cmp::Reverse(row)) = rows.pop() {
        if count % 1024 == 0 {
            checkpoint()?;
        }
        count += 1;
        digest.update((row.len() as u64).to_be_bytes());
        digest.update(row);
    }
    checkpoint()
}

fn triple_json(quad: &Quad) -> Result<Value, HttpError> {
    Ok(json!({
        "s":term_binding(&quad.s)?,
        "p":term_binding(&Term::NamedNode(quad.p.clone()))?,
        "o":term_binding(&quad.o)?
    }))
}

fn term_binding(term: &Term) -> Result<Value, HttpError> {
    match term {
        Term::NamedNode(node) => Ok(json!({"type":"uri","value":node.0})),
        Term::BlankNode(node) => Ok(json!({
            "type":"bnode",
            "value":node.strip_prefix("_:").unwrap_or(node)
        })),
        Term::Literal(literal) => {
            let mut value = json!({"type":"literal","value":literal.lexical});
            let object = value.as_object_mut().expect("literal binding is an object");
            if let Some(datatype) = &literal.datatype {
                object.insert("datatype".into(), json!(datatype.0));
            }
            if let Some(lang) = &literal.lang {
                object.insert("xml:lang".into(), json!(lang));
            }
            if let Some(direction) = literal.dir {
                object.insert("its:dir".into(), json!(direction.as_str()));
            }
            Ok(value)
        }
        Term::Triple(triple) => Ok(json!({
            "type":"triple",
            "value":{
                "subject":term_binding(triple.s())?,
                "predicate":term_binding(&Term::NamedNode(triple.p.clone()))?,
                "object":term_binding(triple.o())?
            }
        })),
    }
}

struct CheckedWriter<'a, F> {
    bytes: Vec<u8>,
    calls: usize,
    check: &'a mut F,
    stopped: Option<HttpError>,
}
impl<F: FnMut() -> Result<(), HttpError>> std::io::Write for CheckedWriter<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.calls & (SERIALIZE_CHECK_INTERVAL - 1) == 0 {
            if let Err(error) = (self.check)() {
                self.stopped = Some(error);
                return Err(std::io::Error::other("scenario serialization cancelled"));
            }
        }
        if self.bytes.len().saturating_add(bytes.len()) > response_byte_limit() {
            self.stopped = Some((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario response exceeds its byte limit".into(),
            ));
            return Err(std::io::Error::other("scenario response byte limit"));
        }
        self.calls += 1;
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Fallible writer checks inside the real RDF serializer, including long
/// literal escaping; cancellation cannot be mistaken for iterator exhaustion.
fn serialize_turtle_checked(
    quads: &[Quad],
    check: &mut impl FnMut() -> Result<(), HttpError>,
) -> Result<Vec<u8>, HttpError> {
    use rena_rdf::serializer::{turtle_star::TurtleStarSerializer, RdfSerializer};
    check()?;
    let mut writer = CheckedWriter {
        bytes: Vec::new(),
        calls: 0,
        check,
        stopped: None,
    };
    let result = TurtleStarSerializer.serialize(
        &mut quads.iter().map(|q| {
            let mut q = q.clone();
            q.g = None;
            q
        }),
        &mut writer,
    );
    if let Some(error) = writer.stopped {
        return Err(error);
    }
    result.map_err(internal)?;
    (writer.check)()?;
    Ok(writer.bytes)
}

fn conflict_body(conflicts: Vec<Value>) -> Value {
    Value::Object(serde_json::Map::from_iter([
        (
            "error".into(),
            Value::String("scenario merge conflict".into()),
        ),
        ("conflicts".into(), Value::Array(conflicts)),
    ]))
}

fn plan_merge(
    fork: &[Quad],
    now: &[Quad],
    effective: &[Quad],
) -> Result<Result<MergePlan, Value>, HttpError> {
    let base_diff = scenario_diff_checked(fork, now, &mut checkpoint)?;
    let branch_diff = scenario_diff_checked(fork, effective, &mut checkpoint)?;
    let mut keys = HashSet::new();
    for (i, q) in base_diff.adds.iter().chain(&base_diff.dels).enumerate() {
        if i % 1024 == 0 {
            checkpoint()?;
        }
        keys.insert((&q.s, &q.p));
    }
    let mut conflicts = Vec::new();
    for (i, q) in branch_diff.adds.iter().chain(&branch_diff.dels).enumerate() {
        if i % 1024 == 0 {
            checkpoint()?;
        }
        if keys.contains(&(&q.s, &q.p)) {
            conflicts.push(json!({
                "triple":triple_json(q)?,
                "reason":"both branches changed subject/predicate"
            }));
        }
    }
    if !conflicts.is_empty() {
        return Ok(Err(conflict_body(conflicts)));
    }
    match three_way_merge_checked(fork, now, effective, &mut checkpoint)? {
        Ok(plan) => Ok(Ok(plan)),
        Err(raw) => {
            for (i, conflict) in raw.into_iter().enumerate() {
                if i % 1024 == 0 {
                    checkpoint()?;
                }
                conflicts.push(json!({"triple":triple_json(&conflict.quad)?}));
            }
            Ok(Err(conflict_body(conflicts)))
        }
    }
}

fn serialize_json_checked(
    value: &Value,
    check: &mut impl FnMut() -> Result<(), HttpError>,
) -> Result<Vec<u8>, HttpError> {
    check()?;
    let mut writer = CheckedWriter {
        bytes: Vec::new(),
        calls: 0,
        check,
        stopped: None,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if let Some(error) = writer.stopped {
        return Err(error);
    }
    result.map_err(internal)?;
    (writer.check)()?;
    Ok(writer.bytes)
}
fn begin_write<D: Dataset>(data: &D) -> Result<Box<D::Tx>, HttpError> {
    for attempt in 0..=WRITE_ATTEMPTS {
        checkpoint()?;
        match data.begin_write() {
            Ok(tx) => return Ok(tx),
            Err(StorageError::WriteConflict) if attempt < WRITE_ATTEMPTS => {
                std::thread::sleep(BACKOFF)
            }
            Err(StorageError::WriteConflict) => {
                return Err((StatusCode::CONFLICT, "write contention; retry".into()))
            }
            Err(error) => return Err(internal(error)),
        }
    }
    unreachable!("bounded loop always returns on final attempt")
}

fn reasoning_permit(lock: &Mutex<()>) -> Result<MutexGuard<'_, ()>, HttpError> {
    for _ in 0..WRITE_ATTEMPTS {
        checkpoint()?;
        match lock.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(_)) => return Err(internal("reasoner write lock poisoned")),
            Err(TryLockError::WouldBlock) => std::thread::sleep(BACKOFF),
        }
    }
    Err((
        StatusCode::CONFLICT,
        "reasoner write contention; retry".into(),
    ))
}

#[derive(Default)]
struct GraphPatch {
    insert: Vec<Quad>,
    remove: Vec<Quad>,
}

struct ScenarioPatch {
    name: String,
    expected_version: u64,
    preview_digest: String,
    adds: GraphPatch,
    deletes: GraphPatch,
}

fn parse_version(value: &Value, field: &str) -> Result<u64, HttpError> {
    match value {
        Value::String(value) => value.parse::<u64>().map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                format!("{field} must be a decimal u64 string or integer"),
            )
        }),
        Value::Number(value) => value.as_u64().ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                format!("{field} must be a decimal u64 string or integer"),
            )
        }),
        _ => Err((
            StatusCode::BAD_REQUEST,
            format!("{field} must be a decimal u64 string or integer"),
        )),
    }
}

fn parse_preview_digest(value: &Value) -> Result<String, HttpError> {
    let digest = value.as_str().ok_or((
        StatusCode::BAD_REQUEST,
        "previewDigest must be a SHA-256 string".into(),
    ))?;
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err((
            StatusCode::BAD_REQUEST,
            "previewDigest must be a 64-character SHA-256 string".into(),
        ));
    }
    Ok(digest.to_ascii_lowercase())
}

fn parse_patch(body: &Value) -> Result<ScenarioPatch, HttpError> {
    let object = body.as_object().ok_or((
        StatusCode::BAD_REQUEST,
        "scenario patch body must be an object".into(),
    ))?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or((StatusCode::BAD_REQUEST, "missing name".into()))?
        .to_string();
    iri(&name)?;
    let expected_version = object
        .get("expectedVersion")
        .ok_or((StatusCode::BAD_REQUEST, "missing expectedVersion".into()))
        .and_then(|value| parse_version(value, "expectedVersion"))?;
    let preview_digest = object
        .get("previewDigest")
        .ok_or((StatusCode::BAD_REQUEST, "missing previewDigest".into()))
        .and_then(parse_preview_digest)?;
    let adds = parse_graph_patch(
        object
            .get("adds")
            .ok_or((StatusCode::BAD_REQUEST, "missing adds".into()))?,
        &NamedNode::new(&name),
        "adds",
    )?;
    // The registered deletion graph is resolved only after lookup. Parse with
    // a placeholder and replace it before applying; request triples never
    // carry graph identity.
    let deletes = parse_graph_patch(
        object
            .get("deletes")
            .ok_or((StatusCode::BAD_REQUEST, "missing deletes".into()))?,
        &NamedNode::new("urn:rena:scenario:pending-delete-graph"),
        "deletes",
    )?;
    let operation_count = adds
        .insert
        .len()
        .saturating_add(adds.remove.len())
        .saturating_add(deletes.insert.len())
        .saturating_add(deletes.remove.len());
    if operation_count > MAX_INPUT_QUADS {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "scenario patch exceeds 1000000 operations".into(),
        ));
    }
    Ok(ScenarioPatch {
        name,
        expected_version,
        preview_digest,
        adds,
        deletes,
    })
}

fn parse_graph_patch(
    value: &Value,
    graph: &NamedNode,
    field: &str,
) -> Result<GraphPatch, HttpError> {
    let object = value.as_object().ok_or((
        StatusCode::BAD_REQUEST,
        format!("{field} must be an object"),
    ))?;
    if object.len() != 2 || !object.contains_key("insert") || !object.contains_key("remove") {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("{field} must contain exactly insert and remove"),
        ));
    }
    let parse = |name: &str| -> Result<Vec<Quad>, HttpError> {
        object[name]
            .as_array()
            .ok_or((
                StatusCode::BAD_REQUEST,
                format!("{field}.{name} must be an array"),
            ))?
            .iter()
            .map(|value| parse_triple(value, graph))
            .collect()
    };
    let insert = parse("insert")?;
    let remove = parse("remove")?;
    let inserted = insert.iter().cloned().collect::<HashSet<_>>();
    if remove.iter().any(|quad| inserted.contains(quad)) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("{field} cannot insert and remove the same triple"),
        ));
    }
    Ok(GraphPatch { insert, remove })
}

fn parse_triple(value: &Value, graph: &NamedNode) -> Result<Quad, HttpError> {
    let object = value.as_object().ok_or((
        StatusCode::BAD_REQUEST,
        "patch triple must be an object".into(),
    ))?;
    if object.len() != 3
        || !object.contains_key("s")
        || !object.contains_key("p")
        || !object.contains_key("o")
    {
        return Err((
            StatusCode::BAD_REQUEST,
            "patch triple must contain exactly s, p and o".into(),
        ));
    }
    let subject = parse_term(&object["s"], 0)?;
    if !matches!(subject, Term::NamedNode(_) | Term::BlankNode(_)) {
        return Err((
            StatusCode::BAD_REQUEST,
            "triple subject must be an IRI or blank node".into(),
        ));
    }
    let predicate = parse_term(&object["p"], 0)?;
    let Term::NamedNode(predicate) = predicate else {
        return Err((
            StatusCode::BAD_REQUEST,
            "triple predicate must be an IRI".into(),
        ));
    };
    Ok(Quad {
        g: Some(graph.clone()),
        s: subject,
        p: predicate,
        o: parse_term(&object["o"], 0)?,
    })
}

fn parse_term(value: &Value, depth: usize) -> Result<Term, HttpError> {
    if depth >= MAX_TERM_DEPTH {
        return Err((
            StatusCode::BAD_REQUEST,
            "RDF triple term nesting exceeds 128".into(),
        ));
    }
    let object = value.as_object().ok_or((
        StatusCode::BAD_REQUEST,
        "RDF binding term must be an object".into(),
    ))?;
    let kind = object.get("type").and_then(Value::as_str).ok_or((
        StatusCode::BAD_REQUEST,
        "RDF binding term type missing".into(),
    ))?;
    match kind {
        "uri" => {
            let value = binding_string(object, "value")?;
            Ok(Term::NamedNode(iri(value)?))
        }
        "bnode" => {
            let value = binding_string(object, "value")?;
            if value.is_empty()
                || value.len() > 1024
                || value
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "blank node label is invalid".into(),
                ));
            }
            let term = Term::BlankNode(if value.starts_with("_:") {
                value.to_string()
            } else {
                format!("_:{value}")
            });
            validate_rdf_atom(&term)?;
            Ok(term)
        }
        "literal" | "typed-literal" => {
            let lexical = binding_string(object, "value")?;
            let datatype = object
                .get("datatype")
                .map(|value| {
                    value
                        .as_str()
                        .ok_or((
                            StatusCode::BAD_REQUEST,
                            "literal datatype must be an IRI".into(),
                        ))
                        .and_then(iri)
                })
                .transpose()?;
            let lang = object
                .get("xml:lang")
                .map(|value| {
                    value.as_str().map(str::to_string).ok_or((
                        StatusCode::BAD_REQUEST,
                        "literal xml:lang must be a string".into(),
                    ))
                })
                .transpose()?;
            let dir = object
                .get("its:dir")
                .map(|value| match value.as_str() {
                    Some("ltr") => Ok(BaseDir::Ltr),
                    Some("rtl") => Ok(BaseDir::Rtl),
                    _ => Err((
                        StatusCode::BAD_REQUEST,
                        "literal its:dir must be ltr or rtl".into(),
                    )),
                })
                .transpose()?;
            if datatype.is_some() && (lang.is_some() || dir.is_some()) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "literal cannot combine datatype with language or direction".into(),
                ));
            }
            if dir.is_some() && lang.is_none() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "directional literal requires xml:lang".into(),
                ));
            }
            let mut literal = Literal {
                lexical: lexical.to_string(),
                datatype,
                lang,
                dir,
            };
            literal.canonicalize();
            let term = Term::Literal(literal);
            validate_rdf_atom(&term)?;
            Ok(term)
        }
        "triple" => {
            let triple = object.get("value").and_then(Value::as_object).ok_or((
                StatusCode::BAD_REQUEST,
                "triple binding value must be an object".into(),
            ))?;
            if triple.len() != 3
                || !triple.contains_key("subject")
                || !triple.contains_key("predicate")
                || !triple.contains_key("object")
            {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "triple binding value must contain subject, predicate and object".into(),
                ));
            }
            let subject = parse_term(&triple["subject"], depth + 1)?;
            if !matches!(subject, Term::NamedNode(_) | Term::BlankNode(_)) {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "quoted triple subject must be an IRI or blank node".into(),
                ));
            }
            let predicate = parse_term(&triple["predicate"], depth + 1)?;
            let Term::NamedNode(predicate) = predicate else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "quoted triple predicate must be an IRI".into(),
                ));
            };
            let object = parse_term(&triple["object"], depth + 1)?;
            Ok(Term::Triple(
                TripleTerm::new(subject, predicate, object).into(),
            ))
        }
        _ => Err((
            StatusCode::BAD_REQUEST,
            "unsupported RDF binding term type".into(),
        )),
    }
}

fn validate_rdf_atom(term: &Term) -> Result<(), HttpError> {
    use rena_rdf::parser::{ntriples_star::NTriplesStarParser, RdfParser};
    let quad = Quad::triple(
        Term::NamedNode(NamedNode::new("urn:rena:term-check:s")),
        NamedNode::new("urn:rena:term-check:p"),
        term.clone(),
    );
    let mut bytes = Vec::new();
    rena_rdf::serializer::canonical::write_quads_canonical(std::iter::once(&quad), &mut bytes)
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid RDF term: {e}")))?;
    let parsed = NTriplesStarParser
        .parse(&bytes)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid RDF term: {e}")))?;
    if parsed.len() != 1 {
        return Err((StatusCode::BAD_REQUEST, "invalid RDF term framing".into()));
    }
    let preserves = match (term, &parsed[0].o) {
        (Term::BlankNode(original), Term::BlankNode(decoded)) => decoded
            .strip_prefix("_:b")
            .and_then(|s| s.split_once('-'))
            .is_some_and(|(session, label)| {
                !session.is_empty()
                    && session.bytes().all(|b| b.is_ascii_digit())
                    && label == original.strip_prefix("_:").unwrap_or(original)
            }),
        (Term::Literal(original), Term::Literal(decoded)) => {
            original.lexical == decoded.lexical
                && original.datatype == decoded.datatype
                && original.dir == decoded.dir
                && original.lang.as_ref().map(|s| s.to_ascii_lowercase())
                    == decoded.lang.as_ref().map(|s| s.to_ascii_lowercase())
        }
        _ => false,
    };
    if !preserves {
        return Err((
            StatusCode::BAD_REQUEST,
            "RDF term changes meaning during standard parsing".into(),
        ));
    }
    Ok(())
}
fn reject_managed_patch_graphs(add: &str, delete: &NamedNode) -> Result<(), HttpError> {
    if is_legacy_managed_sd_graph(add) || is_legacy_managed_sd_graph(&delete.0) {
        return Err((
            StatusCode::BAD_REQUEST,
            "scenario addition/deletion graphs cannot use managed SD model graphs".into(),
        ));
    }
    Ok(())
}

fn binding_string<'a>(
    object: &'a serde_json::Map<String, Value>,
    field: &str,
) -> Result<&'a str, HttpError> {
    object.get(field).and_then(Value::as_str).ok_or((
        StatusCode::BAD_REQUEST,
        format!("RDF binding term {field} missing"),
    ))
}

pub async fn scenario_patch<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Json(body): Json<Value>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_operational_json(st.max_query_ms, move || {
        let mut patch = parse_patch(&body)?;
        apply_patch(&st, &ds, &mut patch)
    })
    .await
}

fn apply_patch<D>(st: &AppState<D>, ds: &str, patch: &mut ScenarioPatch) -> Result<Value, HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let lifecycle = st.dataset_lifecycle_gate(ds).map_err(internal)?;
    let _lifecycle = lifecycle_permit(&lifecycle)?;
    let data = dataset(st, ds)?;
    let record = entry(&st.scenarios, ds, &patch.name)?;
    reject_managed_patch_graphs(&patch.name, &record.delete_graph)?;
    for quad in patch
        .deletes
        .insert
        .iter_mut()
        .chain(patch.deletes.remove.iter_mut())
    {
        quad.g = Some(record.delete_graph.clone());
    }
    let _permit = operation(&record)?;
    validate_entry(st, ds, &data, &record)?;
    if record.life.status.load(Ordering::SeqCst) != ACTIVE {
        return Err((
            StatusCode::CONFLICT,
            "merged scenario cannot be patched".into(),
        ));
    }
    let reasoning_lock = if st.reasoner.is_some() {
        Some(st.reasoner_write_lock(ds).map_err(internal)?)
    } else {
        None
    };
    let _reasoning = reasoning_lock
        .as_ref()
        .map(|lock| reasoning_permit(lock))
        .transpose()?;
    let view = operational_view(data.as_ref(), &record, &patch.name)?;
    let digest = scenario_digest(&patch.name, &record, &view, ACTIVE)?;
    if view.version != patch.expected_version || digest != patch.preview_digest {
        return Err((
            StatusCode::CONFLICT,
            "scenario preview is stale; fetch a fresh preview".into(),
        ));
    }

    let mut final_adds = view
        .adds
        .iter()
        .cloned()
        .map(|mut quad| {
            quad.g = Some(NamedNode::new(patch.name.clone()));
            quad
        })
        .collect::<HashSet<_>>();
    let mut final_deletes = view
        .deletes
        .iter()
        .cloned()
        .map(|mut quad| {
            quad.g = Some(record.delete_graph.clone());
            quad
        })
        .collect::<HashSet<_>>();
    let mut removed = Vec::new();
    let mut inserted = Vec::new();
    apply_graph_patch(&mut final_adds, &patch.adds, &mut removed, &mut inserted);
    apply_graph_patch(
        &mut final_deletes,
        &patch.deletes,
        &mut removed,
        &mut inserted,
    );
    let final_budget = view
        .fork
        .len()
        .saturating_add(view.current.len())
        .saturating_add(final_adds.len())
        .saturating_add(final_deletes.len());
    if final_budget > MAX_INPUT_QUADS {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "scenario snapshot exceeds 1000000 quads".into(),
        ));
    }
    // Check the future graph and digest budgets before opening the write transaction.
    for values in [&final_adds, &final_deletes] {
        let bytes = values
            .iter()
            .fold(0usize, |sum, q| sum.saturating_add(quad_size(q)));
        if bytes > MAX_INPUT_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                "scenario patch would exceed 8 MiB graph budget".into(),
            ));
        }
        let normalized = values
            .iter()
            .cloned()
            .map(|mut q| {
                q.g = record.base_graph.clone();
                q
            })
            .collect::<Vec<_>>();
        digest_quads(&mut Sha256::new(), b"budget", &normalized)?;
    }

    let mut tx = begin_write(data.as_ref())?;
    if data.committed_version() != Some(view.version) {
        return Err((
            StatusCode::CONFLICT,
            "scenario preview is stale; fetch a fresh preview".into(),
        ));
    }
    validate_entry(st, ds, &data, &record)?;

    if removed.is_empty() && inserted.is_empty() {
        drop(tx);
        return Ok(json!({
            "name":patch.name,
            "patched":true,
            "appliedInserts":0,
            "appliedRemoves":0,
            "version":view.version.to_string(),
            "previewDigest":digest,
            "addCount":view.adds.len(),
            "deleteCount":view.deletes.len()
        }));
    }
    for (index, quad) in removed.iter().enumerate() {
        if index % 1024 == 0 {
            checkpoint()?;
        }
        tx.remove(quad).map_err(internal)?;
    }
    for (index, quad) in inserted.iter().enumerate() {
        if index % 1024 == 0 {
            checkpoint()?;
        }
        tx.insert(quad).map_err(internal)?;
    }
    let prepared = crate::reasoning_http::prepare_reasoning_write(
        st,
        ds,
        data.as_ref(),
        tx.as_mut(),
        &removed,
        &inserted,
    )
    .map_err(internal)?;
    checkpoint()?;
    tx.commit().map_err(internal)?;
    #[cfg(test)]
    EXECUTION.with(|slot| {
        if let Some(guard) = slot.borrow_mut().as_mut() {
            if guard.expire_after_commit {
                guard.deadline = Instant::now();
            }
        }
    });
    st.touch_data_version();
    crate::reasoning_http::commit_reasoning_state(st, ds, data.as_ref(), prepared).map_err(
        |e| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                format!("patch committed, but reasoning metadata needs recovery: {e}"),
            )
        },
    )?;
    let refreshed = operational_view(data.as_ref(), &record, &patch.name).and_then(|fresh| {
        let digest = scenario_digest(&patch.name, &record, &fresh, ACTIVE)?;
        Ok((fresh, digest))
    });
    committed_acknowledgement();
    let (fresh, fresh_digest) = match refreshed {
        Ok(value) => value,
        Err((_, reason)) => {
            let reason = reason.chars().take(512).collect::<String>();
            return Ok(
                json!({"name":patch.name,"patched":true,"appliedInserts":inserted.len(),"appliedRemoves":removed.len(),"previewRefreshRequired":true,"version":null,"previewDigest":null,"diagnostic":reason}),
            );
        }
    };
    Ok(json!({
        "name":patch.name,
        "patched":true,
        "appliedInserts":inserted.len(),
        "appliedRemoves":removed.len(),
        "version":fresh.version.to_string(),
        "previewDigest":fresh_digest,
        "addCount":fresh.adds.len(),
        "deleteCount":fresh.deletes.len()
    }))
}

fn apply_graph_patch(
    final_quads: &mut HashSet<Quad>,
    patch: &GraphPatch,
    removed: &mut Vec<Quad>,
    inserted: &mut Vec<Quad>,
) {
    for quad in &patch.remove {
        if final_quads.remove(quad) {
            removed.push(quad.clone());
        }
    }
    for quad in &patch.insert {
        if final_quads.insert(quad.clone()) {
            inserted.push(quad.clone());
        }
    }
}

pub async fn scenario_merge<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    Json(body): Json<Value>,
) -> Response
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    run_json_blocking(st.max_query_ms, move || {
        let name = body
            .get("name")
            .and_then(Value::as_str)
            .ok_or((StatusCode::BAD_REQUEST, "missing name".into()))?;
        iri(name)?;
        let conditions = MergeConditions {
            expected_version: body
                .get("expectedVersion")
                .map(|value| parse_version(value, "expectedVersion"))
                .transpose()?,
            preview_digest: body
                .get("previewDigest")
                .map(parse_preview_digest)
                .transpose()?,
        };
        merge(&st, &ds, name, &conditions)
    })
    .await
}

#[derive(Default)]
struct MergeConditions {
    expected_version: Option<u64>,
    preview_digest: Option<String>,
}

impl MergeConditions {
    fn supplied(&self) -> bool {
        self.expected_version.is_some() || self.preview_digest.is_some()
    }
}

// The operation permit covers the complete state transition; reasoning lock
// precedes storage gate. Materialization stays outside storage/registry locks.
fn merge<D>(
    st: &AppState<D>,
    ds: &str,
    name: &str,
    conditions: &MergeConditions,
) -> Result<(StatusCode, Value), HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    let lifecycle = st.dataset_lifecycle_gate(ds).map_err(internal)?;
    let _lifecycle = lifecycle_permit(&lifecycle)?;
    let data = dataset(st, ds)?;
    let record = entry(&st.scenarios, ds, name)?;
    if record
        .base_graph
        .as_ref()
        .is_some_and(|g| is_legacy_managed_sd_graph(&g.0))
    {
        return Err((StatusCode::CONFLICT,"managed SD model graphs cannot be merged into; save the effective model as a new revision".into()));
    }
    let _permit = operation(&record)?;
    validate_entry(st, ds, &data, &record)?;
    if record.life.status.load(Ordering::SeqCst) == MERGED && !conditions.supplied() {
        return Ok((
            StatusCode::OK,
            json!({"scenario":name,"merged":true,"appliedAdds":0,"appliedDels":0,"version":data.committed_version()}),
        ));
    }
    let reasoning_lock = if st.reasoner.is_some() {
        Some(st.reasoner_write_lock(ds).map_err(internal)?)
    } else {
        None
    };
    let _reasoning = reasoning_lock
        .as_ref()
        .map(|lock| reasoning_permit(lock))
        .transpose()?;
    for _ in 0..MAX_REPLANS {
        checkpoint()?;
        let view = operational_view(data.as_ref(), &record, name)?;
        let status = record.life.status.load(Ordering::SeqCst);
        let version_stale = conditions
            .expected_version
            .is_some_and(|expected| expected != view.version);
        let digest_stale = if let Some(expected) = &conditions.preview_digest {
            scenario_digest(name, &record, &view, status)? != *expected
        } else {
            false
        };
        if version_stale || digest_stale {
            return Err((
                StatusCode::CONFLICT,
                "scenario preview is stale; fetch a fresh preview".into(),
            ));
        }
        if status == MERGED {
            return Ok((
                StatusCode::OK,
                json!({"scenario":name,"merged":true,"appliedAdds":0,"appliedDels":0,"version":data.committed_version()}),
            ));
        }
        let plan = plan_merge(&view.fork, &view.current, &view.effective)?;
        let mut tx = begin_write(data.as_ref())?;
        if data.committed_version() != Some(view.version) {
            drop(tx);
            if conditions.supplied() {
                return Err((
                    StatusCode::CONFLICT,
                    "scenario preview is stale; fetch a fresh preview".into(),
                ));
            }
            std::thread::sleep(BACKOFF);
            continue;
        }
        validate_entry(st, ds, &data, &record)?;
        let plan = match plan {
            Ok(plan) => plan,
            Err(conflicts) => return Ok((StatusCode::CONFLICT, conflicts)),
        };
        for (i, quad) in plan.dels.iter().enumerate() {
            if i % 1024 == 0 {
                checkpoint()?;
            }
            tx.remove(quad).map_err(internal)?;
        }
        for (i, quad) in plan.adds.iter().enumerate() {
            if i % 1024 == 0 {
                checkpoint()?;
            }
            tx.insert(quad).map_err(internal)?;
        }
        let prepared = crate::reasoning_http::prepare_reasoning_write(
            st,
            ds,
            data.as_ref(),
            tx.as_mut(),
            &plan.dels,
            &plan.adds,
        )
        .map_err(internal)?;
        checkpoint()?;
        tx.commit().map_err(internal)?;
        #[cfg(test)]
        EXECUTION.with(|slot| {
            if let Some(guard) = slot.borrow_mut().as_mut() {
                if guard.expire_after_commit {
                    guard.deadline = Instant::now();
                }
            }
        });
        // Mark before side-table publication: post-commit errors must not allow
        // a retry to apply this old fork a second time.
        let _ =
            record
                .life
                .status
                .compare_exchange(ACTIVE, MERGED, Ordering::SeqCst, Ordering::SeqCst);
        st.touch_data_version();
        crate::reasoning_http::commit_reasoning_state(st, ds, data.as_ref(), prepared).map_err(
            |error| {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    format!("merge committed, but reasoning metadata needs recovery: {error}"),
                )
            },
        )?;
        committed_acknowledgement();
        return Ok((
            StatusCode::OK,
            json!({"scenario":name,"merged":true,"appliedAdds":plan.adds.len(),"appliedDels":plan.dels.len(),"version":data.committed_version()}),
        ));
    }
    Err((
        StatusCode::CONFLICT,
        "scenario replan budget exhausted (64 attempts)".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_action::scenario::effective_scenario;
    use rena_storage::{DiskDataset, SnapshotTicket};
    use std::sync::Barrier;

    fn quad(object: &str) -> Quad {
        Quad {
            s: rena_rdf::Term::NamedNode(NamedNode::new("urn:s")),
            p: NamedNode::new("urn:p"),
            o: rena_rdf::Term::NamedNode(NamedNode::new(object)),
            g: None,
        }
    }

    #[tokio::test]
    async fn cg_completed_stage_must_not_return_success_after_deadline() {
        let result = run_scenario_blocking(60_000, || {
            // Controlled final-stage expiry, no timing or scheduler assumptions.
            EXECUTION.with(|slot| slot.borrow_mut().as_mut().unwrap().deadline = Instant::now());
            Ok(StatusCode::OK)
        })
        .await;
        assert_eq!(result.unwrap_err().0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn ch_committed_patch_ack_survives_refresh_timeout_and_stays_bounded() {
        use axum::body::to_bytes;
        let directory = tempfile::tempdir().unwrap();
        let data = DiskDataset::open(directory.path(), 1).unwrap();
        let state = AppState::new(HashMap::from([("ack".into(), data)]), Vec::new());
        create(
            &state,
            "ack",
            &HashMap::from([("name".into(), "urn:ack-branch".into())]),
        )
        .unwrap();
        let data = dataset(&state, "ack").unwrap();
        let record = entry(&state.scenarios, "ack", "urn:ack-branch").unwrap();
        let view = operational_view(data.as_ref(), &record, "urn:ack-branch").unwrap();
        let digest = scenario_digest("urn:ack-branch", &record, &view, ACTIVE).unwrap();
        let mut patch=parse_patch(&json!({
            "name":"urn:ack-branch","expectedVersion":view.version.to_string(),"previewDigest":digest,
            "adds":{"insert":[{"s":{"type":"uri","value":"urn:s"},"p":{"type":"uri","value":"urn:p"},"o":{"type":"literal","value":"committed"}}],"remove":[]},
            "deletes":{"insert":[],"remove":[]}
        })).unwrap();
        let merge_state = state.clone();
        let response = run_operational_json(60_000, move || {
            EXECUTION.with(|slot| slot.borrow_mut().as_mut().unwrap().expire_after_commit = true);
            apply_patch(&state, "ack", &mut patch)
        })
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), MAX_COMMITTED_ACK_BYTES)
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["patched"], true);
        assert_eq!(result["appliedInserts"], 1);
        assert_eq!(result["previewRefreshRequired"], true);
        assert_eq!(
            data.default_graph()
                .unwrap()
                .quads_in_graph(&NamedNode::new("urn:ack-branch"), None, None, None)
                .count(),
            1
        );
        let merged = run_json_blocking(60_000, move || {
            EXECUTION.with(|slot| slot.borrow_mut().as_mut().unwrap().expire_after_commit = true);
            merge(
                &merge_state,
                "ack",
                "urn:ack-branch",
                &MergeConditions {
                    expected_version: None,
                    preview_digest: None,
                },
            )
        })
        .await;
        assert_eq!(merged.status(), StatusCode::OK);
        let result: Value = serde_json::from_slice(
            &to_bytes(merged.into_body(), MAX_COMMITTED_ACK_BYTES)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(result["merged"], true);
        assert_eq!(
            data.default_graph()
                .unwrap()
                .quads(None, None, None)
                .filter(|quad| quad.g.is_none())
                .count(),
            1
        );
        let oversized = run_scenario_blocking(60_000, || {
            committed_acknowledgement();
            serialize_json_checked(
                &json!({"value":"x".repeat(MAX_COMMITTED_ACK_BYTES)}),
                &mut checkpoint,
            )
        })
        .await;
        assert_eq!(oversized.unwrap_err().0, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[test]
    fn cg_default_filter_checks_discarded_rows() {
        let scanned = std::cell::Cell::new(0);
        let mut q = quad("urn:named");
        q.g = Some(NamedNode::new("urn:other"));
        let mut calls = 0;
        let mut used = 0;
        let result = collect_checked(
            std::iter::repeat_n(q, 8192).inspect(|_| scanned.set(scanned.get() + 1)),
            &None,
            &mut used,
            true,
            &mut || {
                calls += 1;
                if calls == 2 {
                    Err((StatusCode::BAD_REQUEST, "controlled cancel".into()))
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result.unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(scanned.get(), 1025);
        assert_eq!(
            used, 0,
            "named quads did not consume the default input budget"
        );
    }

    #[test]
    fn cg_real_turtle_serializer_propagates_mid_output_cancellation() {
        let quads = vec![quad("urn:object"); 8192];
        let mut checks = 0;
        let result = serialize_turtle_checked(&quads, &mut || {
            checks += 1;
            if checks == 3 {
                Err((
                    StatusCode::BAD_REQUEST,
                    "controlled serialization cancel".into(),
                ))
            } else {
                Ok(())
            }
        });
        assert_eq!(result.unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(
            checks, 3,
            "actual writer stopped instead of returning partial Turtle"
        );
        assert!(serialize_turtle_checked(&quads[..1], &mut || Ok(()))
            .unwrap()
            .ends_with(b" .\n"));
    }

    #[test]
    fn cg_json_conflict_serializer_cancels_before_full_output() {
        let value = json!({"conflicts": vec!["conflict"; 8192]});
        let mut checks = 0;
        assert_eq!(
            serialize_json_checked(&value, &mut || {
                checks += 1;
                if checks == 3 {
                    Err((StatusCode::BAD_REQUEST, "controlled JSON cancel".into()))
                } else {
                    Ok(())
                }
            })
            .unwrap_err()
            .0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(checks, 3);
    }

    #[test]
    fn cg_effective_set_addition_wins_and_empty_branch_preserves_base() {
        let a = quad("urn:a");
        let b = quad("urn:b");
        assert_eq!(
            effective_scenario(std::slice::from_ref(&a), &[], &[]),
            vec![a.clone()]
        );
        assert_eq!(
            effective_scenario(
                std::slice::from_ref(&a),
                &[a.clone(), b.clone(), b.clone()],
                std::slice::from_ref(&a)
            ),
            vec![a, b]
        );
    }

    #[test]
    fn cg_budget_is_shared_across_graphs_and_exact_limit_succeeds() {
        let mut used = MAX_INPUT_QUADS - 1;
        assert_eq!(
            collect_bounded(std::iter::once(quad("urn:a")), &None, &mut used)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(used, MAX_INPUT_QUADS);
        assert!(collect_bounded(std::iter::empty(), &None, &mut used)
            .unwrap()
            .is_empty());
        assert_eq!(
            collect_bounded(std::iter::once(quad("urn:b")), &None, &mut used)
                .unwrap_err()
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    #[tokio::test]
    async fn ch_lifecycle_wait_observes_execution_deadline() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let held = gate.try_lock().unwrap();
        let gate2 = gate.clone();
        let task = tokio::spawn(run_scenario_blocking(1, move || {
            let _permit = lifecycle_permit(&gate2)?;
            Ok(())
        }));
        let result = tokio::time::timeout(Duration::from_secs(1), task).await;
        drop(held);
        assert_eq!(
            result.unwrap().unwrap().unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn ch_scenario_bytes_reject_few_large_values_before_unbounded_output() {
        let mut large = quad("urn:object");
        large.o = Term::Literal(Literal {
            lexical: "x".repeat(MAX_INPUT_BYTES),
            datatype: None,
            lang: None,
            dir: None,
        });
        assert_eq!(
            collect_bounded(std::iter::once(large), &None, &mut 0)
                .unwrap_err()
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let value = json!({"literal":"x".repeat(MAX_RESPONSE_BYTES)});
        assert_eq!(
            serialize_json_checked(&value, &mut || Ok(()))
                .unwrap_err()
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let mut item = quad("urn:object");
        item.o = Term::Literal(Literal {
            lexical: "x".repeat(MAX_INPUT_BYTES / 3),
            datatype: None,
            lang: None,
            dir: None,
        });
        assert_eq!(
            sorted_triple_page(&[item.clone(), item.clone(), item], 0, 1)
                .unwrap_err()
                .0,
            StatusCode::PAYLOAD_TOO_LARGE
        );
    }

    struct PinRaceDataset {
        inner: Arc<DiskDataset>,
        barrier: Arc<Barrier>,
    }
    impl Dataset for PinRaceDataset {
        type G = <DiskDataset as Dataset>::G;
        type Tx = <DiskDataset as Dataset>::Tx;
        fn tenant(&self) -> u32 {
            self.inner.tenant()
        }
        fn default_graph(&self) -> Result<Self::G, StorageError> {
            self.inner.default_graph()
        }
        fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
            self.inner.begin_write()
        }
        fn committed_version(&self) -> Option<u64> {
            self.inner.committed_version()
        }
        fn pin_snapshot(&self) -> Result<SnapshotTicket, StorageError> {
            let ticket = self.inner.pin_snapshot()?;
            self.barrier.wait(); // Both requests must pass precheck and allocate a pin.
            Ok(ticket)
        }
        fn read_pinned(&self, id: u64) -> Result<Self::G, StorageError> {
            self.inner.read_pinned(id)
        }
        fn release_pinned(&self, id: u64) -> Result<(), StorageError> {
            self.inner.release_pinned(id)
        }
    }

    #[test]
    fn cg_duplicate_registration_race_releases_losing_pin_and_cleanup_releases_winner() {
        let dir = tempfile::tempdir().unwrap();
        let inner = Arc::new(DiskDataset::open(dir.path(), 1).unwrap());
        let data = PinRaceDataset {
            inner: inner.clone(),
            barrier: Arc::new(Barrier::new(2)),
        };
        let st = AppState::new(HashMap::from([("cg".into(), data)]), Vec::new());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let st = st.clone();
                std::thread::spawn(move || {
                    create(
                        &st,
                        "cg",
                        &HashMap::from([("name".into(), "urn:sc".into())]),
                    )
                })
            })
            .collect();
        let mut codes: Vec<_> = handles
            .into_iter()
            .map(|h| match h.join().unwrap() {
                Ok((code, _)) | Err((code, _)) => code.as_u16(),
            })
            .collect();
        codes.sort_unstable();
        assert_eq!(codes, [201, 409]);
        assert_eq!(inner.pinned_count(), 1);
        clear_dataset_scenarios(&st.scenarios, "cg").unwrap();
        assert_eq!(inner.pinned_count(), 0);
        assert!(st.scenarios.read().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cg_cancelling_handler_stops_blocking_execution() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(run_scenario_blocking(60_000, move || {
            started_tx.send(()).unwrap();
            loop {
                if let Err(error) = checkpoint() {
                    done_tx.send(()).unwrap();
                    return Err::<(), _>(error);
                }
                std::thread::yield_now();
            }
        }));
        started_rx.await.unwrap();
        handle.abort();
        assert!(handle.await.unwrap_err().is_cancelled());
        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn cg_dataset_recreation_rejects_old_pin_even_when_coordinates_match() {
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let st = AppState::new(
            HashMap::from([("cg".into(), DiskDataset::open(old_dir.path(), 1).unwrap())]),
            Vec::new(),
        );
        create(
            &st,
            "cg",
            &HashMap::from([("name".into(), "urn:sc".into())]),
        )
        .unwrap();
        let record = entry(&st.scenarios, "cg", "urn:sc").unwrap();
        let old = dataset(&st, "cg").unwrap();
        let new = Arc::new(DiskDataset::open(new_dir.path(), 1).unwrap());
        assert_eq!(old.committed_version(), new.committed_version());
        st.datasets
            .write()
            .unwrap()
            .insert("cg".into(), new.clone());
        assert_eq!(
            scenario_overlay_quads(&st, "cg", "urn:sc").unwrap_err().0,
            StatusCode::NOT_FOUND
        );
        clear_dataset_scenarios(&st.scenarios, "cg").unwrap();
        assert_eq!(record.life.status.load(Ordering::SeqCst), DELETED);
        assert_eq!(
            old.pinned_count(),
            1,
            "in-flight reference retains only old incarnation"
        );
        drop(record);
        assert_eq!(old.pinned_count(), 0);
        assert_eq!(new.pinned_count(), 0);
    }
}
