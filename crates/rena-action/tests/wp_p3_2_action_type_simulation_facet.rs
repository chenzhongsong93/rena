use rena_action::action_type::{parse_action_type, ActionRegistry, ActionTypeKind};
use rena_action::error::ActionError;
use rena_action::executor::{ActionContext, ActionExecutor, ExecStatus};
use rena_action::function::Params;
use rena_action::simulation_facet::{
    encode_action_type_with_simulation_facet, parse_simulation_facet, DualExecPath, SimEffect,
    SimNumericDomain, SimParamSpec, SimVisibility, SimulationFacet,
};
use rena_action::vocab;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset};
use std::collections::BTreeSet;
use std::sync::Arc;

const XSD_DOUBLE: &str = "http://www.w3.org/2001/XMLSchema#double";

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn sample_facet() -> SimulationFacet {
    SimulationFacet {
        action_id: "ReinforceGrain".into(),
        params: vec![
            SimParamSpec {
                name: "depot".into(),
                param_type: "ex:Depot".into(),
                unit: None,
                domain: None,
                is_actor: false,
            },
            SimParamSpec {
                name: "amount".into(),
                param_type: "double".into(),
                unit: Some("ton".into()),
                domain: Some(SimNumericDomain {
                    values: vec![10.0, 25.0],
                    min: Some(0.0),
                    max: Some(100.0),
                    step: Some(5.0),
                }),
                is_actor: false,
            },
        ],
        preconditions: vec!["depot.grain >= 0.0".into(), "amount > 0.0".into()],
        effects: vec![
            SimEffect::SetProperty {
                target: "depot".into(),
                predicate: "ex:status".into(),
                value: "ex:Reinforced".into(),
            },
            SimEffect::SetScalar {
                target: "depot".into(),
                stock: "ex:reserve".into(),
                value: 42.5,
            },
            SimEffect::SetRoutesFromStatus {
                from: "ex:HQ".into(),
                value: "ex:Open".into(),
            },
            SimEffect::JumpStock {
                target: "depot".into(),
                stock: "ex:grain".into(),
                delta: None,
                delta_param: Some("amount".into()),
                delta_factor: Some(1.5),
            },
            SimEffect::RecordReport {
                holder: "ex:Quartermaster".into(),
                claim: "ex:GrainSecured".into(),
                truth: "True".into(),
                source: "ex:FieldAudit".into(),
            },
        ],
        visibility: SimVisibility::Witnesses(BTreeSet::from([
            "ex:Quartermaster".into(),
            "ex:Commander".into(),
        ])),
    }
}

#[test]
fn dual_path_template_with_simulation_facet_executes_and_roundtrips() {
    let at_iri = nn("https://ex.dev/action/ReinforceGrain");
    let facet = sample_facet();
    let tmpl = r#"
PREFIX ex: <https://ex.dev/ns/>
INSERT { ?depot ex:note "reinforced" } WHERE {}
"#;
    let quads = encode_action_type_with_simulation_facet(
        &at_iri,
        1,
        Some(&nn("https://ex.dev/ns/Depot")),
        DualExecPath::UpdateTemplate(tmpl),
        &facet,
        None,
    )
    .expect("encode dual-path action type");

    let reg = ActionRegistry::from_quads(&quads).expect("load via ActionRegistry::from_quads");
    let compiled = reg.action_type(&at_iri.0).expect("compiled action type");
    assert_eq!(compiled.simulation_facet.as_ref(), Some(&facet));
    assert!(matches!(compiled.kind, ActionTypeKind::Template { .. }));
    assert!(compiled.param_paths.contains_key("depot"));
    assert!(compiled.param_paths.contains_key("amount"));

    let reparsed_facet = parse_simulation_facet(&quads, &at_iri)
        .expect("parse simulation facet")
        .expect("facet present");
    assert_eq!(reparsed_facet, facet);

    let ds = Arc::new(MemoryDataset::new(1));
    let exec = ActionExecutor::new(Arc::new(reg));
    let mut params = Params::new();
    params.insert("depot", Term::NamedNode(nn("https://ex.dev/ns/DepotA")));
    params.insert(
        "amount",
        Term::Literal(Literal {
            lexical: "25.0".into(),
            datatype: Some(nn(XSD_DOUBLE)),
            lang: None,
            dir: None,
        }),
    );
    let receipt = exec
        .submit(
            &*ds,
            &at_iri,
            &params,
            &ActionContext {
                tenant: 1,
                submitted_by: Some(Term::NamedNode(nn("https://ex.dev/user/author"))),
            },
        )
        .expect("dual-path template action should execute");
    assert_eq!(receipt.status, ExecStatus::Committed);
    assert_eq!(receipt.edits_applied, 1);

    let g = ds.default_graph().unwrap();
    let inserted = g
        .quads(
            Some(&Term::NamedNode(nn("https://ex.dev/ns/DepotA"))),
            Some(&nn("https://ex.dev/ns/note")),
            None,
        )
        .count();
    assert_eq!(inserted, 1);
}

#[test]
fn simulation_only_parses_cleanly_but_executor_rejects_with_unsupported_zero_writes() {
    let at_iri = nn("https://ex.dev/action/SimOnlyAction");
    let facet = SimulationFacet {
        action_id: "SimOnlyAction".into(),
        params: vec![SimParamSpec {
            name: "actor".into(),
            param_type: "iri".into(),
            unit: None,
            domain: None,
            is_actor: true,
        }],
        preconditions: vec!["actor.ready == true".into()],
        effects: vec![SimEffect::SetProperty {
            target: "actor".into(),
            predicate: "ex:state".into(),
            value: "ex:Active".into(),
        }],
        visibility: SimVisibility::Covert,
    };

    let quads = encode_action_type_with_simulation_facet(
        &at_iri,
        1,
        None,
        DualExecPath::SimulationOnly,
        &facet,
        None,
    )
    .expect("encode simulation-only action");
    let compiled = parse_action_type(&quads, &at_iri).expect("compile simulation-only action");
    assert_eq!(compiled.kind, ActionTypeKind::SimulationOnly);
    assert_eq!(compiled.simulation_facet.as_ref(), Some(&facet));

    let reg = ActionRegistry::from_quads(&quads).expect("registry from quads");
    let ds = Arc::new(MemoryDataset::new(1));
    let before_audit = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&nn(vocab::AUDIT_GRAPH), None, None, None)
        .count();
    let exec = ActionExecutor::new(Arc::new(reg));
    let mut params = Params::new();
    params.insert("actor", Term::NamedNode(nn("https://ex.dev/ns/Hero")));
    let err = exec
        .submit(&*ds, &at_iri, &params, &ActionContext::default())
        .expect_err("SimulationOnly must fail closed on ActionExecutor");
    assert!(
        matches!(err, ActionError::Unsupported(_)),
        "expected ActionError::Unsupported, got {err:?}"
    );
    let after_audit = ds
        .default_graph()
        .unwrap()
        .quads_in_graph(&nn(vocab::AUDIT_GRAPH), None, None, None)
        .count();
    assert_eq!(before_audit, after_audit);
}

#[test]
fn invalid_simulation_facets_fail_closed() {
    let base_iri = nn("https://ex.dev/action/InvalidCase");

    let mut non_finite = sample_facet();
    non_finite.effects[1] = SimEffect::SetScalar {
        target: "depot".into(),
        stock: "ex:reserve".into(),
        value: f64::NAN,
    };
    assert!(matches!(
        encode_action_type_with_simulation_facet(
            &base_iri,
            1,
            None,
            DualExecPath::SimulationOnly,
            &non_finite,
            None,
        ),
        Err(ActionError::InvalidDefinition(_))
    ));

    let mut dup_param = sample_facet();
    dup_param.params.push(SimParamSpec {
        name: "depot".into(),
        param_type: "ex:Depot".into(),
        unit: None,
        domain: None,
        is_actor: false,
    });
    assert!(matches!(
        encode_action_type_with_simulation_facet(
            &base_iri,
            1,
            None,
            DualExecPath::SimulationOnly,
            &dup_param,
            None,
        ),
        Err(ActionError::InvalidDefinition(_))
    ));

    // Parameter shape vs simulationFacet mismatch must fail closed.
    let mismatch_ttl = r#"
PREFIX rena: <https://rena.dev/ns/>
PREFIX sh: <http://www.w3.org/ns/shacl#>
PREFIX ex: <https://ex.dev/ns/>
PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/Mismatch> a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:alpha ; sh:minCount 1 ]
    ] ;
    rena:simulationFacet [
        a rena:SimulationFacet ;
        rena:simActionId "Mismatch" ;
        rena:simParam [
            a rena:SimParam ;
            rena:order 0 ;
            rena:paramName "beta" ;
            rena:paramType "double"
        ]
    ] .
"#;
    let mismatch_quads: Vec<Quad> = TurtleStarParser
        .parse(mismatch_ttl.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(matches!(
        parse_action_type(&mismatch_quads, &nn("https://ex.dev/action/Mismatch")),
        Err(ActionError::InvalidDefinition(_))
    ));

    // Unknown effectOp and duplicate simulationFacet must fail closed.
    let unknown_op_ttl = r#"
PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/BadOp> a rena:ActionType ;
    rena:version 1 ;
    rena:simulationFacet [
        a rena:SimulationFacet ;
        rena:simActionId "BadOp" ;
        rena:simEffect [
            a rena:SimEffect ;
            rena:order 0 ;
            rena:effectOp "teleport_magic"
        ]
    ] .
"#;
    let bad_op_quads: Vec<Quad> = TurtleStarParser
        .parse(unknown_op_ttl.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(matches!(
        parse_action_type(&bad_op_quads, &nn("https://ex.dev/action/BadOp")),
        Err(ActionError::InvalidDefinition(_))
    ));

    let dup_facet_ttl = r#"
PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/DupFacet> a rena:ActionType ;
    rena:version 1 ;
    rena:simulationFacet [ a rena:SimulationFacet ; rena:simActionId "DupFacet" ] ;
    rena:simulationFacet [ a rena:SimulationFacet ; rena:simActionId "DupFacet" ] .
"#;
    let dup_facet_quads: Vec<Quad> = TurtleStarParser
        .parse(dup_facet_ttl.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(matches!(
        ActionRegistry::from_quads(&dup_facet_quads),
        Err(ActionError::InvalidDefinition(_))
    ));
}
