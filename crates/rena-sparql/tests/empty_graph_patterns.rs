//! ISSUE-RENA-004 empty named graph identity / ISSUE-RENA-003 selected dataset.
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::{
    algebra,
    exec::{execute_query_with_config, Bindings, ExecConfig, QueryResult},
    parser::parse_query,
};
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::BTreeSet;

fn fixture() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    tx.create_graph(&NamedNode::new("urn:A")).unwrap();
    tx.create_graph(&NamedNode::new("urn:C")).unwrap();
    for g in [None, Some(NamedNode::new("urn:B"))] {
        tx.insert(&Quad {
            s: Term::NamedNode(NamedNode::new("urn:s")),
            p: NamedNode::new("urn:p"),
            o: Term::NamedNode(NamedNode::new("urn:o")),
            g,
        })
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}
fn rows(ds: &MemoryDataset, query: &str, union: bool) -> Vec<Bindings> {
    let algebra = algebra::translate(&parse_query(query).unwrap()).unwrap();
    match execute_query_with_config(
        ds,
        &algebra,
        &ExecConfig {
            union_default: union,
            ..Default::default()
        },
    )
    .unwrap()
    {
        QueryResult::Select(rows) => rows,
        _ => panic!("SELECT expected"),
    }
}
fn graphs(rows: &[Bindings]) -> BTreeSet<String> {
    rows.iter()
        .map(|row| match row.get("g") {
            Some(Term::NamedNode(n)) => n.0.clone(),
            other => panic!("bound graph IRI required: {other:?}"),
        })
        .collect()
}

// Covers design §5/§7: GRAPH {} observes empty graph identities, never default.
#[test]
fn empty_graph_variable_enumerates_named_registry() {
    let ds = fixture();
    for union in [false, true] {
        let result = rows(&ds, "SELECT ?g WHERE { GRAPH ?g {} }", union);
        assert_eq!(result.len(), 3);
        assert_eq!(
            graphs(&result),
            BTreeSet::from(["urn:A".into(), "urn:B".into(), "urn:C".into()])
        );
        assert!(rows(
            &MemoryDataset::new(1),
            "SELECT ?g WHERE { GRAPH ?g {} }",
            union
        )
        .is_empty());
    }
}

// Covers design §5/§7: constant GRAPH {} requires actual named graph existence.
#[test]
fn empty_graph_constants_require_registered_membership() {
    let ds = fixture();
    for union in [false, true] {
        assert_eq!(
            rows(&ds, "SELECT * WHERE { GRAPH <urn:A> {} }", union).len(),
            1
        );
        assert_eq!(
            rows(&ds, "SELECT * WHERE { GRAPH <urn:B> {} }", union).len(),
            1
        );
        assert!(rows(&ds, "SELECT * WHERE { GRAPH <urn:absent> {} }", union).is_empty());
    }
}

// Covers design §3/§7: explicit FROM NAMED is the whitelist; FROM-only has none.
#[test]
fn empty_graph_patterns_respect_explicit_dataset_and_nested_select() {
    let ds = fixture();
    for union in [false, true] {
        assert_eq!(
            graphs(&rows(
                &ds,
                "SELECT ?g FROM NAMED <urn:A> WHERE { GRAPH ?g {} }",
                union
            )),
            BTreeSet::from(["urn:A".into()])
        );
        assert!(rows(
            &ds,
            "SELECT * FROM NAMED <urn:A> WHERE { GRAPH <urn:B> {} }",
            union
        )
        .is_empty());
        assert!(rows(&ds, "SELECT ?g FROM <urn:B> WHERE { GRAPH ?g {} }", union).is_empty());
        assert_eq!(
            graphs(&rows(
                &ds,
                "SELECT ?g FROM NAMED <urn:A> WHERE { { SELECT ?g WHERE { GRAPH ?g {} } } }",
                union
            )),
            BTreeSet::from(["urn:A".into()])
        );
        assert_eq!(
            graphs(&rows(
                &ds,
                "SELECT ?g WHERE { GRAPH ?g { { SELECT ?x WHERE {} } } }",
                union
            )),
            BTreeSet::from(["urn:A".into(), "urn:B".into(), "urn:C".into()])
        );
    }
}

// Review P2: cancellation must be checked before graph enumeration, including
// constructing an explicit whitelist, even when fewer than 1024 rows exist.
#[test]
fn empty_graph_enumeration_checks_cancellation_before_work() {
    use rena_sparql::exec::{
        guard::{set_query_guard, QueryGuard},
        physical::WallInstant,
    };
    use std::sync::{atomic::AtomicBool, Arc};
    let ds = fixture();
    for query in [
        "SELECT ?g WHERE { GRAPH ?g {} }",
        "SELECT ?g FROM NAMED <urn:A> WHERE { GRAPH ?g {} }",
        "SELECT * WHERE { GRAPH <urn:A> {} }",
    ] {
        let algebra = algebra::translate(&parse_query(query).unwrap()).unwrap();
        let _guard = set_query_guard(QueryGuard {
            deadline: WallInstant::now() + std::time::Duration::from_secs(60),
            timeout_ms: 60_000,
            cancel: Some(Arc::new(AtomicBool::new(true))),
            max_records: 100,
            memory_lease: None,
        });
        let result = execute_query_with_config(&ds, &algebra, &ExecConfig::default());
        assert!(
            result.is_err(),
            "cancelled graph enumeration must fail: {query}"
        );
        assert!(result.unwrap_err().to_string().contains("取消"));
    }
}

// Review P2: LIMIT reaches the GraphNames leaf and stops at the first row,
// respecting a one-row guard for implicit and explicit selected datasets.
#[test]
fn empty_graph_enumeration_stops_at_limit_before_extra_rows() {
    use rena_sparql::exec::{
        guard::{set_query_guard, QueryGuard},
        physical::WallInstant,
    };
    let ds = fixture();
    for query in ["SELECT ?g WHERE { GRAPH ?g {} } LIMIT 1", "SELECT ?g FROM NAMED <urn:A> FROM NAMED <urn:B> FROM NAMED <urn:C> WHERE { GRAPH ?g {} } LIMIT 1"] {
        let _guard=set_query_guard(QueryGuard {deadline:WallInstant::now()+std::time::Duration::from_secs(60),timeout_ms:60_000,cancel:None,max_records:1,memory_lease:None});
        let result=rows(&ds,query,false);
        assert_eq!(result.len(),1);
        assert_eq!(graphs(&result).len(),1);
    }
}
