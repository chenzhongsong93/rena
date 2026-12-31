use rena_world_spi::{CrossingDirection, EventKey, SpiResult, ThresholdState};

/// Returns true iff `margin` lies strictly on the safe side before threshold crossing.
/// Extracted directly from `crates/rena-causal-volume/src/solver.rs::safe_side`.
pub fn safe_side(direction: CrossingDirection, value: f64, limit: f64) -> bool {
    match direction {
        CrossingDirection::DownInclusive => value > limit,
        CrossingDirection::UpInclusive => value < limit,
    }
}

/// Safe-side check using signed margin where `> 0` is strictly inside safe region
/// and `<= 0` indicates boundary reached or crossed (consistent for both `DownInclusive` and `UpInclusive`).
pub fn safe_margin(margin: f64) -> bool {
    margin > 0.0
}

/// Evaluates whether a continuous interval step from `prev_margin` to `next_margin`
/// causes an armed threshold detector to cross from safe side into the event region.
pub fn check_crossing(state: &ThresholdState, prev_margin: f64, next_margin: f64) -> bool {
    state.armed && safe_margin(prev_margin) && !safe_margin(next_margin)
}

/// Updates threshold detector state after crossing an interval without spurious re-firing.
pub fn advance_threshold_state(
    boundary_id: &str,
    threshold_id: &str,
    state: &mut ThresholdState,
    prev_margin: f64,
    next_margin: f64,
) -> SpiResult<Option<EventKey>> {
    let crossed = check_crossing(state, prev_margin, next_margin);
    let key = if crossed {
        state.ordinal = state.ordinal.saturating_add(1);
        Some(EventKey {
            boundary_id: boundary_id.to_string(),
            threshold_id: threshold_id.to_string(),
            crossing_ordinal: state.ordinal,
        })
    } else {
        None
    };
    state.last_value = next_margin;
    state.armed = safe_margin(next_margin);
    Ok(key)
}
