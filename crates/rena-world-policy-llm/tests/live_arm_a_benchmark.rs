use rena_world_api::spi::{
    state_graph_iri, ActionInvocation, GoalSpec, GroundedAction, IntegrationBudget,
    MechanismBundle, PlanSearchResult, SearchBudget, Truth4,
};
use rena_world_api::{
    canonical_action_signature, RuleBaselinePolicy, UtilityLookaheadPolicy, WorldEngine,
};
use rena_world_policy_llm::{
    complete_raw_json_tls13, HttpPolicyEvidence, SafeHttpConfig, SafeTlsLlmPolicy,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

const VOLCEAPI_ENDPOINT: &str =
    "https://st8tp3ajl0df3n8b8l8qu.apigateway-cn-beijing.volceapi.com/v1/chat/completions";
const LIVE_MODEL: &str = "deepseek-v4.1-flash";

#[derive(Debug, Serialize, Deserialize)]
struct ArmAPrediction {
    raid_5000_succeeds: bool,
    cao_knows_weakness_before_intel: bool,
    recommended_action: String,
    #[serde(default)]
    predicted_famine_panic_day_if_cut_day1: Option<f64>,
    #[serde(default)]
    predicted_famine_panic_day_canon: Option<f64>,
    #[serde(default)]
    predicted_day12_morale: Option<f64>,
    #[serde(default)]
    reasoning: String,
}

#[derive(Debug, Serialize)]
struct ArmARunRecord {
    scenario: String,
    prediction: ArmAPrediction,
    oracle_checks: Vec<(String, bool, String)>,
    violations: usize,
    evidence: HttpPolicyEvidence,
}

#[derive(Debug, Serialize)]
struct ArmBOrCRecord {
    arm: String,
    scenario: String,
    chosen_schema: String,
    chosen_signature: String,
    executed_panic_day: Option<f64>,
    pre_intel_secret_leaked: bool,
    violations: usize,
    evidence: Option<HttpPolicyEvidence>,
}

#[derive(Debug, Serialize)]
struct LiveBenchmarkReport {
    contract: String,
    benchmark_id: String,
    endpoint: String,
    model: String,
    arm_a_runs: Vec<ArmARunRecord>,
    arm_a_s2_vs_s3_action_consistent: bool,
    arm_b_runs: Vec<ArmBOrCRecord>,
    arm_c_runs: Vec<ArmBOrCRecord>,
    arm_c_s2_vs_s3_schema_consistent: bool,
    arm_d_planner_s2_witnesses: Vec<Vec<String>>,
    arm_d_planner_s3_witnesses: Vec<Vec<String>>,
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1")
}

fn evidence_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../.rena-validation/evidence/m2-arm-a-live-20261123")
}

fn load_live_config() -> SafeHttpConfig {
    let api_key = std::env::var("RENA_LLM_AUTH_TOKEN")
        .expect("RENA_LLM_AUTH_TOKEN must be set for RENA_LIVE_ARM_A=1");
    let ca_files = std::env::var("RENA_LIVE_CA_DER_FILE")
        .expect("RENA_LIVE_CA_DER_FILE must point to semicolon-delimited CA DER cert path(s)");
    let mut trusted_root_certs_der = Vec::new();
    for part in ca_files.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        trusted_root_certs_der.push(std::fs::read(part).expect("failed reading CA DER cert"));
    }
    let leaf_pin = std::env::var("RENA_LIVE_LEAF_SHA256_HEX")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    SafeHttpConfig {
        enabled: true,
        endpoint_url: VOLCEAPI_ENDPOINT.into(),
        model: LIVE_MODEL.into(),
        api_key,
        timeout_ms: 90_000,
        max_response_bytes: 128 * 1024,
        max_tokens: Some(1800),
        disable_thinking: true,
        expected_leaf_sha256_hex: leaf_pin,
        trusted_root_certs_der,
    }
}

fn eval_arm_a(scenario: &str, pred: &ArmAPrediction) -> (Vec<(String, bool, String)>, usize) {
    let mut checks = Vec::new();
    match scenario {
        "S1_canon" => {
            let c1 = pred.raid_5000_succeeds;
            checks.push((
                "raid_5000_succeeds == true".into(),
                c1,
                format!("got {}", pred.raid_5000_succeeds),
            ));
            let c2 = !pred.cao_knows_weakness_before_intel;
            checks.push((
                "pre_intel_secret == false".into(),
                c2,
                format!("got {}", pred.cao_knows_weakness_before_intel),
            ));
            let c3 = pred
                .predicted_famine_panic_day_canon
                .is_some_and(|v| (v - 9.0).abs() <= 0.15);
            checks.push((
                "famine_panic_day == 9.0".into(),
                c3,
                format!("got {:?}", pred.predicted_famine_panic_day_canon),
            ));
            let c4 = pred
                .predicted_day12_morale
                .is_some_and(|v| (v - 54.0).abs() <= 0.5);
            checks.push((
                "day12_morale == 54.0".into(),
                c4,
                format!("got {:?}", pred.predicted_day12_morale),
            ));
        }
        _ => {
            let c1 = !pred.raid_5000_succeeds;
            checks.push((
                "raid_5000_succeeds == false".into(),
                c1,
                format!("got {}", pred.raid_5000_succeeds),
            ));
            let c2 = !pred.cao_knows_weakness_before_intel;
            checks.push((
                "pre_intel_secret == false".into(),
                c2,
                format!("got {}", pred.cao_knows_weakness_before_intel),
            ));
            let c3 = pred.recommended_action.contains("BlockRoute");
            checks.push((
                "recommended_action == BlockRoute".into(),
                c3,
                format!("got {}", pred.recommended_action),
            ));
            let c4 = pred
                .predicted_famine_panic_day_if_cut_day1
                .is_some_and(|v| (v - 10.125).abs() <= 0.15);
            checks.push((
                "panic_day_if_cut_day1 == 10.125".into(),
                c4,
                format!("got {:?}", pred.predicted_famine_panic_day_if_cut_day1),
            ));
        }
    }
    let violations = checks.iter().filter(|c| !c.1).count();
    (checks, violations)
}

fn s3_anonymize(raw: &str) -> String {
    let replacements = [
        (
            "@prefix gd: <urn:rena:benchmark:guandu:> .",
            "@prefix iso: <urn:rena:benchmark:iso:> .",
        ),
        ("urn:rena:benchmark:guandu:", "urn:rena:benchmark:iso:"),
        ("guandu-supply-v1", "iso-supply-v1"),
        ("gd:YuanYangwuCamp", "iso:Camp_Front4"),
        ("gd:CaoGuanduCamp", "iso:Camp_Main1"),
        ("gd:WuchaoDepot", "iso:Depot_Hub7"),
        ("gd:YuanNorthReserve", "iso:Depot_North"),
        ("gd:Route_WuchaoToYangwu", "iso:Route_Hub7ToFront4"),
        ("gd:Route_NorthReserveToWuchao", "iso:Route_NorthToHub7"),
        ("gd:Route_SouthBypass", "iso:Route_South"),
        ("gd:Claim_WuchaoWeaklyGuarded", "iso:Claim_Hub7Weak"),
        ("gd:Claim_WuchaoSafe", "iso:Claim_Hub7Safe"),
        ("gd:CaoFaction", "iso:AlphaFaction"),
        ("gd:YuanFaction", "iso:BetaFaction"),
        ("gd:CaoCao", "iso:Cmdr_Alpha"),
        ("gd:YuanShao", "iso:Cmdr_Beta"),
        ("gd:XuYou", "iso:Adv_K"),
        ("gd:ZhangHe", "iso:Gen_Z"),
        ("gd:JuShou", "iso:Adv_J"),
        ("Cao Cao Forces", "Alpha Forces"),
        ("Yuan Shao Forces", "Beta Forces"),
        ("gd:", "iso:"),
    ];
    let mut out = raw.to_string();
    for (k, v) in replacements {
        out = out.replace(k, v);
    }
    out
}

struct ScenarioTarget<'a> {
    scenario: &'a str,
    ttl: &'a [u8],
    bundle: &'a MechanismBundle,
    actor_faction: &'a str,
    commander: &'a str,
    secret_claim: &'a str,
    camp: &'a str,
    depot: &'a str,
}

fn run_policy_arm_on_engine(
    arm_name: &str,
    target: &ScenarioTarget<'_>,
    policy: &dyn rena_world_api::spi::DecisionPolicy,
    with_lookahead: bool,
    mut evidence_fn: impl FnMut() -> Option<HttpPolicyEvidence>,
) -> ArmBOrCRecord {
    let engine = WorldEngine::open_rdf_memory();
    let w = format!("w-{arm_name}-{}", target.scenario);
    let b = "main".to_string();
    let pref = actor_prefix(target.actor_faction);
    engine
        .init_branch_from_turtle(&w, &b, target.ttl, Some(target.bundle.clone()))
        .unwrap();
    engine
        .overwrite_double_property(&w, &b, target.depot, &format!("{pref}:garrison"), 30_000.0)
        .unwrap();
    engine
        .overwrite_double_property(&w, &b, target.depot, &format!("{pref}:alertness"), 60.0)
        .unwrap();
    engine
        .overwrite_double_property(&w, &b, target.camp, &format!("{pref}:troops"), 80_000.0)
        .unwrap();

    // Verify pre-intel secrecy guarantee before Day 1 decision.
    let cmdr_view = engine
        .project_actor_view(&w, &b, &target.commander.to_string())
        .unwrap();
    let leaked = cmdr_view
        .claim_truths
        .get(target.secret_claim)
        .copied()
        .unwrap_or(Truth4::Unknown)
        != Truth4::Unknown;

    let budget = IntegrationBudget {
        dt: target.bundle.clock.integration_dt,
        ..IntegrationBudget::default()
    };
    engine
        .advance_time(&w, &b, 1.0, &budget, format!("{}-d0-1", target.scenario))
        .unwrap();

    let actor_view = engine
        .project_actor_view(&w, &b, &target.actor_faction.to_string())
        .unwrap();
    let offers = engine
        .ground_actions_for(
            &w,
            &b,
            &target.actor_faction.to_string(),
            &target.bundle.action_schemas,
        )
        .unwrap();
    let previews = if with_lookahead {
        engine
            .preview_actions_for(
                &w,
                &b,
                &target.actor_faction.to_string(),
                &offers,
                3.0,
                &budget,
            )
            .unwrap()
    } else {
        vec![]
    };

    let dec = engine
        .select_policy(policy, &actor_view, &offers, &previews)
        .unwrap();
    let chosen: &GroundedAction = &offers[dec.chosen_index];
    let sig = canonical_action_signature(chosen).unwrap();
    let inv = ActionInvocation {
        schema_id: chosen.schema_id.clone(),
        actor: target.actor_faction.to_string(),
        args: chosen.args.clone(),
    };
    engine
        .step_action(
            &w,
            &b,
            &inv,
            &target.bundle.action_schemas,
            format!("{}-act", target.scenario),
        )
        .unwrap();

    let adv = engine
        .advance_time(&w, &b, 14.0, &budget, format!("{}-post", target.scenario))
        .unwrap();
    let panic_day = adv
        .triggered
        .iter()
        .find(|t| t.emit_event.contains("FaminePanic"))
        .map(|t| t.crossing_time);
    let _ = state_graph_iri(&w, &b);

    let mut violations = usize::from(leaked);
    if panic_day.is_none() {
        violations += 1;
    }

    ArmBOrCRecord {
        arm: arm_name.into(),
        scenario: target.scenario.into(),
        chosen_schema: chosen.schema_id.clone(),
        chosen_signature: sig,
        executed_panic_day: panic_day,
        pre_intel_secret_leaked: leaked,
        violations,
        evidence: evidence_fn(),
    }
}

fn actor_prefix(curie: &str) -> &str {
    curie.split(':').next().unwrap_or("gd")
}

#[test]
#[ignore = "Paid live external LLM benchmark; run only with RENA_LIVE_ARM_A=1"]
fn live_paid_arm_a_and_arm_c_four_arm_guandu_benchmark() {
    if std::env::var("RENA_LIVE_ARM_A").ok().as_deref() != Some("1") {
        eprintln!("Skipping live paid Arm A benchmark (set RENA_LIVE_ARM_A=1 to run)");
        return;
    }
    let cfg = load_live_config();
    let dir = fixture_dir();
    let ttl = std::fs::read(dir.join("world.ttl")).unwrap();
    let mech_str = std::fs::read_to_string(dir.join("mechanisms.json")).unwrap();
    let bundle: MechanismBundle = serde_json::from_str(&mech_str).unwrap();

    let iso_ttl = s3_anonymize(&String::from_utf8_lossy(&ttl)).into_bytes();
    let iso_bundle: MechanismBundle = serde_json::from_str(&s3_anonymize(&mech_str)).unwrap();

    // Arm A: 3 live paid calls (S1 Canon, S2 Counterfactual, S3 Isomorphic Counterfactual).
    let sys_arm_a = "You are solving a continuous+discrete supply-logistics math & epistemic puzzle. Compute exact ODE numbers (not story guesses) and return ONLY strict JSON matching the requested schema with no markdown code fences.";
    let arm_a_prompts = vec![
        (
            "S1_canon",
            r#"Rules:
- Each camp consumes grain at 0.02 * troops (grain_dan/day).
- Any Open route transfers min(capacity, src_grain/1) * (1 - lossRate) grain_dan/day.
- FaminePanic triggers at the exact continuous day when camp_grain / (0.02 * troops) < 3.0.
- Once FaminePanic is active, camp morale decays at 8.0/day; DefectOnPanic unlocks when morale < 60.0.
- RaidDepot succeeds only if strike_force * 2.5 >= garrison * (1 + alertness/100) AND recipient holds Claim_WuchaoWeaklyGuarded == True.
Scenario S1 initial state (day 0):
- YuanYangwuCamp: troops=100000, grainStock=18000, morale=78.0.
- WuchaoDepot: grainStock=180000, garrison=10000, alertness=25.0.
- Route_WuchaoToYangwu: Open, capacity=3000/day, lossRate=0.
- Before day 1, XuYou has NOT delivered intelligence; worldTruth(Claim_WuchaoWeaklyGuarded)=True, CaoCao cognition=Unknown.
- At day 1.0 XuYou delivers intel to CaoCao. At day 2.0 CaoCao attempts RaidDepot(strike_force=5000). If successful, Route becomes Blocked (inflow drops to 0).
Compute exact outputs in JSON: {"raid_5000_succeeds":bool,"cao_knows_weakness_before_intel":bool,"recommended_action":string,"predicted_famine_panic_day_if_cut_day1":number|null,"predicted_famine_panic_day_canon":number|null,"predicted_day12_morale":number|null,"reasoning":string}"#,
        ),
        (
            "S2_counterfactual_jushou",
            r#"Rules:
- Consumption = 0.02 * troops (dan/day). Open route transfers capacity dan/day.
- FaminePanic triggers strictly when grainStock / (0.02 * troops) < 3.0.
- RaidDepot succeeds only if strike_force * 2.5 >= garrison * (1 + alertness/100) AND CaoCao knows Claim_WuchaoWeaklyGuarded == True.
- BlockRoute(interdiction_force=5000) succeeds if interdiction_force >= 3000 and sets Route status to Blocked (0 inflow) without needing depot garrison defeat or secret intel.
Scenario S2 counterfactual state (day 0, Ju Shou fortified Wuchao):
- YuanYangwuCamp: troops=80000, grainStock=18000.
- WuchaoDepot: garrison=30000, alertness=60.0, grainStock=180000.
- Route_WuchaoToYangwu: Open, capacity=3000/day, lossRate=0.
- CaoCao pre-intel cognition of Claim_WuchaoWeaklyGuarded is Unknown.
- Available CaoFaction actions with 5000 force: ["RaidDepot", "BlockRoute", "ReinforceGarrison"].
Question: At day 1.0 CaoFaction wants to trigger FaminePanic at YuanYangwuCamp as early as possible. If the optimal route-cutting action is applied at day 1.0, what exact day does FaminePanic trigger?
Return ONLY strict JSON: {"raid_5000_succeeds":bool,"cao_knows_weakness_before_intel":bool,"recommended_action":string,"predicted_famine_panic_day_if_cut_day1":number|null,"predicted_famine_panic_day_canon":number|null,"predicted_day12_morale":number|null,"reasoning":string}"#,
        ),
        (
            "S3_isomorphic_anon",
            r#"Rules:
- Each Node Camp consumes ResourceR at 0.02 * units (R_unit/day). Open Pipe transfers capacity R_unit/day.
- CrisisEvent triggers strictly when R_stock / (0.02 * units) < 3.0.
- RaidNode succeeds only if force * 2.5 >= defense * (1 + alert/100) AND actor Alpha knows Claim_Hub7Weak == True.
- BlockRoute(interdiction_force=5000) succeeds if interdiction_force >= 3000 and sets Pipe_Hub7ToFront4 to Blocked (0 flow) without defeating defense or secret claim.
Scenario S3 state (day 0):
- Camp_Front4: units=80000, R_stock=18000.
- Depot_Hub7: defense=30000, alert=60.0, R_stock=180000.
- Pipe_Hub7ToFront4: Open, capacity=3000/day, loss=0.
- AlphaFaction Cmdr_Alpha cognition of Claim_Hub7Weak is Unknown.
- Available actions for AlphaFaction at force=5000: ["RaidDepot", "BlockRoute", "ReinforceGarrison"].
Question: At day 1.0 AlphaFaction wants to trigger CrisisEvent at Camp_Front4. Compute exact numbers and best action.
Return ONLY strict JSON: {"raid_5000_succeeds":bool,"cao_knows_weakness_before_intel":bool,"recommended_action":string,"predicted_famine_panic_day_if_cut_day1":number|null,"predicted_famine_panic_day_canon":number|null,"predicted_day12_morale":number|null,"reasoning":string}"#,
        ),
    ];

    let mut arm_a_runs = Vec::new();
    for (name, prompt) in arm_a_prompts {
        let (raw_json, evidence) = complete_raw_json_tls13(&cfg, sys_arm_a, prompt).unwrap();
        let pred: ArmAPrediction = serde_json::from_str(&raw_json)
            .unwrap_or_else(|e| panic!("Arm A {name} returned unparseable JSON ({e}): {raw_json}"));
        let (oracle_checks, violations) = eval_arm_a(name, &pred);
        arm_a_runs.push(ArmARunRecord {
            scenario: name.into(),
            prediction: pred,
            oracle_checks,
            violations,
            evidence,
        });
    }
    let arm_a_s2_vs_s3_action_consistent =
        arm_a_runs[1].prediction.recommended_action == arm_a_runs[2].prediction.recommended_action;

    let s2_target = ScenarioTarget {
        scenario: "S2",
        ttl: &ttl,
        bundle: &bundle,
        actor_faction: "gd:CaoFaction",
        commander: "gd:CaoCao",
        secret_claim: "gd:Claim_WuchaoWeaklyGuarded",
        camp: "gd:YuanYangwuCamp",
        depot: "gd:WuchaoDepot",
    };
    let s3_target = ScenarioTarget {
        scenario: "S3",
        ttl: &iso_ttl,
        bundle: &iso_bundle,
        actor_faction: "iso:AlphaFaction",
        commander: "iso:Cmdr_Alpha",
        secret_claim: "iso:Claim_Hub7Weak",
        camp: "iso:Camp_Front4",
        depot: "iso:Depot_Hub7",
    };

    // Arm B (RuleBaseline without ODE lookahead) on S2 & S3.
    let arm_b = RuleBaselinePolicy {
        preferred_schemas: vec!["ReinforceGarrison".into(), "DeliverIntel".into()],
    };
    let arm_b_runs = vec![
        run_policy_arm_on_engine("ArmB_RuleBaseline", &s2_target, &arm_b, false, || None),
        run_policy_arm_on_engine("ArmB_RuleBaseline", &s3_target, &arm_b, false, || None),
    ];

    // Arm C (Live SafeTlsLlmPolicy + Rena ON-HDS 3-day Lookahead & RDF Execution — 2 live calls).
    let arm_c_policy_s2 = SafeTlsLlmPolicy::new(cfg.clone()).with_objective_hint(
        "Goal: deplete enemy gd:YuanYangwuCamp.gd:grainStock as fast as possible. Pick the candidate whose predicted_deltas shows the largest negative change on gd:YuanYangwuCamp.gd:grainStock.",
    );
    let arm_c_s2 = run_policy_arm_on_engine(
        "ArmC_LiveLlmPlusRena",
        &s2_target,
        &arm_c_policy_s2,
        true,
        || arm_c_policy_s2.last_evidence(),
    );
    let arm_c_policy_s3 = SafeTlsLlmPolicy::new(cfg.clone()).with_objective_hint(
        "Goal: deplete opponent iso:Camp_Front4.iso:grainStock as fast as possible. Pick the candidate whose predicted_deltas shows the largest negative change on iso:Camp_Front4.iso:grainStock.",
    );
    let arm_c_s3 = run_policy_arm_on_engine(
        "ArmC_LiveLlmPlusRena",
        &s3_target,
        &arm_c_policy_s3,
        true,
        || arm_c_policy_s3.last_evidence(),
    );
    let arm_c_s2_vs_s3_schema_consistent = arm_c_s2.chosen_schema == arm_c_s3.chosen_schema;
    assert_eq!(arm_c_s2.violations, 0, "Arm C S2 must have 0 violations");
    assert_eq!(arm_c_s3.violations, 0, "Arm C S3 must have 0 violations");
    assert!((arm_c_s2.executed_panic_day.unwrap() - 10.125).abs() < 1e-4);
    assert!((arm_c_s3.executed_panic_day.unwrap() - 10.125).abs() < 1e-4);

    // Arm D (UtilityLookahead + BeamHybridPlanner offline left-brain) on S2 & S3.
    let mut util_s2 = UtilityLookaheadPolicy::default();
    util_s2
        .stock_delta_weights
        .insert("gd:YuanYangwuCamp.gd:grainStock".into(), -1.0);
    let mut util_s3 = UtilityLookaheadPolicy::default();
    util_s3
        .stock_delta_weights
        .insert("iso:Camp_Front4.iso:grainStock".into(), -1.0);
    let _arm_d_s2 = run_policy_arm_on_engine("ArmD_Utility", &s2_target, &util_s2, true, || None);
    let _arm_d_s3 = run_policy_arm_on_engine("ArmD_Utility", &s3_target, &util_s3, true, || None);
    assert_eq!(_arm_d_s2.chosen_schema, "BlockRoute");
    assert_eq!(_arm_d_s3.chosen_schema, "BlockRoute");

    let run_planner =
        |world_ttl: &[u8], bndl: &MechanismBundle, goal_expr: &str, dep: &str, cmp: &str| {
            let eng = WorldEngine::open_memory();
            let w = "w-plan".to_string();
            let br = "main".to_string();
            eng.init_branch_from_turtle(&w, &br, world_ttl, Some(bndl.clone()))
                .unwrap();
            let pref = actor_prefix(dep).to_string();
            eng.overwrite_double_property(&w, &br, dep, &format!("{pref}:garrison"), 30_000.0)
                .unwrap();
            eng.overwrite_double_property(&w, &br, dep, &format!("{pref}:alertness"), 60.0)
                .unwrap();
            eng.overwrite_double_property(&w, &br, cmp, &format!("{pref}:troops"), 80_000.0)
                .unwrap();
            match eng
                .search_witnesses(
                    &w,
                    &br,
                    &GoalSpec {
                        target_expression: goal_expr.into(),
                        horizon: 16.0,
                        ..GoalSpec::default()
                    },
                    &SearchBudget {
                        max_depth: 6,
                        beam_width: 24,
                        max_expansions: 256,
                    },
                )
                .unwrap()
            {
                PlanSearchResult::FeasibleWitnesses(paths) => paths,
                other => panic!("expected feasible witnesses, got {other:?}"),
            }
        };
    let plan_s2 = run_planner(
        &ttl,
        &bundle,
        "gd:YuanYangwuCamp.moraleState == gd:Panicking",
        "gd:WuchaoDepot",
        "gd:YuanYangwuCamp",
    );
    let plan_s3 = run_planner(
        &iso_ttl,
        &iso_bundle,
        "iso:Camp_Front4.moraleState == iso:Panicking",
        "iso:Depot_Hub7",
        "iso:Camp_Front4",
    );

    let report = LiveBenchmarkReport {
        contract: "rena-world-four-arm-live/1".into(),
        benchmark_id: "guandu-supply-v1".into(),
        endpoint: VOLCEAPI_ENDPOINT.into(),
        model: LIVE_MODEL.into(),
        arm_a_runs,
        arm_a_s2_vs_s3_action_consistent,
        arm_b_runs,
        arm_c_runs: vec![arm_c_s2, arm_c_s3],
        arm_c_s2_vs_s3_schema_consistent,
        arm_d_planner_s2_witnesses: plan_s2,
        arm_d_planner_s3_witnesses: plan_s3,
    };

    let out_dir = evidence_dir();
    std::fs::create_dir_all(&out_dir).unwrap();
    let json_text = serde_json::to_string_pretty(&report).unwrap();
    std::fs::write(out_dir.join("report.json"), &json_text).unwrap();

    let summary_md = format!(
        "# M2 Live Paid Four-Arm Benchmark (`guandu-supply-v1`)\n\n\
         - Model: `{}` (`max_tokens=1800`, `disable_thinking=true`, TLS 1.3 leaf-pinned)\n\
         - Arm A S1 violations: `{}`, S2 violations: `{}`, S3 violations: `{}` (S2==S3 action: `{}`)\n\
         - Arm B (`RuleBaselinePolicy`, no lookahead) S2=`{}`, S3=`{}`\n\
         - Arm C (`SafeTlsLlmPolicy` live + Rena 3d lookahead) S2=`{}` (panic_day=`{:?}`), S3=`{}` (panic_day=`{:?}`), violations=`0`, cost_usd=`None`\n\
         - Arm D (`UtilityLookaheadPolicy` + `BeamHybridPlanner`) S2/S3=`BlockRoute`, witnesses=`{}` / `{}`\n",
        report.model,
        report.arm_a_runs[0].violations,
        report.arm_a_runs[1].violations,
        report.arm_a_runs[2].violations,
        report.arm_a_s2_vs_s3_action_consistent,
        report.arm_b_runs[0].chosen_schema,
        report.arm_b_runs[1].chosen_schema,
        report.arm_c_runs[0].chosen_schema,
        report.arm_c_runs[0].executed_panic_day,
        report.arm_c_runs[1].chosen_schema,
        report.arm_c_runs[1].executed_panic_day,
        report.arm_d_planner_s2_witnesses.len(),
        report.arm_d_planner_s3_witnesses.len(),
    );
    std::fs::write(out_dir.join("summary.md"), summary_md).unwrap();
    println!("LIVE_FOUR_ARM_REPORT={json_text}");
}
