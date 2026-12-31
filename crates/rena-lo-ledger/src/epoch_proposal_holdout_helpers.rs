//! `validate_holdout` 快照视图、唯一派生值提取与真实 `certify_pointwise_fiber` 绑定辅助（WP-4 `#219`）。
//!
//! 严格红线：纯同步、零 `tokio`、零 `HashMap / HashSet`、严禁多值喷洒作弊与单世界橡皮图章。

use rena_lo_spi::{
    AuthorityMode, JsonTerm, LoError, LoRef, LoResult, LoSnapshotView, ObservationExpectation,
    PersistedPredictionReceiptDto,
};
use rena_lo_verify::{
    certify_pointwise_fiber, ChallengeNullKind, EpistemicVerdictStatus, FiberCertificationRequest,
    FrozenChallengeFamily, HostObserverSpec, ScopeCoverageCredential,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Deserialize)]
pub(crate) struct FiberCheckPayload {
    pub family: FrozenChallengeFamily,
    pub observer: HostObserverSpec,
    pub observed_record: BTreeMap<String, serde_json::Value>,
    pub coverage: ScopeCoverageCredential,
    #[serde(default)]
    pub depends_on_unverified_assumption: bool,
    #[serde(default)]
    pub candidate_submitted_world_ids: Option<BTreeSet<String>>,
}

pub(crate) struct PrefixSnapshotView<'a> {
    pub dataset_name: &'a str,
    pub resolved_ref: LoRef,
    pub incarnation: usize,
    pub dataset_gen: u64,
    pub authority_mode: AuthorityMode,
    pub epoch: u64,
    pub cursor: u64,
    pub graph_gens: BTreeMap<String, u64>,
    pub quads: &'a [Quad],
    pub open_facts: &'a [Quad],
}

impl LoSnapshotView for PrefixSnapshotView<'_> {
    fn dataset_name(&self) -> &str {
        self.dataset_name
    }
    fn resolved_ref(&self) -> &LoRef {
        &self.resolved_ref
    }
    fn dataset_incarnation(&self) -> usize {
        self.incarnation
    }
    fn dataset_generation(&self) -> u64 {
        self.dataset_gen
    }
    fn effective_state_generation(&self) -> u64 {
        self.dataset_gen
    }
    fn graph_generations(&self) -> &BTreeMap<String, u64> {
        &self.graph_gens
    }
    fn authority_mode(&self) -> AuthorityMode {
        self.authority_mode
    }
    fn active_epoch(&self) -> u64 {
        self.epoch
    }
    fn cursor(&self) -> u64 {
        self.cursor
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        v: &mut dyn FnMut(&Quad) -> bool,
    ) {
        for q in self.quads {
            if s.is_some_and(|x| &q.s != x)
                || p.is_some_and(|x| &q.p != x)
                || o.is_some_and(|x| &q.o != x)
            {
                continue;
            }
            if !v(q) {
                return;
            }
        }
        if include_open_facts {
            self.visit_open_facts(v);
        }
    }
    fn visit_open_facts(&self, v: &mut dyn FnMut(&Quad) -> bool) {
        for q in self.open_facts {
            if !v(q) {
                return;
            }
        }
    }
    fn visit_open_slots(&self, _: &mut dyn FnMut(&Quad) -> bool) {}
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, _: bool) -> bool {
        self.quads
            .iter()
            .chain(self.open_facts.iter())
            .any(|q| &q.s == s && &q.p == p && &q.o == o)
    }
}

pub(crate) fn sat_u128_to_i128(v: u128) -> i128 {
    i128::try_from(v).unwrap_or(i128::MAX)
}

pub(crate) fn collect_distinct_derived_objects(
    derived: &[Quad],
    subject: &str,
    pred: &str,
) -> BTreeSet<Term> {
    derived
        .iter()
        .filter(|q| q.p.0 == pred && matches!(&q.s, Term::NamedNode(n) if n.0 == subject))
        .map(|q| q.o.clone())
        .collect()
}

pub(crate) fn parse_single_derived_micros(term: &Term) -> Option<i128> {
    match term {
        Term::Literal(l) => l.lexical.trim().parse::<i128>().ok().or_else(|| {
            l.lexical
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|x| x.is_finite())
                .map(|x| (x * 1_000_000.0).round() as i128)
        }),
        _ => None,
    }
}

fn json_value_matches_micros(val: &serde_json::Value, expected: i128) -> bool {
    match val {
        serde_json::Value::Number(n) => {
            n.as_i64().map(i128::from) == Some(expected)
                || n.as_u64().map(i128::from) == Some(expected)
        }
        serde_json::Value::String(s) => s.trim().parse::<i128>().ok() == Some(expected),
        _ => false,
    }
}

fn json_value_matches_exact_term(val: &serde_json::Value, jt: &JsonTerm) -> bool {
    if serde_json::to_value(jt).ok().as_ref() == Some(val) {
        return true;
    }
    if let serde_json::Value::String(s) = val {
        return match jt {
            JsonTerm::Literal { lexical, .. } => s == lexical,
            JsonTerm::Iri { value } => s == value,
            JsonTerm::Bnode { id } => s == id,
            JsonTerm::Triple { .. } => false,
        };
    }
    false
}

/// 绑定负向零假设、留出回执谓词/游标覆盖与实测值的真实逐点纤维核验。
pub(crate) fn run_real_fiber_check(
    raw: Option<&serde_json::Value>,
    holdout_rcpts: &[&PersistedPredictionReceiptDto],
) -> LoResult<bool> {
    let val = raw.ok_or_else(|| LoError::Structured {
        status: 422,
        code: "holdout_fiber_uncertified".into(),
        message: "fiber_check_json is required when require_fiber_certification is true".into(),
        details: serde_json::json!({ "pointer": "/fiber_check_json" }),
    })?;
    let payload: FiberCheckPayload =
        serde_json::from_value(val.clone()).map_err(|e| LoError::Structured {
            status: 422,
            code: "holdout_fiber_uncertified".into(),
            message: format!("invalid fiber_check_json: {e}"),
            details: serde_json::json!({ "pointer": "/fiber_check_json" }),
        })?;
    let has_null_kind = payload
        .family
        .mandatory_null_kinds
        .iter()
        .any(|k| !matches!(k, ChallengeNullKind::PositiveTarget));
    let has_neg_world = payload
        .family
        .worlds
        .iter()
        .any(|w| !w.hypothesis_holds && w.satisfies_verified_constraints);
    if !has_null_kind || !has_neg_world || payload.observed_record.is_empty() {
        return Ok(false);
    }
    for r in holdout_rcpts {
        if !payload
            .coverage
            .covered_predicates
            .contains(r.expectation.predicate_iri())
        {
            return Ok(false);
        }
        let eval_cur = r.due_at_cursor.max(r.recorded_at_cursor);
        if payload.coverage.valid_from_cursor > eval_cur
            || !payload
                .observer
                .authorized_observable_fields
                .contains(&r.receipt_id)
        {
            return Ok(false);
        }
        if let Some(until) = payload.coverage.valid_until_cursor {
            if until < eval_cur {
                return Ok(false);
            }
        }
        let Some(rec_val) = payload.observed_record.get(&r.receipt_id) else {
            return Ok(false);
        };
        let matched = match &r.expectation {
            ObservationExpectation::NumericBandMicros { .. } => r
                .observed_value_micros
                .is_some_and(|obs| json_value_matches_micros(rec_val, obs)),
            ObservationExpectation::ExactTerm { .. } => r
                .observed_payload_json
                .as_deref()
                .and_then(|s| serde_json::from_str::<JsonTerm>(s).ok())
                .is_some_and(|jt| json_value_matches_exact_term(rec_val, &jt)),
        };
        if !matched {
            return Ok(false);
        }
    }
    let all_closed = holdout_rcpts
        .iter()
        .all(|r| r.closure_complete == Some(true));
    let has_unverified_assump = holdout_rcpts
        .iter()
        .any(|r| !r.dependent_assumptions.is_empty());
    let mut coverage = payload.coverage;
    coverage.closure_complete = coverage.closure_complete && all_closed;
    let depends_on_unverified = payload.depends_on_unverified_assumption || has_unverified_assump;
    let empty = BTreeSet::new();
    let req = FiberCertificationRequest {
        family: &payload.family,
        observer: &payload.observer,
        observed_record: &payload.observed_record,
        coverage: &coverage,
        depends_on_unverified_assumption: depends_on_unverified,
        candidate_injected_fields: &empty,
        candidate_submitted_world_ids: payload.candidate_submitted_world_ids.as_ref(),
        candidate_extra_worlds: &[],
    };
    let report = certify_pointwise_fiber(&req).map_err(|e| LoError::Structured {
        status: 422,
        code: "holdout_fiber_uncertified".into(),
        message: format!("fiber certification error: {e}"),
        details: serde_json::json!({ "pointer": "/fiber_check_json" }),
    })?;
    Ok(matches!(
        report.verdict,
        EpistemicVerdictStatus::CertifiedInK
    ))
}
