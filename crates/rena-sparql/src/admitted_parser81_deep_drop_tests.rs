//! Isolated normal-stack DATA destructor probes, not Source/runtime qualification.
use super::*;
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
        let total = self
            .used
            .get()
            .checked_add(layout.size())
            .ok_or(AdmissionFailure)?;
        if total > 64 * 1024 * 1024 {
            return Err(AdmissionFailure);
        }
        self.used.set(total);
        Ok(())
    }
}

fn original_integer() -> crate::ast::Expr {
    crate::ast::Expr::Term(rena_rdf::term::Term::Literal(rena_rdf::term::Literal {
        lexical: "1".into(),
        datatype: Some(rena_rdf::term::NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    }))
}

#[test]
#[ignore = "Root isolated default-stack successful AST Drop at original pattern limit; NOT_RUN"]
fn admitted_parser_deep_bind_10000_drop_matches_original_default_stack() {
    const COUNT: usize = MAX_PATTERN_DEPTH;
    let a = Account { used: Cell::new(0) };
    let mut old = crate::ast::GroupGraphPattern::Bgp(Vec::new());
    let mut new = GroupGraphPattern::Bgp(Vec::new());
    for i in 0..COUNT {
        old = crate::ast::GroupGraphPattern::Bind {
            inner: std::boxed::Box::new(old),
            var: format!("v{i}"),
            expr: original_integer(),
        };
        new = GroupGraphPattern::Bind {
            inner: Box::new_on(&a, new).unwrap(),
            var: format_on(&a, format_args!("v{i}")).unwrap(),
            expr: int_expr(&a, 1).unwrap(),
        };
    }
    eprintln!("parser-drop bind old.begin nodes={COUNT}");
    drop(old);
    eprintln!(
        "parser-drop bind old.end admitted.begin admitted_requested={}",
        a.used.get()
    );
    drop(new);
    eprintln!("parser-drop bind admitted.end");
}

#[test]
#[ignore = "Root isolated default-stack successful AST Drop at original pattern limit; NOT_RUN"]
fn admitted_parser_deep_filter_10000_drop_matches_original_default_stack() {
    const COUNT: usize = MAX_PATTERN_DEPTH;
    let a = Account { used: Cell::new(0) };
    let mut old = crate::ast::GroupGraphPattern::Bgp(Vec::new());
    let mut new = GroupGraphPattern::Bgp(Vec::new());
    for _ in 0..COUNT {
        old = crate::ast::GroupGraphPattern::Filter {
            inner: std::boxed::Box::new(old),
            expr: original_integer(),
        };
        new = GroupGraphPattern::Filter {
            inner: Box::new_on(&a, new).unwrap(),
            expr: int_expr(&a, 1).unwrap(),
        };
    }
    eprintln!("parser-drop filter old.begin nodes={COUNT}");
    drop(old);
    eprintln!(
        "parser-drop filter old.end admitted.begin admitted_requested={}",
        a.used.get()
    );
    drop(new);
    eprintln!("parser-drop filter admitted.end");
}

#[test]
#[ignore = "Root isolated default-stack expression Drop at original expression limit; NOT_RUN"]
fn admitted_parser_deep_expr_128_drop_matches_original_default_stack() {
    let a = Account { used: Cell::new(0) };
    let mut old = original_integer();
    let mut new = int_expr(&a, 1).unwrap();
    for _ in 0..MAX_EXPR_DEPTH {
        old = crate::ast::Expr::Add(
            std::boxed::Box::new(old),
            std::boxed::Box::new(original_integer()),
        );
        new = Expr::Add(
            Box::new_on(&a, new).unwrap(),
            Box::new_on(&a, int_expr(&a, 1).unwrap()).unwrap(),
        );
    }
    eprintln!("parser-drop expr old.begin nodes={MAX_EXPR_DEPTH}");
    drop(old);
    eprintln!(
        "parser-drop expr old.end admitted.begin admitted_requested={}",
        a.used.get()
    );
    drop(new);
    eprintln!("parser-drop expr admitted.end");
}
