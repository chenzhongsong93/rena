//! Persistent `Proposal(Stale)` 8-state machine & `:proposals` ledger SPI contracts (`WP-P2-2b` / `#125`).

use crate::diag::{DiagnosticItem, PerspectiveSpec};
use crate::error::{SpiError, SpiResult};
use crate::mechanism::{canonicalize_json_value, validate_effect_finite, MechanismPatch};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const DEFAULT_PROPOSAL_ANCHORED_AT: &str = "1970-01-01T00:00:00Z";
pub const DEFAULT_PROPOSAL_TTL_SECONDS: u64 = 3600;
pub const MAX_PROPOSAL_TTL_SECONDS: u64 = 365 * 24 * 3600;

/// Subgraph IRI for persistent branch proposals ledger (bypasses `RecordingTx`).
pub fn branch_proposals_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:proposals")
}

pub fn proposal_subject_iri(world: &str, proposal_id: &str) -> String {
    format!("urn:rena:world:{world}:proposal:{proposal_id}")
}

/// Validates a proposal identifier (`^[a-zA-Z0-9_-]{1,64}$`) for safe IRI construction.
pub fn validate_proposal_id(id: &str) -> SpiResult<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(SpiError::PolicyError(format!(
            "invalid proposal_id '{id}': expected ^[a-zA-Z0-9_-]{{1,64}}$"
        )));
    }
    Ok(())
}

/// Complete 8-state lifecycle for persisted Living Ontology proposals (`DEC-014` / `#125`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Draft,
    Verified,
    Rehearsed,
    Approved,
    Committed,
    Stale,
    Expired,
    Rejected,
}

impl ProposalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Verified => "verified",
            Self::Rehearsed => "rehearsed",
            Self::Approved => "approved",
            Self::Committed => "committed",
            Self::Stale => "stale",
            Self::Expired => "expired",
            Self::Rejected => "rejected",
        }
    }

    pub fn from_code(raw: &str) -> SpiResult<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "draft" => Ok(Self::Draft),
            "verified" => Ok(Self::Verified),
            "rehearsed" => Ok(Self::Rehearsed),
            "approved" => Ok(Self::Approved),
            "committed" => Ok(Self::Committed),
            "stale" => Ok(Self::Stale),
            "expired" => Ok(Self::Expired),
            "rejected" => Ok(Self::Rejected),
            other => Err(SpiError::Storage(format!(
                "unknown proposal status '{other}'"
            ))),
        }
    }

    /// Returns `true` for irreversible terminal states (`Committed`, `Expired`, `Rejected`).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Committed | Self::Expired | Self::Rejected)
    }

    /// Returns `true` when lazy `base_head != current_head` stale check applies.
    pub fn is_stale_eligible(self) -> bool {
        matches!(
            self,
            Self::Draft | Self::Verified | Self::Rehearsed | Self::Approved
        )
    }
}

/// Non-approval lifecycle transitions (`ApiOp::Write` route).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalWorkAction {
    Verify,
    Rehearse,
    Reverify,
}

/// Privileged approval/rejection/commit transitions (`ApiOp::Admin` route).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalDecideAction {
    Approve,
    Reject,
    Commit,
}

/// Unified Tier-1 (`StageTurtle`) and Tier-2 (`MechanismPatch`) proposal payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProposalPayload {
    StageTurtle {
        #[serde(default)]
        perspective: PerspectiveSpec,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turtle: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        revealed_claims: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        aliases: BTreeMap<String, String>,
        #[serde(default)]
        partial_admit: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_roots: Vec<String>,
    },
    MechanismPatch {
        patch: MechanismPatch,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe_horizon: Option<f64>,
    },
}

impl ProposalPayload {
    pub fn validate(&self) -> SpiResult<()> {
        match self {
            Self::StageTurtle { perspective, .. } => perspective.validate(),
            Self::MechanismPatch {
                patch,
                probe_horizon,
            } => {
                if patch.patch_id.trim().is_empty() {
                    return Err(SpiError::PolicyError(
                        "mechanism patch 'patch_id' must be non-empty".into(),
                    ));
                }
                if let Some(h) = probe_horizon {
                    if !h.is_finite() || *h < 0.0 {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "proposal probe_horizon must be finite non-negative, got {h}"
                        )));
                    }
                }
                for rule in &patch.added_thresholds {
                    for eff in &rule.graph_effects {
                        validate_effect_finite(eff, &rule.id)?;
                    }
                }
                for act in &patch.added_actions {
                    for eff in &act.effects {
                        validate_effect_finite(eff, &act.id)?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Computes deterministic SHA-256 hex digest of canonicalized payload JSON.
    pub fn payload_digest(&self) -> SpiResult<String> {
        self.validate()?;
        let mut val = serde_json::to_value(self)
            .map_err(|e| SpiError::ParseError(format!("serialize proposal payload failed: {e}")))?;
        canonicalize_json_value(&mut val);
        let bytes = serde_json::to_vec(&val)
            .map_err(|e| SpiError::ParseError(format!("encode proposal payload failed: {e}")))?;
        Ok(sha256_hex(&bytes))
    }
}

/// Persisted proposal record stored in branch `:proposals` ledger graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub proposal_id: String,
    pub world_id: String,
    pub branch_id: String,
    pub status: ProposalStatus,
    pub base_head: String,
    pub payload: ProposalPayload,
    pub payload_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_idempotency_key: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub expires_at: String,
    pub ttl_seconds: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<DiagnosticItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rehearsal_summary: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_exec_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_head: Option<String>,
}

impl ProposalRecord {
    /// Computes read-time lazy effective status strictly preserving `Expired > Stale`.
    pub fn effective_status(
        &self,
        current_head: &str,
        anchored_at: &str,
    ) -> SpiResult<ProposalStatus> {
        if self.status.is_terminal() {
            return Ok(self.status);
        }
        let now = parse_rfc3339_utc_secs(anchored_at)?;
        let exp = parse_rfc3339_utc_secs(&self.expires_at)?;
        if now >= exp {
            return Ok(ProposalStatus::Expired);
        }
        if (self.status.is_stale_eligible() || self.status == ProposalStatus::Stale)
            && self.base_head != current_head
        {
            return Ok(ProposalStatus::Stale);
        }
        Ok(self.status)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalSubmitRequest {
    #[serde(default)]
    pub proposal_id: Option<String>,
    pub payload: ProposalPayload,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub ttl_seconds: Option<u64>,
    #[serde(default)]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub created_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalWorkRequest {
    pub action: ProposalWorkAction,
    #[serde(default)]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalDecideRequest {
    pub action: ProposalDecideAction,
    #[serde(default)]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub decided_by: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalQueryFilter {
    #[serde(default)]
    pub proposal_id: Option<String>,
    #[serde(default)]
    pub status: Option<ProposalStatus>,
    #[serde(default)]
    pub anchored_at: Option<String>,
}

/// Deterministic RFC3339 UTC timestamp parser (`YYYY-MM-DDTHH:MM:SS[(.frac)](Z|+00:00)`).
pub fn parse_rfc3339_utc_secs(raw: &str) -> SpiResult<i64> {
    let s = raw.trim();
    let core = s
        .strip_suffix('Z')
        .or_else(|| s.strip_suffix("+00:00"))
        .or_else(|| s.strip_suffix("-00:00"))
        .ok_or_else(|| {
            SpiError::ParseError(format!(
                "anchored timestamp '{raw}' must end with UTC 'Z' or '+00:00'"
            ))
        })?;
    let (date_part, time_part) = core.split_once('T').ok_or_else(|| {
        SpiError::ParseError(format!("invalid RFC3339 timestamp '{raw}': missing 'T'"))
    })?;
    let d_segs: Vec<&str> = date_part.split('-').collect();
    if d_segs.len() != 3 || d_segs[0].len() != 4 || d_segs[1].len() != 2 || d_segs[2].len() != 2 {
        return Err(SpiError::ParseError(format!(
            "invalid RFC3339 date in '{raw}'"
        )));
    }
    let y: i64 = d_segs[0]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid year in '{raw}'")))?;
    let m: u32 = d_segs[1]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid month in '{raw}'")))?;
    let d: u32 = d_segs[2]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid day in '{raw}'")))?;
    if !(1..=12).contains(&m) {
        return Err(SpiError::ParseError(format!(
            "month out of range in '{raw}'"
        )));
    }
    let max_day = days_in_month(y, m);
    if d < 1 || d > max_day {
        return Err(SpiError::ParseError(format!("day out of range in '{raw}'")));
    }
    let main_time = match time_part.split_once('.') {
        Some((hms, frac)) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return Err(SpiError::ParseError(format!(
                    "invalid fractional seconds in '{raw}'"
                )));
            }
            hms
        }
        None => time_part,
    };
    let t_segs: Vec<&str> = main_time.split(':').collect();
    if t_segs.len() != 3 || t_segs[0].len() != 2 || t_segs[1].len() != 2 || t_segs[2].len() != 2 {
        return Err(SpiError::ParseError(format!(
            "invalid RFC3339 time in '{raw}'"
        )));
    }
    let hh: i64 = t_segs[0]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid hour in '{raw}'")))?;
    let mm: i64 = t_segs[1]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid minute in '{raw}'")))?;
    let ss: i64 = t_segs[2]
        .parse()
        .map_err(|_| SpiError::ParseError(format!("invalid second in '{raw}'")))?;
    if !(0..=23).contains(&hh) || !(0..=59).contains(&mm) || !(0..=59).contains(&ss) {
        return Err(SpiError::ParseError(format!(
            "time out of range in '{raw}'"
        )));
    }
    let days = days_from_civil(y, m as i64, d as i64);
    Ok(days * 86_400 + hh * 3_600 + mm * 60 + ss)
}

pub fn format_rfc3339_utc_secs(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let rem = epoch_secs.rem_euclid(86_400);
    let hh = rem / 3_600;
    let mm = (rem % 3_600) / 60;
    let ss = rem % 60;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if y % 4 == 0 && (y % 100 != 0 || y % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// Pure-Rust FIPS-180-4 SHA-256 hex digest (avoids modifying `Cargo.toml`/`Cargo.lock`).
pub fn sha256_hex(input: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut msg = input.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (slot, word_bytes) in w.iter_mut().take(16).zip(chunk.chunks_exact(4)) {
            *slot =
                u32::from_be_bytes([word_bytes[0], word_bytes[1], word_bytes[2], word_bytes[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for (&ki, &wi) in K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(ki)
                .wrapping_add(wi);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = String::with_capacity(64);
    for word in h {
        use std::fmt::Write;
        let _ = write!(&mut out, "{word:08x}");
    }
    out
}
