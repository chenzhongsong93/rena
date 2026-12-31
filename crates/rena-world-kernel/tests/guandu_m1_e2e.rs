use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::term::{NamedNode, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{DiskDataset, MemoryDataset};
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_kernel::{FiniteValueAdmissionHook, WorldKernel};
use rena_world_spi::{
    events_graph_iri, state_graph_iri, ActionArgValue, ActionInvocation, IntegrationBudget,
    MechanismBundle, SpiError, Truth4, WorldStore,
};
use rena_world_store_mem::MemoryWorldStore;
use rena_world_store_rdf::RdfWorldStore;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Deserialize)]
struct ScenariosFile {
    scenarios: Vec<ScenarioEntry>,
}

#[derive(Deserialize)]
struct ScenarioEntry {
    id: String,
    #[serde(default)]
    initial_overrides: BTreeMap<String, f64>,
    #[serde(default)]
    entity_map: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct OracleFile {
    independent_math_checks: OracleChecks,
}

#[derive(Deserialize)]
struct OracleChecks {
    #[serde(rename = "S1_canon_wuchao_raid")]
    s1: S1Oracle,
    #[serde(rename = "S2_counterfactual_jushou_reinforce")]
    s2: S2Oracle,
}

#[derive(Deserialize)]
struct S1Oracle {
    at_day_2_before_raid_yangwu_grain: f64,
    expected_famine_panic_day: f64,
}

#[derive(Deserialize)]
struct S2Oracle {
    expected_famine_panic_day_if_cut_at_day_1: f64,
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1")
}

fn load_fixtures() -> (String, MechanismBundle, ScenariosFile, OracleFile) {
    let dir = fixture_dir();
    let ttl = std::fs::read_to_string(dir.join("world.ttl")).unwrap();
    let mech_raw = std::fs::read_to_string(dir.join("mechanisms.json")).unwrap();
    let mech: MechanismBundle = serde_json::from_str(&mech_raw).unwrap();
    let scen: ScenariosFile =
        serde_json::from_str(&std::fs::read_to_string(dir.join("scenarios.json")).unwrap())
            .unwrap();
    let oracle: OracleFile =
        serde_json::from_str(&std::fs::read_to_string(dir.join("oracle.json")).unwrap()).unwrap();
    (ttl, mech, scen, oracle)
}

fn make_kernel(store: Arc<dyn WorldStore>) -> WorldKernel {
    WorldKernel::new(
        store,
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    )
    .with_hook(Arc::new(FiniteValueAdmissionHook))
}

fn read_prop_str(view: &dyn rena_world_spi::WorldView, subj: &str, pred: &str) -> String {
    match view.object_values(subj, pred).first() {
        Some(Term::NamedNode(n)) => n.0.clone(),
        Some(Term::Literal(l)) => l.lexical.clone(),
        other => panic!("unexpected object for {subj} {pred}: {other:?}"),
    }
}

fn read_prop_f64(view: &dyn rena_world_spi::WorldView, subj: &str, pred: &str) -> f64 {
    read_prop_str(view, subj, pred).parse::<f64>().unwrap()
}

fn anonymize_source(src: &str, entity_map: &BTreeMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = entity_map
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for (k, v) in [
        ("gd:Claim_WuchaoWeaklyGuarded", "iso:Claim_Hub7Weak"),
        ("gd:Claim_WuchaoSafe", "iso:Claim_Hub7Safe"),
        ("gd:Ep_YuanShao_Safe", "iso:Ep_B_Safe"),
        ("gd:Ep_XuYou_Weak", "iso:Ep_K_Weak"),
        ("gd:Ep_CaoCao_WuchaoUnknown", "iso:Ep_A_Unknown"),
        ("gd:Ep_ZhangHe_Suspects", "iso:Ep_Z_Suspects"),
        ("Cao Cao Forces", "Alpha Forces"),
        ("Yuan Shao Forces", "Beta Forces"),
    ] {
        pairs.push((k.to_string(), v.to_string()));
    }
    pairs.sort_by_key(|b| std::cmp::Reverse(b.0.len()));
    let mut out = src
        .replace(
            "@prefix gd: <urn:rena:benchmark:guandu:> .",
            "@prefix iso: <urn:rena:benchmark:iso:> .",
        )
        .replace("urn:rena:benchmark:guandu:", "urn:rena:benchmark:iso:")
        .replace("guandu-supply-v1", "iso-supply-v1");
    for (k, v) in &pairs {
        out = out.replace(k.as_str(), v.as_str());
    }
    out.replace("gd:", "iso:")
}

fn run_s1_on_kernel(
    kernel: &WorldKernel,
    world: &str,
    branch: &str,
    bundle: &MechanismBundle,
    oracle: &OracleFile,
) {
    let budget = IntegrationBudget {
        dt: bundle.clock.integration_dt,
        ..IntegrationBudget::default()
    };

    // Pre-intel RaidDepot must fail cleanly and never appear in grounded offers.
    let pre_offers = kernel
        .ground_actions_for(
            &world.into(),
            &branch.into(),
            &"gd:CaoFaction".into(),
            &bundle.action_schemas,
        )
        .unwrap();
    assert!(!pre_offers.iter().any(|o| o.schema_id == "RaidDepot"));
    let early_raid = kernel
        .apply_action_step(
            &world.into(),
            &branch.into(),
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("gd:CaoFaction".into()),
                    ),
                    (
                        "depot".into(),
                        ActionArgValue::Symbol("gd:WuchaoDepot".into()),
                    ),
                    ("strike_force".into(), ActionArgValue::Number(5000.0)),
                ]),
            },
            &bundle.action_schemas,
            "s1-early-raid",
        )
        .unwrap_err();
    assert!(matches!(early_raid, SpiError::PreconditionFailed(_)));

    // Day 0 -> Day 1: DeliverIntel from XuYou to CaoCao.
    kernel
        .advance_continuous(
            &world.into(),
            &branch.into(),
            1.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s1-d0-1",
        )
        .unwrap();
    kernel
        .apply_action_step(
            &world.into(),
            &branch.into(),
            &ActionInvocation {
                schema_id: "DeliverIntel".into(),
                actor: "gd:XuYou".into(),
                args: BTreeMap::from([
                    ("sender".into(), ActionArgValue::Symbol("gd:XuYou".into())),
                    (
                        "recipient".into(),
                        ActionArgValue::Symbol("gd:CaoCao".into()),
                    ),
                    (
                        "claim".into(),
                        ActionArgValue::Symbol("gd:Claim_WuchaoWeaklyGuarded".into()),
                    ),
                    ("asserted_truth".into(), ActionArgValue::Truth(Truth4::True)),
                ]),
            },
            &bundle.action_schemas,
            "s1-intel",
        )
        .unwrap();

    // Day 1 -> Day 2: check YuanYangwuCamp grain == 20000.0, then RaidDepot!
    kernel
        .advance_continuous(
            &world.into(),
            &branch.into(),
            1.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s1-d1-2",
        )
        .unwrap();
    let v2 = kernel.snapshot(&world.into(), &branch.into()).unwrap();
    let g2 = read_prop_f64(v2.as_ref(), "gd:YuanYangwuCamp", "gd:grainStock");
    assert!(
        (g2 - oracle
            .independent_math_checks
            .s1
            .at_day_2_before_raid_yangwu_grain)
            .abs()
            < 1e-4,
        "day 2 grain mismatch: {g2}"
    );

    kernel
        .apply_action_step(
            &world.into(),
            &branch.into(),
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("gd:CaoFaction".into()),
                    ),
                    (
                        "depot".into(),
                        ActionArgValue::Symbol("gd:WuchaoDepot".into()),
                    ),
                    ("strike_force".into(), ActionArgValue::Number(5000.0)),
                ]),
            },
            &bundle.action_schemas,
            "s1-raid",
        )
        .unwrap();
    let after_raid = kernel.snapshot(&world.into(), &branch.into()).unwrap();
    assert!(read_prop_f64(after_raid.as_ref(), "gd:WuchaoDepot", "gd:grainStock").abs() < 1e-6);
    assert_eq!(
        read_prop_str(after_raid.as_ref(), "gd:Route_WuchaoToYangwu", "gd:status"),
        "urn:rena:benchmark:guandu:Blocked"
    );

    // Day 2 -> Day 12: auto-triggers FaminePanic at t=9.0 and decays morale to 54.0 by t=12.0.
    let adv = kernel
        .advance_continuous(
            &world.into(),
            &branch.into(),
            10.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s1-d2-12",
        )
        .unwrap();
    let panic = adv
        .triggered
        .iter()
        .find(|t| t.emit_event == "gd:FaminePanic")
        .expect("expected gd:FaminePanic");
    assert!(
        (panic.crossing_time - oracle.independent_math_checks.s1.expected_famine_panic_day).abs()
            < 1e-4,
        "panic day mismatch: {}",
        panic.crossing_time
    );

    let v12 = kernel.snapshot(&world.into(), &branch.into()).unwrap();
    assert_eq!(
        read_prop_str(v12.as_ref(), "gd:YuanYangwuCamp", "gd:moraleState"),
        "urn:rena:benchmark:guandu:Panicking"
    );
    let morale12 = read_prop_f64(v12.as_ref(), "gd:YuanYangwuCamp", "gd:morale");
    assert!(
        (morale12 - 54.0).abs() < 1e-3,
        "morale at day 12 mismatch: {morale12}"
    );

    // DefectOnPanic dynamically unlocks once moraleState transitions to Panicking.
    let late_offers = kernel
        .ground_actions_for(
            &world.into(),
            &branch.into(),
            &"gd:CaoFaction".into(),
            &bundle.action_schemas,
        )
        .unwrap();
    assert!(late_offers.iter().any(|o| o.schema_id == "DefectOnPanic"));
}

#[test]
fn guandu_m1_s1_dual_store_epistemic_isolation_and_post_panic_defect() {
    let (ttl_true, bundle, _scen, oracle) = load_fixtures();
    let ttl_false = ttl_true.replacen("cog:worldTruth \"T\"", "cog:worldTruth \"F\"", 1);

    // Byte-identical projection regardless of secret worldTruth.
    let st_t = Arc::new(MemoryWorldStore::new());
    let st_f = Arc::new(MemoryWorldStore::new());
    st_t.init_branch_from_turtle("gd", "main", ttl_true.as_bytes(), Some(bundle.clone()))
        .unwrap();
    st_f.init_branch_from_turtle("gd", "main", ttl_false.as_bytes(), Some(bundle.clone()))
        .unwrap();
    let kt = make_kernel(st_t.clone());
    let kf = make_kernel(st_f.clone());
    assert_eq!(
        serde_json::to_string(
            &kt.project_actor_view(&"gd".into(), &"main".into(), &"gd:CaoCao".into())
                .unwrap()
        )
        .unwrap(),
        serde_json::to_string(
            &kf.project_actor_view(&"gd".into(), &"main".into(), &"gd:CaoCao".into())
                .unwrap()
        )
        .unwrap(),
    );

    // Dual-run S1 on MemoryWorldStore & RdfWorldStore<MemoryDataset>.
    run_s1_on_kernel(&kt, "gd", "main", &bundle, &oracle);

    let rdf_mem = Arc::new(RdfWorldStore::new(Arc::new(MemoryDataset::new(1))));
    rdf_mem
        .init_branch_from_turtle("gd", "main", ttl_true.as_bytes(), Some(bundle.clone()))
        .unwrap();
    let k_rdf = make_kernel(rdf_mem.clone());
    run_s1_on_kernel(&k_rdf, "gd", "main", &bundle, &oracle);
}

#[test]
fn guandu_m1_s2_counterfactual_and_s3_isomorphic_anti_memorization() {
    let (ttl, bundle, scen, oracle) = load_fixtures();
    let s2 = scen
        .scenarios
        .iter()
        .find(|s| s.id == "S2_counterfactual_jushou_reinforce")
        .unwrap();
    let s3 = scen
        .scenarios
        .iter()
        .find(|s| s.id == "S3_isomorphic_anonymized")
        .unwrap();

    // S2 Counterfactual on MemoryWorldStore.
    let mem = Arc::new(MemoryWorldStore::new());
    mem.init_branch_from_turtle("s2", "main", ttl.as_bytes(), Some(bundle.clone()))
        .unwrap();
    for (k, val) in &s2.initial_overrides {
        let (ent, prop) = k.split_once('.').unwrap();
        mem.overwrite_double_property(
            "s2",
            "main",
            &format!("gd:{ent}"),
            &format!("gd:{prop}"),
            *val,
        )
        .unwrap();
    }
    let k2 = make_kernel(mem);
    let budget = IntegrationBudget {
        dt: bundle.clock.integration_dt,
        ..IntegrationBudget::default()
    };

    k2.apply_action_step(
        &"s2".into(),
        &"main".into(),
        &ActionInvocation {
            schema_id: "DeliverIntel".into(),
            actor: "gd:XuYou".into(),
            args: BTreeMap::from([
                ("sender".into(), ActionArgValue::Symbol("gd:XuYou".into())),
                (
                    "recipient".into(),
                    ActionArgValue::Symbol("gd:CaoCao".into()),
                ),
                (
                    "claim".into(),
                    ActionArgValue::Symbol("gd:Claim_WuchaoWeaklyGuarded".into()),
                ),
                ("asserted_truth".into(), ActionArgValue::Truth(Truth4::True)),
            ]),
        },
        &bundle.action_schemas,
        "s2-intel",
    )
    .unwrap();

    // Reinforced garrison must defeat canonical 5000-troop raid even with intel!
    let raid_err = k2
        .apply_action_step(
            &"s2".into(),
            &"main".into(),
            &ActionInvocation {
                schema_id: "RaidDepot".into(),
                actor: "gd:CaoFaction".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("gd:CaoFaction".into()),
                    ),
                    (
                        "depot".into(),
                        ActionArgValue::Symbol("gd:WuchaoDepot".into()),
                    ),
                    ("strike_force".into(), ActionArgValue::Number(5000.0)),
                ]),
            },
            &bundle.action_schemas,
            "s2-raid-fail",
        )
        .unwrap_err();
    assert!(matches!(raid_err, SpiError::PreconditionFailed(_)));

    // BlockRoute at day 1.0 causes panic at t=10.125!
    k2.advance_continuous(
        &"s2".into(),
        &"main".into(),
        1.0,
        &bundle.flow_templates,
        &bundle.threshold_rules,
        &budget,
        "s2-d0-1",
    )
    .unwrap();
    k2.apply_action_step(
        &"s2".into(),
        &"main".into(),
        &ActionInvocation {
            schema_id: "BlockRoute".into(),
            actor: "gd:CaoFaction".into(),
            args: BTreeMap::from([
                (
                    "actor".into(),
                    ActionArgValue::Symbol("gd:CaoFaction".into()),
                ),
                (
                    "route".into(),
                    ActionArgValue::Symbol("gd:Route_WuchaoToYangwu".into()),
                ),
                ("interdiction_force".into(), ActionArgValue::Number(3000.0)),
            ]),
        },
        &bundle.action_schemas,
        "s2-block",
    )
    .unwrap();
    let adv2 = k2
        .advance_continuous(
            &"s2".into(),
            &"main".into(),
            14.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s2-d1-15",
        )
        .unwrap();
    let s2_panic = adv2
        .triggered
        .iter()
        .find(|t| t.emit_event == "gd:FaminePanic")
        .unwrap();
    assert!(
        (s2_panic.crossing_time
            - oracle
                .independent_math_checks
                .s2
                .expected_famine_panic_day_if_cut_at_day_1)
            .abs()
            < 1e-4,
        "S2 panic day mismatch: {}",
        s2_panic.crossing_time
    );

    // S3 Anonymized Isomorphic Twin (zero Three-Kingdoms surface strings).
    let dir = fixture_dir();
    let mech_raw = std::fs::read_to_string(dir.join("mechanisms.json")).unwrap();
    let iso_ttl = anonymize_source(&ttl, &s3.entity_map);
    let iso_mech_raw = anonymize_source(&mech_raw, &s3.entity_map);
    for forbidden in ["guandu", "Wuchao", "Yangwu", "Cao", "Yuan", "XuYou"] {
        assert!(
            !iso_ttl.contains(forbidden),
            "leaked '{forbidden}' into iso TTL"
        );
        assert!(
            !iso_mech_raw.contains(forbidden),
            "leaked '{forbidden}' into iso mechanisms"
        );
    }
    let iso_bundle: MechanismBundle = serde_json::from_str(&iso_mech_raw).unwrap();

    let mem_s3 = Arc::new(MemoryWorldStore::new());
    mem_s3
        .init_branch_from_turtle("s3", "main", iso_ttl.as_bytes(), Some(iso_bundle.clone()))
        .unwrap();
    for (k, val) in &s3.initial_overrides {
        let (ent, prop) = k.split_once('.').unwrap();
        mem_s3
            .overwrite_double_property("s3", "main", ent, &format!("iso:{prop}"), *val)
            .unwrap();
    }
    let k3 = make_kernel(mem_s3);
    k3.advance_continuous(
        &"s3".into(),
        &"main".into(),
        1.0,
        &iso_bundle.flow_templates,
        &iso_bundle.threshold_rules,
        &budget,
        "s3-d0-1",
    )
    .unwrap();
    k3.apply_action_step(
        &"s3".into(),
        &"main".into(),
        &ActionInvocation {
            schema_id: "BlockRoute".into(),
            actor: "iso:Faction_Alpha".into(),
            args: BTreeMap::from([
                (
                    "actor".into(),
                    ActionArgValue::Symbol("iso:Faction_Alpha".into()),
                ),
                (
                    "route".into(),
                    ActionArgValue::Symbol("iso:Corridor_L1".into()),
                ),
                ("interdiction_force".into(), ActionArgValue::Number(3000.0)),
            ]),
        },
        &iso_bundle.action_schemas,
        "s3-block",
    )
    .unwrap();
    let adv3 = k3
        .advance_continuous(
            &"s3".into(),
            &"main".into(),
            14.0,
            &iso_bundle.flow_templates,
            &iso_bundle.threshold_rules,
            &budget,
            "s3-d1-15",
        )
        .unwrap();
    let s3_panic = adv3
        .triggered
        .iter()
        .find(|t| t.emit_event == "iso:FaminePanic")
        .unwrap();
    assert!(
        (s3_panic.crossing_time
            - oracle
                .independent_math_checks
                .s2
                .expected_famine_panic_day_if_cut_at_day_1)
            .abs()
            < 1e-4,
        "S3 panic day mismatch: {}",
        s3_panic.crossing_time
    );
}

#[test]
fn guandu_m1_fork_three_branches_and_native_sparql_readback_plus_disk_reopen() {
    let (ttl, bundle, scen, oracle) = load_fixtures();
    let s2 = scen
        .scenarios
        .iter()
        .find(|s| s.id == "S2_counterfactual_jushou_reinforce")
        .unwrap();
    let budget = IntegrationBudget {
        dt: bundle.clock.integration_dt,
        ..IntegrationBudget::default()
    };

    let ds = Arc::new(MemoryDataset::new(1));
    let rdf_store = Arc::new(RdfWorldStore::new(ds.clone()));
    rdf_store
        .init_branch_from_turtle("guandu", "main", ttl.as_bytes(), Some(bundle.clone()))
        .unwrap();

    let kernel = make_kernel(rdf_store.clone());
    kernel
        .fork_branch(&"guandu".into(), &"main".into(), &"branch_wait".into())
        .unwrap();
    kernel
        .fork_branch(&"guandu".into(), &"main".into(), &"branch_s1_raid".into())
        .unwrap();
    kernel
        .fork_branch(&"guandu".into(), &"main".into(), &"branch_s2_block".into())
        .unwrap();

    // Apply S2 initial overrides solely onto branch_s2_block.
    for (k, val) in &s2.initial_overrides {
        let (ent, prop) = k.split_once('.').unwrap();
        rdf_store
            .overwrite_double_property(
                "guandu",
                "branch_s2_block",
                &format!("gd:{ent}"),
                &format!("gd:{prop}"),
                *val,
            )
            .unwrap();
    }

    // 1. Wait branch stays open & calm over 12 days.
    kernel
        .advance_continuous(
            &"guandu".into(),
            &"branch_wait".into(),
            12.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "wait",
        )
        .unwrap();

    // 2. S1 branch runs canon raid.
    run_s1_on_kernel(&kernel, "guandu", "branch_s1_raid", &bundle, &oracle);

    // 3. S2 branch runs counterfactual BlockRoute at day 1.0.
    kernel
        .advance_continuous(
            &"guandu".into(),
            &"branch_s2_block".into(),
            1.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s2b-d0-1",
        )
        .unwrap();
    kernel
        .apply_action_step(
            &"guandu".into(),
            &"branch_s2_block".into(),
            &ActionInvocation {
                schema_id: "BlockRoute".into(),
                actor: "gd:CaoFaction".into(),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol("gd:CaoFaction".into()),
                    ),
                    (
                        "route".into(),
                        ActionArgValue::Symbol("gd:Route_WuchaoToYangwu".into()),
                    ),
                    ("interdiction_force".into(), ActionArgValue::Number(3000.0)),
                ]),
            },
            &bundle.action_schemas,
            "s2b-block",
        )
        .unwrap();
    kernel
        .advance_continuous(
            &"guandu".into(),
            &"branch_s2_block".into(),
            14.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "s2b-d1-15",
        )
        .unwrap();

    // Direct native rena-sparql execution against CoW overlay view across all 3 parallel branches!
    let cow_ds = rena_world_store_rdf::CowOverlayDataset::open(ds.as_ref(), None).unwrap();
    let exec_sparql = |sparql: &str| -> Vec<rena_sparql::exec::Bindings> {
        let q = parse_query(sparql).unwrap();
        let alg = algebra::translate(&q).unwrap();
        match execute_query(&cow_ds, &alg).unwrap() {
            QueryResult::Select(rows) => rows,
            other => panic!("unexpected query result: {other:?}"),
        }
    };

    let q_s1_state = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         SELECT ?status ?morale WHERE {{
           GRAPH <{}> {{
             gd:Route_WuchaoToYangwu gd:status ?status .
             gd:YuanYangwuCamp gd:moraleState ?morale .
           }}
         }}",
        state_graph_iri("guandu", "branch_s1_raid")
    );
    let r_s1 = exec_sparql(&q_s1_state);
    assert_eq!(r_s1.len(), 1);
    assert_eq!(
        r_s1[0].get("status"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Blocked"
        )))
    );
    assert_eq!(
        r_s1[0].get("morale"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Panicking"
        )))
    );

    let q_wait_state = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         SELECT ?status ?morale WHERE {{
           GRAPH <{}> {{
             gd:Route_WuchaoToYangwu gd:status ?status .
             gd:YuanYangwuCamp gd:moraleState ?morale .
           }}
         }}",
        state_graph_iri("guandu", "branch_wait")
    );
    let r_wait = exec_sparql(&q_wait_state);
    assert_eq!(r_wait.len(), 1);
    assert_eq!(
        r_wait[0].get("status"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Open"
        )))
    );
    assert_eq!(
        r_wait[0].get("morale"),
        Some(&Term::NamedNode(NamedNode::new(
            "urn:rena:benchmark:guandu:Steady"
        )))
    );

    let q_s1_ev = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         PREFIX w: <urn:rena:world-vocab:>
         SELECT ?t ?hd WHERE {{
           GRAPH <{}> {{
             ?ev w:eventKind gd:FaminePanic ;
                 w:eventTime ?t ;
                 w:headDigest ?hd .
           }}
         }}",
        events_graph_iri("guandu", "branch_s1_raid")
    );
    let ev_s1 = exec_sparql(&q_s1_ev);
    assert_eq!(ev_s1.len(), 1);
    let Term::Literal(t_lit) = ev_s1[0].get("t").unwrap() else {
        panic!()
    };
    assert!((t_lit.lexical.parse::<f64>().unwrap() - 9.0).abs() < 1e-4);

    let q_s2_ev = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         PREFIX w: <urn:rena:world-vocab:>
         SELECT ?t WHERE {{
           GRAPH <{}> {{
             ?ev w:eventKind gd:FaminePanic ;
                 w:eventTime ?t .
           }}
         }}",
        events_graph_iri("guandu", "branch_s2_block")
    );
    let ev_s2 = exec_sparql(&q_s2_ev);
    assert_eq!(ev_s2.len(), 1);
    let Term::Literal(t2_lit) = ev_s2[0].get("t").unwrap() else {
        panic!()
    };
    assert!((t2_lit.lexical.parse::<f64>().unwrap() - 10.125).abs() < 1e-4);

    // Also verify full DiskDataset checkpoint -> reopen -> SPARQL query fidelity.
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("guandu_disk");
    {
        let disk = Arc::new(DiskDataset::open(&db_dir, 9).unwrap());
        let disk_store = Arc::new(RdfWorldStore::new(disk.clone()));
        disk_store
            .init_branch_from_turtle("guandu", "main", ttl.as_bytes(), Some(bundle.clone()))
            .unwrap();
        let disk_kernel = make_kernel(disk_store);
        run_s1_on_kernel(&disk_kernel, "guandu", "main", &bundle, &oracle);
        disk.checkpoint().unwrap();
    }
    let reopened = Arc::new(DiskDataset::open(&db_dir, 9).unwrap());
    let reopened_store = RdfWorldStore::new(reopened);
    let q_disk = format!(
        "PREFIX gd: <urn:rena:benchmark:guandu:>
         PREFIX w: <urn:rena:world-vocab:>
         SELECT ?t WHERE {{
           GRAPH <{}> {{ ?ev w:eventKind gd:FaminePanic ; w:eventTime ?t }}
         }}",
        events_graph_iri("guandu", "main")
    );
    let disk_rows = reopened_store.query_select(&q_disk).unwrap();
    assert_eq!(disk_rows.len(), 1);
}
