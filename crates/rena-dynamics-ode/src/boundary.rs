use crate::compiler::{expand_prop_with_entity_ns, local_name};
use crate::expr_eval::safe_clamp;
use rena_world_spi::{
    BoundaryKind, BoundedStockSpec, CompiledStockBoundary, PrefixMap, SpiError, SpiResult,
    StockKey, WorldView,
};
use std::collections::{BTreeMap, BTreeSet};

pub fn compile_stock_boundaries(
    view: &dyn WorldView,
    specs: &[BoundedStockSpec],
    prefixes: &PrefixMap,
    entity_scalars: &BTreeMap<String, BTreeMap<String, f64>>,
    stock_keys_set: &mut BTreeSet<StockKey>,
) -> SpiResult<BTreeMap<StockKey, CompiledStockBoundary>> {
    let mut out = BTreeMap::new();
    for spec in specs {
        if spec.min.is_none() && spec.max.is_none() {
            return Err(SpiError::InvalidDimension(format!(
                "stock boundary on {}.{}: requires at least one bound",
                spec.entity_type, spec.stock
            )));
        }
        let mut entities = view.entities_of_type(&spec.entity_type);
        entities.sort();
        entities.dedup();
        for ent in entities {
            let expanded_prop = expand_prop_with_entity_ns(prefixes, &ent, &spec.stock);
            let mut matched_key = StockKey {
                entity: ent.clone(),
                property: expanded_prop.clone(),
            };
            if !stock_keys_set.contains(&matched_key) {
                if let Some(existing) = stock_keys_set
                    .iter()
                    .find(|k| k.entity == ent && local_name(&k.property) == local_name(&spec.stock))
                {
                    matched_key = existing.clone();
                } else if let Some(props) = entity_scalars.get(&ent) {
                    if let Some((actual_prop, _)) = props
                        .iter()
                        .find(|(p, _)| local_name(p) == local_name(&spec.stock))
                    {
                        matched_key = StockKey {
                            entity: ent.clone(),
                            property: actual_prop.clone(),
                        };
                        stock_keys_set.insert(matched_key.clone());
                    }
                }
            }
            if out.contains_key(&matched_key) {
                return Err(SpiError::ParseError(format!(
                    "duplicate stock boundary for {}.{}",
                    matched_key.entity, matched_key.property
                )));
            }
            out.insert(
                matched_key,
                CompiledStockBoundary {
                    min: spec.min,
                    max: spec.max,
                    kind: spec.kind,
                },
            );
        }
    }
    Ok(out)
}

pub fn check_strict_invariants(
    boundaries: &BTreeMap<StockKey, CompiledStockBoundary>,
    stocks: &BTreeMap<StockKey, f64>,
) -> SpiResult<()> {
    for (key, bound) in boundaries {
        if bound.kind != BoundaryKind::StrictInvariant {
            continue;
        }
        let Some(&val) = stocks.get(key) else {
            continue;
        };
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "StrictInvariant stock {}.{} is non-finite: {val}",
                key.entity, key.property
            )));
        }
        if let Some(lo) = bound.min {
            if val < lo {
                return Err(SpiError::AdmissionDenied(format!(
                    "StrictInvariant violation on {}.{}: value {val} < min {lo}",
                    key.entity, key.property
                )));
            }
        }
        if let Some(hi) = bound.max {
            if val > hi {
                return Err(SpiError::AdmissionDenied(format!(
                    "StrictInvariant violation on {}.{}: value {val} > max {hi}",
                    key.entity, key.property
                )));
            }
        }
    }
    Ok(())
}

pub fn gate_depletion_derivatives(
    boundaries: &BTreeMap<StockKey, CompiledStockBoundary>,
    stocks: &BTreeMap<StockKey, f64>,
    derivs: &mut BTreeMap<StockKey, f64>,
) {
    for (key, bound) in boundaries {
        if bound.kind != BoundaryKind::DepletionOrSaturation {
            continue;
        }
        let Some(&val) = stocks.get(key) else {
            continue;
        };
        let Some(dy) = derivs.get_mut(key) else {
            continue;
        };
        if bound.min.is_some_and(|lo| val <= lo) && *dy < 0.0 {
            *dy = 0.0;
        }
        if bound.max.is_some_and(|hi| val >= hi) && *dy > 0.0 {
            *dy = 0.0;
        }
    }
}

pub fn clamp_depletion_stocks(
    boundaries: &BTreeMap<StockKey, CompiledStockBoundary>,
    stocks: &mut BTreeMap<StockKey, f64>,
) -> SpiResult<()> {
    for (key, bound) in boundaries {
        if bound.kind != BoundaryKind::DepletionOrSaturation {
            continue;
        }
        let Some(val) = stocks.get_mut(key) else {
            continue;
        };
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "DepletionOrSaturation stock {}.{} is non-finite: {val}",
                key.entity, key.property
            )));
        }
        match (bound.min, bound.max) {
            (Some(lo), Some(hi)) => {
                *val = safe_clamp(*val, lo, hi, "DepletionOrSaturation")?;
            }
            (Some(lo), None) => {
                if !lo.is_finite() {
                    return Err(SpiError::NonFiniteNumber("non-finite min bound".into()));
                }
                if *val < lo {
                    *val = lo;
                }
            }
            (None, Some(hi)) => {
                if !hi.is_finite() {
                    return Err(SpiError::NonFiniteNumber("non-finite max bound".into()));
                }
                if *val > hi {
                    *val = hi;
                }
            }
            (None, None) => {}
        }
    }
    Ok(())
}
