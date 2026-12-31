//! Pure DATA oracles against the original SPARQL engine, not Source authority.
use rena_sparql::admitted_ast81_candidate::{Expr, GroupGraphPattern, Query};
use rena_sparql::admitted_expr_semantics87_candidate::{
    eval_boolean_on, eval_expr_on, EvalFailure, RowLookup87,
};
use rena_sparql::admitted_term81_candidate::Term;
use rena_sparql::parse_admission81_candidate::ParseAdmission;
use std::alloc::Layout;
use std::cell::Cell;

struct Account {
    bytes: Cell<usize>,
    cap: usize,
    stopped: Cell<bool>,
}
impl Account {
    fn generous() -> Self {
        Self {
            bytes: Cell::new(0),
            cap: 16 * 1024 * 1024,
            stopped: Cell::new(false),
        }
    }
}
impl ParseAdmission for Account {
    type Error = &'static str;
    fn check_on(&self) -> Result<(), Self::Error> {
        if self.stopped.get() {
            Err("ORIGINAL_STOP")
        } else {
            Ok(())
        }
    }
    fn reserve_layout_on(&self, layout: Layout) -> Result<(), Self::Error> {
        self.check_on()?;
        let next = self
            .bytes
            .get()
            .checked_add(layout.size())
            .ok_or("ORIGINAL_CAPACITY")?;
        if next > self.cap {
            return Err("ORIGINAL_CAPACITY");
        }
        self.bytes.set(next);
        Ok(())
    }
}
struct Empty;
impl RowLookup87 for Empty {
    fn lookup(&self, _: &str) -> Option<&Term> {
        None
    }
}
fn expression(pattern: &GroupGraphPattern) -> &Expr {
    match pattern {
        GroupGraphPattern::Bind { var, expr, .. } if var == "v" => expr,
        GroupGraphPattern::Bind { inner, .. }
        | GroupGraphPattern::Filter { inner, .. }
        | GroupGraphPattern::Group { inner, .. } => expression(inner),
        GroupGraphPattern::Sequence(items) => items
            .iter()
            .find_map(|v| match v {
                GroupGraphPattern::Bind { var, expr, .. } if var == "v" => Some(expr),
                _ => None,
            })
            .expect("original projected Bind expression"),
        _ => panic!("original parser must retain the projected complete expression"),
    }
}
fn query(a: &Account, text: &str) -> Query {
    rena_sparql::parse_query_admitted_on(
        a,
        &format!(
            "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ({text} AS ?v) WHERE {{}}"
        ),
    )
    .unwrap()
}
type LiteralFields = (
    String,
    Option<String>,
    Option<String>,
    Option<rena_rdf::term::BaseDir>,
);

fn old(text: &str) -> Option<LiteralFields> {
    let query = rena_sparql::parser::parse_query(&format!(
        "PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> SELECT ({text} AS ?v) WHERE {{}}"
    ))
    .unwrap();
    let algebra = rena_sparql::algebra::translate(&query).unwrap();
    let ds = rena_storage::MemoryDataset::new(1);
    let rena_sparql::exec::QueryResult::Select(rows) =
        rena_sparql::exec::execute_query(&ds, &algebra).unwrap()
    else {
        panic!("SELECT")
    };
    assert_eq!(rows.len(), 1);
    rows[0].get("v").map(|t| match t {
        rena_rdf::term::Term::Literal(l) => (
            l.lexical.clone(),
            l.datatype.as_ref().map(|d| d.0.clone()),
            l.lang.clone(),
            l.dir,
        ),
        _ => panic!("literal oracle"),
    })
}
fn new(text: &str) -> Option<LiteralFields> {
    let a = Account::generous();
    let q = query(&a, text);
    let mut exists = |_: &GroupGraphPattern| -> Result<bool, &'static str> { Ok(false) };
    match eval_expr_on(&a, expression(&q.pattern), &Empty, &mut exists) {
        Ok(Term::Literal(l)) => Some((l.lexical, l.datatype.map(|d| d.0), l.lang, l.dir)),
        Err(EvalFailure::Value(_)) => None,
        other => panic!("non-value failure must remain observable: {other:?}"),
    }
}

#[test]
fn admitted_numeric_exact_old_whole_term_oracle_and_half_even() {
    for text in [
        "\"170141183460469231731687303715884105727\"^^xsd:integer + 1",
        "0 - \"170141183460469231731687303715884105728\"^^xsd:integer - 1",
        "\"170141183460469231731687303715884105728\"^^xsd:integer * 3",
        "\"1361129467683753853853498429727072845824\"^^xsd:integer / \"340282366920938463463374607431768211456\"^^xsd:integer",
        "\"0.1\"^^xsd:decimal + \"0.2\"^^xsd:decimal",
        "\"1.005\"^^xsd:decimal * 1000",
        "\"1.000\"^^xsd:decimal - \"0.001\"^^xsd:decimal",
        "\"123456789.12345678901234567890\"^^xsd:decimal + \"0.00000000000000000001\"^^xsd:decimal",
        "1/3", "0-1/6", "8/2",
        "5/\"100000000000000000000000000000000000\"^^xsd:integer",
        "15/\"100000000000000000000000000000000000\"^^xsd:integer",
        "1.25e0 + \"2.0\"^^xsd:decimal",
        "\"1.00000000000000001\"^^xsd:decimal < \"1.00000000000000002\"^^xsd:decimal",
        "\"123456789012345678901234567890123456789012345\"^^xsd:integer < \"123456789012345678901234567890123456789012346\"^^xsd:integer",
        "\"1\"^^xsd:integer = \"1.0\"^^xsd:decimal",
    ] {assert_eq!(new(text),old(text),"exact original whole term {text}");}
}

#[test]
fn admitted_expr_old_invalid_ebv_nan_date_unicode_and_three_state_oracle() {
    for text in [
        "\"NaN\"^^xsd:integer + 1",
        "1/0",
        "\"1\"+1",
        "\"NaN\"^^xsd:integer = \"NaN\"^^xsd:integer",
        "\"NaN\"^^xsd:integer < 1",
        "\"NaN\"^^xsd:double = \"NaN\"^^xsd:double",
        "!!\"a\"@en",
        "!!\"bad\"^^xsd:boolean",
        "!!\"NaN\"^^xsd:double",
        "?missing && false",
        "?missing || true",
        "true && ?missing",
        "false || ?missing",
        "\"2026-10-13T08:00:00+08:00\"^^xsd:dateTime = \"2026-10-13T00:00:00Z\"^^xsd:dateTime",
        "\"bad\"^^xsd:dateTime = \"bad\"^^xsd:dateTime",
        "\"bad\"^^xsd:dateTime < \"2026-10-13T00:00:00Z\"^^xsd:dateTime",
        "\"甲😀\" = \"甲😀\"",
        "\"甲\" < \"乙\"",
    ] {
        assert_eq!(new(text), old(text), "original EBV/term semantics {text}");
    }
}

#[test]
fn admitted_filter_never_swallows_original_admission_or_exists_failure() {
    let a = Account::generous();
    let q = query(&a, "?missing && false");
    a.stopped.set(true);
    let mut exists = |_: &GroupGraphPattern| -> Result<bool, &'static str> { Ok(false) };
    assert!(matches!(
        eval_boolean_on(&a, expression(&q.pattern), &Empty, &mut exists),
        Err(EvalFailure::Admission(
            rena_sparql::ParseFailure::Admission("ORIGINAL_STOP")
        ))
    ));
    let a = Account::generous();
    let q = query(&a, "EXISTS {} || true");
    let mut exists =
        |_: &GroupGraphPattern| -> Result<bool, &'static str> { Err("ORIGINAL_SOURCE_CAUSE") };
    assert!(matches!(
        eval_boolean_on(&a, expression(&q.pattern), &Empty, &mut exists),
        Err(EvalFailure::External("ORIGINAL_SOURCE_CAUSE"))
    ));
    let a = Account::generous();
    let q = query(
        &a,
        "\"170141183460469231731687303715884105728\"^^xsd:integer+1",
    );
    let exhausted = Account {
        bytes: Cell::new(0),
        cap: 0,
        stopped: Cell::new(false),
    };
    let mut exists = |_: &GroupGraphPattern| -> Result<bool, &'static str> { Ok(false) };
    assert!(matches!(
        eval_expr_on(&exhausted, expression(&q.pattern), &Empty, &mut exists),
        Err(EvalFailure::Admission(
            rena_sparql::ParseFailure::Admission("ORIGINAL_CAPACITY")
        ))
    ));
    assert_eq!(
        exhausted.bytes.get(),
        0,
        "denied charge precedes allocation and cannot refund/reset"
    );
}
