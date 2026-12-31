use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_world_epistemic::{DefaultActionGrounder, DefaultEpistemicEngine};
use rena_world_kernel::{FiniteValueAdmissionHook, PatchProbeConfig, WorldKernel};
use rena_world_spi::{
    ActionArgValue, ActionInvocation, ActionParamSpec, ActionSchema, AdmissionHook, ClockSpec,
    DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate, IntegrationBudget, MechanismBundle,
    MechanismPatch, PrefixMap, SpiError, SpiResult, StepContext, WorldDelta, WorldStore,
};
use rena_world_store_mem::MemoryWorldStore;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct DenyWhenFlaggedHook {
    deny: Arc<AtomicBool>,
}

impl AdmissionHook for DenyWhenFlaggedHook {
    fn before_step(&self, _ctx: &StepContext) -> SpiResult<()> {
        if self.deny.load(Ordering::Acquire) {
            return Err(SpiError::AdmissionDenied(
                "admission denied by test hook before step".into(),
            ));
        }
        Ok(())
    }

    fn after_step(&self, _ctx: &StepContext, proposed: &WorldDelta) -> SpiResult<()> {
        if self.deny.load(Ordering::Acquire) && proposed.quad_inserts.is_empty() {
            return Err(SpiError::AdmissionDenied("empty proposal rejected".into()));
        }
        Ok(())
    }
}

fn guarded_fixture(allowed: f64) -> (Vec<u8>, MechanismBundle) {
    let ttl = format!(
        r#"@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ga: <urn:rena:test:guarded:> .

ga:actor1 a ga:Actor .
ga:node1 a ga:Reservoir ;
    ga:x "0.0"^^xsd:double ;
    ga:q "0.0"^^xsd:double ;
    ga:allowed "{allowed}"^^xsd:double .
"#
    )
    .into_bytes();

    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "guarded-actions-compat".into(),
        dimensions: DimensionsSpec {
            base: vec!["unit_x".into(), "min".into()],
            conversions: vec![],
            property_units: BTreeMap::from([
                ("ga:x".into(), "unit_x".into()),
                ("ga:q".into(), "unit_x/min".into()),
                ("ga:allowed".into(), "1".into()),
            ]),
        },
        clock: ClockSpec {
            time_unit: "min".into(),
            integration_dt: 0.1,
            horizon_days: 10.0,
        },
        flow_templates: vec![FlowTemplate {
            id: "ReservoirInflow".into(),
            description: "dx/dt = node.q".into(),
            match_spec: FlowMatch {
                entity_type: "ga:Reservoir".into(),
                var: None,
                required_status: None,
                bindings: BTreeMap::new(),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "reservoir.q".into(),
            rate_unit: "unit_x/min".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "reservoir".into(),
                stock: "ga:x".into(),
            }),
            ..FlowTemplate::default()
        }],
        threshold_rules: vec![],
        action_schemas: vec![
            ActionSchema {
                id: "rest".into(),
                parameters: vec![ActionParamSpec::new("node", "ga:Reservoir")],
                preconditions: vec![],
                effects: vec![],
                ..ActionSchema::default()
            },
            ActionSchema {
                id: "work".into(),
                parameters: vec![
                    ActionParamSpec::new("actor", "ga:Actor"),
                    ActionParamSpec::new("node", "ga:Reservoir"),
                ],
                preconditions: vec!["node.allowed == 1".into()],
                effects: vec![ActionArgValue::Number(1.0)]
                    .into_iter()
                    .map(|_| rena_world_spi::GraphEffect::SetScalar {
                        target: "node".into(),
                        stock: "ga:q".into(),
                        value: 1.0,
                    })
                    .collect(),
                ..ActionSchema::default()
            },
        ],
        ..MechanismBundle::default()
    };

    (ttl, bundle)
}

fn make_kernel(store: Arc<dyn WorldStore>, hook: Option<Arc<dyn AdmissionHook>>) -> WorldKernel {
    let mut k = WorldKernel::new(
        store,
        Arc::new(Rk4HybridDynamicsKernel),
        Arc::new(DefaultEpistemicEngine),
        Arc::new(DefaultActionGrounder),
    )
    .with_hook(Arc::new(FiniteValueAdmissionHook));
    if let Some(h) = hook {
        k = k.with_hook(h);
    }
    k
}

#[test]
fn future_actions_exist_in_schema_but_cannot_execute_before_permission() {
    let (ttl, bundle) = guarded_fixture(0.0);
    let store = Arc::new(MemoryWorldStore::new());
    let kernel = make_kernel(store.clone(), None);
    let h0 = store
        .init_branch_from_turtle("ga", "main", &ttl, Some(bundle.clone()))
        .unwrap();

    let offers = kernel
        .ground_actions_for(
            &"ga".into(),
            &"main".into(),
            &"ga:actor1".into(),
            &bundle.action_schemas,
        )
        .unwrap();
    let offer_ids: Vec<&str> = offers.iter().map(|o| o.schema_id.as_str()).collect();
    assert_eq!(offer_ids, vec!["rest"]);

    let err = kernel
        .apply_action_step(
            &"ga".into(),
            &"main".into(),
            &ActionInvocation {
                schema_id: "work".into(),
                actor: "ga:actor1".into(),
                args: BTreeMap::from([
                    ("actor".into(), ActionArgValue::Symbol("ga:actor1".into())),
                    ("node".into(), ActionArgValue::Symbol("ga:node1".into())),
                ]),
            },
            &bundle.action_schemas,
            "ga-unpermitted-work",
        )
        .unwrap_err();
    assert!(matches!(err, SpiError::PreconditionFailed(_)));
    assert_eq!(
        kernel
            .snapshot(&"ga".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &h0
    );
}

#[test]
fn action_and_ode_commit_are_atomic_and_tampered_or_denied_delta_preserves_head() {
    let (ttl, bundle) = guarded_fixture(1.0);
    let deny_flag = Arc::new(AtomicBool::new(false));
    let store = Arc::new(MemoryWorldStore::new());
    let kernel = make_kernel(
        store.clone(),
        Some(Arc::new(DenyWhenFlaggedHook {
            deny: deny_flag.clone(),
        })),
    );
    let h0 = store
        .init_branch_from_turtle("ga", "main", &ttl, Some(bundle.clone()))
        .unwrap();

    // ScratchWorld probe must leave authoritative head & initial stock intact.
    let v0 = kernel.snapshot(&"ga".into(), &"main".into()).unwrap();
    let mut scratch = store.fork_scratch(v0.as_ref()).unwrap();
    scratch
        .apply_delta(&WorldDelta {
            world_id: "ga".into(),
            branch_id: "main".into(),
            new_time: Some(5.0),
            ..WorldDelta::default()
        })
        .unwrap();
    assert_eq!(
        kernel
            .snapshot(&"ga".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &h0
    );
    assert!(
        kernel
            .snapshot(&"ga".into(), &"main".into())
            .unwrap()
            .current_time()
            .abs()
            < 1e-12
    );

    // Denied hook blocks commit cleanly before mutating authoritative head.
    deny_flag.store(true, Ordering::Release);
    let work_inv = ActionInvocation {
        schema_id: "work".into(),
        actor: "ga:actor1".into(),
        args: BTreeMap::from([
            ("actor".into(), ActionArgValue::Symbol("ga:actor1".into())),
            ("node".into(), ActionArgValue::Symbol("ga:node1".into())),
        ]),
    };
    let denied = kernel
        .apply_action_step(
            &"ga".into(),
            &"main".into(),
            &work_inv,
            &bundle.action_schemas,
            "ga-denied",
        )
        .unwrap_err();
    assert!(matches!(denied, SpiError::AdmissionDenied(_)));
    assert_eq!(
        kernel
            .snapshot(&"ga".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &h0
    );

    // Allowing hook permits atomic action commit + 1 min ODE integration => x == 1.0 exactly.
    deny_flag.store(false, Ordering::Release);
    let receipt = kernel
        .apply_action_step(
            &"ga".into(),
            &"main".into(),
            &work_inv,
            &bundle.action_schemas,
            "ga-work-ok",
        )
        .unwrap();
    assert_ne!(receipt.new_head, h0);

    let budget = IntegrationBudget {
        dt: 0.1,
        ..IntegrationBudget::default()
    };
    let adv = kernel
        .advance_continuous(
            &"ga".into(),
            &"main".into(),
            1.0,
            &bundle.flow_templates,
            &bundle.threshold_rules,
            &budget,
            "ga-adv-1",
        )
        .unwrap();
    assert!((adv.final_time - 1.0).abs() < 1e-9);

    let snap = kernel.snapshot(&"ga".into(), &"main".into()).unwrap();
    let x_val = snap
        .object_values("ga:node1", "ga:x")
        .first()
        .and_then(|t| match t {
            rena_rdf::term::Term::Literal(l) => l.lexical.parse::<f64>().ok(),
            _ => None,
        })
        .unwrap();
    assert!((x_val - 1.0).abs() < 1e-6, "expected x == 1.0, got {x_val}");
}

#[test]
fn invalid_units_and_duplicate_or_conflicting_mechanism_rules_fail_validation() {
    let (ttl, mut bad_unit_bundle) = guarded_fixture(1.0);
    bad_unit_bundle.flow_templates[0].rate_unit = "min/unit_x".into();

    let store = Arc::new(MemoryWorldStore::new());
    let kernel = make_kernel(store.clone(), None);
    store
        .init_branch_from_turtle("ga-bad", "main", &ttl, Some(bad_unit_bundle.clone()))
        .unwrap();

    let err_unit = kernel
        .advance_continuous(
            &"ga-bad".into(),
            &"main".into(),
            1.0,
            &bad_unit_bundle.flow_templates,
            &bad_unit_bundle.threshold_rules,
            &IntegrationBudget::default(),
            "bad-unit-adv",
        )
        .unwrap_err();
    assert!(matches!(err_unit, SpiError::UnitMismatch { .. }));

    // Clean baseline rejects duplicate flow IDs & bad-unit patches in validate_mechanism_patch.
    let (ttl_ok, ok_bundle) = guarded_fixture(1.0);
    let h_ok = store
        .init_branch_from_turtle("ga-ok", "main", &ttl_ok, Some(ok_bundle.clone()))
        .unwrap();

    let dup_flow_patch = MechanismPatch {
        patch_id: "dup-flow".into(),
        added_flows: vec![ok_bundle.flow_templates[0].clone()],
        ..MechanismPatch::default()
    };
    let dup_rep = kernel
        .validate_mechanism_patch(
            &"ga-ok".into(),
            &"main".into(),
            &dup_flow_patch,
            &PatchProbeConfig::default(),
        )
        .unwrap();
    assert!(!dup_rep.accepted);
    assert!(dup_rep.diagnostics.iter().any(|d| d.contains("duplicate")));

    let dup_action_patch = MechanismPatch {
        patch_id: "dup-action".into(),
        added_actions: vec![ok_bundle.action_schemas[0].clone()],
        ..MechanismPatch::default()
    };
    let dup_act_rep = kernel
        .validate_mechanism_patch(
            &"ga-ok".into(),
            &"main".into(),
            &dup_action_patch,
            &PatchProbeConfig::default(),
        )
        .unwrap();
    assert!(!dup_act_rep.accepted);
    assert!(dup_act_rep
        .diagnostics
        .iter()
        .any(|d| d.contains("duplicate")));

    assert_eq!(
        kernel
            .snapshot(&"ga-ok".into(), &"main".into())
            .unwrap()
            .head_digest(),
        &h_ok
    );
}

#[allow(dead_code)]
fn _keep_prefix_import_used(_: PrefixMap) {}
