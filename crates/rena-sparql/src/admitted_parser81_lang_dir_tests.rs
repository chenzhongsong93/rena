//! Complete original LANG_DIR DATA normalization/cause comparison.
use super::*;
use crate::admitted_semantic_eq81_candidate::SemanticEq;
use std::alloc::Layout;
use std::cell::Cell;
#[derive(Debug, PartialEq)]
struct Cause(u64);
struct Account {
    limit: usize,
    used: Cell<usize>,
    reserves: Cell<usize>,
}
impl Account {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Cell::new(0),
            reserves: Cell::new(0),
        }
    }
}
impl ParseAdmission for Account {
    type Error = Cause;
    fn check_on(&self) -> Result<(), Cause> {
        Ok(())
    }
    fn reserve_layout_on(&self, layout: Layout) -> Result<(), Cause> {
        self.reserves.set(self.reserves.get() + 1);
        let next = self
            .used
            .get()
            .checked_add(layout.size())
            .ok_or(Cause(812))?;
        if next > self.limit {
            return Err(Cause(812));
        }
        self.used.set(next);
        Ok(())
    }
}
#[test]
fn admitted_parser_lang_dir_normalization_and_denial_match_original() {
    for tag in [
        "en",
        "en--ltr",
        "ar--rtl",
        "zh-Hans-CN--ltr",
        "en--foo",
        "en--LTR",
        "--ltr",
        "en--ltr--rtl",
        "en--",
    ] {
        let a = Account::new(1024 * 1024);
        let old = rena_rdf::term::split_lang_dir(tag);
        let new = split_lang_dir_on(&a, tag);
        match (old, new) {
            (Ok(old), Ok(new)) => assert_eq!(old, new),
            (Err(old), Err(ParseFailure::Syntax(crate::error::QueryError::Parse(new)))) => {
                assert_eq!(old, new)
            }
            (old, new) => panic!("LANG_DIR mismatch: {tag}; old={old:?}, new={new:?}"),
        }
    }
    for tag in ["en--ltr", "en--foo"] {
        let deny = Account::new(0);
        assert!(matches!(
            split_lang_dir_on(&deny, tag),
            Err(ParseFailure::Admission(Cause(812)))
        ));
        assert_eq!(deny.reserves.get(), 1);
    }
    for input in [
        "SELECT * WHERE { ?s <urn:p> \"value\"@en--ltr }",
        "SELECT * WHERE { ?s <urn:p> \"value\"@ar--rtl }",
        "SELECT * WHERE { ?s <urn:p> \"value\"@en--LTR }",
        "SELECT * WHERE { ?s <urn:p> \"value\"@en--foo }",
    ] {
        let a = Account::new(1024 * 1024);
        match (
            crate::parser::parse_query(input),
            crate::parse_query_admitted_on(&a, input),
        ) {
            (Ok(old), Ok(new)) => assert!(new.semantic_eq(&old)),
            (
                Err(crate::error::QueryError::Parse(old)),
                Err(ParseFailure::Syntax(crate::error::QueryError::Parse(new))),
            ) => assert_eq!(old, new),
            (old, new) => panic!("LANG_DIR query mismatch: {input}; old={old:?}, new={new:?}"),
        }
    }
}

#[test]
fn admitted_parser_unicode_function_name_uppercase_is_counted_and_matches_original() {
    for input in ["", "concat", "ß", "ﬃ", "ΐ", "ı", "变量éßﬃ"] {
        let a = Account::new(1024 * 1024);
        let new = unicode_upper_on(&a, input).unwrap();
        assert_eq!(new, input.to_uppercase());
        assert_eq!(a.used.get(), new.len());
    }
    let deny = Account::new(1);
    assert!(matches!(
        unicode_upper_on(&deny, "ß"),
        Err(ParseFailure::Admission(Cause(812)))
    ));
    assert_eq!(deny.reserves.get(), 1);
    assert_eq!(deny.used.get(), 0);
    for input in [
        "SELECT (str(?s) AS ?name) WHERE { ?s ?p ?o }",
        "SELECT (ß(?s) AS ?name) WHERE { ?s ?p ?o }",
        "SELECT (ﬃ(?s) AS ?name) WHERE { ?s ?p ?o }",
    ] {
        let a = Account::new(1024 * 1024);
        match (
            crate::parser::parse_query(input),
            crate::parse_query_admitted_on(&a, input),
        ) {
            (Ok(old), Ok(new)) => assert!(new.semantic_eq(&old)),
            (
                Err(crate::error::QueryError::Parse(old)),
                Err(ParseFailure::Syntax(crate::error::QueryError::Parse(new))),
            ) => assert_eq!(old, new),
            (old, new) => panic!("function-name mismatch: {input}; old={old:?}, new={new:?}"),
        }
    }
}
