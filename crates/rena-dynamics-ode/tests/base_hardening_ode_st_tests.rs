use rena_dynamics_ode::st_derive::{
    derive_st_quads, ST_ENDPOINT_ROLE, ST_INFLUENCE_EDGE, ST_NON_MONOTONIC_INFLUENCE,
    ST_TARGET_ROLE,
};
use rena_dynamics_ode::Rk4HybridDynamicsKernel;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    BoundaryKind, BoundedStockSpec, ClockSpec, ContinuousSnapshot, DimensionsSpec, DynamicsKernel,
    FlowEndpoint, FlowMatch, FlowTemplate, HeadDigest, IntegrationBudget, IntegratorKind,
    MechanismBundle, PrefixMap, SpiError, StockKey, WorldView, RDF_TYPE,
};
use std::collections::BTreeMap;

struct SimpleView {
    world: String,
    branch: String,
    head: HeadDigest,
    time: f64,
    prefixes: PrefixMap,
    mechanisms: MechanismBundle,
    quads: Vec<Quad>,
}

impl WorldView for SimpleView {
    fn world_id(&self) -> &String {
        &self.world
    }
    fn branch_id(&self) -> &String {
        &self.branch
    }
    fn head_digest(&self) -> &HeadDigest {
        &self.head
    }
    fn current_time(&self) -> f64 {
        self.time
    }
    fn prefixes(&self) -> &PrefixMap {
        &self.prefixes
    }
    fn mechanisms(&self) -> Option<&MechanismBundle> {
        Some(&self.mechanisms)
    }
    fn state_quads(&self) -> Vec<Quad> {
        self.quads.clone()
    }
    fn entities_of_type(&self, rdf_type_iri: &str) -> Vec<String> {
        let want = self.prefixes.expand(rdf_type_iri);
        self.quads
            .iter()
            .filter(|q| q.p.0 == RDF_TYPE && matches!(&q.o, Term::NamedNode(n) if n.0 == want))
            .filter_map(|q| match &q.s {
                Term::NamedNode(n) => Some(n.0.clone()),
                _ => None,
            })
            .collect()
    }
    fn object_values(&self, subject_iri: &str, predicate_iri: &str) -> Vec<Term> {
        let s = self.prefixes.expand(subject_iri);
        let p = self.prefixes.expand(predicate_iri);
        self.quads
            .iter()
            .filter(|q| matches!(&q.s, Term::NamedNode(n) if n.0 == s) && q.p.0 == p)
            .map(|q| q.o.clone())
            .collect()
    }
    fn cognition_for(&self, _actor: &String) -> Vec<rena_world_spi::CognitionAssertion> {
        Vec::new()
    }
    fn events(&self) -> Vec<rena_world_spi::CommittedEvent> {
        Vec::new()
    }
    fn threshold_states(&self) -> BTreeMap<String, rena_world_spi::ThresholdState> {
        BTreeMap::new()
    }
    fn continuous_snapshot(&self, tracked: &[StockKey]) -> ContinuousSnapshot {
        let mut stocks = BTreeMap::new();
        for key in tracked {
            for t in self.object_values(&key.entity, &key.property) {
                if let Term::Literal(l) = t {
                    if let Ok(v) = l.lexical.parse::<f64>() {
                        stocks.insert(key.clone(), v);
                        break;
                    }
                }
            }
        }
        ContinuousSnapshot {
            time: self.time,
            stocks,
            threshold_states: BTreeMap::new(),
        }
    }
}

fn depletion_bundle(kind: BoundaryKind) -> (PrefixMap, MechanismBundle, Vec<Quad>) {
    let mut prefixes = PrefixMap::with_standard_defaults();
    prefixes.insert("ex", "urn:rena:hardening:");
    let ttl = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <urn:rena:hardening:> .

ex:DepotA a ex:Depot ;
    ex:grainStock "100.0"^^xsd:double .

ex:CampB a ex:Camp ;
    ex:grainStock "10.0"^^xsd:double .

ex:LinkAB a ex:Route ;
    ex:from ex:DepotA ;
    ex:to ex:CampB ;
    ex:capacity "500.0"^^xsd:double ;
    ex:lossRate "0.0"^^xsd:double .
"#;
    let quads: Vec<Quad> = TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<Quad>, _>>()
        .unwrap();
    let bundle = MechanismBundle {
        contract: "rena-world-mechanisms/1".into(),
        benchmark_id: "depletion-substage".into(),
        dimensions: DimensionsSpec {
            base: vec!["grain_dan".into(), "day".into()],
            conversions: vec![],
            property_units: BTreeMap::from([
                ("ex:grainStock".into(), "grain_dan".into()),
                ("ex:capacity".into(), "grain_dan/day".into()),
            ]),
        },
        clock: ClockSpec::default(),
        flow_templates: vec![
            FlowTemplate {
                id: "Transfer".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Route".into(),
                    var: Some("r".into()),
                    bindings: BTreeMap::from([
                        ("src".into(), "?r -> ex:from".into()),
                        ("dst".into(), "?r -> ex:to".into()),
                    ]),
                    ..FlowMatch::default()
                },
                rate_expression: "min(r.capacity, src.grainStock / 1[day]) * (1 - r.lossRate)"
                    .into(),
                rate_unit: "grain_dan/day".into(),
                outflow: Some(FlowEndpoint {
                    target: "src".into(),
                    stock: "ex:grainStock".into(),
                }),
                inflow: Some(FlowEndpoint {
                    target: "dst".into(),
                    stock: "ex:grainStock".into(),
                }),
                ..FlowTemplate::default()
            },
            FlowTemplate {
                id: "CampBurn".into(),
                match_spec: FlowMatch {
                    entity_type: "ex:Camp".into(),
                    var: Some("c".into()),
                    ..FlowMatch::default()
                },
                rate_expression: "50.0[grain_dan/day]".into(),
                rate_unit: "grain_dan/day".into(),
                outflow: Some(FlowEndpoint {
                    target: "c".into(),
                    stock: "ex:grainStock".into(),
                }),
                ..FlowTemplate::default()
            },
        ],
        stock_boundaries: vec![
            BoundedStockSpec {
                entity_type: "ex:Depot".into(),
                stock: "ex:grainStock".into(),
                min: Some(0.0),
                max: None,
                kind,
            },
            BoundedStockSpec {
                entity_type: "ex:Camp".into(),
                stock: "ex:grainStock".into(),
                min: Some(0.0),
                max: None,
                kind,
            },
        ],
        ..MechanismBundle::default()
    };
    (prefixes, bundle, quads)
}

#[test]
fn depletion_substage_clamping_prevents_negative_stock_and_preserves_strict_invariant() {
    let kernel = Rk4HybridDynamicsKernel;

    // 1. DepletionOrSaturation keeps stocks >= 0.0 under both RK4 and RK45 across large dt.
    let (prefixes, bundle, quads) = depletion_bundle(BoundaryKind::DepletionOrSaturation);
    let view = SimpleView {
        world: "w".into(),
        branch: "main".into(),
        head: "v2:dep".into(),
        time: 0.0,
        prefixes,
        mechanisms: bundle.clone(),
        quads,
    };
    let compiled = kernel
        .compile_from_view(&view, &bundle.flow_templates, &bundle.threshold_rules)
        .unwrap();
    let snap = view.continuous_snapshot(&compiled.stock_keys);
    let k_depot = StockKey {
        entity: "urn:rena:hardening:DepotA".into(),
        property: "urn:rena:hardening:grainStock".into(),
    };
    let k_camp = StockKey {
        entity: "urn:rena:hardening:CampB".into(),
        property: "urn:rena:hardening:grainStock".into(),
    };

    for integrator in [IntegratorKind::Rk4, IntegratorKind::Rk45] {
        let budget = IntegrationBudget {
            dt: 0.5,
            integrator,
            ..IntegrationBudget::default()
        };
        let seg = kernel
            .integrate_until(&compiled, &snap, 5.0, &budget)
            .unwrap();
        let depot_v = *seg.stocks.get(&k_depot).unwrap();
        let camp_v = *seg.stocks.get(&k_camp).unwrap();
        assert!(
            depot_v >= 0.0 && depot_v.is_finite(),
            "{integrator:?} depot={depot_v}"
        );
        assert!(
            camp_v >= 0.0 && camp_v.is_finite(),
            "{integrator:?} camp={camp_v}"
        );
        assert!(
            depot_v < 5.0,
            "expected depot drain close to 0, got {depot_v}"
        );
        assert_eq!(camp_v, 0.0, "expected camp drained & clamped cleanly at 0");
    }

    // 2. StrictInvariant still rejects crossing below min with AdmissionDenied.
    let (p2, b2, q2) = depletion_bundle(BoundaryKind::StrictInvariant);
    let view2 = SimpleView {
        world: "w".into(),
        branch: "main".into(),
        head: "v2:strict".into(),
        time: 0.0,
        prefixes: p2,
        mechanisms: b2.clone(),
        quads: q2,
    };
    let compiled2 = kernel
        .compile_from_view(&view2, &b2.flow_templates, &b2.threshold_rules)
        .unwrap();
    let snap2 = view2.continuous_snapshot(&compiled2.stock_keys);
    let strict_err = kernel
        .integrate_until(
            &compiled2,
            &snap2,
            5.0,
            &IntegrationBudget {
                dt: 0.5,
                ..IntegrationBudget::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(strict_err, SpiError::AdmissionDenied(_)),
        "expected AdmissionDenied, got {strict_err:?}"
    );
}

#[test]
fn st_derive_emits_endpoint_role_target_role_and_mixed_polarity_disambiguation() {
    let (prefixes, bundle, _) = depletion_bundle(BoundaryKind::DepletionOrSaturation);
    let quads = derive_st_quads(&bundle, &prefixes).unwrap();

    let mut roles = Vec::new();
    let mut target_roles = Vec::new();
    let mut non_mono = 0usize;
    let mut edge_types = 0usize;
    for q in &quads {
        if q.p.0 == ST_ENDPOINT_ROLE {
            if let Term::Literal(l) = &q.o {
                roles.push(l.lexical.clone());
            }
        } else if q.p.0 == ST_TARGET_ROLE {
            if let Term::Literal(l) = &q.o {
                target_roles.push(l.lexical.clone());
            }
        } else if q.p.0 == ST_NON_MONOTONIC_INFLUENCE {
            non_mono += 1;
        } else if q.p.0 == RDF_TYPE
            && matches!(&q.o, Term::NamedNode(n) if n.0 == ST_INFLUENCE_EDGE)
        {
            edge_types += 1;
        }
    }
    assert!(edge_types >= 2);
    assert!(roles.contains(&"inflow".to_string()));
    assert!(roles.contains(&"outflow".to_string()));
    assert!(target_roles.contains(&"src".to_string()));
    assert!(target_roles.contains(&"dst".to_string()));
    assert!(
        non_mono >= 1,
        "dual-endpoint flow must flag nonMonotonicInfluence on mixed pairs"
    );
}

#[test]
fn partial_integration_budget_json_deserializes_with_defaults() {
    let parsed: IntegrationBudget = serde_json::from_str(r#"{"integrator":"rk45"}"#).unwrap();
    assert_eq!(parsed.integrator, IntegratorKind::Rk45);
    assert!((parsed.dt - 0.1).abs() < 1e-12);
    assert_eq!(parsed.max_substeps, 10_000);
    assert!((parsed.root_tol - 1e-7).abs() < 1e-15);
    assert_eq!(parsed.boundary_id, "default");
}
