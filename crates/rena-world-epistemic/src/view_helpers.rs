use rena_lo_spi::{
    Truth4 as LoTruth4, RMETA_CONFLICT, RMETA_FALSE, RMETA_TRUE, RMETA_UNKNOWN, RMETA_WORLD_TRUTH,
};
use rena_rdf::term::{Quad, Term};
use rena_world_spi::{
    ActorView, CognitionAssertion, ConditionExpr, PrefixMap, SpiResult, Truth4, COG_CANNOT_OBSERVE,
    COG_OBSERVABLE_BY, COG_VISIBILITY, COG_VISIBLE_TO, COG_WORLD_TRUTH, SYS_URN_PREFIX,
};
use std::borrow::Cow;
use std::collections::BTreeMap;

pub const COG_HTTPS_VISIBILITY: &str = "https://rena.xingdongweitu.com/ns/cognition#visibility";
pub const COG_HTTPS_VISIBLE_TO: &str = "https://rena.xingdongweitu.com/ns/cognition#visibleTo";
pub const COG_HTTPS_OBSERVABLE_BY: &str =
    "https://rena.xingdongweitu.com/ns/cognition#observableBy";
pub const COG_HTTPS_CANNOT_OBSERVE: &str =
    "https://rena.xingdongweitu.com/ns/cognition#cannotObserve";
pub const COG_HTTPS_WORLD_TRUTH: &str = "https://rena.xingdongweitu.com/ns/cognition#worldTruth";

pub(crate) fn is_visibility_pred(p: &str) -> bool {
    matches!(p, COG_VISIBILITY | COG_HTTPS_VISIBILITY)
}

pub(crate) fn is_visible_to_pred(p: &str) -> bool {
    matches!(
        p,
        COG_VISIBLE_TO | COG_OBSERVABLE_BY | COG_HTTPS_VISIBLE_TO | COG_HTTPS_OBSERVABLE_BY
    )
}

pub(crate) fn is_cannot_observe_pred(p: &str) -> bool {
    matches!(p, COG_CANNOT_OBSERVE | COG_HTTPS_CANNOT_OBSERVE)
}

pub(crate) fn is_world_truth_pred(p: &str) -> bool {
    matches!(
        p,
        RMETA_WORLD_TRUTH | COG_WORLD_TRUTH | COG_HTTPS_WORLD_TRUTH
    )
}

pub(crate) fn is_cognition_meta_pred(p: &str) -> bool {
    is_visibility_pred(p)
        || is_visible_to_pred(p)
        || is_cannot_observe_pred(p)
        || is_world_truth_pred(p)
}

pub(crate) fn is_world_retracted(wt: Option<&LoTruth4>) -> bool {
    matches!(wt, Some(LoTruth4::False | LoTruth4::Conflict))
}

pub(crate) fn parse_rmeta_truth4(t: &Term) -> Option<LoTruth4> {
    match t {
        Term::NamedNode(n) => match n.0.as_str() {
            RMETA_TRUE => Some(LoTruth4::True),
            RMETA_FALSE => Some(LoTruth4::False),
            RMETA_UNKNOWN => Some(LoTruth4::Unknown),
            RMETA_CONFLICT => Some(LoTruth4::Conflict),
            _ => None,
        },
        _ => None,
    }
}

pub(crate) fn is_sys_quad(q: &Quad) -> bool {
    term_str_cow(&q.s).starts_with(SYS_URN_PREFIX)
        || q.p.0.starts_with(SYS_URN_PREFIX)
        || term_str_cow(&q.o).starts_with(SYS_URN_PREFIX)
}

pub(crate) fn term_str_cow(t: &Term) -> Cow<'_, str> {
    match t {
        Term::NamedNode(n) => Cow::Borrowed(&n.0),
        Term::Literal(l) => Cow::Borrowed(&l.lexical),
        _ => Cow::Owned(term_str(t)),
    }
}

pub(crate) fn expand_term_cow<'a>(prefixes: &PrefixMap, t: &'a Term) -> Cow<'a, str> {
    match t {
        Term::NamedNode(n) => Cow::Borrowed(&n.0),
        Term::Literal(l) if l.lexical.contains(':') => Cow::Owned(prefixes.expand(&l.lexical)),
        Term::Literal(l) => Cow::Borrowed(&l.lexical),
        _ => Cow::Owned(term_str(t)),
    }
}

fn contains_ignore_ascii_case(haystack: &str, needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack
            .as_bytes()
            .windows(needle.len())
            .any(|w| w.eq_ignore_ascii_case(needle))
}

pub(crate) fn is_sensitive_token_ascii(s: &str) -> bool {
    contains_ignore_ascii_case(s, b"secret")
        || contains_ignore_ascii_case(s, b"private")
        || contains_ignore_ascii_case(s, b"classified")
        || contains_ignore_ascii_case(s, b"hidden")
        || contains_ignore_ascii_case(s, b"covert")
        || contains_ignore_ascii_case(s, b"stealth")
}

pub(crate) fn is_covert_cause_ascii(s: &str) -> bool {
    is_sensitive_token_ascii(s) || contains_ignore_ascii_case(s, b"unobserved")
}

pub fn aggregate_claim_truths(assertions: &[CognitionAssertion]) -> BTreeMap<String, Truth4> {
    aggregate_claim_truths_ref(assertions)
}

pub(crate) fn aggregate_claim_truths_ref(
    assertions: &[CognitionAssertion],
) -> BTreeMap<String, Truth4> {
    let mut pairs: BTreeMap<String, (bool, bool)> = BTreeMap::new();
    for a in assertions {
        let (p, n) = a.truth.pair();
        let entry = pairs.entry(a.claim.clone()).or_insert((false, false));
        entry.0 |= p;
        entry.1 |= n;
    }
    pairs
        .into_iter()
        .map(|(k, (p, n))| (k, Truth4::supports(p, n)))
        .collect()
}

pub fn eval_condition(actor_view: &ActorView, expr: &ConditionExpr) -> SpiResult<Truth4> {
    match expr {
        ConditionExpr::ClaimHolds { claim } => {
            let expanded = actor_view.prefixes.expand(claim);
            Ok(actor_view
                .claim_truths
                .get(&expanded)
                .copied()
                .unwrap_or(Truth4::Unknown))
        }
        ConditionExpr::And(items) => {
            let mut acc = Truth4::True;
            for item in items {
                acc = acc.and(eval_condition(actor_view, item)?);
            }
            Ok(acc)
        }
        ConditionExpr::Or(items) => {
            let mut acc = Truth4::False;
            for item in items {
                acc = acc.or(eval_condition(actor_view, item)?);
            }
            Ok(acc)
        }
        ConditionExpr::Not(inner) => Ok(eval_condition(actor_view, inner)?.negate()),
    }
}

pub fn term_str(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(x) => format!("{x:?}"),
    }
}

pub fn local_name(iri: &str) -> &str {
    match iri.rfind([':', '#', '/']) {
        Some(idx) => &iri[idx + 1..],
        None => iri,
    }
}
