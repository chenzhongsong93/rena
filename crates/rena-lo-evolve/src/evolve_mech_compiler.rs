//! 从 `SchemaEpoch` 提取可选 `MechanismBundle` 并执行静态量纲推导与错配拦截（`#61` · `0 HashMap`）。

use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_lo_ops::parse_str_term;
use rena_lo_spi::{lo_bad_req, LoError, LoResult, LO_SYS_MECHANISMS_JSON};
use rena_rdf::term::Quad;
use rena_world_spi::{
    CompiledDynamics, DimensionRegistry, DimensionVector, DynamicsKernel, MechanismBundle,
    SpiError, StockKey, WorldView,
};
use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Default)]
pub struct CompiledEvolveMechanisms {
    pub bundle: Option<Arc<MechanismBundle>>,
    pub dim_registry: DimensionRegistry,
}

/// 从纪元四元组提取 `lo-sys:mechanismsJson`；纯符号纪元返回空 `None`（零 ODE 开销）。
pub fn extract_mechanisms_from_epoch_quads(quads: &[Quad]) -> LoResult<CompiledEvolveMechanisms> {
    let mut raw_json: Option<String> = None;
    for q in quads {
        if q.p.0 == LO_SYS_MECHANISMS_JSON {
            if let Some(s) = parse_str_term(&q.o) {
                raw_json = Some(s);
                break;
            }
        }
    }
    let Some(text) = raw_json else {
        return Ok(CompiledEvolveMechanisms::default());
    };
    let bundle: MechanismBundle = serde_json::from_str(&text).map_err(|e| LoError::Structured {
        status: 422,
        code: "invalid_mechanisms_bundle".into(),
        message: format!("failed to parse lo-sys:mechanismsJson: {e}"),
        details: serde_json::json!({ "pointer": "/mechanisms" }),
    })?;
    let dim_registry = build_dimension_registry(&bundle)?;
    Ok(CompiledEvolveMechanisms {
        bundle: Some(Arc::new(bundle)),
        dim_registry,
    })
}

pub fn build_dimension_registry(bundle: &MechanismBundle) -> LoResult<DimensionRegistry> {
    let mut reg = DimensionRegistry::default();
    for base in &bundle.dimensions.base {
        reg.register_base(base).map_err(map_spi_dim_err)?;
    }
    for conv in &bundle.dimensions.conversions {
        reg.register_conversion(conv.clone())
            .map_err(map_spi_dim_err)?;
    }
    Ok(reg)
}

fn dimensions_commensurable(
    reg: &DimensionRegistry,
    actual: &DimensionVector,
    expected: &DimensionVector,
) -> bool {
    if actual == expected {
        return true;
    }
    // Check if every non-matching unit pair has a declared linear conversion factor matching exponents.
    let mut remaining_actual = actual.exponents().clone();
    let mut remaining_expected = expected.exponents().clone();
    let shared: Vec<String> = remaining_actual
        .keys()
        .filter(|k| remaining_expected.contains_key(*k))
        .cloned()
        .collect();
    for k in shared {
        let ae = remaining_actual.remove(&k).unwrap_or(0);
        let ee = remaining_expected.remove(&k).unwrap_or(0);
        let diff = ae - ee;
        if diff > 0 {
            remaining_actual.insert(k, diff);
        } else if diff < 0 {
            remaining_expected.insert(k, -diff);
        }
    }
    if remaining_actual.is_empty() && remaining_expected.is_empty() {
        return true;
    }
    if remaining_actual.len() != remaining_expected.len() {
        return false;
    }
    let mut used_expected = BTreeSet::new();
    for (u_act, e_act) in &remaining_actual {
        let matched = remaining_expected.iter().find(|(u_exp, e_exp)| {
            !used_expected.contains(*u_exp)
                && *e_exp == e_act
                && reg.conversion_factor(u_act, u_exp).is_some()
        });
        let Some((u_exp, _)) = matched else {
            return false;
        };
        used_expected.insert(u_exp.clone());
    }
    true
}

pub fn compile_dynamics_checked(
    view: &dyn WorldView,
    bundle: &MechanismBundle,
) -> LoResult<(Option<CompiledDynamics>, Vec<StockKey>)> {
    if bundle.flow_templates.is_empty() {
        return Ok((None, Vec::new()));
    }
    let reg = build_dimension_registry(bundle)?;
    let time_unit = &bundle.clock.time_unit;
    // Run open dimensional check BEFORE invoking ODE compiler so incompatible base units always yield 422 dimension_unit_mismatch.
    for ft in &bundle.flow_templates {
        let rate_dim = DimensionVector::parse(&ft.rate_unit).map_err(map_spi_dim_err)?;
        reg.validate_dimension(&rate_dim).map_err(map_spi_dim_err)?;
        for ep in [&ft.inflow, &ft.outflow].into_iter().flatten() {
            let stock_unit = bundle
                .dimensions
                .property_units
                .get(&ep.stock)
                .map(String::as_str);
            if let Some(su) = stock_unit {
                let expected_rate_unit = format!("{su}/{time_unit}");
                let expected_dim =
                    DimensionVector::parse(&expected_rate_unit).map_err(map_spi_dim_err)?;
                reg.validate_dimension(&expected_dim)
                    .map_err(map_spi_dim_err)?;
                if !dimensions_commensurable(&reg, &rate_dim, &expected_dim) {
                    return Err(LoError::Structured {
                        status: 422,
                        code: "dimension_unit_mismatch".into(),
                        message: format!(
                            "flow template '{}' rate_unit '{}' is incompatible with stock '{}' unit '{su}' per '{time_unit}'",
                            ft.id, ft.rate_unit, ep.stock
                        ),
                        details: serde_json::json!({
                            "pointer": "/horizon/ode_solver_id",
                            "flow_id": ft.id,
                            "expected": expected_rate_unit,
                            "actual": ft.rate_unit
                        }),
                    });
                }
            }
        }
    }

    let kernel = Rk4HybridDynamicsKernel;
    let compiled = kernel
        .compile_from_view(view, &bundle.flow_templates, &bundle.threshold_rules)
        .map_err(map_spi_dim_err)?;
    let mut keys = BTreeSet::new();
    for f in &compiled.flows {
        if let Some(k) = &f.inflow {
            keys.insert(k.clone());
        }
        if let Some(k) = &f.outflow {
            keys.insert(k.clone());
        }
    }
    for b in &bundle.stock_boundaries {
        for ent in view.entities_of_type(&b.entity_type) {
            keys.insert(StockKey {
                entity: ent,
                property: b.stock.clone(),
            });
        }
    }
    for ch in &compiled.delay_chains {
        for sk in &ch.stage_keys {
            keys.insert(sk.clone());
        }
    }
    Ok((Some(compiled), keys.into_iter().collect()))
}

pub fn map_spi_dim_err(err: SpiError) -> LoError {
    match err {
        SpiError::InvalidDimension(msg) => LoError::Structured {
            status: 422,
            code: "dimension_unit_mismatch".into(),
            message: msg,
            details: serde_json::json!({ "pointer": "/horizon/ode_solver_id" }),
        },
        SpiError::UnitMismatch {
            expected,
            actual,
            context,
        } => LoError::Structured {
            status: 422,
            code: "dimension_unit_mismatch".into(),
            message: format!("unit mismatch in {context}: expected '{expected}', got '{actual}'"),
            details: serde_json::json!({
                "pointer": "/horizon/ode_solver_id",
                "expected": expected,
                "actual": actual,
            }),
        },
        SpiError::BudgetExhausted(msg) => LoError::Structured {
            status: 429,
            code: "ode_budget_exhausted".into(),
            message: msg,
            details: serde_json::json!({ "pointer": "/horizon/max_substeps" }),
        },
        SpiError::AdmissionDenied(msg) => LoError::Structured {
            status: 422,
            code: "hard_constraint_unsat".into(),
            message: msg,
            details: serde_json::json!({ "pointer": "/horizon" }),
        },
        other => lo_bad_req(
            "/mechanisms",
            "invalid_mechanisms_bundle",
            other.to_string(),
            "valid MechanismBundle",
        ),
    }
}
