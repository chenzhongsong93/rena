//! Bounded physical dataset transport. Never apply the query union view.
use axum::extract::{Path, RawQuery, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use rena_rdf::serializer::{
    nquads::NQuadsSerializer, nquads_star::NQuadsStarSerializer, RdfSerializer,
};
use rena_rdf::term::Term;
use rena_storage::{Dataset, Graph, StorageError};
use serde_json::json;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::bnode_sanitize::{rewrite_term_bnodes, BlankNodeSanitizer};
use crate::routes::pct_decode_query;
use crate::state::AppState;
type HttpError = (StatusCode, String);
const MAX_QUADS: u64 = 100_000;
const MAX_GRAPHS: u64 = 10_000;
const MAX_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MS: u64 = 30_000;
const PROFILE_V1: &str = "rena-physical-dataset/1";
const PROFILE_V2: &str = "rena-physical-dataset/2";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportProfile {
    PhysicalV1,
    PhysicalV2,
}

impl ExportProfile {
    fn as_str(self) -> &'static str {
        match self {
            Self::PhysicalV1 => PROFILE_V1,
            Self::PhysicalV2 => PROFILE_V2,
        }
    }
}

struct Limits {
    quads: usize,
    graphs: usize,
    bytes: usize,
    ms: u64,
    version: Option<u64>,
    profile: ExportProfile,
}
impl Limits {
    fn parse<D>(raw: Option<&str>, st: &AppState<D>) -> Result<Self, HttpError>
    where
        D: Dataset + Send + Sync + 'static,
        D::G: Send + Sync,
    {
        let mut values: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for field in raw.unwrap_or("").split('&').filter(|s| !s.is_empty()) {
            let (raw_name, raw_value) = field
                .split_once('=')
                .ok_or_else(|| bad("export parameters require a value"))?;
            let name = pct_decode_query(raw_name);
            let value = pct_decode_query(raw_value);
            if !matches!(
                name.as_str(),
                "maxQuads" | "maxGraphs" | "maxBytes" | "maxMs" | "version" | "profile"
            ) {
                return Err(bad("unknown export parameter"));
            }
            if values.insert(name, value).is_some() {
                return Err(bad("duplicate export parameter"));
            }
        }
        let get = |name: &str, cap: u64| -> Result<u64, HttpError> {
            match values.get(name) {
                None => Ok(cap),
                Some(v) => {
                    let n = v
                        .parse::<u64>()
                        .map_err(|_| bad("export budgets require positive decimal integers"))?;
                    if n == 0 || n > cap {
                        return Err(bad(
                            "export budget must be positive and cannot exceed server limit",
                        ));
                    }
                    Ok(n)
                }
            }
        };
        let cap_quads = if st.effective_max_query_records() == 0 {
            MAX_QUADS
        } else {
            MAX_QUADS.min(st.effective_max_query_records())
        };
        let cap_bytes = if st.max_query_memory_mb == 0 {
            MAX_BYTES
        } else {
            MAX_BYTES.min(st.max_query_memory_mb.saturating_mul(1024 * 1024))
        };
        let cap_ms = if st.max_query_ms == 0 {
            MAX_MS
        } else {
            MAX_MS.min(st.max_query_ms)
        };
        let version = values
            .get("version")
            .map(|v| {
                v.parse::<u64>()
                    .map_err(|_| bad("version requires a pinned ticket id"))
            })
            .transpose()?;
        let profile = match values.get("profile").map(String::as_str) {
            None | Some(PROFILE_V1) => ExportProfile::PhysicalV1,
            Some(PROFILE_V2) => ExportProfile::PhysicalV2,
            Some(other) => {
                return Err(bad(&format!(
                    "unsupported export profile '{other}' (expected {PROFILE_V1} or {PROFILE_V2})"
                )));
            }
        };
        Ok(Self {
            quads: get("maxQuads", cap_quads)? as usize,
            graphs: get("maxGraphs", MAX_GRAPHS)? as usize,
            bytes: get("maxBytes", cap_bytes)? as usize,
            ms: get("maxMs", cap_ms)?,
            version,
            profile,
        })
    }
}
fn bad(message: &str) -> HttpError {
    (StatusCode::BAD_REQUEST, message.into())
}
fn unavailable() -> HttpError {
    (
        StatusCode::NOT_IMPLEMENTED,
        "complete physical inventory is unavailable for this storage provenance/backend".into(),
    )
}
fn storage_error(e: StorageError, profile: ExportProfile) -> HttpError {
    match e {
        StorageError::Unsupported => unavailable(),
        StorageError::PinnedTicketNotFound(_) => {
            (StatusCode::GONE, "pinned snapshot ticket not found".into())
        }
        StorageError::ExportLimitExceeded(_) => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "export storage budget exceeded".into(),
        ),
        StorageError::ExportCancelled | StorageError::ExportTimeout => {
            (StatusCode::REQUEST_TIMEOUT, "export interrupted".into())
        }
        StorageError::Rdf(err) => {
            let msg = match profile {
                ExportProfile::PhysicalV1 => "term unsupported by RDF 1.1 export profile".into(),
                ExportProfile::PhysicalV2 => {
                    format!("term unsupported by RDF 1.2 export profile: {err}")
                }
            };
            (StatusCode::UNPROCESSABLE_ENTITY, msg)
        }
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "physical snapshot read failed".into(),
        ),
    }
}

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub(crate) async fn export_get<D>(
    Path(ds): Path<String>,
    State(st): State<AppState<D>>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
) -> Result<Response, HttpError>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    crate::negotiate::negotiate_json(
        headers
            .get(header::ACCEPT)
            .map(|v| v.to_str().map_err(|_| bad("invalid Accept header")))
            .transpose()?,
    )?;
    let limits = Limits::parse(raw.as_deref(), &st)?;
    let cancel = Arc::new(AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(Arc::clone(&cancel));
    crate::routes::run_blocking(move || {
        let dataset = st.dataset_arc(&ds).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "dataset registry unavailable".into()))?.ok_or_else(|| (StatusCode::NOT_FOUND, "dataset not found".into()))?;
        let profile = limits.profile;
        let view = match limits.version {
            Some(ticket) => dataset.read_pinned(ticket),
            None => dataset.default_graph(),
        }.map_err(|e| storage_error(e, profile))?;
        let deadline = Instant::now() + Duration::from_millis(limits.ms);
        let check = || -> Result<(), HttpError> {
            if cancel.load(Ordering::Relaxed) { return Err((StatusCode::REQUEST_TIMEOUT, "export cancelled".into())); }
            if Instant::now() >= deadline { return Err((StatusCode::REQUEST_TIMEOUT, "export time budget exceeded".into())); }
            Ok(())
        };
        check()?;
        if !view.inventory_complete() { return Err(unavailable()); }
        let version = view.snapshot_txid().ok_or_else(unavailable)?;
        let mut storage_check = || {
            if cancel.load(Ordering::Relaxed) { return Err(StorageError::ExportCancelled); }
            if Instant::now() >= deadline { return Err(StorageError::ExportTimeout); }
            Ok(())
        };
        let mut graphs = Vec::new();
        let mut graph_bytes = 0usize;
        view.visit_named_graphs(limits.graphs, &mut |name| {
            storage_check()?;
            graph_bytes = graph_bytes.saturating_add(name.0.len());
            if graph_bytes > limits.bytes { return Err(StorageError::ExportLimitExceeded("graph bytes")); }
            graphs.push(name.0); Ok(())
        }).map_err(|e| storage_error(e, profile))?;
        // PhysicalV1 is standard RDF 1.1 N-Quads; PhysicalV2 exports RDF 1.2 N-Quads-star.
        // Pass 1 validates blank node alias scope and streams directly when no reserved (`__`) blank
        // node exists; if a persisted reserved blank node is encountered, Pass 1 finishes collecting
        // all occupied labels for collision-free remapping and Pass 2 emits the rewritten N-Quads.
        let mut sanitizer = BlankNodeSanitizer::default();
        let mut body = BoundedWriter { bytes: Vec::new(), max: limits.bytes, deadline, cancel: &cancel, exceeded: false };
        let mut needs_remap = false;
        let mut count = view.visit_physical_quads(limits.quads, &mut |q| {
            if profile == ExportProfile::PhysicalV1
                && [&q.s, &q.o].iter().any(|t| {
                    matches!(
                        t,
                        Term::Triple(_)
                            | Term::Literal(rena_rdf::term::Literal { dir: Some(_), .. })
                    )
                })
            {
                return Err(StorageError::Rdf(rena_rdf::RdfError::Serialize(
                    "unsupported RDF 1.2 term".into(),
                )));
            }
            for term in [&q.s, &q.o] {
                if sanitizer.observe_term(term).map_err(StorageError::Rdf)? && !needs_remap {
                    needs_remap = true;
                    body.bytes.clear();
                    body.exceeded = false;
                }
            }
            if !needs_remap {
                let ser_res = match profile {
                    ExportProfile::PhysicalV1 => NQuadsSerializer.serialize(&mut std::iter::once(q), &mut body),
                    ExportProfile::PhysicalV2 => NQuadsStarSerializer.serialize(&mut std::iter::once(q), &mut body),
                };
                ser_res.map_err(|error| {
                    if body.exceeded { StorageError::ExportLimitExceeded("bytes") }
                    else if cancel.load(Ordering::Relaxed) { StorageError::ExportCancelled }
                    else if Instant::now() >= deadline { StorageError::ExportTimeout }
                    else { StorageError::Rdf(error) }
                })?;
            }
            Ok(())
        }, &mut storage_check).map_err(|e| storage_error(e, profile))?;
        if needs_remap {
            let remap = sanitizer.build_remap();
            body = BoundedWriter { bytes: Vec::new(), max: limits.bytes, deadline, cancel: &cancel, exceeded: false };
            count = view.visit_physical_quads(limits.quads, &mut |q| {
                let rewritten = rena_rdf::Quad {
                    g: q.g,
                    s: rewrite_term_bnodes(&q.s, &remap),
                    p: q.p,
                    o: rewrite_term_bnodes(&q.o, &remap),
                };
                let ser_res = match profile {
                    ExportProfile::PhysicalV1 => NQuadsSerializer.serialize(&mut std::iter::once(rewritten), &mut body),
                    ExportProfile::PhysicalV2 => NQuadsStarSerializer.serialize(&mut std::iter::once(rewritten), &mut body),
                };
                ser_res.map_err(|error| {
                    if body.exceeded { StorageError::ExportLimitExceeded("bytes") }
                    else if cancel.load(Ordering::Relaxed) { StorageError::ExportCancelled }
                    else if Instant::now() >= deadline { StorageError::ExportTimeout }
                    else { StorageError::Rdf(error) }
                })
            }, &mut storage_check).map_err(|e| storage_error(e, profile))?;
        }
        check()?;
        let nq = String::from_utf8(body.bytes).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "RDF serialization is not UTF-8".into()))?;
        // Budget includes escaped JSON and inventory metadata, not only RDF bytes.
        let mut response = json!({ "profile": profile.as_str(), "complete": true,
            "physicalDefault": true, "snapshotVersion": version, "storageFormat": view.storage_format(),
            "namedGraphs": graphs, "quadCount": count, "nquads": nq });
        if profile == ExportProfile::PhysicalV2 {
            response["rdfVersion"] = json!("1.2");
        }
        let mut encoded = BoundedWriter { bytes: Vec::new(), max: limits.bytes, deadline, cancel: &cancel, exceeded: false };
        serde_json::to_writer(&mut encoded, &response).map_err(|_| {
            if encoded.exceeded { (StatusCode::PAYLOAD_TOO_LARGE, "export byte budget exceeded".into()) }
            else { (StatusCode::REQUEST_TIMEOUT, "export envelope interrupted".into()) }
        })?;
        check()?;
        Ok(([(header::CONTENT_TYPE, "application/json")], encoded.bytes).into_response())
    }).await
}

#[cfg(test)]
fn validate_blank_scope(
    term: &Term,
    scope: &mut std::collections::HashMap<String, String>,
) -> Result<(), StorageError> {
    let mut stack = vec![term];
    while let Some(cur) = stack.pop() {
        match cur {
            Term::BlankNode(raw) => {
                let label = raw.strip_prefix("_:").unwrap_or(raw);
                if let Some(previous) = scope.get(label) {
                    if previous != raw {
                        return Err(StorageError::Rdf(rena_rdf::RdfError::Serialize(
                            "ambiguous blank node aliases".into(),
                        )));
                    }
                } else {
                    scope.insert(label.to_string(), raw.clone());
                }
            }
            Term::Triple(tt) => {
                stack.push(tt.s());
                stack.push(tt.o());
            }
            _ => {}
        }
    }
    Ok(())
}

struct BoundedWriter<'a> {
    bytes: Vec<u8>,
    max: usize,
    deadline: Instant,
    cancel: &'a AtomicBool,
    exceeded: bool,
}
impl Write for BoundedWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) || Instant::now() >= self.deadline {
            return Err(io::Error::other("export interrupted"));
        }
        if bytes.len() > self.max.saturating_sub(self.bytes.len()) {
            self.exceeded = true;
            return Err(io::Error::other("export byte budget exceeded"));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn output_writer_checks_budget_time_and_cancellation() {
        let cancel = AtomicBool::new(false);
        let mut w = BoundedWriter {
            bytes: Vec::new(),
            max: 2,
            deadline: Instant::now() + Duration::from_secs(1),
            cancel: &cancel,
            exceeded: false,
        };
        assert_eq!(w.write(b"ab").unwrap(), 2);
        assert!(w.write(b"c").is_err());
        assert_eq!(w.bytes, b"ab");
        cancel.store(true, Ordering::Relaxed);
        assert!(w.write(b"").is_err());
        cancel.store(false, Ordering::Relaxed);
        w.deadline = Instant::now();
        assert!(w.write(b"").is_err());
    }
    #[test]
    fn distinct_raw_blank_identities_cannot_merge_in_one_response() {
        let mut scope = std::collections::HashMap::new();
        validate_blank_scope(&Term::BlankNode("same".into()), &mut scope).unwrap();
        validate_blank_scope(&Term::BlankNode("same".into()), &mut scope).unwrap();
        assert!(validate_blank_scope(&Term::BlankNode("_:same".into()), &mut scope).is_err());
    }
}
