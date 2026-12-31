use crate::aux_dag::eval_lookup_table;
use crate::expr::{BinOp, CmpOp, Expr, FuncName, MAX_EXPR_DEPTH};
use rena_world_spi::{LookupTable, SpiError, SpiResult};
use std::collections::{BTreeMap, BTreeSet};

pub fn safe_clamp(x: f64, lo: f64, hi: f64, ctx: &str) -> SpiResult<f64> {
    if !x.is_finite() || !lo.is_finite() || !hi.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "{ctx}: non-finite clamp argument"
        )));
    }
    if lo > hi {
        return Err(SpiError::ParseError(format!(
            "{ctx}: invalid clamp bounds: lower ({lo}) > upper ({hi})"
        )));
    }
    if x < lo {
        Ok(lo)
    } else if x > hi {
        Ok(hi)
    } else {
        Ok(x)
    }
}

pub struct EvalContext<'a, F> {
    pub lookup: &'a F,
    pub aux_values: &'a BTreeMap<String, f64>,
    pub delay_outputs: &'a BTreeMap<String, f64>,
    pub lookup_tables: &'a BTreeMap<String, LookupTable>,
    pub single_entities: &'a BTreeSet<String>,
    pub multi_entities: &'a BTreeMap<String, Vec<String>>,
}

/// Evaluates an expression to `(numeric_value, signed_margin_for_comparisons)`.
pub fn eval_expr_with_margin<F>(expr: &Expr, lookup: &F) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    let empty_f64 = BTreeMap::new();
    let empty_tbl = BTreeMap::new();
    let empty_single = BTreeSet::new();
    let empty_multi = BTreeMap::new();
    let ctx = EvalContext {
        lookup,
        aux_values: &empty_f64,
        delay_outputs: &empty_f64,
        lookup_tables: &empty_tbl,
        single_entities: &empty_single,
        multi_entities: &empty_multi,
    };
    eval_expr_with_context(expr, &ctx)
}

pub fn eval_expr_with_context<F>(
    expr: &Expr,
    ctx: &EvalContext<'_, F>,
) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    let mut overrides = BTreeMap::new();
    eval_ctx_depth(expr, ctx, &mut overrides, 0)
}

fn eval_ctx_depth<F>(
    expr: &Expr,
    ctx: &EvalContext<'_, F>,
    overrides: &mut BTreeMap<String, String>,
    depth: usize,
) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    if depth > MAX_EXPR_DEPTH {
        return Err(SpiError::ParseError(format!(
            "expression evaluation depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
        )));
    }
    match expr {
        Expr::Number { value, .. } => Ok((*value, None)),
        Expr::EntityRef(alias) => Err(SpiError::ParseError(format!(
            "bare entity alias '{alias}' is only allowed directly inside count()"
        ))),
        Expr::Field { target, prop } => eval_field(target, prop, ctx, overrides),
        Expr::Lookup { table, arg } => eval_lookup(table, arg, ctx, overrides, depth),
        Expr::UnaryNeg(inner) => {
            let (v, _) = eval_ctx_depth(inner, ctx, overrides, depth + 1)?;
            Ok((-v, None))
        }
        Expr::Binary { op, left, right } => {
            let (l, _) = eval_ctx_depth(left, ctx, overrides, depth + 1)?;
            let (r, _) = eval_ctx_depth(right, ctx, overrides, depth + 1)?;
            let val = match op {
                BinOp::Add => l + r,
                BinOp::Sub => l - r,
                BinOp::Mul => l * r,
                BinOp::Div => {
                    if r == 0.0 {
                        return Err(SpiError::NonFiniteNumber(
                            "division by zero in ODE expr".into(),
                        ));
                    }
                    l / r
                }
            };
            if !val.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "arithmetic overflow produced non-finite value".into(),
                ));
            }
            Ok((val, None))
        }
        Expr::Compare { op, left, right } => {
            let (l, _) = eval_ctx_depth(left, ctx, overrides, depth + 1)?;
            let (r, _) = eval_ctx_depth(right, ctx, overrides, depth + 1)?;
            let (holds, margin) = match op {
                CmpOp::Lt => (l < r, l - r),
                CmpOp::Le => (l <= r, l - r),
                CmpOp::Gt => (l > r, r - l),
                CmpOp::Ge => (l >= r, r - l),
                CmpOp::Eq => ((l - r).abs() <= 1e-12, -(l - r).abs()),
                CmpOp::Ne => ((l - r).abs() > 1e-12, (l - r).abs()),
            };
            Ok((if holds { 1.0 } else { 0.0 }, Some(margin)))
        }
        Expr::Call { func, args } => eval_call(*func, args, ctx, overrides, depth),
    }
}

fn eval_field<F>(
    target: &str,
    prop: &str,
    ctx: &EvalContext<'_, F>,
    overrides: &BTreeMap<String, String>,
) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    if !overrides.contains_key(target) {
        if target == "aux" {
            if let Some(&v) = ctx.aux_values.get(prop) {
                if !v.is_finite() {
                    return Err(SpiError::NonFiniteNumber(format!(
                        "aux.{prop} is non-finite: {v}"
                    )));
                }
                return Ok((v, None));
            }
        }
        if target == "delay" {
            if let Some(&v) = ctx.delay_outputs.get(prop) {
                if !v.is_finite() {
                    return Err(SpiError::NonFiniteNumber(format!(
                        "delay.{prop} is non-finite: {v}"
                    )));
                }
                return Ok((v, None));
            }
        }
        if ctx.multi_entities.contains_key(target) {
            return Err(SpiError::ParseError(format!(
                "multi-edge alias '{target}' cannot access '.{prop}' directly without sum/avg/count/min/max"
            )));
        }
    }
    let resolved = overrides.get(target).map(String::as_str).unwrap_or(target);
    let v = (ctx.lookup)(resolved, prop)?;
    if !v.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "field {target}.{prop} is non-finite: {v}"
        )));
    }
    Ok((v, None))
}

fn eval_lookup<F>(
    table: &str,
    arg: &Expr,
    ctx: &EvalContext<'_, F>,
    overrides: &mut BTreeMap<String, String>,
    depth: usize,
) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    let tbl = ctx
        .lookup_tables
        .get(table)
        .ok_or_else(|| SpiError::UnknownEntity(format!("lookup table '{table}' not found")))?;
    let (x, _) = eval_ctx_depth(arg, ctx, overrides, depth + 1)?;
    let y = eval_lookup_table(tbl, x)?;
    if !y.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "lookup('{table}') produced non-finite value: {y}"
        )));
    }
    Ok((y, None))
}

fn eval_call<F>(
    func: FuncName,
    args: &[Expr],
    ctx: &EvalContext<'_, F>,
    overrides: &mut BTreeMap<String, String>,
    depth: usize,
) -> SpiResult<(f64, Option<f64>)>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    let out = match func {
        FuncName::IfElse => {
            let [cond, then_e, else_e] = args else {
                return Err(SpiError::ParseError(
                    "wrong argument count for IfElse (expected 3)".into(),
                ));
            };
            let (c, _) = eval_ctx_depth(cond, ctx, overrides, depth + 1)?;
            let chosen = if c > 0.5 { then_e } else { else_e };
            eval_ctx_depth(chosen, ctx, overrides, depth + 1)?.0
        }
        FuncName::Delay1 | FuncName::Delay3 => {
            return Err(SpiError::ParseError(
                "inline delay1/delay3 must be lowered during compile_dynamics".into(),
            ));
        }
        FuncName::Sum | FuncName::Avg | FuncName::Count | FuncName::Min | FuncName::Max
            if args.len() == 1 =>
        {
            eval_single_arg_aggregate(func, &args[0], ctx, overrides, depth)?
        }
        _ => {
            let mut vals = Vec::with_capacity(args.len());
            for a in args {
                vals.push(eval_ctx_depth(a, ctx, overrides, depth + 1)?.0);
            }
            match (func, vals.as_slice()) {
                (FuncName::Min, [a, b]) => a.min(*b),
                (FuncName::Max, [a, b]) => a.max(*b),
                (FuncName::Sum, vs) if !vs.is_empty() => vs.iter().copied().sum(),
                (FuncName::Avg, vs) if !vs.is_empty() => {
                    vs.iter().copied().sum::<f64>() / (vs.len() as f64)
                }
                (FuncName::Abs, [a]) => a.abs(),
                (FuncName::Clamp, [x, lo, hi]) => safe_clamp(*x, *lo, *hi, "clamp")?,
                (FuncName::Step, [x]) => {
                    if *x >= 0.0 {
                        1.0
                    } else {
                        0.0
                    }
                }
                (FuncName::Exp, [x]) => {
                    let v = crate::det_math::det_exp(*x);
                    if !v.is_finite() {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "exp({x}) overflowed to non-finite value"
                        )));
                    }
                    v
                }
                (FuncName::Ln, [x]) => {
                    if *x <= 0.0 {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "ln({x}) domain error: argument must be strictly positive"
                        )));
                    }
                    crate::det_math::det_ln(*x)
                }
                (FuncName::Sqrt, [x]) => {
                    if *x < 0.0 {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "sqrt({x}) domain error: argument must be non-negative"
                        )));
                    }
                    x.sqrt()
                }
                (FuncName::Pow, [base, exp]) => {
                    if *base < 0.0 && exp.fract() != 0.0 {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "pow({base}, {exp}) domain error: negative base with fractional exponent"
                        )));
                    }
                    if *base == 0.0 && *exp < 0.0 {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "pow({base}, {exp}) domain error: zero base with negative exponent"
                        )));
                    }
                    let v = crate::det_math::det_pow(*base, *exp);
                    if !v.is_finite() {
                        return Err(SpiError::NonFiniteNumber(format!(
                            "pow({base}, {exp}) produced non-finite value"
                        )));
                    }
                    v
                }
                _ => {
                    return Err(SpiError::ParseError(format!(
                        "wrong argument count for {func:?}"
                    )));
                }
            }
        }
    };
    if !out.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "call to {func:?} produced non-finite value"
        )));
    }
    Ok((out, None))
}

fn eval_single_arg_aggregate<F>(
    func: FuncName,
    arg: &Expr,
    ctx: &EvalContext<'_, F>,
    overrides: &mut BTreeMap<String, String>,
    depth: usize,
) -> SpiResult<f64>
where
    F: Fn(&str, &str) -> SpiResult<f64>,
{
    let multi_used = collect_multi_aliases_in_expr(arg, ctx.multi_entities, overrides);
    if multi_used.len() > 1 {
        return Err(SpiError::ParseError(format!(
            "{func:?} cannot mix multiple 1-N aliases in one expression: {multi_used:?}"
        )));
    }
    if let Some(alias) = multi_used.into_iter().next() {
        let entities = &ctx.multi_entities[alias];
        if func == FuncName::Count && matches!(arg, Expr::EntityRef(a) if a == alias) {
            return Ok(entities.len() as f64);
        }
        if entities.is_empty() {
            return match func {
                FuncName::Sum | FuncName::Count => Ok(0.0),
                FuncName::Avg | FuncName::Min | FuncName::Max => Err(SpiError::ParseError(
                    format!("{func:?} over empty multi-edge binding '{alias}'"),
                )),
                _ => unreachable!(),
            };
        }
        let mut vals = Vec::with_capacity(entities.len());
        let prev = overrides.remove(alias);
        for ent in entities {
            overrides.insert(alias.to_string(), ent.clone());
            vals.push(eval_ctx_depth(arg, ctx, overrides, depth + 1)?.0);
        }
        overrides.remove(alias);
        if let Some(old) = prev {
            overrides.insert(alias.to_string(), old);
        }
        return Ok(reduce_vals(func, &vals));
    }

    if func == FuncName::Count {
        if let Expr::EntityRef(alias) = arg {
            if ctx.single_entities.contains(alias) || overrides.contains_key(alias) {
                return Ok(1.0);
            }
            return Err(SpiError::UnknownEntity(format!(
                "count(): unbound entity alias '{alias}'"
            )));
        }
        let _ = eval_ctx_depth(arg, ctx, overrides, depth + 1)?;
        return Ok(1.0);
    }

    match func {
        FuncName::Sum | FuncName::Avg => {
            eval_ctx_depth(arg, ctx, overrides, depth + 1).map(|v| v.0)
        }
        FuncName::Min | FuncName::Max => Err(SpiError::ParseError(format!(
            "wrong argument count for {func:?}"
        ))),
        _ => unreachable!(),
    }
}

fn reduce_vals(func: FuncName, vals: &[f64]) -> f64 {
    match func {
        FuncName::Sum => vals.iter().copied().sum(),
        FuncName::Avg => vals.iter().copied().sum::<f64>() / (vals.len() as f64),
        FuncName::Count => vals.len() as f64,
        FuncName::Min => vals.iter().copied().fold(f64::INFINITY, f64::min),
        FuncName::Max => vals.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => unreachable!(),
    }
}

fn collect_multi_aliases_in_expr<'a>(
    expr: &'a Expr,
    multi_entities: &BTreeMap<String, Vec<String>>,
    overrides: &BTreeMap<String, String>,
) -> BTreeSet<&'a str> {
    let mut found = BTreeSet::new();
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            Expr::Field { target, .. } | Expr::EntityRef(target) => {
                if !overrides.contains_key(target) && multi_entities.contains_key(target.as_str()) {
                    found.insert(target.as_str());
                }
            }
            Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => stack.push(arg),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            Expr::Call { args, .. } => stack.extend(args.iter()),
            Expr::Number { .. } => {}
        }
    }
    found
}
