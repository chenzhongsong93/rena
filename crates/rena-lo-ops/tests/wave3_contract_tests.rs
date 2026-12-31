use rena_lo_ops::{
    build_reclassify_to_belief_quads, parse_open_slot_records, serialize_open_slot_record,
};
use rena_lo_spi::{
    format_bp_decimal, BeliefReclassifySpec, JsonTerm, JsonTripleTerm, OpenLifecycleStatus,
    OpenSlotRecord, RMETA_BELIEF, RMETA_FALSE, RMETA_VALID_FROM, RMETA_VALID_UNTIL,
    RMETA_WORLD_TRUTH,
};
use rena_rdf::term::Term;

#[test]
fn open_slot_rdf_roundtrip_and_bp_formatting_are_deterministic() {
    assert_eq!(format_bp_decimal(7500), "0.7500");
    assert_eq!(format_bp_decimal(10000), "1.0000");
    assert_eq!(format_bp_decimal(12345), "1.0000");

    let rec = OpenSlotRecord {
        slot_iri: "urn:slot:route".into(),
        about: JsonTerm::Iri {
            value: "urn:sc:order1".into(),
        },
        on_property: "urn:sc:assignedCarrier".into(),
        candidates: vec![
            JsonTerm::Iri {
                value: "urn:sc:carrierA".into(),
            },
            JsonTerm::Iri {
                value: "urn:sc:carrierB".into(),
            },
        ],
        keep_open: 1,
        collapse_guard: Some("urn:sc:guard:audit".into()),
        entangled_with: vec!["urn:slot:warehouse".into()],
        status: OpenLifecycleStatus::Forced,
        created_cursor: 5,
        collapsed_value: None,
        collapsed_cursor: None,
        archived_cursor: None,
    };
    let quads = serialize_open_slot_record(&rec);
    let parsed = parse_open_slot_records(&quads);
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0], rec);
}

#[test]
fn reclassify_quads_omit_valid_until_on_world_false_and_guard_reserved_ns() {
    let spec = BeliefReclassifySpec {
        retract_triple: JsonTripleTerm {
            s: JsonTerm::Iri {
                value: "urn:sc:Batch204".into(),
            },
            p: "urn:sc:qualityGrade".into(),
            o: JsonTerm::Literal {
                lexical: "PASS".into(),
                datatype: None,
                lang: None,
                dir: None,
            },
        },
        replacement_triple: Some(JsonTripleTerm {
            s: JsonTerm::Iri {
                value: "urn:sc:Batch204".into(),
            },
            p: "urn:sc:qualityGrade".into(),
            o: JsonTerm::Literal {
                lexical: "QUARANTINED".into(),
                datatype: None,
                lang: None,
                dir: None,
            },
        }),
        cursor: 42,
        belief_holders: vec!["urn:sc:DispatcherEast".into()],
        valid_from_cursor: Some(10),
    };
    let (adds, dels) = build_reclassify_to_belief_quads(&spec, None, "rc_test").unwrap();
    assert_eq!(dels.len(), 1);
    let wt_nodes: Vec<_> = adds
        .iter()
        .filter(|q| {
            q.p.0 == RMETA_WORLD_TRUTH && matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_FALSE)
        })
        .map(|q| q.s.clone())
        .collect();
    assert_eq!(wt_nodes.len(), 1);
    assert!(
        !adds
            .iter()
            .any(|q| q.s == wt_nodes[0] && q.p.0 == RMETA_VALID_UNTIL),
        "worldTruth=False MUST NOT carry validUntil"
    );
    let belief_nodes: Vec<_> = adds
        .iter()
        .filter(|q| matches!(&q.o, Term::NamedNode(n) if n.0 == RMETA_BELIEF))
        .map(|q| q.s.clone())
        .collect();
    assert_eq!(belief_nodes.len(), 1);
    assert!(adds
        .iter()
        .any(|q| q.s == belief_nodes[0] && q.p.0 == RMETA_VALID_FROM));
    assert!(adds
        .iter()
        .any(|q| q.s == belief_nodes[0] && q.p.0 == RMETA_VALID_UNTIL));

    let bad_spec = BeliefReclassifySpec {
        retract_triple: JsonTripleTerm {
            s: JsonTerm::Iri {
                value: "https://rena.xingdongweitu.com/meta#Belief".into(),
            },
            p: "urn:sc:p".into(),
            o: JsonTerm::Iri {
                value: "urn:sc:o".into(),
            },
        },
        replacement_triple: None,
        cursor: 1,
        belief_holders: vec![],
        valid_from_cursor: None,
    };
    assert!(build_reclassify_to_belief_quads(&bad_spec, None, "bad").is_err());

    let bad_window = BeliefReclassifySpec {
        valid_from_cursor: Some(42),
        ..spec
    };
    assert!(build_reclassify_to_belief_quads(&bad_window, None, "badwin").is_err());
}
