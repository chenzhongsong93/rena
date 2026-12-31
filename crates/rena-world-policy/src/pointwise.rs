use crate::canonical_action_signature;
use rena_world_spi::{
    ActionConsequencePreview, ActorView, DecisionPolicy, GroundedAction, PluginKind,
    PluginManifest, PolicyDecision, RenaPlugin, SpiError, SpiResult, PLUGIN_CONTRACT_V1,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const FEATURE_DIM: usize = 12;

/// Single lookahead decision trajectory sample used to train or calibrate `PointwiseCalibratedPolicy`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectorySample {
    pub actor_view: ActorView,
    pub grounded: Vec<GroundedAction>,
    pub lookahead: Vec<ActionConsequencePreview>,
    pub chosen_canonical_sig: String,
}

/// Permutation-invariant pointwise linear-softmax policy with temperature calibration.
///
/// Each candidate is scored purely from its own `(actor_view, grounded_action, preview)` features;
/// candidate list indices and prompt ordering never enter feature extraction or argmax ties.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PointwiseCalibratedPolicy {
    pub weights: Vec<f64>,
    pub temperature: f64,
    pub l2_reg: f64,
}

impl RenaPlugin for PointwiseCalibratedPolicy {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            contract: PLUGIN_CONTRACT_V1.into(),
            id: "rena.policy.pointwise-calibrated".into(),
            group: "policy".into(),
            version: "v1".into(),
            kind: PluginKind::Capability,
            summary: "Permutation-invariant pointwise calibrated linear-softmax decision policy"
                .into(),
            capabilities: vec![
                "decision-policy".into(),
                "policy:pointwise-calibrated".into(),
            ],
            dependencies: Vec::new(),
        }
    }
}

impl Default for PointwiseCalibratedPolicy {
    fn default() -> Self {
        let mut weights = vec![0.0; FEATURE_DIM];
        // Sensible prior before distillation: avoid fatal crises and favor lower toxicity/stress.
        weights[2] = -3.0;
        weights[5] = 2.0;
        weights[6] = 1.0;
        Self {
            weights,
            temperature: 1.0,
            l2_reg: 1e-3,
        }
    }
}

impl PointwiseCalibratedPolicy {
    pub fn new(weights: Vec<f64>, temperature: f64) -> SpiResult<Self> {
        if weights.len() != FEATURE_DIM {
            return Err(SpiError::PolicyError(format!(
                "pointwise weights len must be {FEATURE_DIM}, got {}",
                weights.len()
            )));
        }
        if !temperature.is_finite() || temperature <= 0.0 {
            return Err(SpiError::PolicyError(
                "temperature must be finite and positive".into(),
            ));
        }
        if weights.iter().any(|w| !w.is_finite()) {
            return Err(SpiError::NonFiniteNumber(
                "pointwise weights must be finite".into(),
            ));
        }
        Ok(Self {
            weights,
            temperature,
            l2_reg: 1e-3,
        })
    }

    /// Distills deterministic weights from labeled trajectory samples via L2-regularized GD.
    pub fn fit_from_trajectories(
        samples: &[TrajectorySample],
        epochs: usize,
        lr: f64,
    ) -> SpiResult<Self> {
        if samples.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot distill policy from empty trajectory slice".into(),
            ));
        }
        if !lr.is_finite() || lr <= 0.0 {
            return Err(SpiError::PolicyError(
                "learning rate must be finite and positive".into(),
            ));
        }

        let mut policy = Self {
            weights: vec![0.0; FEATURE_DIM],
            temperature: 1.0,
            l2_reg: 1e-3,
        };
        let encoded = encode_samples(samples)?;

        for _ in 0..epochs.max(1) {
            let mut grad = [0.0f64; FEATURE_DIM];
            let mut total = 0usize;
            for sample in &encoded {
                let probs = softmax_sorted(&policy.weights, 1.0, &sample.candidates);
                for (i, cand) in sample.candidates.iter().enumerate() {
                    let target = if cand.sig == sample.chosen_sig {
                        1.0
                    } else {
                        0.0
                    };
                    let err = probs[i] - target;
                    for (g_slot, &feat) in grad.iter_mut().zip(cand.features.iter()) {
                        *g_slot += err * feat;
                    }
                }
                total += 1;
            }
            let denom = total.max(1) as f64;
            for (d, g) in grad.iter().enumerate() {
                let step = (g / denom) + policy.l2_reg * policy.weights[d];
                policy.weights[d] -= lr * step;
            }
        }
        Ok(policy)
    }

    /// Returns temperature-scaled softmax probabilities aligned 1:1 with `grounded`.
    pub fn calibrated_probabilities(
        &self,
        actor_view: &ActorView,
        grounded: &[GroundedAction],
        lookahead: &[ActionConsequencePreview],
    ) -> SpiResult<Vec<f64>> {
        if grounded.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot score empty grounded actions".into(),
            ));
        }
        let cands = extract_candidates(actor_view, grounded, lookahead)?;
        let probs = softmax_sorted(&self.weights, self.temperature, &cands);
        Ok(probs)
    }

    /// Fits scalar temperature on validation trajectories and returns `(ece_before, ece_after)`.
    pub fn calibrate_temperature(
        &mut self,
        validation: &[TrajectorySample],
    ) -> SpiResult<(f64, f64)> {
        if validation.is_empty() {
            return Err(SpiError::PolicyError(
                "cannot calibrate temperature on empty validation slice".into(),
            ));
        }
        let encoded = encode_samples(validation)?;
        let ece_before = compute_ece(&self.weights, self.temperature, &encoded);
        let before_nll = compute_nll(&self.weights, self.temperature, &encoded);
        let mut best_temp = self.temperature;
        let mut best_ece = ece_before;
        let mut best_obj = ece_before + 0.05 * before_nll;

        for step in 1..=60 {
            let t = 0.1 * (step as f64);
            let ece = compute_ece(&self.weights, t, &encoded);
            let nll = compute_nll(&self.weights, t, &encoded);
            let obj = ece + 0.05 * nll;
            if ece <= ece_before + 1e-12 && obj < best_obj - 1e-12 {
                best_obj = obj;
                best_ece = ece;
                best_temp = t;
            }
        }
        self.temperature = best_temp;
        Ok((ece_before, best_ece.min(ece_before)))
    }
}

impl DecisionPolicy for PointwiseCalibratedPolicy {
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
        let cands = extract_candidates(actor_view, grounded, lookahead)?;
        let probs = softmax_sorted(&self.weights, self.temperature, &cands);

        let mut best: Option<(f64, String, usize)> = None;
        for (idx, cand) in cands.iter().enumerate() {
            let score = dot(&self.weights, &cand.features);
            let replace = match &best {
                None => true,
                Some((best_score, best_sig, _)) => {
                    score > *best_score + 1e-12
                        || ((score - *best_score).abs() <= 1e-12 && cand.sig < *best_sig)
                }
            };
            if replace {
                best = Some((score, cand.sig.clone(), idx));
            }
        }

        let (best_score, sig, chosen_index) = best.expect("grounded non-empty");
        Ok(PolicyDecision {
            chosen_index,
            rationale: format!(
                "pointwise score={best_score:.4} p={:.4} temp={:.2} schema={} sig={}",
                probs[chosen_index],
                self.temperature,
                grounded[chosen_index].schema_id,
                &sig[..12]
            ),
        })
    }
}

struct EncodedCandidate {
    sig: String,
    features: [f64; FEATURE_DIM],
}

struct EncodedSample {
    chosen_sig: String,
    candidates: Vec<EncodedCandidate>,
}

fn encode_samples(samples: &[TrajectorySample]) -> SpiResult<Vec<EncodedSample>> {
    let mut out = Vec::with_capacity(samples.len());
    for s in samples {
        if s.grounded.is_empty() {
            return Err(SpiError::PolicyError(
                "trajectory sample contains empty grounded slice".into(),
            ));
        }
        let cands = extract_candidates(&s.actor_view, &s.grounded, &s.lookahead)?;
        if !cands.iter().any(|c| c.sig == s.chosen_canonical_sig) {
            return Err(SpiError::PolicyError(format!(
                "trajectory chosen_canonical_sig '{}' not found in grounded candidates",
                s.chosen_canonical_sig
            )));
        }
        out.push(EncodedSample {
            chosen_sig: s.chosen_canonical_sig.clone(),
            candidates: cands,
        });
    }
    Ok(out)
}

fn extract_candidates(
    actor_view: &ActorView,
    grounded: &[GroundedAction],
    lookahead: &[ActionConsequencePreview],
) -> SpiResult<Vec<EncodedCandidate>> {
    let preview_by_idx: BTreeMap<usize, &ActionConsequencePreview> =
        lookahead.iter().map(|p| (p.action_index, p)).collect();
    let mut out = Vec::with_capacity(grounded.len());
    for (idx, action) in grounded.iter().enumerate() {
        let preview = preview_by_idx.get(&idx).copied();
        let sig = canonical_action_signature(action)?;
        let features = extract_single_candidate_features(actor_view, action, preview);
        out.push(EncodedCandidate { sig, features });
    }
    Ok(out)
}

fn extract_single_candidate_features(
    actor_view: &ActorView,
    action: &GroundedAction,
    preview: Option<&ActionConsequencePreview>,
) -> [f64; FEATURE_DIM] {
    let mut f = [0.0f64; FEATURE_DIM];
    f[0] = 1.0;

    if let Some(p) = preview {
        f[1] = (p.triggered_events.len() as f64 / 4.0).tanh();
        let has_crisis = p.triggered_events.iter().any(|ev| {
            ev.contains("Crisis")
                || ev.contains("Panic")
                || ev.contains("Fatal")
                || ev.contains("Overload")
        });
        f[2] = if has_crisis { 1.0 } else { 0.0 };

        let mut pos_sum = 0.0f64;
        let mut neg_mag = 0.0f64;
        let mut max_neg_mag = 0.0f64;
        let mut max_pos_gain = 0.0f64;
        for &delta in p.predicted_deltas.values() {
            if delta > 0.0 {
                pos_sum += delta;
                max_pos_gain = max_pos_gain.max(delta);
            } else {
                let mag = -delta;
                neg_mag += mag;
                max_neg_mag = max_neg_mag.max(mag);
            }
        }
        f[3] = (pos_sum / 100.0).tanh();
        f[4] = (neg_mag / 100.0).tanh();
        f[5] = (max_neg_mag / 50.0).tanh();
        f[6] = (max_pos_gain / 50.0).tanh();
    }

    f[7] = (actor_view.assertions.len().min(10) as f64) / 10.0;
    let schema_hash = Sha256::digest(action.schema_id.as_bytes());
    for i in 0..4 {
        f[8 + i] = (schema_hash[i] as f64 / 127.5) - 1.0;
    }
    f
}

fn dot(weights: &[f64], features: &[f64; FEATURE_DIM]) -> f64 {
    weights
        .iter()
        .zip(features.iter())
        .map(|(w, x)| w * x)
        .sum()
}

fn softmax_sorted(weights: &[f64], temp: f64, cands: &[EncodedCandidate]) -> Vec<f64> {
    let mut order: Vec<(String, usize, f64)> = cands
        .iter()
        .enumerate()
        .map(|(i, c)| (c.sig.clone(), i, dot(weights, &c.features) / temp))
        .collect();
    order.sort_by(|a, b| a.0.cmp(&b.0));

    let max_z = order.iter().map(|x| x.2).fold(f64::NEG_INFINITY, f64::max);
    let mut denom = 0.0f64;
    for (_, _, z) in &order {
        denom += (z - max_z).exp();
    }
    let mut probs = vec![0.0f64; cands.len()];
    for (_, orig_idx, z) in order {
        probs[orig_idx] = (z - max_z).exp() / denom.max(1e-15);
    }
    probs
}

fn compute_nll(weights: &[f64], temp: f64, samples: &[EncodedSample]) -> f64 {
    let mut total = 0.0f64;
    for s in samples {
        let probs = softmax_sorted(weights, temp, &s.candidates);
        if let Some(idx) = s.candidates.iter().position(|c| c.sig == s.chosen_sig) {
            total += -probs[idx].max(1e-12).ln();
        }
    }
    total / (samples.len().max(1) as f64)
}

fn compute_ece(weights: &[f64], temp: f64, samples: &[EncodedSample]) -> f64 {
    const BINS: usize = 10;
    let mut bin_count = [0usize; BINS];
    let mut bin_conf = [0.0f64; BINS];
    let mut bin_acc = [0.0f64; BINS];

    for s in samples {
        let probs = softmax_sorted(weights, temp, &s.candidates);
        let mut best_i = 0usize;
        let mut best_p = -1.0f64;
        for (i, (&p, cand)) in probs.iter().zip(s.candidates.iter()).enumerate() {
            if p > best_p + 1e-12
                || ((p - best_p).abs() <= 1e-12 && cand.sig < s.candidates[best_i].sig)
            {
                best_p = p;
                best_i = i;
            }
        }
        let conf = best_p.clamp(0.0, 1.0);
        let acc = if s.candidates[best_i].sig == s.chosen_sig {
            1.0
        } else {
            0.0
        };
        let b = ((conf * (BINS as f64)).floor() as usize).min(BINS - 1);
        bin_count[b] += 1;
        bin_conf[b] += conf;
        bin_acc[b] += acc;
    }

    let n = samples.len().max(1) as f64;
    let mut ece = 0.0f64;
    for b in 0..BINS {
        if bin_count[b] > 0 {
            let cnt = bin_count[b] as f64;
            ece += (cnt / n) * ((bin_acc[b] / cnt) - (bin_conf[b] / cnt)).abs();
        }
    }
    ece
}
