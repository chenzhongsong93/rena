use crate::schema_rdf::{is_mech_projection_quad, project_mechanism_quads};
use crate::shacl_gate::{
    compute_subclass_closure_from_quads, format_shacl_result, is_prefix_decl_quad,
    schema_has_shacl_shapes, InMemoryShaclSnapshot, ShaclViolation,
};
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::NamedNode;
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_storage::Graph;
use rena_world_spi::{
    branch_schema_graph_iri, schema_graph_iri, MechanismBundle, SpiError, SpiResult,
};

const BUILTIN_MECH_SHACL_TTL: &str = r#"
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix mech: <https://rena.dev/mech#> .

mech:MechanismBundleShape a sh:NodeShape ;
    sh:targetClass mech:MechanismBundle ;
    sh:property [
        sh:path mech:schemaVersion ;
        sh:hasValue "2" ;
    ] ;
    sh:property [
        sh:path mech:hasFiniteClock ;
        sh:hasValue true ;
        sh:message "clock integration_dt / horizon_days must be finite and valid" ;
    ] .

mech:FlowTemplateShape a sh:NodeShape ;
    sh:targetClass mech:FlowTemplate ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:rateExpression ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
        sh:message "flow template requires non-empty rateExpression" ;
    ] ;
    sh:property [
        sh:path mech:endpointCount ;
        sh:minCount 1 ;
        sh:datatype xsd:integer ;
        sh:minInclusive 1 ;
        sh:message "flow template requires at least one inflow or outflow endpoint" ;
    ] ;
    sh:property [
        sh:path mech:usesLookupTable ;
        sh:class mech:LookupTable ;
        sh:message "dangling lookup() reference without matching LookupTable" ;
    ] .

mech:EndpointShape a sh:NodeShape ;
    sh:targetClass mech:Endpoint ;
    sh:property [
        sh:path mech:target ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
        sh:message "flow endpoint requires non-empty target" ;
    ] ;
    sh:property [
        sh:path mech:stock ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
        sh:message "flow endpoint requires non-empty stock" ;
    ] .

mech:AuxFormulaShape a sh:NodeShape ;
    sh:targetClass mech:AuxFormula ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:usesLookupTable ;
        sh:class mech:LookupTable ;
        sh:message "aux formula references undefined lookup table" ;
    ] .

mech:DelaySpecShape a sh:NodeShape ;
    sh:targetClass mech:DelaySpec ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:inputExpression ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:delayTimeExpression ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:usesLookupTable ;
        sh:class mech:LookupTable ;
        sh:message "delay spec references undefined lookup table" ;
    ] .

mech:ThresholdRuleShape a sh:NodeShape ;
    sh:targetClass mech:ThresholdRule ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:condition ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:emitEvent ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:hasFiniteCondition ;
        sh:hasValue true ;
        sh:message "threshold rule condition contains non-finite token" ;
    ] ;
    sh:property [
        sh:path mech:usesLookupTable ;
        sh:class mech:LookupTable ;
        sh:message "threshold rule references undefined lookup table" ;
    ] .

mech:BoundedStockShape a sh:NodeShape ;
    sh:targetClass mech:BoundedStockSpec ;
    sh:property [
        sh:path mech:entityType ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:stock ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:boundCount ;
        sh:minCount 1 ;
        sh:minInclusive 1 ;
        sh:message "stock boundary requires at least one min or max bound" ;
    ] ;
    sh:property [
        sh:path mech:hasFiniteBounds ;
        sh:hasValue true ;
        sh:message "stock boundary min/max must be finite with min <= max" ;
    ] .

mech:LookupTableShape a sh:NodeShape ;
    sh:targetClass mech:LookupTable ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:pointCount ;
        sh:minCount 1 ;
        sh:minInclusive 2 ;
    ] ;
    sh:property [
        sh:path mech:hasFinitePoints ;
        sh:hasValue true ;
        sh:message "lookup table points must be finite with strictly increasing x" ;
    ] .

mech:AnchorSpecShape a sh:NodeShape ;
    sh:targetClass mech:AnchorSpec ;
    sh:property [
        sh:path mech:id ;
        sh:minCount 1 ;
        sh:minLength 1 ;
        sh:pattern ".*\\S.*" ;
    ] ;
    sh:property [
        sh:path mech:hasFiniteWeight ;
        sh:hasValue true ;
    ] .
"#;

/// Validates `bundle` against built-in + custom `rena-shacl` shapes BEFORE starting any `begin_write()`.
pub(crate) fn validate_mechanism_bundle_shacl<G: Graph>(
    g: &G,
    world: &str,
    branch: &str,
    bundle: &MechanismBundle,
) -> SpiResult<()> {
    let mut shape_quads = Vec::new();
    for item in TurtleParser.parse(BUILTIN_MECH_SHACL_TTL.as_bytes()) {
        shape_quads
            .push(item.map_err(|e| SpiError::Storage(format!("builtin mech SHACL parse: {e}")))?);
    }

    let schema_gn = NamedNode::new(schema_graph_iri(world));
    let world_schema: Vec<_> = g
        .quads_in_graph(&schema_gn, None, None, None)
        .filter(|q| !is_prefix_decl_quad(q))
        .collect();
    if schema_has_shacl_shapes(&world_schema) {
        shape_quads.extend(world_schema.iter().cloned());
    }

    let bschema_gn = NamedNode::new(branch_schema_graph_iri(world, branch));
    let branch_custom: Vec<_> = g
        .quads_in_graph(&bschema_gn, None, None, None)
        .filter(|q| !is_prefix_decl_quad(q) && !is_mech_projection_quad(q))
        .collect();
    if schema_has_shacl_shapes(&branch_custom) {
        shape_quads.extend(branch_custom);
    }

    if !bundle.action_schemas.is_empty() {
        let action_quads = crate::action_bridge::project_action_schemas_as_rdf_action_types(
            world,
            branch,
            &bundle.action_schemas,
            None,
            None,
        )?;
        rena_action::ActionRegistry::from_quads(&action_quads)
            .map_err(|e| SpiError::AdmissionDenied(format!("action RDF schema invalid: {e}")))?;
    }

    let shapes = ShapesGraph::from_quads(&shape_quads)
        .map_err(|e| SpiError::ParseError(format!("invalid mechanism SHACL shapes: {e}")))?;

    let mut data_triples = project_mechanism_quads(world, branch, bundle, None, None);
    let (_, subclass_quads) = compute_subclass_closure_from_quads(&world_schema);
    data_triples.extend(subclass_quads);

    let data_snap = InMemoryShaclSnapshot {
        triples: data_triples,
    };
    let report = CoreValidator::new()
        .validate(&data_snap, &shapes)
        .map_err(|e| SpiError::AdmissionDenied(format!("mechanism SHACL eval failed: {e}")))?;
    if !report.has_violation && (report.conforms || report.results.is_empty()) {
        return Ok(());
    }

    let violations: Vec<ShaclViolation> = report
        .results
        .into_iter()
        .map(|r| ShaclViolation {
            focus_node: r.focus_node,
            component: r.source_constraint_component.0,
            message: r
                .messages
                .first()
                .map(|m| m.lexical.clone())
                .unwrap_or_else(|| "mechanism SHACL constraint violated".to_string()),
        })
        .collect();
    format_shacl_result(&violations)
}
