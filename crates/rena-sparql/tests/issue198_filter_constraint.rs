//! Regression for Issue #198 (BSBM Q5): FILTER Constraint followed directly by
//! a TriplePattern without the optional `.` separator (W3C SPARQL 1.1 [69]).

use rena_sparql::admitted_semantic_eq81_candidate::SemanticEq;
use rena_sparql::algebra::translate;
use rena_sparql::exec::execute_algebra;
use rena_sparql::update::execute_update;
use rena_sparql::{parse_query, parse_query_admitted_on, parse_update, ParseAdmission};
use rena_storage::MemoryDataset;
use std::alloc::Layout;

struct AllowAll;

impl ParseAdmission for AllowAll {
    type Error = ();
    fn check_on(&self) -> Result<(), ()> {
        Ok(())
    }
    fn reserve_layout_on(&self, _requested: Layout) -> Result<(), ()> {
        Ok(())
    }
}

#[test]
fn filter_constraints_without_trailing_dot_match_admitted_and_eval() {
    let q_paren = "SELECT DISTINCT ?p ?label WHERE { \
        ?p <http://example.org/label> ?label . \
        FILTER (<http://example.org/p1> != ?p) \
        <http://example.org/p1> <http://example.org/f> ?pf . \
        ?p <http://example.org/f> ?pf . \
    } ORDER BY ?label ?p";
    let q_exists = "SELECT ?p WHERE { \
        ?p <http://example.org/label> ?label . \
        FILTER EXISTS { ?p <http://example.org/k> ?v } \
        <http://example.org/p1> <http://example.org/f> ?pf . \
        ?p <http://example.org/f> ?pf . \
    }";
    let q_not_exists = "SELECT ?p WHERE { \
        ?p <http://example.org/label> ?label . \
        FILTER NOT EXISTS { ?p <http://example.org/k> ?v } \
        <http://example.org/p1> <http://example.org/f> ?pf . \
        ?p <http://example.org/f> ?pf . \
    }";

    let ds = MemoryDataset::new(1);
    let seed = parse_update(
        "INSERT DATA { \
            <http://example.org/p1> <http://example.org/label> \"P1\" ; <http://example.org/f> <http://example.org/f1> . \
            <http://example.org/p2> <http://example.org/label> \"P2\" ; <http://example.org/f> <http://example.org/f1> ; <http://example.org/k> \"yes\" . \
            <http://example.org/p3> <http://example.org/label> \"P3\" ; <http://example.org/f> <http://example.org/f1> . \
        }",
    )
    .unwrap();
    execute_update(&ds, &seed).unwrap();

    for (q, expected_len) in [(q_paren, 2), (q_exists, 1), (q_not_exists, 2)] {
        let old = parse_query(q).unwrap_or_else(|e| panic!("parse_query failed: {e}: {q}"));
        let new = parse_query_admitted_on(&AllowAll, q)
            .unwrap_or_else(|e| panic!("parse_query_admitted_on failed: {e:?}: {q}"));
        assert!(new.semantic_eq(&old), "AST mismatch between parsers: {q}");
        let alg = translate(&old).unwrap();
        let rows = execute_algebra(&ds, &alg).unwrap();
        assert_eq!(rows.len(), expected_len, "unexpected row count for: {q}");
    }
}
