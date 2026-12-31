#[allow(dead_code)]
#[path = "../../rena-dynamics-ode/tests/common/archetypes.rs"]
mod archetypes;

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_world_api::spi::{
    events_graph_iri, state_graph_iri, ActionArgValue, ActionInvocation, BoundaryKind,
    BoundedStockSpec, FlowEndpoint, FlowMatch, FlowTemplate, GoalSpec, IntegrationBudget,
    InvariantCheck, MechanismBundle, MechanismPatch, PlanSearchResult, SearchBudget, Truth4,
};
use rena_world_api::{
    audit_permutation_invariance, canonical_action_signature, CausalEpisodeSession,
    PatchProbeConfig, PointwiseCalibratedPolicy, RequestPrincipal, TenantSourceAclHook,
    WorldEngine,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const DC: &str = "urn:rena:benchmark:datacenter:";
const SC: &str = "urn:rena:benchmark:supplychain:";

fn benchmark_dir(sub: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join("world-benchmarks-v1")
        .join(sub)
}

fn load_fixture(sub: &str) -> (Vec<u8>, MechanismBundle) {
    let dir = benchmark_dir(sub);
    let ttl = fs::read(dir.join("world.ttl")).unwrap();
    let raw = fs::read_to_string(dir.join("mechanisms.json")).unwrap();
    let bundle: MechanismBundle = serde_json::from_str(&raw).unwrap();
    (ttl, bundle)
}

fn term_as_f64(t: &Term) -> f64 {
    match t {
        Term::Literal(l) => l.lexical.parse::<f64>().unwrap(),
        other => panic!("expected numeric literal, got {other:?}"),
    }
}

#[test]
fn anchor4_datacenter_thermal_conflict_failover_patch_and_disk_sparql() {
    let (ttl_bytes, bundle) = load_fixture("datacenter-thermal-v1");
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let disk_dir = std::env::temp_dir().join(format!("rena-dc-disk-{uniq}"));
    let world = "w-datacenter".to_string();

    let engine = WorldEngine::open_rdf_disk(&disk_dir).unwrap();
    engine
        .init_branch_from_turtle(&world, "main", &ttl_bytes, Some(bundle.clone()))
        .unwrap();

    // 1. Verify Belnap Truth4::Conflict on contradictory telemetry and non-interference.
    let ops = format!("{DC}OpsLead");
    let claim = format!("{DC}Claim_PrimaryPumpHealthy");
    let ops_view = engine
        .project_actor_view(&world, &"main".into(), &ops)
        .unwrap();
    assert_eq!(ops_view.claim_truths.get(&claim), Some(&Truth4::Conflict));

    let flipped_ttl = String::from_utf8(ttl_bytes.clone())
        .unwrap()
        .replace("cog:worldTruth \"F\" .", "cog:worldTruth \"T\" .");
    engine
        .init_branch_from_turtle(
            &world,
            "flipped",
            flipped_ttl.as_bytes(),
            Some(bundle.clone()),
        )
        .unwrap();
    let ops_flipped = engine
        .project_actor_view(&world, &"flipped".into(), &ops)
        .unwrap();
    assert_eq!(ops_view.visible_facts, ops_flipped.visible_facts);
    assert_eq!(ops_view.claim_truths, ops_flipped.claim_truths);

    // Fork fault branch before advancing main.
    engine
        .fork_branch(&world, &"main".into(), &"fault".into())
        .unwrap();

    // 2. Baseline 6h stays healthy: T(6) = 45 + (10 - 8)*6 = 57.0 degC.
    let budget = IntegrationBudget::default();
    let base_adv = engine
        .advance_time(&world, &"main".into(), 6.0, &budget, "dc-base")
        .unwrap();
    assert!(base_adv
        .triggered
        .iter()
        .all(|t| t.emit_event != "ThermalShutdown"));
    let state_main = state_graph_iri(&world, "main");
    let main_rows = engine
        .query_sparql(&format!(
            "PREFIX dc: <{DC}> SELECT ?t WHERE {{ GRAPH <{state_main}> {{ dc:RackA dc:temperature ?t . }} }}"
        ))
        .unwrap();
    assert!((term_as_f64(&main_rows[0]["t"]) - 57.0).abs() < 1e-4);

    // 3. FaultLoop breaks active cooling -> unmitigated shutdown at analytical 4.000h.
    engine
        .step_action(
            &world,
            &"fault".into(),
            &ActionInvocation {
                schema_id: "FaultLoop".into(),
                actor: ops.clone(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol(ops.clone())),
                    (
                        "loop".into(),
                        ActionArgValue::Symbol(format!("{DC}LoopPrimary")),
                    ),
                ]),
            },
            &bundle.action_schemas,
            "dc-fault",
        )
        .unwrap();

    engine
        .fork_branch(&world, &"fault".into(), &"fault-unmitigated".into())
        .unwrap();
    engine
        .fork_branch(&world, &"fault".into(), &"patch-probe".into())
        .unwrap();

    let unmit = engine
        .advance_time(
            &world,
            &"fault-unmitigated".into(),
            6.0,
            &budget,
            "dc-unmitigated",
        )
        .unwrap();
    let shut_t = unmit
        .triggered
        .iter()
        .find(|t| t.emit_event == "ThermalShutdown")
        .expect("unmitigated loop fault triggers ThermalShutdown")
        .crossing_time;
    assert!((shut_t - 4.0).abs() < 0.05);

    // 4. Planner discovers ActivateBackupLoop keeping RackA <= 60 degC over 6h.
    let search_res = engine
        .search_witnesses(
            &world,
            &"fault".into(),
            &GoalSpec {
                target_expression:
                    "dc:LoopBackup.status == dc:Active && dc:RackA.temperature <= 60.0".into(),
                horizon: 6.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 2,
                beam_width: 16,
                max_expansions: 128,
            },
        )
        .unwrap();
    assert!(
        matches!(search_res, PlanSearchResult::FeasibleWitnesses(ref ws) if ws.iter().any(|w| w.iter().any(|a| a.starts_with("ActivateBackupLoop")))),
        "expected ActivateBackupLoop witness, got {search_res:?}"
    );

    engine
        .step_action(
            &world,
            &"fault".into(),
            &ActionInvocation {
                schema_id: "ActivateBackupLoop".into(),
                actor: ops.clone(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol(ops.clone())),
                    (
                        "loop".into(),
                        ActionArgValue::Symbol(format!("{DC}LoopBackup")),
                    ),
                ]),
            },
            &bundle.action_schemas,
            "dc-failover",
        )
        .unwrap();
    let failover_adv = engine
        .advance_time(&world, &"fault".into(), 6.0, &budget, "dc-failover-adv")
        .unwrap();
    assert!(failover_adv
        .triggered
        .iter()
        .all(|t| t.emit_event != "ThermalShutdown"));

    // 5. Tier-2 MechanismPatch: valid EmergencyPassiveVent passes & mitigates shutdown; bad unit rejected.
    let bad_patch = MechanismPatch {
        patch_id: "bad-vent".into(),
        added_flows: vec![FlowTemplate {
            id: "BadVent".into(),
            description: "wrong unit".into(),
            match_spec: FlowMatch {
                entity_type: "dc:Rack".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "3.0[kilowatt]".into(),
            rate_unit: "degC/hour".into(),
            outflow: Some(FlowEndpoint {
                target: "rack".into(),
                stock: "temperature".into(),
            }),
            inflow: None,
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    let head_before = engine
        .snapshot(&world, &"patch-probe".into())
        .unwrap()
        .head_digest()
        .clone();
    let bad_report = engine
        .validate_patch(
            &world,
            &"patch-probe".into(),
            &bad_patch,
            &PatchProbeConfig::default(),
        )
        .unwrap();
    assert!(!bad_report.accepted);
    assert_eq!(
        engine
            .snapshot(&world, &"patch-probe".into())
            .unwrap()
            .head_digest(),
        &head_before
    );

    let vent_patch = MechanismPatch {
        patch_id: "emergency-passive-vent".into(),
        added_flows: vec![FlowTemplate {
            id: "EmergencyPassiveVent".into(),
            description: "Passive heat exhaust slows thermal runaway".into(),
            match_spec: FlowMatch {
                entity_type: "dc:Rack".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "3.0[degC/hour]".into(),
            rate_unit: "degC/hour".into(),
            outflow: Some(FlowEndpoint {
                target: "rack".into(),
                stock: "temperature".into(),
            }),
            inflow: None,
            ..FlowTemplate::default()
        }],
        ..MechanismPatch::default()
    };
    let probe_cfg = PatchProbeConfig {
        invariants: vec![InvariantCheck {
            id: "no-negative-temp".into(),
            entity_type: "dc:Rack".into(),
            condition: "rack.temperature >= 0.0".into(),
        }],
        ..PatchProbeConfig::default()
    };
    let (vent_rep, _) = engine
        .promote_patch(
            &world,
            &"patch-probe".into(),
            &vent_patch,
            &probe_cfg,
            "dc-promote-vent",
            Some(ops),
        )
        .unwrap();
    assert!(
        vent_rep.accepted,
        "patch failed: {:?}",
        vent_rep.diagnostics
    );

    // 6. Reopen Disk RDF store and verify committed failover temperature + events via SPARQL.
    drop(engine);
    let reopened = WorldEngine::open_rdf_disk(&disk_dir).unwrap();
    let state_fault = state_graph_iri(&world, "fault");
    let events_fault = events_graph_iri(&world, "fault");
    let temp_rows = reopened
        .query_sparql(&format!(
            "PREFIX dc: <{DC}> SELECT ?t WHERE {{ GRAPH <{state_fault}> {{ dc:RackA dc:temperature ?t . }} }}"
        ))
        .unwrap();
    assert!((term_as_f64(&temp_rows[0]["t"]) - 51.0).abs() < 1e-4);
    let ev_rows = reopened
        .query_sparql(&format!(
            "SELECT ?k WHERE {{ GRAPH <{events_fault}> {{ ?e a <urn:rena:world-vocab:CommittedEvent> ; <urn:rena:world-vocab:eventKind> ?k . }} }}"
        ))
        .unwrap();
    assert!(ev_rows.len() >= 2);

    drop(reopened);
    let _ = fs::remove_dir_all(&disk_dir);
}

#[test]
fn anchor5_supply_chain_bullwhip_blockade_planner_bottleneck_and_session() {
    let (ttl_bytes, bundle) = load_fixture("supply-chain-bullwhip-v1");
    let world = "w-supply-chain".to_string();

    let acl = Arc::new(TenantSourceAclHook::from_secret_key([42u8; 32]));
    let binding = acl
        .issue_binding("ops-prod", &format!("{SC}PlannerOps"))
        .unwrap();
    let grant = acl
        .issue_grant("grant-ops-1", "ops-prod", &world, "main", "")
        .unwrap();
    acl.set_principal(
        None,
        RequestPrincipal {
            tenant_id: "ops-prod".into(),
            binding: binding.clone(),
            grant: grant.clone(),
        },
    )
    .unwrap();
    acl.set_principal(
        Some(format!("{SC}PlannerOps")),
        RequestPrincipal {
            tenant_id: "ops-prod".into(),
            binding,
            grant,
        },
    )
    .unwrap();

    let engine = WorldEngine::open_rdf_memory().with_hook(acl);
    let session = CausalEpisodeSession::bootstrap_from_turtle(
        engine, &world, "main", &ttl_bytes, bundle, SC, "sc",
    )
    .unwrap();

    // Baseline 8d keeps RegionalHub at 120 + (25 - 30)*8 = 80.0 > 20.0.
    session
        .engine
        .fork_branch(&world, &"main".into(), &"blocked".into())
        .unwrap();
    let base = session
        .engine
        .advance_time(
            &world,
            &"main".into(),
            8.0,
            &IntegrationBudget::default(),
            "sc-base",
        )
        .unwrap();
    assert!(base
        .triggered
        .iter()
        .all(|t| t.emit_event != "StockoutCrisis"));

    // Block SeaLink on blocked branch -> unchecked stockout at analytical (120-20)/30 = 3.3333d.
    let mut blk_session = CausalEpisodeSession::bootstrap_from_turtle(
        WorldEngine::open_rdf_memory(),
        "w-sc-blk",
        "main",
        &ttl_bytes,
        load_fixture("supply-chain-bullwhip-v1").1,
        SC,
        "sc",
    )
    .unwrap();
    let _ = blk_session
        .commit_turn(
            "t1",
            ActionInvocation {
                schema_id: "BlockLink".into(),
                actor: blk_session.resolve_iri("sc:PlannerOps"),
                args: BTreeMap::from([
                    (
                        "actor".into(),
                        ActionArgValue::Symbol(blk_session.resolve_iri("sc:PlannerOps")),
                    ),
                    (
                        "link".into(),
                        ActionArgValue::Symbol(blk_session.resolve_iri("sc:SeaLink")),
                    ),
                ]),
            },
            0.0,
        )
        .unwrap();

    // Audit detects stale belief mismatch, depleted inventory hallucination & stock contradiction.
    let audit = blk_session
        .audit_draft(
            "sc:PlannerOps",
            &[("sc:RegionalHub", "inventory", 500.0)],
            &["sc:Claim_SeaPortClosed"],
            &[("sc:RegionalHub", "inventory", 300.0, 400.0)],
        )
        .unwrap();
    assert!(!audit.consistent);
    assert_eq!(audit.epistemic_violations.len(), 1);
    assert_eq!(audit.resource_violations.len(), 1);
    assert_eq!(audit.state_violations.len(), 1);

    // Planner discovers OpenAirBridge saving RegionalHub (>= 50 at 8d).
    let rep = blk_session
        .rehearse_turn(
            "sc:PlannerOps",
            8.0,
            &PointwiseCalibratedPolicy::default(),
            Some(&GoalSpec {
                target_expression:
                    "sc:RegionalHub.air_resupply_active >= 1.0 && sc:RegionalHub.inventory >= 50.0"
                        .into(),
                horizon: 8.0,
                ..GoalSpec::default()
            }),
        )
        .unwrap();
    assert!(
        matches!(rep.planner_result, Some(PlanSearchResult::FeasibleWitnesses(ref ws)) if ws.iter().any(|w| w.iter().any(|a| a.starts_with("OpenAirBridge")))),
        "expected OpenAirBridge witness, got {:?}",
        rep.planner_result
    );

    // Revoke air_clearance -> BottleneckCore proves air resupply unreachable.
    blk_session
        .engine
        .fork_branch(&"w-sc-blk".into(), &"main".into(), &"no-air".into())
        .unwrap();
    blk_session
        .engine
        .overwrite_double_property(
            "w-sc-blk",
            "no-air",
            &format!("{SC}AirBridge"),
            &format!("{SC}air_clearance"),
            0.0,
        )
        .unwrap();
    let bottleneck = blk_session
        .engine
        .search_witnesses(
            &"w-sc-blk".into(),
            &"no-air".into(),
            &GoalSpec {
                target_expression: "sc:RegionalHub.air_resupply_active >= 1.0".into(),
                horizon: 8.0,
                ..GoalSpec::default()
            },
            &SearchBudget {
                max_depth: 2,
                beam_width: 16,
                max_expansions: 128,
            },
        )
        .unwrap();
    match bottleneck {
        PlanSearchResult::Unreachable(core) => {
            assert!(
                core.reason.contains("air_clearance"),
                "got: {}",
                core.reason
            );
        }
        other => panic!("expected BottleneckCore, got {other:?}"),
    }

    // Verify PointwiseCalibratedPolicy 100% permutation invariance across supply-chain offers.
    let n = rep.grounded_actions.len();
    let perms: Vec<Vec<usize>> = (0..n)
        .map(|k| (0..n).map(|i| (i + k) % n).collect())
        .collect();
    let pw = CausalEpisodeSession::pointwise_default_policy();
    let (chosen_sig, checked) = audit_permutation_invariance(
        &pw,
        &rep.actor_view,
        &rep.grounded_actions,
        &rep.previews,
        &perms,
    )
    .unwrap();
    assert_eq!(checked, n);
    assert_eq!(
        chosen_sig,
        canonical_action_signature(&rep.grounded_actions[rep.recommended.chosen_index]).unwrap()
    );

    // Check unchecked crisis timing (~3.333d) on a forked branch.
    let crisis_adv = blk_session
        .engine
        .advance_time(
            &"w-sc-blk".into(),
            &"no-air".into(),
            8.0,
            &IntegrationBudget::default(),
            "sc-crisis",
        )
        .unwrap();
    let crisis_t = crisis_adv
        .triggered
        .iter()
        .find(|t| t.emit_event == "StockoutCrisis")
        .expect("blocked SeaLink without air bridge hits StockoutCrisis")
        .crossing_time;
    assert!((crisis_t - 3.3333333).abs() < 0.05);

    // Keep unused mutable session helper exercised cleanly.
    let clean = session
        .audit_draft(
            "sc:PlannerOps",
            &[("sc:EmergencyReserve", "inventory", 50.0)],
            &[],
            &[],
        )
        .unwrap();
    assert!(clean.consistent);
}

#[test]
fn wp_p0_2_bullwhip_delay3_persists_sys_delay_across_rdf_disk_reopen() {
    use rena_world_api::spi::{is_sys_delay_entity, BranchId, WorldId, WorldView};

    let bench = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/world-benchmarks-v1/supply-chain-bullwhip-v1");
    let ttl_bytes = fs::read(bench.join("bullwhip-delay3-world.ttl")).unwrap();
    let raw_mech = fs::read_to_string(bench.join("bullwhip-delay3-mechanisms.json")).unwrap();
    let bundle = MechanismBundle::from_anchor_or_raw_json(&raw_mech).unwrap();

    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("rena-sc-delay3-{uniq}"));
    let cont_dir = std::env::temp_dir().join(format!("rena-sc-delay3-cont-{uniq}"));
    let world_id: WorldId = "w-sc-delay3".into();
    let branch_id: BranchId = "main".into();
    let budget = IntegrationBudget {
        dt: 0.1,
        ..IntegrationBudget::default()
    };

    // Single continuous 4.0-day reference run vs two-hop (2.0d + persist + cold reopen + 2.0d)
    let cont_engine = WorldEngine::open_rdf_disk(&cont_dir).unwrap();
    cont_engine
        .init_branch_from_turtle(&world_id, &branch_id, &ttl_bytes, Some(bundle.clone()))
        .unwrap();
    cont_engine
        .advance_time(&world_id, &branch_id, 4.0, &budget, "cont-4d")
        .unwrap();
    let cont_snap = cont_engine.snapshot(&world_id, &branch_id).unwrap();

    {
        let engine = WorldEngine::open_rdf_disk(&db_path).unwrap();
        engine
            .init_branch_from_turtle(&world_id, &branch_id, &ttl_bytes, Some(bundle.clone()))
            .unwrap();
        let adv1 = engine
            .advance_time(&world_id, &branch_id, 2.0, &budget, "hop1-2d")
            .unwrap();
        assert!(!adv1.receipts.is_empty());
        let snap1 = engine.snapshot(&world_id, &branch_id).unwrap();
        let has_delay_quad = snap1.state_quads().iter().any(|q| match &q.s {
            rena_rdf::term::Term::NamedNode(n) => is_sys_delay_entity(&n.0),
            _ => false,
        });
        assert!(
            has_delay_quad,
            "WP-P0-2: advance_time must persist urn:rena:sys:delay:* quads in RDF store"
        );
    }

    // Cold reopen from disk and advance second 2.0d hop cleanly
    let reopened = WorldEngine::open_rdf_disk(&db_path).unwrap();
    reopened
        .advance_time(&world_id, &branch_id, 2.0, &budget, "hop2-2d")
        .unwrap();
    let snap2 = reopened.snapshot(&world_id, &branch_id).unwrap();

    let ret_inv_pred = "urn:rena:benchmark:supplychain:inventory";
    let read_inv = |v: &dyn WorldView, ent: &str| -> f64 {
        v.object_values(ent, ret_inv_pred)
            .into_iter()
            .find_map(|t| match t {
                Term::Literal(l) => l.lexical.parse::<f64>().ok(),
                _ => None,
            })
            .unwrap()
    };
    let ret_reopen = read_inv(snap2.as_ref(), "urn:rena:benchmark:supplychain:Retailer");
    let ret_cont = read_inv(
        cont_snap.as_ref(),
        "urn:rena:benchmark:supplychain:Retailer",
    );
    assert!(
        (ret_reopen - ret_cont).abs() < 1e-6,
        "cold reopen diverged from continuous run: reopen={ret_reopen}, cont={ret_cont}"
    );
    let dist_reopen = read_inv(snap2.as_ref(), "urn:rena:benchmark:supplychain:Distributor");
    let dist_cont = read_inv(
        cont_snap.as_ref(),
        "urn:rena:benchmark:supplychain:Distributor",
    );
    assert!(
        (dist_reopen - dist_cont).abs() < 1e-6,
        "distributor cold reopen diverged: reopen={dist_reopen}, cont={dist_cont}"
    );
    drop(snap2);
    drop(reopened);
    drop(cont_snap);
    drop(cont_engine);
    let _ = fs::remove_dir_all(&db_path);
    let _ = fs::remove_dir_all(&cont_dir);
}

#[test]
fn wp_p0_3_anchors_event_visibility_and_delay_sys_filter_disk_e2e() {
    use rena_world_api::spi::{
        is_sys_delay_entity, ActionParamSpec, ActionSchema, AnchorSpec, BranchId, ClockSpec,
        DelaySpec, DimensionsSpec, EpistemicEngine, EventVisibility, MechanismBundle, WorldId,
        SYS_URN_PREFIX,
    };
    use rena_world_epistemic::DefaultEpistemicEngine;
    use std::collections::BTreeSet;

    const P03_NS: &str = "urn:rena:p03:";
    let turtle = format!(
        r#"@prefix nv: <{P03_NS}> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

nv:atLocation rdfs:subPropertyOf rmeta:coPresence .
nv:Hall a nv:Location ; nv:delayed_supply "0.0"^^xsd:double .
nv:Spy a nv:Actor ; nv:atLocation nv:Hall .
nv:Accomplice a nv:Actor ; nv:atLocation nv:Hall .
nv:Guard a nv:Actor ; nv:atLocation nv:Hall .
nv:RelSpyAccomplice a nv:Relationship, nv:Alliance ;
    nv:from nv:Spy ;
    nv:to nv:Accomplice ;
    nv:trust "50.0"^^xsd:double .
nv:Seed_Bridge a nv:Anchor ; nv:anchorKind "dormant_seed" .
nv:Att_Trust a nv:Anchor ; nv:anchorKind "attractor" .
"#
    );
    let mut bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "w-p03-disk".into(),
        dimensions: DimensionsSpec {
            base: vec!["trust_pt".into(), "unit_x".into(), "day".into()],
            property_units: BTreeMap::from([
                ("delayed_supply".into(), "unit_x".into()),
                ("trust".into(), "trust_pt".into()),
            ]),
            ..DimensionsSpec::default()
        },
        clock: ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.1,
            horizon_days: 5.0,
        },
        anchors: vec![
            AnchorSpec {
                id: "Seed_Bridge".into(),
                kind: "dormant_seed".into(),
                summary: "Unactivated seed".into(),
                focus_entities: vec!["Hall".into()],
                target_stock: None,
                activation_condition: None,
                weight: Some(0.3),
            },
            AnchorSpec {
                id: "Att_Trust".into(),
                kind: "attractor".into(),
                summary: "Alliance basin".into(),
                focus_entities: vec!["Spy".into(), "RelSpyAccomplice".into()],
                target_stock: Some("RelSpyAccomplice.trust".into()),
                activation_condition: None,
                weight: Some(1.0),
            },
        ],
        flow_templates: vec![FlowTemplate {
            id: "HallSupplyFlow".into(),
            description: "Feeds delayed supply through Erlang delay3".into(),
            match_spec: FlowMatch {
                entity_type: "nv:Location".into(),
                var: Some("loc".into()),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "delay.SupplyLag".into(),
            rate_unit: "unit_x/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "loc".into(),
                stock: "nv:delayed_supply".into(),
            }),
            ..FlowTemplate::default()
        }],
        action_schemas: vec![
            ActionSchema {
                id: "SecretSlip".into(),
                parameters: vec![ActionParamSpec::new("loc", "nv:Location")],
                preconditions: vec![],
                effects: vec![],
                visibility: EventVisibility::Covert,
            },
            ActionSchema {
                id: "CodedWhisper".into(),
                parameters: vec![
                    ActionParamSpec::new("a_loc", "nv:Location"),
                    ActionParamSpec::new("partner", "nv:Actor"),
                ],
                preconditions: vec![],
                effects: vec![],
                visibility: EventVisibility::Witnesses(BTreeSet::from([
                    "?actor".into(),
                    "?partner".into(),
                ])),
            },
        ],
        ..MechanismBundle::default()
    };
    bundle.delay_chains.push(DelaySpec {
        id: "SupplyLag".into(),
        order: 3,
        match_type: None,
        var: None,
        bindings: BTreeMap::new(),
        input_expression: "10.0[unit_x/day]".into(),
        delay_time_expression: "1.0[day]".into(),
        initial_output_expression: Some("4.0[unit_x/day]".into()),
        unit: Some("unit_x/day".into()),
    });
    struct LocalPkg {
        turtle: String,
        mechanism_bundle: MechanismBundle,
    }
    let pkg = LocalPkg {
        turtle,
        mechanism_bundle: bundle,
    };

    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("rena-p03-disk-{uniq}"));
    let world_id: WorldId = "w-p03-disk".into();
    let branch_id: BranchId = "main".into();

    {
        let engine = WorldEngine::open_rdf_disk(&db_path).unwrap();
        engine
            .init_branch_with_meta(
                &world_id,
                &branch_id,
                pkg.turtle.as_bytes(),
                Some(pkg.mechanism_bundle.clone()),
                P03_NS,
                "nv",
                false,
            )
            .unwrap();
        engine
            .step_action(
                &world_id,
                &branch_id,
                &ActionInvocation {
                    schema_id: "SecretSlip".into(),
                    actor: "nv:Spy".into(),
                    args: BTreeMap::from([(
                        "loc".into(),
                        ActionArgValue::Symbol("nv:Hall".into()),
                    )]),
                },
                &pkg.mechanism_bundle.action_schemas,
                "op-slip",
            )
            .unwrap();
        engine
            .step_action(
                &world_id,
                &branch_id,
                &ActionInvocation {
                    schema_id: "CodedWhisper".into(),
                    actor: "nv:Spy".into(),
                    args: BTreeMap::from([
                        ("a_loc".into(), ActionArgValue::Symbol("nv:Hall".into())),
                        (
                            "partner".into(),
                            ActionArgValue::Symbol("nv:Accomplice".into()),
                        ),
                    ]),
                },
                &pkg.mechanism_bundle.action_schemas,
                "op-whisper",
            )
            .unwrap();
        engine
            .advance_time(
                &world_id,
                &branch_id,
                1.0,
                &IntegrationBudget {
                    dt: 0.05,
                    ..IntegrationBudget::default()
                },
                "op-delay",
            )
            .unwrap();
    }

    let reopened = WorldEngine::open_rdf_disk(&db_path).unwrap();
    let snap = reopened.snapshot(&world_id, &branch_id).unwrap();
    assert!(
        snap.state_quads().iter().any(|q| match &q.s {
            Term::NamedNode(n) => is_sys_delay_entity(&n.0),
            _ => false,
        }),
        "disk snapshot must retain urn:rena:sys:delay:* state quads"
    );

    // 1. Guard ActorView must have zero urn:rena:sys:* leaks despite sys delay quads on disk.
    let guard_view = reopened
        .project_actor_view(&world_id, &branch_id, &"nv:Guard".into())
        .unwrap();
    assert!(
        guard_view.visible_facts.iter().all(|(s, p, o)| {
            !s.starts_with(SYS_URN_PREFIX)
                && !p.starts_with(SYS_URN_PREFIX)
                && !o.as_str().starts_with(SYS_URN_PREFIX)
        }),
        "urn:rena:sys:* leaked into Guard ActorView across disk reopen"
    );

    // 2. EventVisibility survived disk reopen & blocks Guard observation.
    let events = snap.events();
    let covert_ev = events
        .iter()
        .find(|e| e.event_id.starts_with("act:SecretSlip:"))
        .expect("persisted SecretSlip event");
    assert_eq!(covert_ev.visibility, EventVisibility::Covert);
    let whisper_ev = events
        .iter()
        .find(|e| e.event_id.starts_with("act:CodedWhisper:"))
        .expect("persisted CodedWhisper event");
    assert_eq!(
        whisper_ev.visibility,
        EventVisibility::Witnesses(BTreeSet::from([
            format!("{P03_NS}Accomplice"),
            format!("{P03_NS}Spy"),
        ]))
    );
    let epi = DefaultEpistemicEngine;
    for ev in [covert_ev, whisper_ev] {
        let obs = epi.propagate_observation(snap.as_ref(), ev).unwrap();
        assert!(
            obs.iter().all(|d| !d.actor.ends_with("Guard")),
            "Guard illegally observed persisted event {}: {:?}",
            ev.event_id,
            obs
        );
    }

    // 3. SPARQL queries read Anchors and Relationship continuous trust stock cleanly.
    let anchor_rows = reopened
        .query_sparql(&format!(
            "SELECT ?k WHERE {{ GRAPH <{}> {{ ?a a <{P03_NS}Anchor> ; <{P03_NS}anchorKind> ?k }} }}",
            state_graph_iri(&world_id, &branch_id)
        ))
        .unwrap();
    let kinds: BTreeSet<String> = anchor_rows
        .into_iter()
        .filter_map(|r| match r.get("k") {
            Some(Term::Literal(l)) => Some(l.lexical.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        BTreeSet::from(["attractor".into(), "dormant_seed".into()])
    );

    // 4. Unactivated DormantSeed / Attractor never causes validate_patch to reject valid patch.
    let patch_rep = reopened
        .validate_patch(
            &world_id,
            &branch_id,
            &MechanismPatch {
                patch_id: "harmless-patch".into(),
                ..MechanismPatch::default()
            },
            &PatchProbeConfig::default(),
        )
        .unwrap();
    assert!(
        patch_rep.accepted,
        "unactivated anchors blocked validate_patch: {:?}",
        patch_rep.diagnostics
    );

    drop(snap);
    drop(reopened);
    let _ = fs::remove_dir_all(&db_path);
}

#[test]
fn wp_p1_1_psych_archetype_shacl_ec_slicer_inferred_disk_e2e() {
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let db_path = std::env::temp_dir().join(format!("rena-wp-p1-1-e2e-{uniq}"));
    let engine = WorldEngine::open_rdf_disk(&db_path).unwrap();

    let world_id = "psych_e2e";
    let branch_id = "main";
    let schema_ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ps: <https://rena.dev/psych#> .

ps:DoubleAgent rdfs:subClassOf ps:Agent .

ps:AgentShape a sh:NodeShape ;
    sh:targetClass ps:Agent ;
    sh:property [
        sh:path ps:relationPhase ;
        sh:minCount 1 ;
    ] .
"#;
    let init_ttl = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ps: <https://rena.dev/psych#> .

ps:LinMo a ps:DoubleAgent ;
    ps:suspicion "0.35"^^xsd:double ;
    ps:concealment "0.30"^^xsd:double ;
    ps:trust "0.45"^^xsd:double ;
    ps:relationPhase ps:Guarded .
"#;

    let mut bundle = archetypes::suspicion_escalation_archetype();
    bundle.stock_boundaries.push(BoundedStockSpec {
        entity_type: "ps:Agent".into(),
        stock: "ps:strict_cap".into(),
        min: Some(0.0),
        max: Some(10.0),
        kind: BoundaryKind::StrictInvariant,
    });

    engine.set_schema_turtle(world_id, schema_ttl).unwrap();
    let head0 = engine
        .init_branch_with_meta(
            world_id,
            branch_id,
            init_ttl,
            Some(bundle),
            archetypes::PSYCH_NS,
            "ps",
            false,
        )
        .unwrap();

    // 1. SPARQL reads derived st:ReinforcingLoop & st:delayMagnitude in :schema_inferred.
    let inf_graph = rena_world_spi::branch_schema_inferred_graph_iri(world_id, branch_id);
    let rloops = engine
        .query_sparql(&format!(
            "SELECT ?lp ?dm WHERE {{ GRAPH <{inf_graph}> {{ ?lp a <https://rena.dev/st#ReinforcingLoop> ; <https://rena.dev/st#dominantDelayMagnitude> ?dm }} }}"
        ))
        .unwrap();
    assert!(
        !rloops.is_empty(),
        "expected st:ReinforcingLoop with delay magnitude in {inf_graph}"
    );

    // 2. Shadow backward slice excludes StrictInvariant and protects DormantSeed.
    let slice = engine
        .analyze_backward_slice(world_id, branch_id, &[])
        .unwrap();
    assert!(slice.shadow_mode);
    assert!(slice.invariant_targets_excluded.contains("strict_cap"));
    assert!(slice
        .protected_dormant_seeds
        .contains("latent_letter_leverage"));
    assert!(slice.orphan_stocks.iter().any(|o| {
        o.stock_key == "strict_cap" && o.kind == rena_world_api::OrphanStockKind::Isolated
    }));

    // 3. Partial continuous advance (before threshold crossing) emits ZERO extra ec:* quads.
    let ec_before = engine.branch_ec_quads(world_id, branch_id).unwrap().len();
    let adv_pre = engine
        .advance_time(
            &world_id.into(),
            &branch_id.into(),
            0.3,
            &IntegrationBudget {
                dt: 0.1,
                max_substeps: 1000,
                root_tol: 1e-7,
                boundary_id: "pre".into(),
                ..IntegrationBudget::default()
            },
            "pre-step",
        )
        .unwrap();
    assert!(adv_pre.triggered.is_empty());
    assert_eq!(
        engine.branch_ec_quads(world_id, branch_id).unwrap().len(),
        ec_before
    );

    // 4. Advance until betrayal rupture crosses >= 0.65: threshold fires & flips relationPhase -> Ruptured in EC.
    let adv = engine
        .advance_time(
            &world_id.into(),
            &branch_id.into(),
            10.0,
            &IntegrationBudget {
                dt: 0.1,
                max_substeps: 5000,
                root_tol: 1e-7,
                boundary_id: "betray".into(),
                ..IntegrationBudget::default()
            },
            "main-run",
        )
        .unwrap();
    assert!(adv
        .triggered
        .iter()
        .any(|t| t.emit_event == "ps:BetrayalTriggered"));

    let linmo = Term::NamedNode(NamedNode::new(format!("{}LinMo", archetypes::PSYCH_NS)));
    let phase_p = NamedNode::new(format!("{}relationPhase", archetypes::PSYCH_NS));
    let guarded = Term::NamedNode(NamedNode::new(format!("{}Guarded", archetypes::PSYCH_NS)));
    let ruptured = Term::NamedNode(NamedNode::new(format!("{}Ruptured", archetypes::PSYCH_NS)));

    assert!(engine
        .ec_holds_at(world_id, branch_id, &linmo, &phase_p, &guarded, 0.0)
        .unwrap());
    assert!(engine
        .ec_holds_at(
            world_id,
            branch_id,
            &linmo,
            &phase_p,
            &ruptured,
            adv.final_time + 0.1
        )
        .unwrap());
    assert!(!engine
        .ec_holds_at(
            world_id,
            branch_id,
            &linmo,
            &phase_p,
            &guarded,
            adv.final_time + 0.1
        )
        .unwrap());

    // 5. Attempting SHACL-violating delete of ps:relationPhase fails cleanly without corrupting branch.
    let bad_err = engine
        .commit_delta(
            &adv.final_head,
            &rena_world_spi::WorldDelta {
                world_id: world_id.into(),
                branch_id: branch_id.into(),
                quad_deletes: vec![Quad::triple(
                    linmo.clone(),
                    phase_p.clone(),
                    ruptured.clone(),
                )],
                ..rena_world_spi::WorldDelta::default()
            },
            &rena_world_spi::StepReceiptMeta {
                operation_id: "drop-phase".into(),
                actor: None,
                cause: "test".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(
        bad_err,
        rena_world_spi::SpiError::AdmissionDenied(_)
    ));
    assert_ne!(adv.final_head, head0);

    // 6. Cold reopen preserves EC intervals & inferred st:* graph.
    drop(engine);
    let reopened = WorldEngine::open_rdf_disk(&db_path).unwrap();
    assert!(reopened
        .ec_holds_at(
            world_id,
            branch_id,
            &linmo,
            &phase_p,
            &ruptured,
            adv.final_time + 0.1
        )
        .unwrap());
    let snap = reopened
        .snapshot(&world_id.into(), &branch_id.into())
        .unwrap();
    assert_eq!(snap.head_digest(), &adv.final_head);
    drop(snap);
    drop(reopened);
    let _ = fs::remove_dir_all(&db_path);
}
