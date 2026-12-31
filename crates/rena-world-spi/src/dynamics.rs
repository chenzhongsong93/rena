use crate::error::{SpiError, SpiResult};
use crate::model::StockKey;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_LOOKUP_POINTS: usize = 256;
pub const MAX_AUX_FORMULAS: usize = 256;
pub const MAX_DELAY_ORDER: u8 = 6;
pub const MAX_DELAY_CHAINS: usize = 128;
pub const SYS_DELAY_PREFIX: &str = "urn:rena:sys:delay:";
pub const SYS_DELAY_LEVEL_PROP: &str = "urn:rena:sys:delay:level";

pub fn is_sys_delay_entity(iri: &str) -> bool {
    iri.starts_with(SYS_DELAY_PREFIX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegratorKind {
    #[default]
    Rk4,
    Rk45,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoundaryKind {
    StrictInvariant,
    DepletionOrSaturation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Polarity {
    Pos,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DelayMagnitude {
    MinorDelay,
    SignificantDelay,
    DominantDelay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CalibrationSource {
    Measured,
    Expert,
    ArchetypeDefault,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualitativeDriver {
    pub target: String,
    pub polarity: Polarity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revealed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EquationSpec {
    Qualitative {
        drivers: Vec<QualitativeDriver>,
        delay_mag: DelayMagnitude,
        #[serde(default)]
        non_monotonic: bool,
    },
    Calibrated {
        expr: String,
        calibration: CalibrationSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provenance: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sensitivity_band: Option<(f64, f64)>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AuxFormula {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub var: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<String, String>,
    #[serde(default)]
    pub expression: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equation_spec: Option<EquationSpec>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LookupTable {
    pub id: String,
    pub points: Vec<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_unit: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DelaySpec {
    pub id: String,
    pub order: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub match_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub var: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<String, String>,
    pub input_expression: String,
    pub delay_time_expression: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_output_expression: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BoundedStockSpec {
    pub entity_type: String,
    pub stock: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    pub kind: BoundaryKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledAuxInstance {
    pub aux_id: String,
    pub entity: Option<String>,
    pub env_entities: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_multi_entities: BTreeMap<String, Vec<String>>,
    pub expression: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledDelayChain {
    pub chain_id: String,
    pub alias_key: String,
    pub entity: Option<String>,
    pub order: u8,
    pub stage_keys: Vec<StockKey>,
    pub env_entities: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env_multi_entities: BTreeMap<String, Vec<String>>,
    pub input_expression: String,
    pub delay_time_expression: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_output_expression: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CompiledStockBoundary {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub kind: BoundaryKind,
}

pub fn validate_equation_spec(spec: &EquationSpec, ctx: &str) -> SpiResult<()> {
    match spec {
        EquationSpec::Qualitative { drivers, .. } => {
            for d in drivers {
                if let Some(conf) = d.confidence {
                    if !conf.is_finite() {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "{ctx}: non-finite driver confidence on '{}'",
                            d.target
                        )));
                    }
                    if !(0.0..=1.0).contains(&conf) {
                        return Err(SpiError::InvalidDimension(format!(
                            "{ctx}: driver confidence {conf} out of [0, 1] on '{}'",
                            d.target
                        )));
                    }
                }
            }
            Ok(())
        }
        EquationSpec::Calibrated {
            sensitivity_band: Some((lo, hi)),
            ..
        } => {
            if !lo.is_finite() || !hi.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "{ctx}: non-finite sensitivity_band"
                )));
            }
            if lo > hi {
                return Err(SpiError::InvalidDimension(format!(
                    "{ctx}: sensitivity_band lower ({lo}) > upper ({hi})"
                )));
            }
            Ok(())
        }
        EquationSpec::Calibrated { .. } => Ok(()),
    }
}

pub fn validate_dynamics_specs(
    aux_formulas: &[AuxFormula],
    lookup_tables: &[LookupTable],
    delay_chains: &[DelaySpec],
    stock_boundaries: &[BoundedStockSpec],
    flow_eq_specs: &[(&str, &EquationSpec)],
) -> SpiResult<()> {
    if aux_formulas.len() > MAX_AUX_FORMULAS {
        return Err(SpiError::ParseError(format!(
            "aux_formulas count {} exceeds MAX_AUX_FORMULAS ({MAX_AUX_FORMULAS})",
            aux_formulas.len()
        )));
    }
    let mut aux_ids = BTreeSet::new();
    for aux in aux_formulas {
        if aux.id.trim().is_empty() || !aux_ids.insert(aux.id.as_str()) {
            return Err(SpiError::ParseError(format!(
                "invalid or duplicate AuxFormula id '{}'",
                aux.id
            )));
        }
        if let Some(spec) = &aux.equation_spec {
            validate_equation_spec(spec, &format!("aux '{}'", aux.id))?;
        }
    }

    let mut table_ids = BTreeSet::new();
    for tbl in lookup_tables {
        if tbl.id.trim().is_empty() || !table_ids.insert(tbl.id.as_str()) {
            return Err(SpiError::ParseError(format!(
                "invalid or duplicate LookupTable id '{}'",
                tbl.id
            )));
        }
        if tbl.points.len() < 2 || tbl.points.len() > MAX_LOOKUP_POINTS {
            return Err(SpiError::ParseError(format!(
                "lookup table '{}' must have 2..={MAX_LOOKUP_POINTS} points, got {}",
                tbl.id,
                tbl.points.len()
            )));
        }
        for &(x, y) in &tbl.points {
            if !x.is_finite() || !y.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "lookup table '{}' contains non-finite coordinate",
                    tbl.id
                )));
            }
        }
        for w in tbl.points.windows(2) {
            if w[0].0 >= w[1].0 {
                return Err(SpiError::ParseError(format!(
                    "lookup table '{}' x coordinates must be strictly increasing ({} >= {})",
                    tbl.id, w[0].0, w[1].0
                )));
            }
        }
    }

    if delay_chains.len() > MAX_DELAY_CHAINS {
        return Err(SpiError::ParseError(format!(
            "delay_chains count {} exceeds MAX_DELAY_CHAINS ({MAX_DELAY_CHAINS})",
            delay_chains.len()
        )));
    }
    let mut delay_ids = BTreeSet::new();
    for d in delay_chains {
        if d.id.trim().is_empty() || !delay_ids.insert(d.id.as_str()) {
            return Err(SpiError::ParseError(format!(
                "invalid or duplicate DelaySpec id '{}'",
                d.id
            )));
        }
        if d.order == 0 || d.order > MAX_DELAY_ORDER {
            return Err(SpiError::ParseError(format!(
                "delay '{}' order {} out of 1..={MAX_DELAY_ORDER}",
                d.id, d.order
            )));
        }
    }

    for b in stock_boundaries {
        if b.min.is_none() && b.max.is_none() {
            return Err(SpiError::InvalidDimension(format!(
                "stock boundary on {}.{}: requires at least one of min or max",
                b.entity_type, b.stock
            )));
        }
        if b.min.is_some_and(|v| !v.is_finite()) || b.max.is_some_and(|v| !v.is_finite()) {
            return Err(SpiError::NonFiniteNumber(format!(
                "stock boundary on {}.{} contains non-finite bound",
                b.entity_type, b.stock
            )));
        }
        if let (Some(lo), Some(hi)) = (b.min, b.max) {
            if lo > hi {
                return Err(SpiError::InvalidDimension(format!(
                    "stock boundary on {}.{} has min ({lo}) > max ({hi})",
                    b.entity_type, b.stock
                )));
            }
        }
    }

    for &(id, spec) in flow_eq_specs {
        validate_equation_spec(spec, &format!("flow '{id}'"))?;
    }
    Ok(())
}
