use crate::view::local_name;
use rena_world_spi::{
    ActionArgValue, ActorView, DimensionVector, SpiError, SpiResult, Truth4, COG_ABOUT,
};
use std::collections::BTreeMap;

/// Evaluates declarative action schema precondition strings against an isolated `ActorView`.
pub fn check_precondition(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param_units: &BTreeMap<String, Option<String>>,
    raw: &str,
) -> SpiResult<bool> {
    let trimmed = raw.trim();
    if let Some((lhs_raw, rhs_raw)) = split_top_cmp(trimmed) {
        let (op, lhs_s, rhs_s) = (lhs_raw.1, lhs_raw.0.trim(), rhs_raw.trim());
        // Epistemic guard functions:
        if lhs_s.starts_with("actor_knows_location_or_weakness(")
            || lhs_s.starts_with("actor_knows_about(")
        {
            let fn_name = if lhs_s.starts_with("actor_knows_about(") {
                "actor_knows_about"
            } else {
                "actor_knows_location_or_weakness"
            };
            let call_args = parse_call_args(lhs_s, fn_name)?;
            if call_args.len() != 2 {
                return Err(SpiError::ParseError(format!(
                    "expected 2 args in '{trimmed}'"
                )));
            }
            let _actor_iri = resolve_symbol_arg(view, args, &call_args[0])?;
            let target_iri = try_eval_symbol_expr(view, args, &call_args[1])
                .unwrap_or_else(|| resolve_symbol_or_iri(view, args, &call_args[1]));
            let truth = check_actor_knows_about(view, &target_iri);
            let want = resolve_truth_rhs(args, rhs_s)?;
            return eval_truth_cmp(op, truth, want);
        }
        if lhs_s.starts_with("sender_has_cognition(") || lhs_s.starts_with("actor_holds_claim(") {
            let fn_name = if lhs_s.starts_with("actor_holds_claim(") {
                "actor_holds_claim"
            } else {
                "sender_has_cognition"
            };
            let call_args = parse_call_args(lhs_s, fn_name)?;
            if call_args.len() != 2 {
                return Err(SpiError::ParseError(format!(
                    "expected 2 args in '{trimmed}'"
                )));
            }
            let sender_iri = resolve_symbol_arg(view, args, &call_args[0])?;
            let claim_iri = try_eval_symbol_expr(view, args, &call_args[1])
                .unwrap_or_else(|| resolve_symbol_or_iri(view, args, &call_args[1]));
            let truth = if view.actor == sender_iri {
                view.claim_truths
                    .get(&claim_iri)
                    .copied()
                    .unwrap_or(Truth4::Unknown)
            } else {
                // Only inspect assertions already projected for the active actor view.
                let mut pos = false;
                let mut neg = false;
                for a in &view.assertions {
                    if a.holder == sender_iri && a.claim == claim_iri {
                        let (p, n) = a.truth.pair();
                        pos |= p;
                        neg |= n;
                    }
                }
                Truth4::supports(pos, neg)
            };
            let want = resolve_truth_rhs(args, rhs_s)?;
            return eval_truth_cmp(op, truth, want);
        }

        // Symbolic equality / inequality (`route.status == gd:Open`, `door.fromLocation == actor.atLocation`)
        if matches!(op, "==" | "!=") && !rhs_s.contains(['+', '-', '*', '/']) {
            let lhs_opt = try_eval_symbol_expr(view, args, lhs_s);
            let rhs_opt = try_eval_symbol_expr(view, args, rhs_s).or_else(|| {
                if !rhs_s.contains('.') && is_symbolic_token(rhs_s) {
                    Some(resolve_symbol_or_iri(view, args, rhs_s))
                } else {
                    None
                }
            });
            let both_numeric = lhs_opt.as_deref().is_some_and(|l| l.parse::<f64>().is_ok())
                && (rhs_opt.as_deref().is_some_and(|r| r.parse::<f64>().is_ok())
                    || rhs_s
                        .split('[')
                        .next()
                        .is_some_and(|s| s.trim().parse::<f64>().is_ok()));
            if !both_numeric {
                if let (Some(lv), Some(rv)) = (lhs_opt, rhs_opt) {
                    return Ok(if op == "==" { lv == rv } else { lv != rv });
                }
                if lhs_s.contains('.') && (rhs_s.contains('.') || is_symbolic_token(rhs_s)) {
                    return Ok(op == "!=");
                }
            }
        }

        // Numeric arithmetic comparison (`strike_force * 2.5 >= depot.garrison * (1 + depot.alertness / 100.0)`)
        let lval = eval_numeric_expr(view, args, param_units, lhs_s)?;
        let rval = eval_numeric_expr(view, args, param_units, rhs_s)?;
        return Ok(match op {
            "==" => (lval - rval).abs() <= 1e-9,
            "!=" => (lval - rval).abs() > 1e-9,
            ">=" => lval >= rval - 1e-12,
            "<=" => lval <= rval + 1e-12,
            ">" => lval > rval,
            "<" => lval < rval,
            _ => unreachable!(),
        });
    }
    Err(SpiError::ParseError(format!(
        "unsupported precondition format '{trimmed}'"
    )))
}

fn check_actor_knows_about(view: &ActorView, target_iri: &str) -> Truth4 {
    let about_expanded = view.prefixes.expand(COG_ABOUT);
    let mut pos = false;
    let mut neg = false;
    let mut matched = false;
    for (s, p, o) in &view.visible_facts {
        if (p == &about_expanded || local_name(p) == "about") && o.as_str() == target_iri {
            if let Some(t) = view.claim_truths.get(s) {
                let (tp, tn) = t.pair();
                pos |= tp;
                neg |= tn;
                matched = true;
            }
        }
    }
    if matched {
        Truth4::supports(pos, neg)
    } else {
        Truth4::Unknown
    }
}

pub fn lookup_fact_value(view: &ActorView, entity_iri: &str, prop_name: &str) -> Option<String> {
    let expanded = view.prefixes.expand(prop_name);
    let want_local = local_name(prop_name);
    for (s, p, o) in &view.visible_facts {
        if s == entity_iri && (p == &expanded || local_name(p) == want_local) {
            return Some(o.as_str().to_string());
        }
    }
    None
}

fn resolve_symbol_arg(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param: &str,
) -> SpiResult<String> {
    let val = args
        .get(param)
        .ok_or_else(|| SpiError::PreconditionFailed(format!("missing argument '{param}'")))?;
    let sym = val.as_symbol().ok_or_else(|| {
        SpiError::PreconditionFailed(format!("argument '{param}' must be symbol/IRI"))
    })?;
    Ok(view.prefixes.expand(sym))
}

fn resolve_symbol_or_iri(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    tok: &str,
) -> String {
    if let Some(val) = args.get(tok) {
        if let Some(sym) = val.as_symbol() {
            return view.prefixes.expand(sym);
        }
    }
    view.prefixes.expand(tok)
}

fn try_eval_symbol_expr(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    expr: &str,
) -> Option<String> {
    if let Some((target_param, prop)) = expr.split_once('.') {
        let ent = resolve_symbol_arg(view, args, target_param.trim()).ok()?;
        let val = lookup_fact_value(view, &ent, prop.trim())?;
        return Some(view.prefixes.expand(&val));
    }
    if args.contains_key(expr) {
        return resolve_symbol_arg(view, args, expr).ok();
    }
    None
}

fn is_symbolic_token(s: &str) -> bool {
    !s.is_empty() && !s.as_bytes()[0].is_ascii_digit()
}

fn parse_call_args(call: &str, fn_name: &str) -> SpiResult<Vec<String>> {
    let inner = call
        .strip_prefix(fn_name)
        .and_then(|r| r.strip_prefix('('))
        .and_then(|r| r.strip_suffix(')'))
        .ok_or_else(|| SpiError::ParseError(format!("malformed call '{call}'")))?;
    Ok(inner
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

fn resolve_truth_rhs(args: &BTreeMap<String, ActionArgValue>, rhs_s: &str) -> SpiResult<Truth4> {
    if let Some(v) = args.get(rhs_s) {
        return v.as_truth();
    }
    Truth4::from_code(rhs_s)
}

fn eval_truth_cmp(op: &str, truth: Truth4, want: Truth4) -> SpiResult<bool> {
    match op {
        "==" => Ok(truth == want),
        "!=" => Ok(truth != want),
        _ => Err(SpiError::ParseError(format!(
            "invalid op '{op}' for Truth4 guard"
        ))),
    }
}

pub(crate) fn split_top_cmp(s: &str) -> Option<((&str, &str), &str)> {
    for op in ["==", "!=", ">=", "<=", ">", "<"] {
        if let Some(idx) = s.find(op) {
            return Some(((&s[..idx], op), &s[idx + op.len()..]));
        }
    }
    None
}

fn eval_numeric_expr(
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param_units: &BTreeMap<String, Option<String>>,
    src: &str,
) -> SpiResult<f64> {
    let tokens = tokenize_num(src)?;
    let mut pos = 0usize;
    let val = parse_add(&tokens, &mut pos, view, args, param_units)?;
    if pos < tokens.len() {
        return Err(SpiError::ParseError(format!(
            "unexpected trailing token in '{src}'"
        )));
    }
    Ok(val)
}

#[derive(Debug, Clone)]
enum NTok {
    Num(f64),
    Field(String, String),
    Ident(String),
    LParen,
    RParen,
    Plus,
    Minus,
    Star,
    Slash,
}

fn tokenize_num(src: &str) -> SpiResult<Vec<NTok>> {
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut out = Vec::new();
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b'(' => {
                out.push(NTok::LParen);
                i += 1;
            }
            b')' => {
                out.push(NTok::RParen);
                i += 1;
            }
            b'+' => {
                out.push(NTok::Plus);
                i += 1;
            }
            b'-' => {
                out.push(NTok::Minus);
                i += 1;
            }
            b'*' => {
                out.push(NTok::Star);
                i += 1;
            }
            b'/' => {
                out.push(NTok::Slash);
                i += 1;
            }
            b'0'..=b'9' => {
                let st = i;
                while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                    i += 1;
                }
                let val: f64 = src[st..i]
                    .parse()
                    .map_err(|_| SpiError::ParseError(format!("bad number '{}'", &src[st..i])))?;
                if i < bytes.len() && bytes[i] == b'[' {
                    while i < bytes.len() && bytes[i] != b']' {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err(SpiError::ParseError("unclosed unit bracket".into()));
                    }
                    i += 1;
                }
                out.push(NTok::Num(val));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let st = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                let head = &src[st..i];
                if i < bytes.len() && bytes[i] == b'.' {
                    i += 1;
                    let p_st = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    out.push(NTok::Field(head.into(), src[p_st..i].into()));
                } else {
                    out.push(NTok::Ident(head.into()));
                }
            }
            ch => {
                return Err(SpiError::ParseError(format!(
                    "unexpected char '{}' in numeric expr '{src}'",
                    ch as char
                )));
            }
        }
    }
    Ok(out)
}

fn parse_add(
    t: &[NTok],
    p: &mut usize,
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param_units: &BTreeMap<String, Option<String>>,
) -> SpiResult<f64> {
    let mut lhs = parse_mul(t, p, view, args, param_units)?;
    while let Some(tok) = t.get(*p) {
        match tok {
            NTok::Plus => {
                *p += 1;
                lhs += parse_mul(t, p, view, args, param_units)?;
            }
            NTok::Minus => {
                *p += 1;
                lhs -= parse_mul(t, p, view, args, param_units)?;
            }
            _ => break,
        }
    }
    Ok(lhs)
}

fn parse_mul(
    t: &[NTok],
    p: &mut usize,
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param_units: &BTreeMap<String, Option<String>>,
) -> SpiResult<f64> {
    let mut lhs = parse_atom(t, p, view, args, param_units)?;
    while let Some(tok) = t.get(*p) {
        match tok {
            NTok::Star => {
                *p += 1;
                lhs *= parse_atom(t, p, view, args, param_units)?;
            }
            NTok::Slash => {
                *p += 1;
                let rhs = parse_atom(t, p, view, args, param_units)?;
                if rhs == 0.0 {
                    return Err(SpiError::NonFiniteNumber(
                        "division by zero in guard".into(),
                    ));
                }
                lhs /= rhs;
            }
            _ => break,
        }
    }
    Ok(lhs)
}

fn parse_atom(
    t: &[NTok],
    p: &mut usize,
    view: &ActorView,
    args: &BTreeMap<String, ActionArgValue>,
    param_units: &BTreeMap<String, Option<String>>,
) -> SpiResult<f64> {
    let Some(tok) = t.get(*p).cloned() else {
        return Err(SpiError::ParseError(
            "unexpected EOF in numeric expr".into(),
        ));
    };
    *p += 1;
    match tok {
        NTok::Num(v) => Ok(v),
        NTok::Minus => Ok(-parse_atom(t, p, view, args, param_units)?),
        NTok::LParen => {
            let v = parse_add(t, p, view, args, param_units)?;
            if !matches!(t.get(*p), Some(NTok::RParen)) {
                return Err(SpiError::ParseError("missing ')' in numeric expr".into()));
            }
            *p += 1;
            Ok(v)
        }
        NTok::Ident(name) => {
            let arg = args.get(&name).ok_or_else(|| {
                SpiError::PreconditionFailed(format!("missing numeric arg '{name}'"))
            })?;
            if let ActionArgValue::Quantity { unit, .. } = arg {
                if let Some(Some(expected_u)) = param_units.get(&name) {
                    let actual_d = DimensionVector::parse(unit)?;
                    let expected_d = DimensionVector::parse(expected_u)?;
                    if actual_d != expected_d {
                        return Err(SpiError::UnitMismatch {
                            expected: expected_d.to_string(),
                            actual: actual_d.to_string(),
                            context: format!("action parameter '{name}'"),
                        });
                    }
                }
            }
            let v = arg.as_f64().ok_or_else(|| {
                SpiError::PreconditionFailed(format!("arg '{name}' is not numeric"))
            })?;
            if !v.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "arg '{name}' non-finite"
                )));
            }
            Ok(v)
        }
        NTok::Field(target_param, prop) => {
            let ent = resolve_symbol_arg(view, args, &target_param)?;
            let raw = lookup_fact_value(view, &ent, &prop).ok_or_else(|| {
                SpiError::UnknownProperty(format!("missing numeric field {ent}.{prop}"))
            })?;
            raw.parse::<f64>().map_err(|_| {
                SpiError::ParseError(format!("field {ent}.{prop} = '{raw}' is not numeric"))
            })
        }
        other => Err(SpiError::ParseError(format!(
            "unexpected token {other:?} in numeric expr"
        ))),
    }
}
