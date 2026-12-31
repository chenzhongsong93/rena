use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_world_spi::{EventVisibility, FactValue, IntentTerm, MAX_FACT_TERM_DEPTH};
use std::sync::Arc;

#[test]
fn fact_value_and_intent_term_roundtrip_nested_triple_and_base_dir() {
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/actor1")),
        NamedNode::new("https://example.org/believes"),
        Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    let outer = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new("https://example.org/claim1")),
        NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        Term::Triple(Arc::new(inner)),
    )));

    let fv = FactValue::try_from_term(&outer).expect("depth 2 must succeed");
    assert!(matches!(fv, FactValue::Triple { .. }));
    let fv_json = serde_json::to_string(&fv).unwrap();
    let fv_back: FactValue = serde_json::from_str(&fv_json).unwrap();
    assert_eq!(fv_back.try_to_term().unwrap(), outer);
    assert_eq!(fv_back.to_term(), outer);

    let it = IntentTerm::try_from_term(&outer).expect("IntentTerm depth 2 must succeed");
    let it_json = serde_json::to_string(&it).unwrap();
    let it_back: IntentTerm = serde_json::from_str(&it_json).unwrap();
    assert_eq!(it_back.try_to_term().unwrap(), outer);
    assert_eq!(it_back.to_term(), outer);

    // RDF 1.1 literal (dir=None) omits `dir` field so historical JSON / digest stays identical
    let rdf11 = FactValue::from_term(&Term::Literal(Literal {
        lexical: "plain".into(),
        datatype: None,
        lang: Some("en".into()),
        dir: None,
    }));
    let rdf11_json = serde_json::to_string(&rdf11).unwrap();
    assert!(!rdf11_json.contains("\"dir\""));
}

#[test]
fn triple_term_nesting_above_max_depth_is_rejected() {
    let mut cur = Term::NamedNode(NamedNode::new("https://example.org/leaf"));
    for i in 0..=(MAX_FACT_TERM_DEPTH + 1) {
        cur = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new(format!("https://example.org/s{i}"))),
            NamedNode::new("https://example.org/p"),
            cur,
        )));
    }
    assert!(FactValue::try_from_term(&cur).is_err());
    assert!(IntentTerm::try_from_term(&cur).is_err());
}

#[test]
fn event_visibility_deserializes_legacy_public_at_location_alias() {
    let legacy: EventVisibility = serde_json::from_str("\"public_at_location\"").unwrap();
    assert_eq!(legacy, EventVisibility::PublicByExposure);
    assert!(legacy.is_public_by_exposure());
    assert_eq!(
        serde_json::to_string(&EventVisibility::PublicByExposure).unwrap(),
        "\"public_by_exposure\""
    );
}
