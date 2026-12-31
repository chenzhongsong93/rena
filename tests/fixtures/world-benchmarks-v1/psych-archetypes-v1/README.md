# Novel Psychological Archetypes (`WP-P1-1`)

Human-readable companion fixtures for `crates/rena-dynamics-ode/src/archetypes.rs` (`DEC-007` / `DEC-013` / `RENA-SD-NEW-05`):

1. `suspicion-escalation.ttl` — initial actor state (`ps:Agent`) for `suspicion_escalation_archetype()` (`st:ReinforcingLoop` with `delay1` + `exp`, `CalibrationSource::ArchetypeDefault`).
2. `stress-resilience.ttl` — initial actor state (`ps:Character`) for `stress_resilience_archetype()` (`st:BalancingLoop` with `delay3` + `ln` + `sqrt` + `pow`, `CalibrationSource::ArchetypeDefault`).

> Scientific integrity note (`DEC-001` / `DEC-007`): Parameters use `ArchetypeDefault` with explicit `sensitivity_band` bounds for mechanistic counterfactual wind-tunnel simulation, not empirical causal identification.
