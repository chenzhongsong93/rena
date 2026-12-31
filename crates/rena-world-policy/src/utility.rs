use rena_world_spi::{
    ActionArgValue, ActionConsequencePreview, ActorView, DecisionPolicy, GroundedAction,
    PluginKind, PluginManifest, PolicyDecision, RenaPlugin, SpiError, SpiResult,
    PLUGIN_CONTRACT_V1,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// Computes a deterministic SHA-256 signature of a grounded action independent of slice order.
pub fn canonical_action_signature(action: &GroundedAction) -> SpiResult<String> {
    #[derive(Serialize)]
    struct CanonicalArg<'a> {
        name: &'a str,
        value: &'a ActionArgValue,
    }
    #[derive(Serialize)]
    struct CanonicalAction<'a> {
        schema_id: &'a str,
        args: Vec<CanonicalArg<'a>>,
    }
    let args = action
        .args
        .iter()
        .map(|(k, v)| CanonicalArg {
            name: k.as_str(),
            value: v,
        })
        .collect();
    let payload = serde_json::to_vec(&CanonicalAction {
        schema_id: action.schema_id.as_str(),
        args,
    })
    .map_err(|e| SpiError::PolicyError(format!("canonical action serialization failed: {e}")))?;
    let digest = Sha256::digest(&payload);
    Ok(hex_lower(&digest))
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Deterministic order-invariant heuristic policy ranking candidates purely by semantic content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UtilityLookaheadPolicy {
    pub schema_weights: BTreeMap<String, f64>,
    pub stock_delta_weights: BTreeMap<String, f64>,
    pub event_weights: BTreeMap<String, f64>,
    pub default_delta_weight: f64,
    /// Optional domain-level preference for non-label arg patterns (e.g. claim_truth bonus).
    pub positive_claim_bonus: f64,
}

impl RenaPlugin for UtilityLookaheadPolicy {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.policy.utility-lookahead".into(),
            group: "policy".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Order-invariant semantic utility-lookahead decision policy".into(),
            capabilities: vec!["decision-policy".into(), "policy:utility-lookahead".into()],
            dependencies: Vec::new(),
        }
    }
}

impl Default for UtilityLookaheadPolicy {
    fn default() -> Self {
        Self {
            schema_weights: BTreeMap::new(),
            stock_delta_weights: BTreeMap::new(),
            event_weights: BTreeMap::new(),
            default_delta_weight: 0.0,
            positive_claim_bonus: 0.0,
        }
    }
}

impl UtilityLookaheadPolicy {
    /// Returns true iff caller/domain configured explicit utility weights or preferences beyond defaults.
    pub fn has_explicit_preferences(&self) -> bool {
        !self.schema_weights.is_empty()
            || !self.stock_delta_weights.is_empty()
            || !self.event_weights.is_empty()
            || self.default_delta_weight != 0.0
            || self.positive_claim_bonus != 0.0
    }

    pub fn score_candidate(
        &self,
        actor_view: &ActorView,
        action: &GroundedAction,
        preview: Option<&ActionConsequencePreview>,
    ) -> SpiResult<f64> {
        let mut score = *self.schema_weights.get(&action.schema_id).unwrap_or(&0.0);
        if !score.is_finite() {
            return Err(SpiError::PolicyError("non-finite schema weight".into()));
        }
        if let Some(p) = preview {
            for (k, delta) in &p.predicted_deltas {
                if !delta.is_finite() {
                    return Err(SpiError::PolicyError(format!(
                        "non-finite predicted delta for '{k}'"
                    )));
                }
                let w = *self
                    .stock_delta_weights
                    .get(k)
                    .unwrap_or(&self.default_delta_weight);
                score += delta * w;
            }
            let mut sorted_events = p.triggered_events.clone();
            sorted_events.sort();
            sorted_events.dedup();
            for ev in &sorted_events {
                if let Some(w) = self.event_weights.get(ev) {
                    score += *w;
                }
            }
        }
        if self.positive_claim_bonus != 0.0 {
            for val in action.args.values() {
                if let Some(sym) = val.as_symbol() {
                    if let Some(t) = actor_view.claim_truths.get(sym) {
                        if *t == rena_world_spi::Truth4::True {
                            score += self.positive_claim_bonus;
                        }
                    }
                }
            }
        }
        if !score.is_finite() {
            return Err(SpiError::PolicyError(
                "computed non-finite utility score".into(),
            ));
        }
        Ok(score)
    }
}

impl DecisionPolicy for UtilityLookaheadPolicy {
    fn select(
        &self,
        actor_view: &ActorView,
        grounded: &[GroundedAction],
        lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<PolicyDecision> {
        if grounded.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot select from empty grounded actions".into(),
            ));
        }
        let mut preview_by_idx: BTreeMap<usize, &ActionConsequencePreview> = BTreeMap::new();
        for p in lookahead {
            preview_by_idx.insert(p.action_index, p);
        }

        let mut best: Option<(i128, String, usize, f64)> = None;
        for (idx, action) in grounded.iter().enumerate() {
            let sig = canonical_action_signature(action)?;
            let preview = preview_by_idx.get(&idx).copied();
            let raw_score = self.score_candidate(actor_view, action, preview)?;
            let quantized = (raw_score * 1_000_000_000.0).round() as i128;

            let replace = match &best {
                None => true,
                Some((best_q, best_sig, _, _)) => {
                    quantized > *best_q || (quantized == *best_q && sig < *best_sig)
                }
            };
            if replace {
                best = Some((quantized, sig, idx, raw_score));
            }
        }

        let (_, chosen_sig, chosen_index, score) = best.expect("grounded is non-empty");
        Ok(PolicyDecision {
            chosen_index,
            rationale: format!(
                "utility_lookahead score={score:.6} schema={} sig={}",
                grounded[chosen_index].schema_id,
                &chosen_sig[..12]
            ),
        })
    }
}

/// Deterministic rule-priority baseline policy (Arm B) ordering strictly by schema priority and canonical signature.
#[derive(Debug, Clone, Default)]
pub struct RuleBaselinePolicy {
    pub preferred_schemas: Vec<String>,
}

impl RenaPlugin for RuleBaselinePolicy {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.policy.rule-baseline".into(),
            group: "policy".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Deterministic schema-priority rule baseline decision policy".into(),
            capabilities: vec!["decision-policy".into(), "policy:rule".into()],
            dependencies: Vec::new(),
        }
    }
}

impl DecisionPolicy for RuleBaselinePolicy {
    fn select(
        &self,
        _actor_view: &ActorView,
        grounded: &[GroundedAction],
        _lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<PolicyDecision> {
        if grounded.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot select from empty grounded actions".into(),
            ));
        }
        let mut best: Option<(usize, String, usize)> = None;
        for (idx, action) in grounded.iter().enumerate() {
            let rank = self
                .preferred_schemas
                .iter()
                .position(|s| s == &action.schema_id)
                .unwrap_or(usize::MAX);
            let sig = canonical_action_signature(action)?;
            let replace = match &best {
                None => true,
                Some((best_rank, best_sig, _)) => {
                    rank < *best_rank || (rank == *best_rank && sig < *best_sig)
                }
            };
            if replace {
                best = Some((rank, sig, idx));
            }
        }
        let (rank, sig, chosen_index) = best.expect("grounded is non-empty");
        Ok(PolicyDecision {
            chosen_index,
            rationale: format!(
                "rule_baseline rank={} schema={} sig={}",
                rank,
                grounded[chosen_index].schema_id,
                &sig[..12]
            ),
        })
    }
}

/// Audits whether permuting candidate + lookahead order alters the canonically selected action.
pub fn audit_permutation_invariance(
    policy: &dyn DecisionPolicy,
    actor_view: &ActorView,
    grounded: &[GroundedAction],
    lookahead: &[ActionConsequencePreview],
    permutations: &[Vec<usize>],
) -> SpiResult<(String, usize)> {
    let base_dec = policy.select(actor_view, grounded, lookahead)?;
    let base_sig = canonical_action_signature(&grounded[base_dec.chosen_index])?;
    let preview_by_idx: BTreeMap<usize, &ActionConsequencePreview> =
        lookahead.iter().map(|p| (p.action_index, p)).collect();

    for (perm_i, order) in permutations.iter().enumerate() {
        if order.len() != grounded.len() {
            return Err(SpiError::PolicyError(format!(
                "permutation {perm_i} length mismatch"
            )));
        }
        let mut permuted_actions = Vec::with_capacity(order.len());
        let mut permuted_previews = Vec::with_capacity(order.len());
        for (new_idx, &orig_idx) in order.iter().enumerate() {
            let action = grounded.get(orig_idx).ok_or_else(|| {
                SpiError::PolicyError(format!("invalid permutation index {orig_idx}"))
            })?;
            permuted_actions.push(action.clone());
            if let Some(orig_p) = preview_by_idx.get(&orig_idx) {
                permuted_previews.push(ActionConsequencePreview {
                    action_index: new_idx,
                    predicted_deltas: orig_p.predicted_deltas.clone(),
                    triggered_events: orig_p.triggered_events.clone(),
                });
            }
        }
        let dec = policy.select(actor_view, &permuted_actions, &permuted_previews)?;
        let sig = canonical_action_signature(&permuted_actions[dec.chosen_index])?;
        if sig != base_sig {
            return Err(SpiError::PolicyError(format!(
                "order variance detected at permutation {perm_i}: expected {base_sig}, got {sig}"
            )));
        }
    }
    Ok((base_sig, permutations.len()))
}
