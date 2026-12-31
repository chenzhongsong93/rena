//! Original parser boundary on the normal libtest thread; no stack override.
use super::*;
use crate::admitted_semantic_eq81_candidate::SemanticEq;
use std::{alloc::Layout, cell::Cell};
#[derive(Debug)]
struct AdmissionFailure;
struct Account {
    used: Cell<usize>,
}
impl ParseAdmission for Account {
    type Error = AdmissionFailure;
    fn check_on(&self) -> Result<(), Self::Error> {
        Ok(())
    }
    fn reserve_layout_on(&self, layout: Layout) -> Result<(), Self::Error> {
        let next = self
            .used
            .get()
            .checked_add(layout.size())
            .ok_or(AdmissionFailure)?;
        if next > 64 * 1024 * 1024 {
            return Err(AdmissionFailure);
        }
        self.used.set(next);
        Ok(())
    }
}
#[test]
fn admitted_parser_original_group_127_128_and_600_boundaries_match_on_default_stack() {
    for groups in [1, 32, 126, 127, 128, 129, 600] {
        let mut input = String::from("ASK ");
        for _ in 0..groups {
            input.push('{');
        }
        for _ in 0..groups {
            input.push('}');
        }
        let old = crate::parser::parse_query(&input);
        // The original query-level frame uses one of the unchanged 128 units.
        assert_eq!(old.is_ok(), groups <= 127, "original boundary {groups}");
        let a = Account { used: Cell::new(0) };
        match (old, crate::parse_query_admitted_on(&a, &input)) {
            (Ok(old), Ok(new)) => assert!(new.semantic_eq(&old), "whole AST {groups}"),
            (Err(QueryError::Parse(old)), Err(ParseFailure::Syntax(QueryError::Parse(new)))) => {
                assert_eq!(old, new)
            }
            (old, new) => panic!("boundary mismatch {groups}: old={old:?}, new={new:?}"),
        }
    }
}
