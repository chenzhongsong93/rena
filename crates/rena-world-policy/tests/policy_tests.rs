use rena_world_policy::{
    audit_permutation_invariance, canonical_action_signature, RuleBaselinePolicy,
    UtilityLookaheadPolicy,
};
use rena_world_spi::{
    ActionArgValue, ActionConsequencePreview, ActorView, DecisionPolicy, GroundedAction, PrefixMap,
    Truth4,
};
use std::collections::BTreeMap;

fn sample_actor_view() -> ActorView {
    let mut claims = BTreeMap::new();
    claims.insert("ar:ClaimAudit".into(), Truth4::True);
    ActorView {
        world_id: "w-m2".into(),
        branch_id: "main".into(),
        actor: "ar:Archivist".into(),
        current_time_bits: 0f64.to_bits(),
        prefixes: PrefixMap::default(),
        visible_facts: vec![],
        assertions: vec![],
        claim_truths: claims,
    }
}

fn v05_candidate_offer() -> (Vec<GroundedAction>, Vec<ActionConsequencePreview>) {
    let mut a0_args = BTreeMap::new();
    a0_args.insert(
        "actor".into(),
        ActionArgValue::Symbol("ar:Archivist".into()),
    );
    a0_args.insert("seal".into(), ActionArgValue::Symbol("ar:BrassSeal".into()));

    let mut a1_args = BTreeMap::new();
    a1_args.insert(
        "actor".into(),
        ActionArgValue::Symbol("ar:Archivist".into()),
    );
    a1_args.insert(
        "token".into(),
        ActionArgValue::Symbol("ar:ClaimAudit".into()),
    );

    let mut a2_args = BTreeMap::new();
    a2_args.insert(
        "actor".into(),
        ActionArgValue::Symbol("ar:Archivist".into()),
    );
    a2_args.insert("wing".into(), ActionArgValue::Symbol("ar:EastWing".into()));

    let grounded = vec![
        GroundedAction {
            schema_id: "archive_move".into(),
            args: a2_args,
        },
        GroundedAction {
            schema_id: "archive_pick_seal".into(),
            args: a0_args,
        },
        GroundedAction {
            schema_id: "archive_submit_claim".into(),
            args: a1_args,
        },
    ];

    let mut d0 = BTreeMap::new();
    d0.insert("ar:sealed".into(), 0.0);
    let mut d1 = BTreeMap::new();
    d1.insert("ar:sealed".into(), 1.0);
    d1.insert("ar:alarm".into(), 0.25);
    let mut d2 = BTreeMap::new();
    d2.insert("ar:delivered".into(), 1.0);

    let previews = vec![
        ActionConsequencePreview {
            action_index: 2,
            predicted_deltas: d2,
            triggered_events: vec!["ev:audit".into(), "ev:unlock".into()],
        },
        ActionConsequencePreview {
            action_index: 0,
            predicted_deltas: d0,
            triggered_events: vec![],
        },
        ActionConsequencePreview {
            action_index: 1,
            predicted_deltas: d1,
            triggered_events: vec!["ev:seal".into()],
        },
    ];
    (grounded, previews)
}

#[test]
fn utility_lookahead_and_baseline_are_100_percent_order_and_tie_invariant() {
    let view = sample_actor_view();
    let (grounded, previews) = v05_candidate_offer();

    let mut policy = UtilityLookaheadPolicy::default();
    policy
        .stock_delta_weights
        .insert("ar:delivered".into(), 10.0);
    policy.stock_delta_weights.insert("ar:sealed".into(), 4.0);
    policy.stock_delta_weights.insert("ar:alarm".into(), -2.0);
    policy.event_weights.insert("ev:unlock".into(), 1.0);
    policy.positive_claim_bonus = 2.0;

    let all_6_perms = vec![
        vec![0, 1, 2],
        vec![0, 2, 1],
        vec![1, 0, 2],
        vec![1, 2, 0],
        vec![2, 0, 1],
        vec![2, 1, 0],
    ];
    let (chosen_sig, audited) =
        audit_permutation_invariance(&policy, &view, &grounded, &previews, &all_6_perms).unwrap();
    assert_eq!(audited, 6);
    assert_eq!(
        chosen_sig,
        canonical_action_signature(&grounded[2]).unwrap()
    );

    // Identical utility tie across all 3 candidates must still be 100% permutation-invariant.
    let zero_policy = UtilityLookaheadPolicy::default();
    let (tied_sig, _) =
        audit_permutation_invariance(&zero_policy, &view, &grounded, &previews, &all_6_perms)
            .unwrap();
    let min_sig = grounded
        .iter()
        .map(|g| canonical_action_signature(g).unwrap())
        .min()
        .unwrap();
    assert_eq!(tied_sig, min_sig);

    // Event order inside ActionConsequencePreview must not alter scores/choices either.
    let mut rev_events_previews = previews.clone();
    rev_events_previews[0].triggered_events.reverse();
    let dec_a = policy.select(&view, &grounded, &previews).unwrap();
    let dec_b = policy
        .select(&view, &grounded, &rev_events_previews)
        .unwrap();
    assert_eq!(
        canonical_action_signature(&grounded[dec_a.chosen_index]).unwrap(),
        canonical_action_signature(&grounded[dec_b.chosen_index]).unwrap()
    );

    let baseline = RuleBaselinePolicy {
        preferred_schemas: vec!["archive_pick_seal".into()],
    };
    let (base_sig, _) =
        audit_permutation_invariance(&baseline, &view, &grounded, &previews, &all_6_perms).unwrap();
    assert_eq!(base_sig, canonical_action_signature(&grounded[1]).unwrap());
}

#[test]
fn pointwise_calibrated_policy_distills_calibrates_ece_and_is_permutation_invariant() {
    use rena_world_policy::{PointwiseCalibratedPolicy, TrajectorySample};
    use rena_world_spi::ActionArgValue;

    let view = sample_actor_view();
    let act_cure = GroundedAction {
        schema_id: "AdministerAntidotePill".into(),
        args: BTreeMap::from([(
            "host".into(),
            ActionArgValue::Symbol("jg:Outcast_Apprentice".into()),
        )]),
    };
    let act_panic = GroundedAction {
        schema_id: "WaitAndObserve".into(),
        args: BTreeMap::from([(
            "actor".into(),
            ActionArgValue::Symbol("jg:Outcast_Apprentice".into()),
        )]),
    };
    let act_herb = GroundedAction {
        schema_id: "ApplyCrimsonHerb".into(),
        args: BTreeMap::from([(
            "host".into(),
            ActionArgValue::Symbol("jg:Outcast_Apprentice".into()),
        )]),
    };

    let grounded = vec![act_panic.clone(), act_cure.clone(), act_herb.clone()];
    let previews = vec![
        ActionConsequencePreview {
            action_index: 0,
            predicted_deltas: BTreeMap::from([("jg:Outcast_Apprentice.toxicity".into(), 55.0)]),
            triggered_events: vec!["ToxinFatalCrisis".into()],
        },
        ActionConsequencePreview {
            action_index: 1,
            predicted_deltas: BTreeMap::from([
                ("jg:Outcast_Apprentice.toxicity".into(), -70.0),
                ("jg:Outcast_Apprentice.herb_relief_score".into(), 0.0),
            ]),
            triggered_events: Vec::new(),
        },
        ActionConsequencePreview {
            action_index: 2,
            predicted_deltas: BTreeMap::from([
                ("jg:Outcast_Apprentice.toxicity".into(), -35.0),
                ("jg:Outcast_Apprentice.herb_relief_score".into(), 1.0),
            ]),
            triggered_events: Vec::new(),
        },
    ];

    let cure_sig = canonical_action_signature(&act_cure).unwrap();
    let samples = vec![
        TrajectorySample {
            actor_view: view.clone(),
            grounded: grounded.clone(),
            lookahead: previews.clone(),
            chosen_canonical_sig: cure_sig.clone(),
        },
        TrajectorySample {
            actor_view: view.clone(),
            grounded: vec![act_herb, act_panic, act_cure.clone()],
            lookahead: vec![
                ActionConsequencePreview {
                    action_index: 0,
                    predicted_deltas: previews[2].predicted_deltas.clone(),
                    triggered_events: Vec::new(),
                },
                ActionConsequencePreview {
                    action_index: 1,
                    predicted_deltas: previews[0].predicted_deltas.clone(),
                    triggered_events: vec!["ToxinFatalCrisis".into()],
                },
                ActionConsequencePreview {
                    action_index: 2,
                    predicted_deltas: previews[1].predicted_deltas.clone(),
                    triggered_events: Vec::new(),
                },
            ],
            chosen_canonical_sig: cure_sig.clone(),
        },
    ];

    let mut policy = PointwiseCalibratedPolicy::fit_from_trajectories(&samples, 120, 0.35)
        .expect("distillation succeeds");
    let dec = policy.select(&view, &grounded, &previews).unwrap();
    assert_eq!(dec.chosen_index, 1, "must select AdministerAntidotePill");

    let (ece_before, ece_after) = policy.calibrate_temperature(&samples).unwrap();
    assert!(
        ece_after <= ece_before + 1e-12,
        "calibration must not worsen ECE: before={ece_before}, after={ece_after}"
    );

    let probs = policy
        .calibrated_probabilities(&view, &grounded, &previews)
        .unwrap();
    let sum: f64 = probs.iter().sum();
    assert!((sum - 1.0).abs() < 1e-9);
    assert!(probs[1] > probs[0] && probs[1] > probs[2]);

    let perms = vec![
        vec![0, 1, 2],
        vec![1, 2, 0],
        vec![2, 0, 1],
        vec![2, 1, 0],
        vec![1, 0, 2],
        vec![0, 2, 1],
    ];
    let (sig, checked) =
        audit_permutation_invariance(&policy, &view, &grounded, &previews, &perms).unwrap();
    assert_eq!(sig, cure_sig);
    assert_eq!(checked, 6);
}

#[test]
fn utility_lookahead_has_explicit_preferences_detects_defaults() {
    let empty = UtilityLookaheadPolicy::default();
    assert!(!empty.has_explicit_preferences());

    let with_bonus = UtilityLookaheadPolicy {
        positive_claim_bonus: 1.5,
        ..Default::default()
    };
    assert!(with_bonus.has_explicit_preferences());

    let mut with_weight = UtilityLookaheadPolicy::default();
    with_weight.schema_weights.insert("act:probe".into(), 2.0);
    assert!(with_weight.has_explicit_preferences());
}
