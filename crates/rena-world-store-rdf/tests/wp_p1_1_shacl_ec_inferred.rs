use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::DiskDataset;
use rena_world_spi::{
    ClockSpec, CommittedEvent, DimensionsSpec, FlowEndpoint, FlowMatch, FlowTemplate,
    MechanismBundle, SpiError, StepReceiptMeta, WorldDelta, WorldStore, RDF_TYPE, ST_NS,
    WORLD_EVENT_KIND, XSD_DECIMAL, XSD_DOUBLE,
};
use rena_world_store_rdf::RdfWorldStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use tempfile::tempdir;

const PSYCH_NS: &str = "https://rena.dev/psych#";

const SCHEMA_TTL: &[u8] = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ps: <https://rena.dev/psych#> .

ps:Spy rdfs:subClassOf ps:Agent .
ps:DoubleAgent rdfs:subClassOf ps:Spy .

ps:AgentDataShape
    a sh:NodeShape ;
    sh:targetClass ps:Agent ;
    sh:property [
        sh:path ps:codeName ;
        sh:minCount 1 ;
        sh:datatype xsd:string ;
    ] ;
    sh:property [
        sh:path ps:clearance ;
        sh:minCount 1 ;
        sh:datatype xsd:integer ;
    ] ;
    sh:property [
        sh:path ps:relationPhase ;
        sh:minCount 1 ;
    ] .
"#;

const VALID_STATE_TTL: &[u8] = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ps: <https://rena.dev/psych#> .

ps:LinMo a ps:DoubleAgent ;
    ps:codeName "Vesper" ;
    ps:clearance "3"^^xsd:integer ;
    ps:relationPhase ps:Guarded ;
    ps:suspicion "0.3"^^xsd:double .
"#;

const INVALID_STATE_TTL: &[u8] = br#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ps: <https://rena.dev/psych#> .

ps:LinMo a ps:DoubleAgent ;
    ps:clearance "3"^^xsd:integer ;
    ps:relationPhase ps:Guarded .
"#;

fn test_mechanism_bundle() -> MechanismBundle {
    let mut property_units = BTreeMap::new();
    property_units.insert("ps:suspicion".into(), "1".into());
    MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "psych-shacl-ec-test".into(),
        dimensions: DimensionsSpec {
            base: vec!["day".into()],
            conversions: Vec::new(),
            property_units,
        },
        clock: ClockSpec::default(),
        flow_templates: vec![FlowTemplate {
            id: "suspicion_growth".into(),
            description: "sample stock writer".into(),
            match_spec: FlowMatch {
                entity_type: "ps:Agent".into(),
                var: Some("self".into()),
                ..FlowMatch::default()
            },
            active_when: None,
            rate_expression: "0.1[1/day] * self.suspicion".into(),
            rate_unit: "1/day".into(),
            outflow: None,
            inflow: Some(FlowEndpoint {
                target: "self".into(),
                stock: "ps:suspicion".into(),
            }),
            equation_spec: None,
        }],
        ..MechanismBundle::default()
    }
}

#[test]
fn r1_shacl_commit_gate_with_schema_subclass_closure_and_rollback() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("shacl-gate.db");
    let ds = Arc::new(DiskDataset::open(&db_path, 16).unwrap());
    let store = RdfWorldStore::new(Arc::clone(&ds));

    store.set_schema_turtle("w1", SCHEMA_TTL).unwrap();

    // Missing ps:codeName on ps:DoubleAgent (2-hop rdfs:subClassOf ps:Agent) rejected on init.
    let bad_init = store.init_branch_with_meta(
        "w1",
        "bad",
        INVALID_STATE_TTL,
        Some(test_mechanism_bundle()),
        PSYCH_NS,
        "ps",
        false,
    );
    assert!(
        matches!(bad_init, Err(SpiError::AdmissionDenied(_))),
        "expected SHACL AdmissionDenied on bad init, got {bad_init:?}"
    );
    assert!(store.snapshot(&"w1".into(), &"bad".into()).is_err());

    // Valid init + P0-P1 MechanismBundle JSON anchor (exempt from SHACL validation).
    let head0 = store
        .init_branch_with_meta(
            "w1",
            "main",
            VALID_STATE_TTL,
            Some(test_mechanism_bundle()),
            PSYCH_NS,
            "ps",
            false,
        )
        .unwrap();

    let snap0 = store.snapshot(&"w1".into(), &"main".into()).unwrap();
    let agents = snap0.entities_of_type("ps:Agent");
    assert_eq!(agents, vec![format!("{PSYCH_NS}LinMo")]);

    // Deleting required ps:codeName during commit_cas fails BEFORE write tx & rolls back cleanly.
    let linmo = Term::NamedNode(NamedNode::new(format!("{PSYCH_NS}LinMo")));
    let code_p = NamedNode::new(format!("{PSYCH_NS}codeName"));
    let bad_delta = WorldDelta {
        world_id: "w1".into(),
        branch_id: "main".into(),
        quad_deletes: vec![Quad::triple(
            linmo.clone(),
            code_p,
            Term::Literal(Literal {
                lexical: "Vesper".into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        )],
        ..WorldDelta::default()
    };
    let err = store
        .commit_cas(
            &head0,
            &bad_delta,
            &StepReceiptMeta {
                operation_id: "drop-code".into(),
                actor: None,
                cause: "test".into(),
            },
        )
        .unwrap_err();
    assert!(matches!(err, SpiError::AdmissionDenied(_)), "got {err:?}");

    drop(snap0);
    drop(store);
    drop(ds);

    // Cold reopen confirms zero mutation & original head preserved.
    let ds2 = Arc::new(DiskDataset::open(&db_path, 16).unwrap());
    let store2 = RdfWorldStore::new(ds2);
    let snap2 = store2.snapshot(&"w1".into(), &"main".into()).unwrap();
    assert_eq!(snap2.head_digest(), &head0);
    assert_eq!(snap2.object_values("ps:LinMo", "ps:codeName").len(), 1);
}

#[test]
fn r2_ec_discrete_and_threshold_emission_excludes_continuous_stocks() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("ec-emit.db");
    let ds = Arc::new(DiskDataset::open(&db_path, 16).unwrap());
    let store = RdfWorldStore::new(Arc::clone(&ds));
    store.set_schema_turtle("w1", SCHEMA_TTL).unwrap();

    let bundle = test_mechanism_bundle();
    let head0 = store
        .init_branch_with_meta(
            "w1",
            "main",
            VALID_STATE_TTL,
            Some(bundle),
            PSYCH_NS,
            "ps",
            false,
        )
        .unwrap();

    let linmo = Term::NamedNode(NamedNode::new(format!("{PSYCH_NS}LinMo")));
    let phase_p = NamedNode::new(format!("{PSYCH_NS}relationPhase"));
    let guarded = Term::NamedNode(NamedNode::new(format!("{PSYCH_NS}Guarded")));
    let ruptured = Term::NamedNode(NamedNode::new(format!("{PSYCH_NS}Ruptured")));
    let sus_p = NamedNode::new(format!("{PSYCH_NS}suspicion"));

    // 1. Initial :ec emits ec:initially for discrete facts, ZERO for continuous ps:suspicion.
    let ec0 = store.build_event_calculus("w1", "main").unwrap();
    assert!(ec0.holds_at(
        &(
            linmo.clone(),
            Term::NamedNode(phase_p.clone()),
            guarded.clone()
        ),
        rena_owl::ec::engine::f64_key(0.0)
    ));
    let ec_quads0 = store.branch_ec_quads("w1", "main").unwrap();
    let ec_cnt0 = ec_quads0.len();
    assert!(ec_cnt0 > 0);
    assert!(ec_quads0
        .iter()
        .all(|q| !matches!(&q.o, Term::NamedNode(n) if n.0 == sus_p.0)));

    // 2. Pure continuous stock step emits ZERO ec:* triples.
    let cont_delta = WorldDelta {
        world_id: "w1".into(),
        branch_id: "main".into(),
        new_time: Some(1.0),
        quad_deletes: vec![Quad::triple(
            linmo.clone(),
            sus_p.clone(),
            Term::Literal(Literal {
                lexical: "0.3".into(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            }),
        )],
        quad_inserts: vec![Quad::triple(
            linmo.clone(),
            sus_p.clone(),
            Term::Literal(Literal {
                lexical: "0.55".into(),
                datatype: Some(NamedNode::new(XSD_DOUBLE)),
                lang: None,
                dir: None,
            }),
        )],
        ..WorldDelta::default()
    };
    let rc1 = store
        .commit_cas(
            &head0,
            &cont_delta,
            &StepReceiptMeta {
                operation_id: "cont-step".into(),
                actor: None,
                cause: "continuous_advance".into(),
            },
        )
        .unwrap();
    assert_eq!(store.branch_ec_quads("w1", "main").unwrap().len(), ec_cnt0);

    // 3. Discrete property transition + BetrayalTriggered event + schema_inferred write.
    let reinforcing_iri = format!("{ST_NS}ReinforcingLoop");
    let inf_quads = vec![Quad::triple(
        Term::NamedNode(NamedNode::new("urn:rena:st:loop:0")),
        NamedNode::new(RDF_TYPE),
        Term::NamedNode(NamedNode::new(&reinforcing_iri)),
    )];
    let disc_delta = WorldDelta {
        world_id: "w1".into(),
        branch_id: "main".into(),
        new_time: Some(2.5),
        quad_deletes: vec![
            Quad::triple(linmo.clone(), phase_p.clone(), guarded.clone()),
            Quad::triple(
                linmo.clone(),
                sus_p.clone(),
                Term::Literal(Literal {
                    lexical: "0.55".into(),
                    datatype: Some(NamedNode::new(XSD_DOUBLE)),
                    lang: None,
                    dir: None,
                }),
            ),
        ],
        quad_inserts: vec![
            Quad::triple(linmo.clone(), phase_p.clone(), ruptured.clone()),
            Quad::triple(
                linmo.clone(),
                sus_p,
                Term::Literal(Literal {
                    lexical: "0.65".into(),
                    datatype: Some(NamedNode::new(XSD_DOUBLE)),
                    lang: None,
                    dir: None,
                }),
            ),
        ],
        events: vec![CommittedEvent {
            event_id: "th:betrayal:1".into(),
            kind: "ps:BetrayalTriggered".into(),
            time: 2.5,
            target_entity: format!("{PSYCH_NS}LinMo"),
            ..CommittedEvent::default()
        }],
        schema_inferred_quads: Some(inf_quads),
        ..WorldDelta::default()
    };
    let rc2 = store
        .commit_cas(
            &rc1.new_head,
            &disc_delta,
            &StepReceiptMeta {
                operation_id: "betrayal".into(),
                actor: None,
                cause: "continuous_advance".into(),
            },
        )
        .unwrap();

    // Fork branch isolates :ec & :schema_inferred, and delete_branch drops them cleanly.
    let whatif_head = store
        .fork_branch(&"w1".into(), &"main".into(), &"whatif".into())
        .unwrap();
    assert!(!whatif_head.is_empty());
    assert!(!store.branch_ec_quads("w1", "whatif").unwrap().is_empty());
    assert!(!store
        .branch_schema_inferred_quads("w1", "whatif")
        .unwrap()
        .is_empty());

    drop(store);
    drop(ds);

    // Cold reopen checks ec:happensAt xsd:decimal, half-open intervals, and schema_inferred R-loop.
    let ds2 = Arc::new(DiskDataset::open(&db_path, 16).unwrap());
    let store2 = RdfWorldStore::new(ds2);
    let ec_quads2 = store2.branch_ec_quads("w1", "main").unwrap();
    assert!(ec_quads2.len() > ec_cnt0);
    assert!(ec_quads2.iter().all(|q| {
        if q.p.0 == "https://rena.dev/ec#happensAt" {
            matches!(&q.o, Term::Literal(l) if l.datatype.as_ref().map(|d| d.0.as_str()) == Some(XSD_DECIMAL))
        } else {
            true
        }
    }));

    let ec = store2.build_event_calculus("w1", "main").unwrap();
    let k_guarded = (linmo.clone(), Term::NamedNode(phase_p.clone()), guarded);
    let k_ruptured = (linmo.clone(), Term::NamedNode(phase_p), ruptured);
    let k_event = (
        linmo,
        Term::NamedNode(NamedNode::new(WORLD_EVENT_KIND)),
        Term::Literal(Literal {
            lexical: "ps:BetrayalTriggered".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    );
    assert!(ec.holds_at(&k_guarded, rena_owl::ec::engine::f64_key(1.0)));
    assert!(!ec.holds_at(&k_guarded, rena_owl::ec::engine::f64_key(2.5)));
    assert!(!ec.holds_at(&k_ruptured, rena_owl::ec::engine::f64_key(2.4)));
    assert!(ec.holds_at(&k_ruptured, rena_owl::ec::engine::f64_key(2.5)));
    assert!(ec.holds_at(&k_event, rena_owl::ec::engine::f64_key(2.5)));

    let inf = store2.branch_schema_inferred_quads("w1", "main").unwrap();
    assert!(
        inf.iter()
            .any(|q| q.p.0 == RDF_TYPE
                && matches!(&q.o, Term::NamedNode(n) if n.0 == reinforcing_iri))
    );

    // Verify fork/delete isolation.
    store2.delete_branch("w1", "whatif").unwrap();
    assert!(store2.branch_ec_quads("w1", "whatif").unwrap().is_empty());
    assert!(store2
        .branch_schema_inferred_quads("w1", "whatif")
        .unwrap()
        .is_empty());
    assert!(!store2.branch_ec_quads("w1", "main").unwrap().is_empty());
    assert!(!rc2.new_head.is_empty());
}
