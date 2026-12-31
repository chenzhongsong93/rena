use rena_lo_engine::LoSparqlBridge;
use rena_rdf::parser::turtle::TurtleParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::Quad;
use rena_shacl::engine::{CoreValidator, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::sync::Arc;

#[test]
fn lo_sparql_bridge_evaluates_shacl_sparql_constraint() {
    let shapes_ttl = r#"
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix ex: <https://example.org/ns#> .
ex:NoBadShape a sh:NodeShape ;
  sh:targetClass ex:Item ;
  sh:sparql [
    a sh:SPARQLConstraint ;
    sh:severity sh:Violation ;
    sh:select "PREFIX ex: <https://example.org/ns#> SELECT $this WHERE { $this ex:bad true }"
  ] .
"#;
    let data_ttl = r#"
@prefix ex: <https://example.org/ns#> .
ex:i1 a ex:Item ; ex:bad true .
"#;
    let sg_quads: Vec<Quad> = TurtleParser
        .parse(shapes_ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let data_ds = MemoryDataset::new(1);
    let mut tx = data_ds.begin_write().unwrap();
    for q in TurtleParser.parse(data_ttl.as_bytes()) {
        tx.insert(&q.unwrap()).unwrap();
    }
    tx.commit().unwrap();
    let sg = ShapesGraph::from_quads(&sg_quads).unwrap();
    let validator = CoreValidator::with_sparql_evaluator(Arc::new(LoSparqlBridge::new()));
    let report = validator
        .validate(&data_ds.default_graph().unwrap(), &sg)
        .unwrap();
    assert!(!report.conforms, "sh:SPARQLConstraint must fire violation");
}
