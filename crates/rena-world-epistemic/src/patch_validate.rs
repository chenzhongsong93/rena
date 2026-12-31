use rena_world_spi::{DimensionVector, MechanismPatch, PatchValidationReport, SpiResult};

pub(crate) fn validate_patch_impl(patch: &MechanismPatch) -> SpiResult<PatchValidationReport> {
    let mut diagnostics = Vec::new();
    for (prop, unit) in &patch.added_property_units {
        if let Err(e) = DimensionVector::parse(unit) {
            diagnostics.push(format!("property_unit '{prop}' invalid unit '{unit}': {e}"));
        }
    }
    for flow in &patch.added_flows {
        if let Err(e) = DimensionVector::parse(&flow.rate_unit) {
            diagnostics.push(format!("flow '{}' invalid rate_unit: {e}", flow.id));
        }
        if flow.rate_expression.trim().is_empty() {
            diagnostics.push(format!("flow '{}' has empty rate_expression", flow.id));
        }
    }
    for rule in &patch.added_thresholds {
        if rule.condition.trim().is_empty() {
            diagnostics.push(format!("threshold '{}' has empty condition", rule.id));
        }
        if rule.emit_event.trim().is_empty() {
            diagnostics.push(format!("threshold '{}' has empty emit_event", rule.id));
        }
    }
    for act in &patch.added_actions {
        if act.id.trim().is_empty() {
            diagnostics.push("added action schema has empty id".into());
        }
        if act.preconditions.iter().any(|p| p.trim().is_empty()) {
            diagnostics.push(format!("action '{}' contains empty precondition", act.id));
        }
        for p in &act.parameters {
            if let Some(u) = &p.unit {
                if let Err(e) = DimensionVector::parse(u) {
                    diagnostics.push(format!(
                        "action '{}' param '{}' invalid unit '{u}': {e}",
                        act.id, p.name
                    ));
                }
            }
            if let Some(dom) = &p.domain {
                if let Err(e) = dom.enumerate(64) {
                    diagnostics.push(format!(
                        "action '{}' param '{}' invalid domain: {e}",
                        act.id, p.name
                    ));
                }
            }
        }
    }
    Ok(PatchValidationReport {
        patch_id: patch.patch_id.clone(),
        accepted: diagnostics.is_empty(),
        diagnostics,
        trajectory_diff: None,
    })
}
