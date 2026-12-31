use crate::dimension::UnitConversion;
use crate::dynamics::{
    validate_dynamics_specs, AuxFormula, BoundedStockSpec, DelaySpec, EquationSpec, LookupTable,
};
use crate::error::{SpiError, SpiResult};
use crate::observability::ObservabilityRule;
use crate::truth::{AnchorSpec, EventVisibility, Truth4};

fn is_false(v: &bool) -> bool {
    !*v
}
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Schema declaration of dimensions and optional property units for a world model.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DimensionsSpec {
    #[serde(default)]
    pub base: Vec<String>,
    #[serde(default)]
    pub conversions: Vec<UnitConversion>,
    #[serde(default)]
    pub property_units: BTreeMap<String, String>,
}

/// Simulation clock parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClockSpec {
    pub time_unit: String,
    pub integration_dt: f64,
    pub horizon_days: f64,
}

impl Default for ClockSpec {
    fn default() -> Self {
        Self {
            time_unit: "day".into(),
            integration_dt: 0.1,
            horizon_days: 10.0,
        }
    }
}

/// Entity pattern matching spec inside a `FlowTemplate`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowMatch {
    pub entity_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub var: Option<String>,
    #[serde(default)]
    pub required_status: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub required_properties: BTreeMap<String, String>,
    #[serde(default)]
    pub bindings: BTreeMap<String, String>,
}

/// Endpoint target and stock property mutated by a flow template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowEndpoint {
    pub target: String,
    pub stock: String,
}

/// Topology-lifted continuous flow template matching ontology patterns dynamically.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct FlowTemplate {
    pub id: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "match")]
    pub match_spec: FlowMatch,
    #[serde(default)]
    pub active_when: Option<String>,
    pub rate_expression: String,
    pub rate_unit: String,
    #[serde(default)]
    pub outflow: Option<FlowEndpoint>,
    #[serde(default)]
    pub inflow: Option<FlowEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equation_spec: Option<EquationSpec>,
}

/// Direction of threshold zero-crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrossingDirection {
    #[serde(rename = "down_inclusive")]
    DownInclusive,
    #[serde(rename = "up_inclusive")]
    UpInclusive,
}

/// Declarative graph/state effect triggered by thresholds or discrete actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GraphEffect {
    SetProperty {
        target: String,
        predicate: String,
        value: String,
    },
    SetScalar {
        target: String,
        stock: String,
        value: f64,
    },
    SetRoutesFromStatus {
        from: String,
        value: String,
    },
    JumpStock {
        target: String,
        stock: String,
        #[serde(default)]
        delta: Option<f64>,
        #[serde(default)]
        delta_param: Option<String>,
        #[serde(default)]
        delta_factor: Option<f64>,
    },
    RecordReport {
        holder: String,
        claim: String,
        truth: String,
        source: String,
    },
}

/// Hybrid threshold rule detected continuously during ODE integration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdRule {
    pub id: String,
    pub match_type: String,
    pub condition: String,
    pub direction: CrossingDirection,
    pub emit_event: String,
    #[serde(default)]
    pub graph_effects: Vec<GraphEffect>,
}

/// Discrete finite numeric domain specification for continuous (`double`) action parameters.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NumericDomainSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
}

impl NumericDomainSpec {
    /// Expands explicit `values` and `[min, max]` grid steps into a sorted, deduplicated list.
    pub fn enumerate(&self, max_points: usize) -> SpiResult<Vec<f64>> {
        let mut pts = Vec::new();
        for &v in &self.values {
            if !v.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "numeric domain 'values' contains non-finite number".into(),
                ));
            }
            pts.push(v);
        }
        if self.min.is_some() || self.max.is_some() || self.step.is_some() {
            let (Some(lo), Some(hi)) = (self.min, self.max) else {
                return Err(SpiError::InvalidDimension(
                    "numeric domain range requires both 'min' and 'max'".into(),
                ));
            };
            if !lo.is_finite() || !hi.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "numeric domain 'min'/'max' must be finite".into(),
                ));
            }
            if hi < lo {
                return Err(SpiError::InvalidDimension(format!(
                    "numeric domain has max ({hi}) < min ({lo})"
                )));
            }
            let step = match self.step {
                Some(s) if s.is_finite() && s > 0.0 => s,
                Some(s) => {
                    return Err(SpiError::InvalidDimension(format!(
                        "numeric domain 'step' must be finite positive, got {s}"
                    )));
                }
                None => 1.0,
            };
            if (hi - lo).abs() <= 1e-12 {
                pts.push(lo);
            } else {
                let mut k = 0usize;
                loop {
                    let val = lo + (k as f64) * step;
                    if val > hi + 1e-9 {
                        break;
                    }
                    pts.push(val.min(hi));
                    if pts.len() > max_points {
                        return Err(SpiError::BudgetExhausted(format!(
                            "numeric domain exceeded max candidate points ({max_points})"
                        )));
                    }
                    k += 1;
                }
            }
        }
        if pts.is_empty() {
            return Err(SpiError::InvalidDimension(
                "numeric domain produced no candidate values".into(),
            ));
        }
        pts.sort_by(|a, b| a.total_cmp(b));
        let mut deduped: Vec<f64> = Vec::with_capacity(pts.len());
        for v in pts {
            let norm = if v == 0.0 { 0.0 } else { v };
            if deduped
                .last()
                .is_none_or(|prev| (norm - prev).abs() > 1e-12)
            {
                deduped.push(norm);
            }
        }
        if deduped.len() > max_points {
            return Err(SpiError::BudgetExhausted(format!(
                "numeric domain exceeded max candidate points ({max_points})"
            )));
        }
        Ok(deduped)
    }
}

/// Parameter slot specification inside a parameterized `ActionSchema`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionParamSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub param_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<NumericDomainSpec>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_actor: bool,
}

impl ActionParamSpec {
    pub fn new(name: impl Into<String>, param_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            param_type: param_type.into(),
            unit: None,
            domain: None,
            is_actor: false,
        }
    }

    pub fn with_unit(mut self, unit: impl Into<String>) -> Self {
        self.unit = Some(unit.into());
        self
    }

    pub fn with_domain(mut self, domain: NumericDomainSpec) -> Self {
        self.domain = Some(domain);
        self
    }

    pub fn with_actor(mut self, is_actor: bool) -> Self {
        self.is_actor = is_actor;
        self
    }
}

/// Reusable parameterized action schema instantiated dynamically over the current graph.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ActionSchema {
    pub id: String,
    #[serde(default)]
    pub parameters: Vec<ActionParamSpec>,
    #[serde(default)]
    pub preconditions: Vec<String>,
    #[serde(default)]
    pub effects: Vec<GraphEffect>,
    #[serde(
        default,
        skip_serializing_if = "EventVisibility::is_public_by_exposure"
    )]
    pub visibility: EventVisibility,
}

/// Complete serializable mechanism bundle matching `rena-world-mechanisms/1`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MechanismBundle {
    pub contract: String,
    pub benchmark_id: String,
    #[serde(default)]
    pub dimensions: DimensionsSpec,
    pub clock: ClockSpec,
    #[serde(default)]
    pub flow_templates: Vec<FlowTemplate>,
    #[serde(default)]
    pub threshold_rules: Vec<ThresholdRule>,
    #[serde(default)]
    pub action_schemas: Vec<ActionSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aux_formulas: Vec<AuxFormula>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lookup_tables: Vec<LookupTable>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delay_chains: Vec<DelaySpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stock_boundaries: Vec<BoundedStockSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub anchors: Vec<AnchorSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observability: Vec<ObservabilityRule>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub observability_v1_shacl: bool,
}

/// Canonical single-source RDF anchor wrapper (`DEC-004`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MechanismAnchorEnvelope {
    pub format: String,
    pub bundle: MechanismBundle,
}

pub(crate) fn validate_effect_finite(eff: &GraphEffect, context: &str) -> SpiResult<()> {
    match eff {
        GraphEffect::SetScalar {
            target,
            stock,
            value,
        } if !value.is_finite() => Err(SpiError::NonFiniteNumber(format!(
            "{context}: non-finite scalar {target}.{stock}"
        ))),
        GraphEffect::JumpStock {
            target,
            stock,
            delta,
            delta_factor,
            ..
        } => {
            if delta.is_some_and(|v| !v.is_finite()) {
                return Err(SpiError::NonFiniteNumber(format!(
                    "{context}: non-finite jump delta on {target}.{stock}"
                )));
            }
            if delta_factor.is_some_and(|v| !v.is_finite()) {
                return Err(SpiError::NonFiniteNumber(format!(
                    "{context}: non-finite jump delta_factor on {target}.{stock}"
                )));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

pub(crate) fn canonicalize_json_value(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::Number(n) => {
            if let Some(f) = n.as_f64() {
                if f == 0.0 && f.is_sign_negative() {
                    if let Some(clean) = serde_json::Number::from_f64(0.0) {
                        *n = clean;
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                canonicalize_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            let mut sorted = BTreeMap::new();
            for (k, mut v) in std::mem::take(map) {
                canonicalize_json_value(&mut v);
                sorted.insert(k, v);
            }
            for (k, v) in sorted {
                map.insert(k, v);
            }
        }
        _ => {}
    }
}

impl MechanismBundle {
    /// Rejects non-finite floats before canonical JSON serialization (`DEC-004`).
    pub fn validate_finite(&self) -> SpiResult<()> {
        for c in &self.dimensions.conversions {
            if !c.factor.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "non-finite unit conversion {} -> {}",
                    c.from, c.to
                )));
            }
        }
        if !self.clock.integration_dt.is_finite() || !self.clock.horizon_days.is_finite() {
            return Err(SpiError::NonFiniteNumber(
                "mechanism clock contains non-finite dt or horizon".into(),
            ));
        }
        for rule in &self.threshold_rules {
            for eff in &rule.graph_effects {
                validate_effect_finite(eff, &rule.id)?;
            }
        }
        for action in &self.action_schemas {
            for param in &action.parameters {
                if let Some(domain) = &param.domain {
                    if domain.values.iter().any(|v| !v.is_finite())
                        || domain.min.is_some_and(|v| !v.is_finite())
                        || domain.max.is_some_and(|v| !v.is_finite())
                        || domain.step.is_some_and(|v| !v.is_finite())
                    {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "action '{}' param '{}' domain contains non-finite value",
                            action.id, param.name
                        )));
                    }
                }
            }
            for eff in &action.effects {
                validate_effect_finite(eff, &action.id)?;
            }
        }
        let flow_eq_specs: Vec<(&str, &EquationSpec)> = self
            .flow_templates
            .iter()
            .filter_map(|f| f.equation_spec.as_ref().map(|e| (f.id.as_str(), e)))
            .collect();
        validate_dynamics_specs(
            &self.aux_formulas,
            &self.lookup_tables,
            &self.delay_chains,
            &self.stock_boundaries,
            &flow_eq_specs,
        )?;
        for anchor in &self.anchors {
            anchor.validate()?;
        }
        Ok(())
    }

    /// Serializes this mechanism bundle to deterministic canonical JSON bytes.
    pub fn canonical_json_bytes(&self) -> SpiResult<Vec<u8>> {
        self.validate_finite()?;
        let mut val = serde_json::to_value(self)
            .map_err(|e| SpiError::Storage(format!("canonical mechanism serialize failed: {e}")))?;
        canonicalize_json_value(&mut val);
        serde_json::to_vec(&val)
            .map_err(|e| SpiError::Storage(format!("canonical mechanism encode failed: {e}")))
    }

    /// Serializes as a wrapped canonical `"rena-mechanism-bundle/1"` anchor envelope (`DEC-004`).
    pub fn canonical_anchor_json_bytes(&self) -> SpiResult<Vec<u8>> {
        self.validate_finite()?;
        let envelope = MechanismAnchorEnvelope {
            format: crate::model::MECHANISM_ANCHOR_FORMAT_V1.to_string(),
            bundle: self.clone(),
        };
        let mut val = serde_json::to_value(&envelope)
            .map_err(|e| SpiError::Storage(format!("mechanism anchor serialize failed: {e}")))?;
        canonicalize_json_value(&mut val);
        serde_json::to_vec(&val)
            .map_err(|e| SpiError::Storage(format!("mechanism anchor encode failed: {e}")))
    }

    /// Decodes a `"rena-mechanism-bundle/1"` anchor or legacy bare `MechanismBundle` JSON.
    pub fn from_anchor_or_raw_json(raw: &str) -> SpiResult<Self> {
        let val: serde_json::Value = serde_json::from_str(raw)
            .map_err(|e| SpiError::Storage(format!("invalid mechanism JSON: {e}")))?;
        let bundle = match val.as_object() {
            Some(obj) if obj.contains_key("format") || obj.contains_key("bundle") => {
                let env: MechanismAnchorEnvelope = serde_json::from_value(val).map_err(|e| {
                    SpiError::Storage(format!("invalid mechanism anchor envelope: {e}"))
                })?;
                if env.format != crate::model::MECHANISM_ANCHOR_FORMAT_V1 {
                    return Err(SpiError::Storage(format!(
                        "unsupported mechanism anchor format '{}'",
                        env.format
                    )));
                }
                env.bundle
            }
            _ => serde_json::from_value(val).map_err(|e| {
                SpiError::Storage(format!("invalid legacy mechanism bundle JSON: {e}"))
            })?,
        };
        bundle.validate_finite()?;
        Ok(bundle)
    }
}

/// Scalar/symbolic argument value supplied to a grounded or invoked action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ActionArgValue {
    Quantity { value: f64, unit: String },
    Number(f64),
    Truth(Truth4),
    Symbol(String),
}

impl ActionArgValue {
    pub fn as_symbol(&self) -> Option<&str> {
        match self {
            Self::Symbol(s) => Some(s.as_str()),
            Self::Truth(t) => Some(t.code()),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Quantity { value, .. } | Self::Number(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_truth(&self) -> SpiResult<Truth4> {
        match self {
            Self::Truth(t) => Ok(*t),
            Self::Symbol(s) => Truth4::from_code(s),
            other => Err(SpiError::PreconditionFailed(format!(
                "expected Truth4 argument, got {other:?}"
            ))),
        }
    }
}

/// Dynamically grounded action offer valid for a specific actor view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GroundedAction {
    pub schema_id: String,
    pub args: BTreeMap<String, ActionArgValue>,
}

/// Concrete discrete action invocation submitted to the kernel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionInvocation {
    pub schema_id: String,
    pub actor: String,
    pub args: BTreeMap<String, ActionArgValue>,
}

/// Proposed Tier-2 structural mechanism change (validated in isolation before admission).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MechanismPatch {
    pub patch_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added_dimensions: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub added_property_units: BTreeMap<String, String>,
    #[serde(default)]
    pub added_flows: Vec<FlowTemplate>,
    #[serde(default)]
    pub added_thresholds: Vec<ThresholdRule>,
    #[serde(default)]
    pub added_actions: Vec<ActionSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upgraded_flows: Vec<FlowTemplate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upgraded_aux_formulas: Vec<AuxFormula>,
}

/// Author invariant constraint checked during Tier-2 mechanism patch regression probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvariantCheck {
    pub id: String,
    pub entity_type: String,
    pub condition: String,
}

/// Before/after trajectory comparison produced during Tier-2 patch validation.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PatchTrajectoryDiff {
    pub baseline_final: BTreeMap<String, f64>,
    pub patched_final: BTreeMap<String, f64>,
    pub baseline_events: Vec<String>,
    pub patched_events: Vec<String>,
}

/// Diagnostic validation result returned before promoting a `MechanismPatch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatchValidationReport {
    pub patch_id: String,
    pub accepted: bool,
    pub diagnostics: Vec<String>,
    #[serde(default)]
    pub trajectory_diff: Option<PatchTrajectoryDiff>,
}
