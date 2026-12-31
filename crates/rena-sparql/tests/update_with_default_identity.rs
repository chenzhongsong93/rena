//! Regression: WITH remaps the default read graph; it is not an explicit GRAPH
//! clause requiring an existing named graph before evaluating an empty identity.
use rena_rdf::term::NamedNode;
use rena_sparql::{parse_update, update::execute_update};
use rena_storage::{Dataset, Graph, MemoryDataset};

#[test]
fn with_missing_graph_empty_or_bind_where_still_inserts() {
    for pattern in [
        "",
        "BIND(1 AS ?value)",
        "FILTER EXISTS {}",
        "{ SELECT ?value WHERE { BIND(1 AS ?value) } }",
    ] {
        let ds = MemoryDataset::new(1);
        let update = parse_update(&format!(
            "WITH <urn:new> INSERT {{ <urn:s> <urn:p> <urn:o> }} WHERE {{ {pattern} }}"
        ))
        .unwrap();
        execute_update(&ds, &update).unwrap();
        let graph = ds.default_graph().unwrap();
        assert_eq!(
            graph
                .quads_in_graph(&NamedNode::new("urn:new"), None, None, None)
                .count(),
            1,
            "default identity must survive remapping: {pattern}"
        );
        assert_eq!(graph.quads(None, None, None).count(), 0);
    }
}

#[test]
fn with_missing_graph_explicit_graph_still_requires_membership() {
    let ds = MemoryDataset::new(1);
    let update = parse_update(
        "WITH <urn:new> INSERT { <urn:s> <urn:p> <urn:o> } WHERE { GRAPH <urn:missing> {} }",
    )
    .unwrap();
    execute_update(&ds, &update).unwrap();
    let graph = ds.default_graph().unwrap();
    assert_eq!(
        graph
            .quads_in_graph(&NamedNode::new("urn:new"), None, None, None)
            .count(),
        0
    );
    assert_eq!(graph.named_graphs().count(), 0);
}
