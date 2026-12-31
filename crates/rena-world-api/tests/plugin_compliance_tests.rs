use rena_world_api::plugin_spi::{
    PluginError, PluginKind, PluginRegistry, RenaPlugin, PLUGIN_CONTRACT_V1,
};
use rena_world_api::{
    PointwiseCalibratedPolicy, ProgressiveWorldCompiler, RuleBaselinePolicy,
    UtilityLookaheadPolicy, WorldEngine,
};
use std::collections::BTreeSet;

#[test]
fn memory_and_rdf_engines_register_all_l5b_capability_plugins_cleanly() {
    let mem_engine = WorldEngine::open_memory();
    let mut mem_reg = PluginRegistry::new();
    mem_engine
        .register_capability_plugins(&mut mem_reg)
        .expect("memory capability plugins register cleanly");
    mem_reg
        .validate_dependencies()
        .expect("memory capability plugin dependencies satisfied");

    let mem_entries = mem_reg.list_plugins();
    assert_eq!(mem_entries.len(), 9);
    let mem_ids: BTreeSet<String> = mem_entries.iter().map(|e| e.manifest.id.clone()).collect();
    for expected in [
        "rena.store.memory",
        "rena.dynamics.ode",
        "rena.epistemic.truth4",
        "rena.epistemic.grounder",
        "rena.planner.beam",
        "rena.policy.utility-lookahead",
        "rena.policy.rule-baseline",
        "rena.policy.pointwise-calibrated",
        "rena.compiler.progressive",
    ] {
        assert!(mem_ids.contains(expected), "missing plugin {expected}");
    }
    for entry in &mem_entries {
        assert_eq!(entry.manifest.contract, PLUGIN_CONTRACT_V1);
        assert_eq!(entry.manifest.kind, PluginKind::Capability);
        assert!(entry.health.is_ready());
        assert!(entry.manifest.validate().is_ok());
    }

    // `plugin_manifests()` must match registry inventory identically.
    let via_helper: BTreeSet<String> = mem_engine
        .plugin_manifests()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(via_helper, mem_ids);

    // RDF engine replaces `rena.store.memory` with `rena.store.rdf` while keeping all other L5b plugins.
    let rdf_engine = WorldEngine::open_rdf_memory();
    let mut rdf_reg = PluginRegistry::new();
    rdf_engine
        .register_capability_plugins(&mut rdf_reg)
        .expect("rdf capability plugins register cleanly");
    rdf_reg
        .validate_dependencies()
        .expect("rdf capability plugin dependencies satisfied");
    assert!(rdf_reg.get_manifest("rena.store.rdf").is_some());
    assert!(rdf_reg.get_manifest("rena.store.memory").is_none());

    // Standalone policy/compiler structs conform directly to RenaPlugin (`SafeTlsLlmPolicy` lives in `rena-world-policy-llm`).
    assert_eq!(
        UtilityLookaheadPolicy::default().manifest().id,
        "rena.policy.utility-lookahead"
    );
    assert_eq!(
        RuleBaselinePolicy::default().manifest().id,
        "rena.policy.rule-baseline"
    );
    assert_eq!(
        PointwiseCalibratedPolicy::default().manifest().id,
        "rena.policy.pointwise-calibrated"
    );
    assert_eq!(
        ProgressiveWorldCompiler.manifest().id,
        "rena.compiler.progressive"
    );

    // Re-registering the same engine plugins into the same registry is rejected atomically.
    let dup = rdf_engine.register_capability_plugins(&mut rdf_reg);
    assert!(matches!(dup, Err(PluginError::DuplicatePluginId(_))));
}
