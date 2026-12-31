mod common;

use common::{
    compile_narrative_mutation, compile_narrative_world, NarrativeActorSpec, NarrativeLocationSpec,
    NarrativeRelationshipSpec, NarrativeWorldDraft, NarrativeWorldMutation,
    NARRATIVE_MUTATION_CONTRACT_V1, NARRATIVE_WORLD_CONTRACT_V1,
};
use rena_world_compiler::{DraftDimensions, DraftStockSpec};
use rena_world_spi::{AnchorSpec, ClockSpec, EventVisibility, SpiError};
use std::collections::{BTreeMap, BTreeSet};

fn base_draft() -> NarrativeWorldDraft {
    NarrativeWorldDraft {
        contract: NARRATIVE_WORLD_CONTRACT_V1.into(),
        world_id: "w-anchors".into(),
        prefix: Some("st".into()),
        description: "Anchors and psychological/relational stocks".into(),
        dimensions: DraftDimensions {
            base: vec!["trust_pt".into(), "tension_pt".into(), "day".into()],
            ..DraftDimensions::default()
        },
        clock: Some(ClockSpec {
            time_unit: "day".into(),
            integration_dt: 0.25,
            horizon_days: 5.0,
        }),
        actors: vec![
            NarrativeActorSpec {
                id: "Alice".into(),
                roles: vec!["Protagonist".into()],
                location: Some("Library".into()),
                faction: None,
                status: None,
                properties: BTreeMap::new(),
                stocks: BTreeMap::from([(
                    "anxiety".into(),
                    DraftStockSpec {
                        value: 15.0,
                        unit: "tension_pt".into(),
                    },
                )]),
            },
            NarrativeActorSpec {
                id: "Bob".into(),
                roles: vec![],
                location: Some("Library".into()),
                faction: None,
                status: None,
                properties: BTreeMap::new(),
                stocks: BTreeMap::new(),
            },
        ],
        locations: vec![NarrativeLocationSpec {
            id: "Library".into(),
            tags: vec![],
            status: None,
            properties: BTreeMap::new(),
            stocks: BTreeMap::new(),
        }],
        doors: vec![],
        items: vec![],
        clues: vec![],
        timers: vec![],
        relationships: vec![NarrativeRelationshipSpec {
            id: "RelAliceBob".into(),
            from: "Alice".into(),
            to: "Bob".into(),
            kind: Some("Rivalry".into()),
            properties: BTreeMap::from([("stance".into(), "guarded".into())]),
            stocks: BTreeMap::from([(
                "trust".into(),
                DraftStockSpec {
                    value: 40.0,
                    unit: "trust_pt".into(),
                },
            )]),
        }],
        anchors: vec![
            AnchorSpec {
                id: "Q1_Betrayal".into(),
                kind: "question".into(),
                summary: "Will \"Alice\" expose Bob's forgery?".into(),
                focus_entities: vec!["Alice".into(), "RelAliceBob".into()],
                target_stock: Some("RelAliceBob.trust".into()),
                activation_condition: Some("RelAliceBob.trust < 20[trust_pt]".into()),
                weight: Some(1.5),
            },
            AnchorSpec {
                id: "Att_Reconciliation".into(),
                kind: "attractor".into(),
                summary: "Joint confession attractor".into(),
                focus_entities: vec!["Alice".into(), "Bob".into()],
                target_stock: Some("Alice.anxiety".into()),
                activation_condition: None,
                weight: Some(0.8),
            },
            AnchorSpec {
                id: "Seed_OldDebt".into(),
                kind: "dormant_seed".into(),
                summary: "Latent vault debt seed".into(),
                focus_entities: vec!["Library".into()],
                target_stock: None,
                activation_condition: None,
                weight: Some(0.2),
            },
        ],
        stocks: BTreeMap::new(),
        flows: vec![],
        triggers: vec![],
        actions: vec![rena_world_spi::ActionSchema {
            id: "SecretNotePass".into(),
            visibility: EventVisibility::Witnesses(BTreeSet::from(["?actor".into()])),
            ..rena_world_spi::ActionSchema::default()
        }],
        include_standard_actions: false,
        standard_action_sets: vec![],
    }
}

#[test]
fn r4_narrative_anchors_dormant_seeds_and_relational_stocks_compile_and_fail_closed() {
    let draft = base_draft();
    let pkg = compile_narrative_world(&draft, "urn:rena:anchors:").unwrap();

    // 1. Anchors preserved in MechanismBundle and RDF Turtle.
    assert_eq!(pkg.mechanism_bundle.anchors.len(), 3);
    assert!(pkg
        .turtle
        .contains("st:Q1_Betrayal a st:Anchor, st:QuestionAnchor"));
    assert!(pkg
        .turtle
        .contains("st:Att_Reconciliation a st:Anchor, st:AttractorSpec"));
    assert!(pkg
        .turtle
        .contains("st:Seed_OldDebt a st:Anchor, st:DormantSeed"));
    assert!(pkg
        .turtle
        .contains("st:RelAliceBob a st:Relationship, st:Rivalry"));
    assert!(pkg.turtle.contains("st:trust \"40.0\"^^xsd:double"));
    assert!(pkg.turtle.contains("st:anxiety \"15.0\"^^xsd:double"));
    assert_eq!(
        pkg.mechanism_bundle
            .dimensions
            .property_units
            .get("trust")
            .map(String::as_str),
        Some("trust_pt")
    );
    assert_eq!(
        pkg.mechanism_bundle
            .dimensions
            .property_units
            .get("anxiety")
            .map(String::as_str),
        Some("tension_pt")
    );

    // 2. Canonical bundle roundtrip preserves EventVisibility and Anchors cleanly.
    let bytes = pkg.mechanism_bundle.canonical_anchor_json_bytes().unwrap();
    let raw = String::from_utf8(bytes).unwrap();
    let decoded = rena_world_spi::MechanismBundle::from_anchor_or_raw_json(&raw).unwrap();
    assert_eq!(decoded.anchors, draft.anchors);
    assert_eq!(
        decoded.action_schemas[0].visibility,
        EventVisibility::Witnesses(BTreeSet::from(["?actor".into()]))
    );

    // 3. Incremental mutation accepts add_relationships & add_anchors.
    let mut_res = compile_narrative_mutation(
        &NarrativeWorldMutation {
            contract: NARRATIVE_MUTATION_CONTRACT_V1.into(),
            add_relationships: vec![NarrativeRelationshipSpec {
                id: "RelBobLibrary".into(),
                from: "Bob".into(),
                to: "Library".into(),
                kind: None,
                properties: BTreeMap::new(),
                stocks: BTreeMap::from([(
                    "familiarity".into(),
                    DraftStockSpec {
                        value: 8.0,
                        unit: "trust_pt".into(),
                    },
                )]),
            }],
            add_anchors: vec![AnchorSpec {
                id: "Seed_HiddenDoor".into(),
                kind: "dormant_seed".into(),
                summary: "Later bookcase seed".into(),
                focus_entities: vec!["Library".into()],
                target_stock: None,
                activation_condition: None,
                weight: Some(0.4),
            }],
            ..NarrativeWorldMutation::default()
        },
        "urn:rena:anchors:",
        "st",
        "day",
        2.0,
    )
    .unwrap();
    assert!(mut_res
        .turtle_inserts
        .contains("st:RelBobLibrary a st:Relationship"));
    assert!(mut_res
        .turtle_inserts
        .contains("st:Seed_HiddenDoor a st:Anchor, st:DormantSeed"));

    // 4. Fail-closed validations: unknown focus_entity, duplicate anchor id, negative/NaN weight.
    let mut bad_ref = base_draft();
    bad_ref.anchors[0]
        .focus_entities
        .push("MissingEntity".into());
    assert!(matches!(
        compile_narrative_world(&bad_ref, "urn:rena:anchors:"),
        Err(SpiError::UnknownEntity(_))
    ));

    let mut dup_anchor = base_draft();
    dup_anchor.anchors[1].id = "Q1_Betrayal".into();
    assert!(matches!(
        compile_narrative_world(&dup_anchor, "urn:rena:anchors:"),
        Err(SpiError::ParseError(_))
    ));

    let mut bad_weight = base_draft();
    bad_weight.anchors[0].weight = Some(f64::NAN);
    assert!(matches!(
        compile_narrative_world(&bad_weight, "urn:rena:anchors:"),
        Err(SpiError::NonFiniteNumber(_))
    ));

    let mut neg_weight = base_draft();
    neg_weight.anchors[0].weight = Some(-1.0);
    assert!(matches!(
        compile_narrative_world(&neg_weight, "urn:rena:anchors:"),
        Err(SpiError::NonFiniteNumber(_))
    ));
}
