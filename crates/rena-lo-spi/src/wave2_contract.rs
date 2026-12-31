use crate::error::{LoError, LoResult};
use crate::lo_contract::{AuthorityMode, JsonTerm, LoFeedEventPayload, LoRef};
use crate::rmeta_vocab::is_rmeta_iri;
use rena_rdf::term::{NamedNode, Quad, Term};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TOMBSTONE_CAP: usize = 128;

pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
pub fn lo_bad_req(
    ptr: impl Into<String>,
    code: &str,
    msg: impl Into<String>,
    exp: &str,
) -> LoError {
    LoError::BadRequest {
        pointer: ptr.into(),
        code: code.into(),
        message: msg.into(),
        expected: exp.into(),
    }
}

#[inline]
pub fn lo_conflict_err(code: &str, msg: impl Into<String>, ptr: &str) -> LoError {
    LoError::Structured {
        status: 409,
        code: code.into(),
        message: msg.into(),
        details: serde_json::json!({ "pointer": ptr }),
    }
}

/// 校验用户写集（Adds / Deletes）绝不触碰受管命名空间 `urn:rena:lo:*` / `urn:rena:sys:*` / `rmeta:`
pub fn validate_user_delta_quads(
    adds: &[Quad],
    deletes: &[Quad],
    ptr_prefix: &str,
) -> LoResult<()> {
    let is_reserved = |iri: &str| {
        is_rmeta_iri(iri) || iri.starts_with("urn:rena:lo:") || iri.starts_with("urn:rena:sys:")
    };
    for (i, q) in adds.iter().chain(deletes.iter()).enumerate() {
        if let Some(gn) = &q.g {
            if is_reserved(&gn.0) {
                return Err(lo_bad_req(
                    format!("{ptr_prefix}/delta/{i}/g"),
                    "reserved_graph_write",
                    format!("cannot mutate reserved system graph '{}'", gn.0),
                    "non-reserved graph IRI or default graph",
                ));
            }
        }
        if let Term::NamedNode(sn) = &q.s {
            if is_reserved(&sn.0) {
                return Err(lo_bad_req(
                    format!("{ptr_prefix}/delta/{i}/s"),
                    "reserved_subject_write",
                    format!("cannot write reserved subject '{}'", sn.0),
                    "user domain subject",
                ));
            }
        }
    }
    Ok(())
}

/// 纯同步单写者门：SeqCst CAS + Condvar 阻塞排队，支持取消检查
#[derive(Debug, Default)]
pub struct LoWriteGate {
    busy: AtomicBool,
    mu: Mutex<()>,
    cv: Condvar,
}

impl LoWriteGate {
    pub fn acquire_wait(
        &self,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<LoWriteGateGuard<'_>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(LoError::Cancelled);
            }
            if self
                .busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return Ok(LoWriteGateGuard { gate: self });
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return Err(LoError::WriteConflict("LO write gate timeout".into()));
            }
            let g = self
                .mu
                .lock()
                .map_err(|_| LoError::Internal("lo write gate poisoned".into()))?;
            let _ = self
                .cv
                .wait_timeout(g, (deadline - now).min(Duration::from_millis(20)));
        }
    }
}

pub struct LoWriteGateGuard<'a> {
    gate: &'a LoWriteGate,
}

impl Drop for LoWriteGateGuard<'_> {
    fn drop(&mut self) {
        self.gate.busy.store(false, Ordering::SeqCst);
        if let Ok(_g) = self.gate.mu.lock() {
            self.gate.cv.notify_all();
        }
    }
}

/// 有界过期/已删 Ref 墓碑环（区分 `409 ref_expired` 与 `404 NotFound`）
#[derive(Debug, Default)]
pub struct TombstoneRing {
    ring: VecDeque<String>,
}

impl TombstoneRing {
    pub fn record(&mut self, id: String) {
        if self.ring.iter().any(|x| x == &id) {
            return;
        }
        if self.ring.len() >= TOMBSTONE_CAP {
            self.ring.pop_front();
        }
        self.ring.push_back(id);
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ring.iter().any(|x| x == id)
    }
}

/// Wave 2 CAS 乐观并发先决条件目标
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasTarget {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub graph_generations: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_epoch: Option<u64>,
}

/// 单数据集风洞与临时引用硬配额/TTL 策略（`T-21` / A1）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoQuotaPolicy {
    pub max_active_overlays: usize,
    pub max_active_branches: usize,
    pub max_total_transient_refs: usize,
    pub default_overlay_ttl_ms: u64,
    pub max_overlay_ttl_ms: u64,
    pub default_branch_ttl_ms: u64,
    pub max_branch_ttl_ms: u64,
    pub max_delta_quads_per_request: usize,
    pub max_body_bytes: usize,
}

impl Default for LoQuotaPolicy {
    fn default() -> Self {
        Self {
            max_active_overlays: 16,
            max_active_branches: 16,
            max_total_transient_refs: 32,
            default_overlay_ttl_ms: 300_000,
            max_overlay_ttl_ms: 3_600_000,
            default_branch_ttl_ms: 86_400_000,
            max_branch_ttl_ms: 604_800_000,
            max_delta_quads_per_request: 4_096,
            max_body_bytes: 1_048_576,
        }
    }
}

impl LoQuotaPolicy {
    /// 校验配额与 TTL 上下界配置合法性，非法管理员配置返回可读原因（转译 400）
    pub fn validate(&self) -> Result<(), String> {
        if self.max_active_overlays == 0 || self.max_active_overlays > 1024 {
            return Err("max_active_overlays must be in 1..=1024".into());
        }
        if self.max_active_branches == 0 || self.max_active_branches > 1024 {
            return Err("max_active_branches must be in 1..=1024".into());
        }
        if self.max_total_transient_refs == 0 || self.max_total_transient_refs > 2048 {
            return Err("max_total_transient_refs must be in 1..=2048".into());
        }
        if self.default_overlay_ttl_ms == 0 || self.default_overlay_ttl_ms > self.max_overlay_ttl_ms
        {
            return Err("default_overlay_ttl_ms must be in 1..=max_overlay_ttl_ms".into());
        }
        if self.max_overlay_ttl_ms > 86_400_000 {
            return Err("max_overlay_ttl_ms exceeds 24h hard ceiling".into());
        }
        if self.default_branch_ttl_ms == 0 || self.default_branch_ttl_ms > self.max_branch_ttl_ms {
            return Err("default_branch_ttl_ms must be in 1..=max_branch_ttl_ms".into());
        }
        if self.max_branch_ttl_ms > 2_592_000_000 {
            return Err("max_branch_ttl_ms exceeds 30d hard ceiling".into());
        }
        if self.max_delta_quads_per_request == 0 || self.max_delta_quads_per_request > 65_536 {
            return Err("max_delta_quads_per_request must be in 1..=65536".into());
        }
        if self.max_body_bytes < 4096 || self.max_body_bytes > 16 * 1024 * 1024 {
            return Err("max_body_bytes must be in 4096..=16777216".into());
        }
        Ok(())
    }
}

/// Mode U `canonical:reconcile` 模式枚举
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconcileMode {
    #[default]
    TruncateAndRecompute,
}

/// Mode U `POST /lo/refs/canonical:reconcile` 请求 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileRequestDto {
    pub cursor_watermark: u64,
    #[serde(default)]
    pub mode: ReconcileMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// `POST /lo/refs/canonical:reconcile` 响应 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileResponseDto {
    pub dataset: String,
    pub authority_mode: AuthorityMode,
    pub mode: ReconcileMode,
    pub cursor_watermark: u64,
    pub reconciled_generation: u64,
    pub state_generation: u64,
    pub idempotent_replay: bool,
    pub truncated_open_slots: u32,
    pub truncated_open_facts: u32,
    pub reset_tension_entries: u32,
}

/// `/lo/feed` 单条输出事件 DTO（严格单调 generation）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoFeedEventDto {
    pub generation: u64,
    pub timestamp_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<u64>,
    #[serde(flatten)]
    pub payload: LoFeedEventPayload,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefKindTag {
    Canonical,
    Branch,
    Overlay,
}

/// 统一 `Ref` 描述摘要（供 `/lo/refs` 与 `:fork` 返回）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefSummaryDto {
    pub id: String,
    pub kind: RefKindTag,
    pub reference: LoRef,
    pub dataset: String,
    pub authority_mode: AuthorityMode,
    pub base_state_generation: u64,
    pub schema_epoch: u64,
    pub persistent: bool,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

/// `:fork` 输入规格
#[derive(Debug, Clone)]
pub struct ForkRequest {
    pub kind: RefKindTag,
    pub name: Option<String>,
    pub base_ref: LoRef,
    pub ttl_ms: Option<u64>,
    pub persistent: bool,
    pub initial_adds: Vec<Quad>,
    pub initial_deletes: Vec<Quad>,
}

/// JSON 形式单条四元组输入（零在线 TriG 解析税路径）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RippleQuadJson {
    pub s: JsonTerm,
    pub p: String,
    pub o: JsonTerm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub g: Option<String>,
}

impl RippleQuadJson {
    pub fn to_quad(&self, ptr: &str) -> LoResult<Quad> {
        let s = self
            .s
            .to_rdf_term()
            .map_err(|m| lo_bad_req(format!("{ptr}/s"), "invalid_rdf_term", m, "valid JsonTerm"))?;
        let p_t = self.p.trim();
        if p_t.is_empty() || !p_t.contains(':') {
            return Err(lo_bad_req(
                format!("{ptr}/p"),
                "invalid_predicate_iri",
                format!("invalid predicate IRI '{}'", self.p),
                "non-empty IRI",
            ));
        }
        let o = self
            .o
            .to_rdf_term()
            .map_err(|m| lo_bad_req(format!("{ptr}/o"), "invalid_rdf_term", m, "valid JsonTerm"))?;
        Ok(Quad {
            g: self
                .g
                .as_deref()
                .map(|i| NamedNode::new(i.trim().to_string())),
            s,
            p: NamedNode::new(p_t.to_string()),
            o,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RippleCandidateInput {
    pub id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub adds_rdf: Option<String>,
    #[serde(default)]
    pub deletes_rdf: Option<String>,
    #[serde(default)]
    pub adds: Vec<RippleQuadJson>,
    #[serde(default)]
    pub deletes: Vec<RippleQuadJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RippleMetaDto {
    pub dataset: String,
    pub base_ref: LoRef,
    pub base_state_generation: u64,
    pub schema_epoch: u64,
    pub cursor: u64,
    pub authority_mode: AuthorityMode,
    pub candidate_count: usize,
    pub cluster_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RippleClusterDto {
    pub cluster_id: String,
    pub candidate_ids: Vec<String>,
    pub fingerprint_digest: String,
    pub signal_predicates: Vec<String>,
    pub quantized_facets: BTreeMap<String, f64>,
}
