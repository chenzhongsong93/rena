use rena_world_spi::{
    cognition_graph_iri, events_graph_iri, schema_graph_iri, state_graph_iri, DimensionRegistry,
    DimensionVector, EventKey, MechanismBundle, NumericDomainSpec, Quantity, SpiError, Truth4,
    UnitConversion,
};
use std::path::PathBuf;

#[test]
fn truth4_exhaustive_16_cell_lattice_and_pair_laws() {
    let all = [
        Truth4::True,
        Truth4::False,
        Truth4::Unknown,
        Truth4::Conflict,
    ];
    assert_eq!(Truth4::True.code(), "T");
    assert_eq!(Truth4::False.code(), "F");
    assert_eq!(Truth4::Unknown.code(), "U");
    assert_eq!(Truth4::Conflict.code(), "C");

    assert_eq!(Truth4::supports(true, false), Truth4::True);
    assert_eq!(Truth4::supports(false, true), Truth4::False);
    assert_eq!(Truth4::supports(false, false), Truth4::Unknown);
    assert_eq!(Truth4::supports(true, true), Truth4::Conflict);

    for a in all {
        let (p, n) = a.pair();
        assert_eq!(Truth4::supports(p, n), a);
        assert_eq!(a.negate().negate(), a);
        for b in all {
            let (q, m) = b.pair();
            assert_eq!(a.and(b), Truth4::supports(p && q, n || m));
            assert_eq!(a.or(b), Truth4::supports(p || q, n && m));
        }
    }
    assert_eq!(Truth4::True.and(Truth4::Unknown), Truth4::Unknown);
    assert_eq!(Truth4::False.and(Truth4::Unknown), Truth4::False);
    assert_eq!(Truth4::True.or(Truth4::False), Truth4::True);
    assert_eq!(Truth4::True.and(Truth4::False), Truth4::False);
    assert_eq!(Truth4::Unknown.negate(), Truth4::Unknown);
    assert_eq!(Truth4::Conflict.negate(), Truth4::Conflict);
}

#[test]
fn open_dimension_algebra_parses_simplifies_and_rejects_mismatches() {
    let rate = DimensionVector::parse("grain_dan/(soldier*day)").unwrap();
    let troops = DimensionVector::base("soldier").unwrap();
    let day = DimensionVector::base("day").unwrap();

    let daily_grain = rate.mul(&troops).unwrap();
    assert_eq!(
        daily_grain,
        DimensionVector::parse("grain_dan/day").unwrap()
    );

    let grain = daily_grain.mul(&day).unwrap();
    assert_eq!(grain, DimensionVector::base("grain_dan").unwrap());
    assert!(grain.div(&grain).unwrap().is_dimensionless());

    let q_grain = Quantity::new(1000.0, grain).unwrap();
    let q_troops = Quantity::new(500.0, troops).unwrap();
    let err = q_grain.checked_add(&q_troops, "unit_test").unwrap_err();
    assert!(matches!(err, SpiError::UnitMismatch { .. }));

    let non_finite = Quantity::new(f64::NAN, DimensionVector::dimensionless()).unwrap_err();
    assert!(matches!(non_finite, SpiError::NonFiniteNumber(_)));

    let reg = DimensionRegistry::from_bases(
        ["day", "min", "grain_dan"],
        vec![UnitConversion {
            from: "day".into(),
            to: "min".into(),
            factor: 1440.0,
        }],
    )
    .unwrap();
    assert!(reg.validate_dimension(&q_grain.unit).is_ok());
    assert!(matches!(
        reg.validate_dimension(&DimensionVector::base("mana").unwrap()),
        Err(SpiError::InvalidDimension(_))
    ));
    assert!((reg.conversion_factor("day", "min").unwrap() - 1440.0).abs() < 1e-12);
}

#[test]
fn event_key_is_lossless_and_named_graphs_follow_convention() {
    let k1 = EventKey {
        boundary_id: "a|b".into(),
        threshold_id: "c".into(),
        crossing_ordinal: 1,
    };
    let k2 = EventKey {
        boundary_id: "a".into(),
        threshold_id: "b|c".into(),
        crossing_ordinal: 1,
    };
    assert_ne!(k1.index().unwrap(), k2.index().unwrap());

    assert_eq!(schema_graph_iri("guandu"), "urn:rena:world:guandu:schema");
    assert_eq!(
        state_graph_iri("guandu", "main"),
        "urn:rena:world:guandu:branch:main:state"
    );
    assert_eq!(
        events_graph_iri("guandu", "main"),
        "urn:rena:world:guandu:branch:main:events"
    );
    assert!(
        cognition_graph_iri("guandu", "main", "urn:rena:benchmark:guandu:CaoCao")
            .starts_with("urn:rena:world:guandu:branch:main:cognition:")
    );
}

#[test]
fn deserializes_guandu_mechanisms_fixture_cleanly() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mech_path = manifest_dir
        .join("../../tests/fixtures/world-benchmarks-v1/guandu-supply-v1/mechanisms.json");
    let raw = std::fs::read_to_string(&mech_path).expect("read guandu mechanisms.json");
    let bundle: MechanismBundle =
        serde_json::from_str(&raw).expect("parse guandu mechanisms.json into SPI IR");
    assert_eq!(bundle.benchmark_id, "guandu-supply-v1");
    assert_eq!(bundle.flow_templates.len(), 3);
    assert_eq!(bundle.threshold_rules.len(), 2);
    assert_eq!(bundle.action_schemas.len(), 5);
}

#[test]
fn numeric_domain_spec_enumerates_values_and_grid_and_rejects_invalid() {
    let dom = NumericDomainSpec {
        values: vec![200.0, 50.0, 100.0],
        min: Some(0.0),
        max: Some(100.0),
        step: Some(50.0),
    };
    assert_eq!(dom.enumerate(16).unwrap(), vec![0.0, 50.0, 100.0, 200.0]);

    let empty = NumericDomainSpec::default();
    assert!(matches!(
        empty.enumerate(16),
        Err(SpiError::InvalidDimension(_))
    ));

    let bad_step = NumericDomainSpec {
        min: Some(0.0),
        max: Some(10.0),
        step: Some(0.0),
        ..NumericDomainSpec::default()
    };
    assert!(matches!(
        bad_step.enumerate(16),
        Err(SpiError::InvalidDimension(_))
    ));

    let too_many = NumericDomainSpec {
        min: Some(0.0),
        max: Some(100.0),
        step: Some(1.0),
        ..NumericDomainSpec::default()
    };
    assert!(matches!(
        too_many.enumerate(16),
        Err(SpiError::BudgetExhausted(_))
    ));
}

#[test]
fn dimension_parser_enforces_length_and_depth_bounds() {
    use rena_world_spi::dimension::{MAX_DIM_EXPR_DEPTH, MAX_DIM_EXPR_LEN};
    let too_long = "m".repeat(MAX_DIM_EXPR_LEN + 1);
    assert!(matches!(
        DimensionVector::parse(&too_long),
        Err(SpiError::InvalidDimension(_))
    ));

    let deep = format!(
        "{}m{}",
        "(".repeat(MAX_DIM_EXPR_DEPTH + 1),
        ")".repeat(MAX_DIM_EXPR_DEPTH + 1)
    );
    assert!(matches!(
        DimensionVector::parse(&deep),
        Err(SpiError::InvalidDimension(_))
    ));

    let within = format!(
        "{}m{}",
        "(".repeat(MAX_DIM_EXPR_DEPTH),
        ")".repeat(MAX_DIM_EXPR_DEPTH)
    );
    assert_eq!(
        DimensionVector::parse(&within).unwrap(),
        DimensionVector::base("m").unwrap()
    );
}
