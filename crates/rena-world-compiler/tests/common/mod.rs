#![allow(dead_code, unused_imports)]

pub mod narrative_actions;
pub mod narrative_anchors;
pub mod narrative_compile;
pub mod narrative_emit;
pub mod narrative_model;

pub use narrative_compile::{compile_narrative_mutation, compile_narrative_world};
pub use narrative_model::{
    NarrativeActorSpec, NarrativeLocationSpec, NarrativeRelationshipSpec, NarrativeWorldDraft,
    NarrativeWorldMutation, NARRATIVE_MUTATION_CONTRACT_V1, NARRATIVE_WORLD_CONTRACT_V1,
};

use rena_world_spi::{SpiError, SpiResult};

pub fn fmt_double(v: f64) -> String {
    if !v.is_finite() {
        return "0.0".into();
    }
    let s = format!("{v}");
    if s.contains('.') || s.contains('e') || s.contains('E') {
        s
    } else {
        format!("{s}.0")
    }
}

pub fn validate_local_ident(raw: &str, ctx: &str) -> SpiResult<()> {
    if raw.is_empty()
        || !raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(SpiError::ParseError(format!(
            "invalid {ctx} identifier '{raw}'"
        )));
    }
    Ok(())
}
