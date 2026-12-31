//! Pure admitted AST semantics. Graph/Source authority remains at the caller.
use crate::admitted_ast81_candidate::{Expr, GroupGraphPattern};
use crate::admitted_numeric87_candidate::{
    self as numeric, Arithmetic, NumericFailure, NumericProbe,
};
use crate::admitted_term81_candidate::{Literal, NamedNode, Term};
use crate::parse_admission81_candidate::{
    check_on, format_on, push_on, text_on, CloneOn, ParseAdmission, ParseFailure, ParseResult,
};
use std::cmp::Ordering;

#[derive(Debug)]
pub enum EvalFailure<AE, E = AE> {
    Admission(ParseFailure<AE>),
    External(E),
    Value(String),
    Static(String),
}
impl<AE, E> From<ParseFailure<AE>> for EvalFailure<AE, E> {
    fn from(v: ParseFailure<AE>) -> Self {
        Self::Admission(v)
    }
}
pub trait RowLookup87 {
    fn lookup(&self, name: &str) -> Option<&Term>;
}
pub type EvalResult<T, A, E> = Result<T, EvalFailure<<A as ParseAdmission>::Error, E>>;
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";
const XSD_DATETIME: &str = "http://www.w3.org/2001/XMLSchema#dateTime";
const XSD_STRING: &str = "http://www.w3.org/2001/XMLSchema#string";
fn value_on<A: ParseAdmission, E>(a: &A, message: &str) -> EvalResult<Term, A, E> {
    Err(EvalFailure::Value(text_on(a, message)?))
}
fn boolean_term_on<A: ParseAdmission>(a: &A, value: bool) -> ParseResult<Term, A> {
    Ok(Term::Literal(Literal {
        lexical: text_on(a, if value { "true" } else { "false" })?,
        datatype: Some(NamedNode(text_on(a, XSD_BOOLEAN)?)),
        lang: None,
        dir: None,
    }))
}
pub fn ebv_on<A: ParseAdmission>(
    a: &A,
    t: &Term,
) -> Result<bool, EvalFailure<A::Error, std::convert::Infallible>> {
    check_on(a)?;
    let Term::Literal(l) = t else {
        return Err(EvalFailure::Value(text_on(a, "EBV requires a literal")?));
    };
    match l.datatype.as_ref().map(|d| d.0.as_str()) {
        Some(XSD_BOOLEAN) => match l.lexical.trim() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(EvalFailure::Value(text_on(
                a,
                "invalid boolean lexical for EBV",
            )?)),
        },
        Some(numeric::XSD_INTEGER)
        | Some(numeric::XSD_DECIMAL)
        | Some(numeric::XSD_DOUBLE)
        | Some(numeric::XSD_FLOAT) => match numeric::probe_on(a, t)? {
            NumericProbe::Numeric(n) => Ok(numeric::nonzero_on(a, &n)?),
            _ => Err(EvalFailure::Value(text_on(
                a,
                "invalid numeric lexical for EBV",
            )?)),
        },
        Some(XSD_STRING) => Ok(!l.lexical.is_empty()),
        None if l.lang.is_none() => Ok(!l.lexical.is_empty()),
        None => Err(EvalFailure::Value(text_on(
            a,
            "EBV type error (language-tagged literal)",
        )?)),
        Some(_) => Err(EvalFailure::Value(text_on(a, "EBV type error")?)),
    }
}
fn lift_ebv<AE, E>(error: EvalFailure<AE, std::convert::Infallible>) -> EvalFailure<AE, E> {
    match error {
        EvalFailure::Admission(v) => EvalFailure::Admission(v),
        EvalFailure::External(v) => match v {},
        EvalFailure::Value(v) => EvalFailure::Value(v),
        EvalFailure::Static(v) => EvalFailure::Static(v),
    }
}
fn datetime(t: &Term) -> Option<Option<i64>> {
    let Term::Literal(l) = t else {
        return None;
    };
    if l.datatype.as_ref().map(|d| d.0.as_str()) != Some(XSD_DATETIME) {
        return None;
    }
    Some(rena_rdf::datetime::DateTime::parse(l.lexical.trim()).map(|v| v.to_epoch_micros()))
}
fn derived_rank(t: &Term) -> u8 {
    match t {
        Term::NamedNode(_) => 0,
        Term::BlankNode(_) => 1,
        Term::Literal(_) => 2,
        Term::TripleTerm(_) => 3,
    }
}
fn order_rank(t: &Term) -> u8 {
    match t {
        Term::BlankNode(_) => 0,
        Term::NamedNode(_) => 1,
        Term::Literal(_) => 2,
        Term::TripleTerm(_) => 3,
    }
}
fn lexical_literal_cmp(x: &Literal, y: &Literal) -> Ordering {
    x.lexical
        .cmp(&y.lexical)
        .then_with(|| {
            x.datatype
                .as_ref()
                .map(|d| d.0.as_str())
                .cmp(&y.datatype.as_ref().map(|d| d.0.as_str()))
        })
        .then_with(|| {
            x.lang
                .as_deref()
                .map(str::to_ascii_lowercase)
                .cmp(&y.lang.as_deref().map(str::to_ascii_lowercase))
        })
        .then_with(|| x.dir.cmp(&y.dir))
}
fn derived_cmp_on<A: ParseAdmission>(a: &A, x: &Term, y: &Term) -> ParseResult<Ordering, A> {
    enum Pair<'r> {
        Term(&'r Term, &'r Term),
        Predicate(&'r str, &'r str),
    }
    let mut stack = Vec::new();
    push_on(a, &mut stack, Pair::Term(x, y))?;
    while let Some(pair) = stack.pop() {
        check_on(a)?;
        let result = match pair {
            Pair::Predicate(x, y) => x.cmp(y),
            Pair::Term(x, y) => {
                let rank = derived_rank(x).cmp(&derived_rank(y));
                if rank != Ordering::Equal {
                    return Ok(rank);
                }
                match (x, y) {
                    (Term::NamedNode(x), Term::NamedNode(y)) => x.0.cmp(&y.0),
                    (Term::BlankNode(x), Term::BlankNode(y)) => x.cmp(y),
                    (Term::Literal(x), Term::Literal(y)) => lexical_literal_cmp(x, y),
                    (Term::TripleTerm(x), Term::TripleTerm(y)) => {
                        push_on(a, &mut stack, Pair::Term(&x.o, &y.o))?;
                        push_on(a, &mut stack, Pair::Predicate(&x.p.0, &y.p.0))?;
                        push_on(a, &mut stack, Pair::Term(&x.s, &y.s))?;
                        continue;
                    }
                    _ => unreachable!(),
                }
            }
        };
        check_on(a)?;
        if result != Ordering::Equal {
            return Ok(result);
        }
    }
    Ok(Ordering::Equal)
}
pub fn compare_terms_on<A: ParseAdmission>(
    a: &A,
    x: &Term,
    y: &Term,
) -> ParseResult<Option<Ordering>, A> {
    check_on(a)?;
    match (numeric::probe_on(a, x)?, numeric::probe_on(a, y)?) {
        (NumericProbe::Numeric(x), NumericProbe::Numeric(y)) => numeric::compare_on(a, &x, &y),
        (NumericProbe::IllTyped, _) | (_, NumericProbe::IllTyped) => Ok(None),
        _ => match (datetime(x), datetime(y)) {
            (Some(x), Some(y)) => {
                check_on(a)?;
                Ok(x.zip(y).map(|(x, y)| x.cmp(&y)))
            }
            _ => Ok(Some(derived_cmp_on(a, x, y)?)),
        },
    }
}
pub fn term_value_equal_on<A: ParseAdmission>(
    a: &A,
    left: &Term,
    right: &Term,
) -> ParseResult<bool, A> {
    let mut stack = Vec::new();
    push_on(a, &mut stack, (left, right))?;
    while let Some((x, y)) = stack.pop() {
        check_on(a)?;
        match (x, y) {
            (Term::TripleTerm(x), Term::TripleTerm(y)) => {
                if x.p.0 != y.p.0 {
                    return Ok(false);
                }
                push_on(a, &mut stack, (&x.o, &y.o))?;
                push_on(a, &mut stack, (&x.s, &y.s))?;
            }
            (Term::Literal(_), Term::Literal(_)) => {
                let same = match (numeric::probe_on(a, x)?, numeric::probe_on(a, y)?) {
                    (NumericProbe::Numeric(x), NumericProbe::Numeric(y)) => {
                        numeric::compare_on(a, &x, &y)? == Some(Ordering::Equal)
                    }
                    _ => match (datetime(x), datetime(y)) {
                        (Some(Some(x)), Some(Some(y))) => x == y,
                        _ => derived_cmp_on(a, x, y)? == Ordering::Equal,
                    },
                };
                check_on(a)?;
                if !same {
                    return Ok(false);
                }
            }
            _ => {
                if derived_cmp_on(a, x, y)? != Ordering::Equal {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}
pub fn order_terms_on<A: ParseAdmission>(a: &A, x: &Term, y: &Term) -> ParseResult<Ordering, A> {
    enum Pair<'r> {
        Term(&'r Term, &'r Term),
        Predicate(&'r str, &'r str),
    }
    let mut stack = Vec::new();
    push_on(a, &mut stack, Pair::Term(x, y))?;
    while let Some(pair) = stack.pop() {
        check_on(a)?;
        let result = match pair {
            Pair::Predicate(x, y) => x.cmp(y),
            Pair::Term(x, y) => {
                let rank = order_rank(x).cmp(&order_rank(y));
                if rank != Ordering::Equal {
                    return Ok(rank);
                }
                match (x, y) {
                    (Term::TripleTerm(x), Term::TripleTerm(y)) => {
                        push_on(a, &mut stack, Pair::Term(&x.o, &y.o))?;
                        push_on(a, &mut stack, Pair::Predicate(&x.p.0, &y.p.0))?;
                        push_on(a, &mut stack, Pair::Term(&x.s, &y.s))?;
                        continue;
                    }
                    _ => compare_terms_on(a, x, y)?.unwrap_or(Ordering::Equal),
                }
            }
        };
        check_on(a)?;
        if result != Ordering::Equal {
            return Ok(result);
        }
    }
    Ok(Ordering::Equal)
}
enum Tri {
    True,
    False,
    Error,
}
fn tri_on<A, R, X, E>(a: &A, e: &Expr, row: &R, exists: &mut X) -> EvalResult<Tri, A, E>
where
    A: ParseAdmission,
    R: RowLookup87,
    X: ?Sized + FnMut(&GroupGraphPattern) -> Result<bool, E>,
{
    match eval_expr_on(a, e, row, exists) {
        Ok(term) => match ebv_on(a, &term) {
            Ok(true) => Ok(Tri::True),
            Ok(false) => Ok(Tri::False),
            Err(EvalFailure::Value(_)) => Ok(Tri::Error),
            Err(other) => Err(lift_ebv(other)),
        },
        Err(EvalFailure::Value(_)) => Ok(Tri::Error),
        Err(other) => Err(other),
    }
}
pub fn eval_expr_on<A, R, X, E>(a: &A, e: &Expr, row: &R, exists: &mut X) -> EvalResult<Term, A, E>
where
    A: ParseAdmission,
    R: RowLookup87,
    X: ?Sized + FnMut(&GroupGraphPattern) -> Result<bool, E>,
{
    check_on(a)?;
    match e {
        Expr::Variable(v) => match row.lookup(v) {
            Some(term) => Ok(term.clone_on(a)?),
            None => Err(EvalFailure::Value(format_on(
                a,
                format_args!("unbound variable ?{v}"),
            )?)),
        },
        Expr::Term(t) => Ok(t.clone_on(a)?),
        Expr::And(x, y) | Expr::Or(x, y) => {
            let (x, y) = (tri_on(a, x, row, exists)?, tri_on(a, y, row, exists)?);
            let value = if matches!(e, Expr::And(..)) {
                match (x, y) {
                    (Tri::False, _) | (_, Tri::False) => Some(false),
                    (Tri::True, Tri::True) => Some(true),
                    _ => None,
                }
            } else {
                match (x, y) {
                    (Tri::True, _) | (_, Tri::True) => Some(true),
                    (Tri::False, Tri::False) => Some(false),
                    _ => None,
                }
            };
            match value {
                Some(v) => Ok(boolean_term_on(a, v)?),
                None => value_on(
                    a,
                    if matches!(e, Expr::And(..)) {
                        "AND operand evaluation error"
                    } else {
                        "OR operand evaluation error"
                    },
                ),
            }
        }
        Expr::Not(x) => {
            let term = eval_expr_on(a, x, row, exists)?;
            Ok(boolean_term_on(a, !ebv_on(a, &term).map_err(lift_ebv)?)?)
        }
        Expr::Eq(x, y) | Expr::Ne(x, y) => {
            let (x, y) = (
                eval_expr_on(a, x, row, exists)?,
                eval_expr_on(a, y, row, exists)?,
            );
            let equal = term_value_equal_on(a, &x, &y)?;
            Ok(boolean_term_on(
                a,
                if matches!(e, Expr::Eq(..)) {
                    equal
                } else {
                    !equal
                },
            )?)
        }
        Expr::Lt(x, y) | Expr::Le(x, y) | Expr::Gt(x, y) | Expr::Ge(x, y) => {
            let (x, y) = (
                eval_expr_on(a, x, row, exists)?,
                eval_expr_on(a, y, row, exists)?,
            );
            let Some(order) = compare_terms_on(a, &x, &y)? else {
                return value_on(a, "incomparable terms");
            };
            let value = match e {
                Expr::Lt(..) => order == Ordering::Less,
                Expr::Le(..) => order != Ordering::Greater,
                Expr::Gt(..) => order == Ordering::Greater,
                _ => order != Ordering::Less,
            };
            Ok(boolean_term_on(a, value)?)
        }
        Expr::Add(x, y) | Expr::Sub(x, y) | Expr::Mul(x, y) | Expr::Div(x, y) => {
            let (x, y) = (
                eval_expr_on(a, x, row, exists)?,
                eval_expr_on(a, y, row, exists)?,
            );
            let op = match e {
                Expr::Add(..) => Arithmetic::Add,
                Expr::Sub(..) => Arithmetic::Sub,
                Expr::Mul(..) => Arithmetic::Mul,
                _ => Arithmetic::Div,
            };
            match numeric::arithmetic_on(a, &x, &y, op) {
                Ok(term) => Ok(term),
                Err(NumericFailure::Admission(e)) => Err(EvalFailure::Admission(e)),
                Err(NumericFailure::Value(reason)) => {
                    let reason = if matches!(e, Expr::Div(..)) {
                        if reason == "division by zero" {
                            "division by zero"
                        } else {
                            "division requires numeric operands"
                        }
                    } else {
                        match e {
                            Expr::Add(..) => "arithmetic error (add)",
                            Expr::Sub(..) => "arithmetic error (sub)",
                            _ => "arithmetic error (mul)",
                        }
                    };
                    value_on(a, reason)
                }
            }
        }
        Expr::Exists(p) | Expr::NotExists(p) => {
            let v = exists(p).map_err(EvalFailure::External)?;
            check_on(a)?;
            Ok(boolean_term_on(
                a,
                if matches!(e, Expr::Exists(..)) { v } else { !v },
            )?)
        }
        // Source's original safety validator rejects all function calls before
        // this engine. This is a static error, never a silent FILTER false or
        // an assertion that the full default SPARQL parser is a subset.
        Expr::FunctionCall { iri, .. } => Err(EvalFailure::Static(format_on(
            a,
            format_args!("unknown function {iri}"),
        )?)),
    }
}
pub fn eval_boolean_on<A, R, X, E>(
    a: &A,
    e: &Expr,
    row: &R,
    exists: &mut X,
) -> EvalResult<bool, A, E>
where
    A: ParseAdmission,
    R: RowLookup87,
    X: ?Sized + FnMut(&GroupGraphPattern) -> Result<bool, E>,
{
    let term = eval_expr_on(a, e, row, exists)?;
    ebv_on(a, &term).map_err(lift_ebv)
}
