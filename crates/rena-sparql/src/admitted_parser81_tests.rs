//! Semantic/cause checks, no global allocator instrumentation or AST rebuild.
use super::*;
use crate::admitted_semantic_eq81_candidate::SemanticEq;
use std::alloc::Layout;
use std::cell::Cell;
#[derive(Debug, PartialEq)]
enum Cause {
    Stop(u64),
    Memory(u64),
}
struct Account {
    limit: usize,
    used: Cell<usize>,
    reserves: Cell<usize>,
    stop: Cell<bool>,
}
impl Account {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Cell::new(0),
            reserves: Cell::new(0),
            stop: Cell::new(false),
        }
    }
}
impl ParseAdmission for Account {
    type Error = Cause;
    fn check_on(&self) -> Result<(), Cause> {
        if self.stop.get() {
            Err(Cause::Stop(711))
        } else {
            Ok(())
        }
    }
    fn reserve_layout_on(&self, layout: Layout) -> Result<(), Cause> {
        self.check_on()?;
        self.reserves.set(self.reserves.get() + 1);
        let n = self
            .used
            .get()
            .checked_add(layout.size())
            .ok_or(Cause::Memory(812))?;
        if n > self.limit {
            return Err(Cause::Memory(812));
        }
        self.used.set(n);
        Ok(())
    }
}
fn paired(input: &str) {
    let old = crate::parser::parse_query(input);
    let a = Account::new(64 * 1024 * 1024);
    let new = crate::parse_query_admitted_on(&a, input);
    match (old, new) {
        (Ok(old), Ok(new)) => {
            assert!(new.semantic_eq(&old), "different whole AST: {input}");
            assert_eq!(
                new.in_scope_vars_on(&a).unwrap(),
                old.in_scope_vars(),
                "scope order: {input}"
            );
            assert_eq!(
                new.select_projection_vars_on(&a).unwrap(),
                old.select_projection_vars(),
                "projection order: {input}"
            );
        }
        (
            Err(crate::error::QueryError::Parse(old)),
            Err(ParseFailure::Syntax(crate::error::QueryError::Parse(new))),
        ) => assert_eq!(old, new),
        (
            Err(crate::error::QueryError::Unsupported(old)),
            Err(ParseFailure::Syntax(crate::error::QueryError::Unsupported(new))),
        ) => assert_eq!(old, new),
        (old, new) => panic!("different result old={old:?} new={new:?} for {input}"),
    }
}
#[test]
fn admitted_parser_all_query_forms_aggregates_paths_unicode_and_scope_match_original() {
    for input in [
        "PREFIX ex: <http://example/> SELECT DISTINCT ?s WHERE { ?s ex:p ?o } ORDER BY ?s LIMIT 3 OFFSET 1",
        "PREFIX ex: <http://example/> ASK { GRAPH ?g { ?s ex:p ?o } OPTIONAL { ?s ex:q ?v } MINUS { ?s ex:r ?z } }",
        "BASE <http://example/> CONSTRUCT { ?s <p> ?o } WHERE { ?s <p> ?o }",
        "DESCRIBE <http://example/a> ?s WHERE { ?s ?p ?o }",
        "SELECT ?x (COUNT(?s) AS ?n) WHERE { ?s <http://example/p> ?x } GROUP BY ?x HAVING (COUNT(?s) > 1) ORDER BY DESC(?n)",
        "SELECT * WHERE { ?s (<http://example/p>|^<http://example/q>)/<http://example/r>* ?o . FILTER(EXISTS { ?s ?p ?v }) }",
        "SELECT * WHERE { VALUES (?x ?y) { (1 UNDEF) (2 true) } BIND(?x + 1 AS ?z) }",
        "PREFIX 名: <http://example/> SELECT ?变量 WHERE { ?变量 名:值 \"中文\\u4e2d\"@zh }",
        "SELECT ?s WHERE { { SELECT ?s WHERE { ?s <http://example/p> ?o } } }",
        "SELECT * WHERE { ?s <http://example/p> (1 2 3) . [ <http://example/q> ?v ] <http://example/r> ?o }",
        "SELECT * WHERE { <<( ?s <http://example/p> ?o )>> <http://example/a> ?value }",
        "SELECT * WHERE { ?s <http://example/p> ?x . BIND(1 AS ?x) }",
        "SELECT (?x AS ?s) WHERE { ?s <http://example/p> ?x }",
        "SELECT * WHERE { VALUES (?x ?x) { (1 2) } }",
        "SELECT * WHERE { ?s <http://example/p> \"\\uD800\" }",
    ]{paired(input);}
}
#[test]
fn admitted_parser_denies_before_container_allocation_and_preserves_original_cause() {
    let a = Account::new(0);
    let mut values: Vec<u64> = Vec::new();
    assert!(matches!(
        push_on(&a, &mut values, 5),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));
    assert_eq!(values.capacity(), 0);
    assert!(values.is_empty());
    assert_eq!(a.reserves.get(), 1);
    let a = Account::new(0);
    let mut text = String::new();
    assert!(matches!(
        push_str_on(&a, &mut text, "UTF8 中文"),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));
    assert_eq!(text.capacity(), 0);
    assert!(text.is_empty());
    let a = Account::new(0);
    assert!(matches!(
        crate::parse_query_admitted_on(
            &a,
            "PREFIX ex: <http://example/> SELECT * WHERE { ?s ex:p ?o }"
        ),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));
    let a = Account::new(0);
    a.stop.set(true);
    assert!(matches!(
        crate::parse_query_admitted_on(&a, "SELECT * WHERE { ?s ?p ?o }"),
        Err(ParseFailure::Admission(Cause::Stop(711)))
    ));
    assert_eq!(a.reserves.get(), 0);
}
#[test]
fn admitted_parser_original_depth_boundary_and_nested_unicode_failures_match() {
    let a = Account::new(64 * 1024 * 1024);
    let mut input = String::from("ASK ");
    for _ in 0..600 {
        input.push('{');
    }
    for _ in 0..600 {
        input.push('}');
    }
    assert!(crate::parser::parse_query(&input).is_err());
    assert!(matches!(
        crate::parse_query_admitted_on(&a, &input),
        Err(ParseFailure::Syntax(crate::error::QueryError::Parse(_)))
    ));
    paired("PREFIXFOO:x SELECT * WHERE { ?s ?p ?o }");
    paired("PREFIX ex:<http://example/> SELECT * WHERE { ?s ex:p ?o }");
    paired("SELECT * WHERE { VALUES (?a ?b) { (1) } }");
}

#[test]
fn admitted_parser_complete_ground_triple_comparison_and_clone_denial() {
    use crate::admitted_term81_candidate as data;
    use rena_rdf::term as original;
    let a = Account::new(1024 * 1024);
    let new = data::Term::TripleTerm(
        ParseBox::new_on(
            &a,
            data::TripleTerm {
                s: data::Term::NamedNode(data::NamedNode::new_on(&a, "urn:subject").unwrap()),
                p: data::NamedNode::new_on(&a, "urn:predicate").unwrap(),
                o: data::Term::Literal(data::Literal {
                    lexical: text_on(&a, "中文").unwrap(),
                    datatype: None,
                    lang: Some(text_on(&a, "zh").unwrap()),
                    dir: Some(original::BaseDir::Ltr),
                }),
            },
        )
        .unwrap(),
    );
    let old = original::Term::Triple(std::sync::Arc::new(rena_rdf::triple_term::TripleTerm::new(
        original::Term::NamedNode(original::NamedNode::new("urn:subject")),
        original::NamedNode::new("urn:predicate"),
        original::Term::Literal(original::Literal {
            lexical: "中文".into(),
            datatype: None,
            lang: Some("zh".into()),
            dir: Some(original::BaseDir::Ltr),
        }),
    )));
    assert!(new.semantic_eq(&old));
    let mut changed = old.clone();
    if let original::Term::Triple(node) = &mut changed {
        std::sync::Arc::make_mut(node).p = original::NamedNode::new("urn:changed");
    }
    assert!(!new.semantic_eq(&changed));
    let deny = Account::new(0);
    assert!(matches!(
        new.clone_on(&deny),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));
    assert_eq!(deny.reserves.get(), 1);
    assert!(new.semantic_eq(&old));
}

#[test]
fn admitted_parser_scope_projection_use_same_account_and_errors_need_no_debug() {
    let mut a = Account::new(1024 * 1024);
    let query = crate::parse_query_admitted_on(&a, "SELECT * WHERE { ?s ?p ?o }").unwrap();
    a.limit = a.used.get();
    assert!(matches!(
        query.in_scope_vars_on(&a),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));
    assert!(matches!(
        query.select_projection_vars_on(&a),
        Err(ParseFailure::Admission(Cause::Memory(812)))
    ));

    // Original caller failures are neither formatted nor cloned by the parser.
    enum OpaqueCause {
        Original,
    }
    struct Denied;
    impl ParseAdmission for Denied {
        type Error = OpaqueCause;
        fn check_on(&self) -> Result<(), Self::Error> {
            Err(OpaqueCause::Original)
        }
        fn reserve_layout_on(&self, _: Layout) -> Result<(), Self::Error> {
            Err(OpaqueCause::Original)
        }
    }
    assert!(matches!(
        crate::parse_query_admitted_on(&Denied, "ASK {}"),
        Err(ParseFailure::Admission(OpaqueCause::Original))
    ));
}
#[test]
#[ignore = "Root whole original W3C query corpus comparison; set RENA_SPARQL_W3C_ROOT; NOT_RUN"]
fn admitted_parser_full_w3c_query_corpus_matches_original_ast_and_syntax() {
    let raw_root = std::path::PathBuf::from(
        std::env::var_os("RENA_SPARQL_W3C_ROOT")
            .expect("exact original vendored query corpus root"),
    );
    let root = if raw_root.exists() || raw_root.is_absolute() {
        raw_root
    } else {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join(raw_root)
    };
    let mut todo = vec![root];
    let mut count = 0usize;
    while let Some(path) = todo.pop() {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rq") {
                let query = std::fs::read_to_string(&path).unwrap();
                paired(&query);
                count += 1;
            }
        }
    }
    assert!(
        count >= 200,
        "require complete original corpus, not a small subset"
    );
}

#[test]
fn admitted_parser_original_adjacent_prefix_gap_and_spaced_control_match_whole_cause() {
    // SPARQL token adjacency is valid in the standard; this test records the
    // existing shared legacy implementation gap, not standard qualification.
    for expression in [
        "\"170141183460469231731687303715884105727\"^^xsd:integer + 1",
        "\"NaN\"^^xsd:integer + 1",
        "?missing && false",
    ] {
        let adjacent = format!(
            "PREFIX xsd:<http://www.w3.org/2001/XMLSchema#> SELECT ({expression} AS ?v) WHERE {{}}"
        );
        let a = Account::new(16 * 1024 * 1024);
        // Both are evaluated independently: new-first panic must not hide old.
        let old = crate::parser::parse_query(&adjacent);
        let new = crate::parse_query_admitted_on(&a, &adjacent);
        match (old, new) {
            (
                Err(crate::error::QueryError::Parse(old)),
                Err(ParseFailure::Syntax(crate::error::QueryError::Parse(new))),
            ) => {
                assert_eq!(old, new);
                assert_eq!(old, format!("malformed PREFIX label: {adjacent}"));
            }
            (old, new) => panic!("shared PREFIX cause changed: old={old:?}, new={new:?}"),
        }
        let spaced = format!("PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ({expression} AS ?v) WHERE {{}}");
        assert!(crate::parser::parse_query(&spaced).is_ok());
        assert!(crate::parse_query_admitted_on(&a, &spaced).is_ok());
        paired(&spaced);
    }
}

#[test]
fn admitted_parser_prefix_diagnostic_and_valid_prefix_preserve_original_admission_cause() {
    for input in [
        "PREFIX xsd:<http://www.w3.org/2001/XMLSchema#> SELECT (1 AS ?v) WHERE {}",
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT (1 AS ?v) WHERE {}",
    ] {
        let a = Account::new(0);
        assert!(matches!(
            crate::parse_query_admitted_on(&a, input),
            Err(ParseFailure::Admission(Cause::Memory(812)))
        ));
        assert_eq!(a.reserves.get(), 1);
        assert_eq!(a.used.get(), 0);
        let a = Account::new(0);
        a.stop.set(true);
        assert!(matches!(
            crate::parse_query_admitted_on(&a, input),
            Err(ParseFailure::Admission(Cause::Stop(711)))
        ));
        assert_eq!(a.reserves.get(), 0);
        assert_eq!(a.used.get(), 0);
    }
}

#[test]
fn admitted_parser_matches_original_w3c_blank_node_labels() {
    for valid in [
        "SELECT * WHERE { ?s <urn:p> _:b1-gen1 . }",
        "SELECT * WHERE { ?s <urn:p> _:bupd_0_0_0_b1-gen1 . }",
        "SELECT * WHERE { ?s <urn:p> _:a.b-c. }",
        "SELECT * WHERE { ?s <urn:p> _:0-9.a . }",
        "CONSTRUCT { <urn:s> <urn:p> _:node-1-2 . } WHERE { ?s ?p ?o }",
    ] {
        assert!(crate::parser::parse_query(valid).is_ok(), "{valid}");
        paired(valid);
    }
    for invalid in [
        "SELECT * WHERE { ?s <urn:p> _:-bad . }",
        "SELECT * WHERE { ?s <urn:p> _:.bad . }",
        "SELECT * WHERE { ?s <urn:p> _:__upd_0 . }",
    ] {
        assert!(crate::parser::parse_query(invalid).is_err(), "{invalid}");
        paired(invalid);
    }
}
