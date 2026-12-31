use crate::expr::{BinOp, Expr, FuncName, MAX_EXPR_DEPTH};
use rena_world_spi::{DimensionRegistry, DimensionVector, LookupTable, SpiError, SpiResult};
use std::collections::BTreeMap;

fn check_depth(depth: usize) -> SpiResult<()> {
    if depth > MAX_EXPR_DEPTH {
        return Err(SpiError::ParseError(format!(
            "expression nesting depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
        )));
    }
    Ok(())
}

/// Infers and statically validates open dimensions across expressions using constraint propagation.
pub fn infer_and_check_dimensions(
    registry: &DimensionRegistry,
    known_props: &mut BTreeMap<String, DimensionVector>,
    equations: &[(&Expr, Option<DimensionVector>, &str)],
) -> SpiResult<()> {
    infer_and_check_dimensions_with_context(
        registry,
        known_props,
        equations,
        &BTreeMap::new(),
        &BTreeMap::new(),
    )
}

pub fn infer_and_check_dimensions_with_context(
    registry: &DimensionRegistry,
    known_props: &mut BTreeMap<String, DimensionVector>,
    equations: &[(&Expr, Option<DimensionVector>, &str)],
    lookup_tables: &BTreeMap<String, LookupTable>,
    known_aux: &BTreeMap<String, DimensionVector>,
) -> SpiResult<()> {
    let ctx = DimCtx {
        lookup_tables,
        known_aux,
    };
    for (expr, _, _) in equations {
        validate_explicit_units(registry, expr, 0)?;
    }
    for _pass in 0..8 {
        let mut progress = false;
        for (expr, expected, label) in equations {
            if let Some(dim) = expected {
                registry.validate_dimension(dim)?;
            }
            if propagate_expr(expr, expected.as_ref(), known_props, &ctx, label, 0)? {
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    for (expr, expected, label) in equations {
        if let Some(actual) = eval_expr_dim(expr, known_props, &ctx, label, 0)? {
            if let Some(exp) = expected {
                if &actual != exp {
                    return Err(SpiError::UnitMismatch {
                        expected: exp.to_string(),
                        actual: actual.to_string(),
                        context: (*label).to_string(),
                    });
                }
            }
        }
    }
    Ok(())
}

struct DimCtx<'a> {
    lookup_tables: &'a BTreeMap<String, LookupTable>,
    known_aux: &'a BTreeMap<String, DimensionVector>,
}

fn validate_explicit_units(reg: &DimensionRegistry, expr: &Expr, depth: usize) -> SpiResult<()> {
    check_depth(depth)?;
    match expr {
        Expr::Number { unit: Some(u), .. } => reg.validate_dimension(u),
        Expr::Number { unit: None, .. } | Expr::Field { .. } | Expr::EntityRef(_) => Ok(()),
        Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => {
            validate_explicit_units(reg, arg, depth + 1)
        }
        Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
            validate_explicit_units(reg, left, depth + 1)?;
            validate_explicit_units(reg, right, depth + 1)
        }
        Expr::Call { args, .. } => {
            for a in args {
                validate_explicit_units(reg, a, depth + 1)?;
            }
            Ok(())
        }
    }
}

fn propagate_expr(
    expr: &Expr,
    expected: Option<&DimensionVector>,
    known: &mut BTreeMap<String, DimensionVector>,
    ctx: &DimCtx<'_>,
    label: &str,
    depth: usize,
) -> SpiResult<bool> {
    check_depth(depth)?;
    let mut changed = false;
    match expr {
        Expr::EntityRef(alias) => {
            return Err(SpiError::ParseError(format!(
                "bare entity alias '{alias}' only allowed directly inside count()"
            )));
        }
        Expr::Field { target, prop } => {
            if let Some(exp) = expected {
                if target == "aux" {
                    if let Some(known_d) = ctx.known_aux.get(prop) {
                        ensure_eq(exp, known_d, &format!("{label} aux.{prop}"))?;
                        return Ok(false);
                    }
                }
                if target != "delay" && target != "aux" {
                    if let Some(existing) = known.get(prop) {
                        ensure_eq(exp, existing, &format!("{label} field '.{prop}'"))?;
                    } else {
                        known.insert(prop.clone(), exp.clone());
                        changed = true;
                    }
                }
            }
        }
        Expr::Number { unit: Some(u), .. } => {
            if let Some(exp) = expected {
                ensure_eq(exp, u, label)?;
            }
        }
        Expr::Number { unit: None, .. } => {}
        Expr::Lookup { table, arg } => {
            let input_exp = ctx
                .lookup_tables
                .get(table)
                .and_then(|t| t.input_unit.as_deref())
                .map(DimensionVector::parse)
                .transpose()?;
            changed |= propagate_expr(arg, input_exp.as_ref(), known, ctx, label, depth + 1)?;
        }
        Expr::UnaryNeg(inner) => {
            changed |= propagate_expr(inner, expected, known, ctx, label, depth + 1)?
        }
        Expr::Call {
            func: FuncName::Min | FuncName::Max | FuncName::Sum | FuncName::Avg,
            args,
        } => {
            let mut joined = expected.cloned();
            if joined.is_none() {
                for a in args {
                    if let Some(d) = eval_expr_dim(a, known, ctx, label, depth + 1)? {
                        joined = Some(d);
                        break;
                    }
                }
            }
            for a in args {
                changed |= propagate_expr(a, joined.as_ref(), known, ctx, label, depth + 1)?;
            }
        }
        Expr::Call {
            func: FuncName::Count,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError("count() requires 1 argument".into()));
            }
            if !matches!(&args[0], Expr::EntityRef(_)) {
                changed |= propagate_expr(&args[0], None, known, ctx, label, depth + 1)?;
            }
        }
        Expr::Call {
            func: FuncName::Delay1 | FuncName::Delay3,
            args,
        } => {
            if args.len() != 2 && args.len() != 3 {
                return Err(SpiError::ParseError(
                    "delay1/delay3 requires 2 or 3 arguments".into(),
                ));
            }
            let d0 = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            let d2 = args
                .get(2)
                .map(|a| eval_expr_dim(a, known, ctx, label, depth + 1))
                .transpose()?
                .flatten();
            let common = expected.cloned().or(d0).or(d2);
            changed |= propagate_expr(&args[0], common.as_ref(), known, ctx, label, depth + 1)?;
            changed |= propagate_expr(&args[1], None, known, ctx, label, depth + 1)?;
            if let Some(init_e) = args.get(2) {
                changed |= propagate_expr(init_e, common.as_ref(), known, ctx, label, depth + 1)?;
            }
        }
        Expr::Call {
            func: FuncName::IfElse,
            args,
        } => {
            if args.len() != 3 {
                return Err(SpiError::ParseError(
                    "if_else() requires 3 arguments".into(),
                ));
            }
            changed |= propagate_expr(&args[0], None, known, ctx, label, depth + 1)?;
            let td = eval_expr_dim(&args[1], known, ctx, label, depth + 1)?;
            let ed = eval_expr_dim(&args[2], known, ctx, label, depth + 1)?;
            let common = expected.cloned().or(td).or(ed);
            changed |= propagate_expr(&args[1], common.as_ref(), known, ctx, label, depth + 1)?;
            changed |= propagate_expr(&args[2], common.as_ref(), known, ctx, label, depth + 1)?;
        }
        Expr::Call {
            func: FuncName::Step,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError("step() requires 1 argument".into()));
            }
            changed |= propagate_expr(&args[0], None, known, ctx, label, depth + 1)?;
        }
        Expr::Call {
            func: FuncName::Exp | FuncName::Ln,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError(
                    "exp/ln requires exactly 1 argument".into(),
                ));
            }
            let unit_one = DimensionVector::dimensionless();
            if let Some(exp) = expected {
                ensure_eq(exp, &unit_one, label)?;
            }
            changed |= propagate_expr(&args[0], Some(&unit_one), known, ctx, label, depth + 1)?;
        }
        Expr::Call {
            func: FuncName::Sqrt,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError(
                    "sqrt requires exactly 1 argument".into(),
                ));
            }
            if let Some(exp) = expected {
                let sq = exp.pow(2)?;
                changed |= propagate_expr(&args[0], Some(&sq), known, ctx, label, depth + 1)?;
            } else {
                changed |= propagate_expr(&args[0], None, known, ctx, label, depth + 1)?;
            }
        }
        Expr::Call {
            func: FuncName::Pow,
            args,
        } => {
            if args.len() != 2 {
                return Err(SpiError::ParseError(
                    "pow requires exactly 2 arguments (base, exponent)".into(),
                ));
            }
            let unit_one = DimensionVector::dimensionless();
            changed |= propagate_expr(&args[1], Some(&unit_one), known, ctx, label, depth + 1)?;
            if matches!(
                &args[1],
                Expr::Number { value, unit: None }
                    if (*value - 1.0).abs() <= 1e-12
            ) {
                changed |= propagate_expr(&args[0], expected, known, ctx, label, depth + 1)?;
            } else {
                changed |= propagate_expr(&args[0], None, known, ctx, label, depth + 1)?;
            }
        }
        Expr::Call {
            func: FuncName::Abs | FuncName::Clamp,
            args,
        } => {
            if let Some(first) = args.first() {
                changed |= propagate_expr(first, expected, known, ctx, label, depth + 1)?;
            }
        }
        Expr::Compare { left, right, .. } => {
            let common = eval_expr_dim(left, known, ctx, label, depth + 1)?.or(eval_expr_dim(
                right,
                known,
                ctx,
                label,
                depth + 1,
            )?);
            if common.is_some() {
                changed |= propagate_expr(left, common.as_ref(), known, ctx, label, depth + 1)?;
                changed |= propagate_expr(right, common.as_ref(), known, ctx, label, depth + 1)?;
            }
        }
        Expr::Binary {
            op: BinOp::Add | BinOp::Sub,
            left,
            right,
        } => {
            let ld = eval_expr_dim(left, known, ctx, label, depth + 1)?;
            let rd = eval_expr_dim(right, known, ctx, label, depth + 1)?;
            let common = expected.cloned().or(ld).or(rd);
            changed |= propagate_expr(left, common.as_ref(), known, ctx, label, depth + 1)?;
            changed |= propagate_expr(right, common.as_ref(), known, ctx, label, depth + 1)?;
        }
        Expr::Binary {
            op: BinOp::Mul | BinOp::Div,
            left,
            right,
        } => {
            let is_mul = matches!(expr, Expr::Binary { op: BinOp::Mul, .. });
            let ld = eval_expr_dim(left, known, ctx, label, depth + 1)?;
            let rd = eval_expr_dim(right, known, ctx, label, depth + 1)?;
            if let Some(exp) = expected {
                match (&ld, &rd) {
                    (Some(l), None) => {
                        let target_r = if is_mul { exp.div(l)? } else { l.div(exp)? };
                        changed |=
                            propagate_expr(right, Some(&target_r), known, ctx, label, depth + 1)?;
                    }
                    (None, Some(r)) => {
                        let target_l = if is_mul { exp.div(r)? } else { exp.mul(r)? };
                        changed |=
                            propagate_expr(left, Some(&target_l), known, ctx, label, depth + 1)?;
                    }
                    _ => {}
                }
            } else {
                changed |= propagate_expr(left, None, known, ctx, label, depth + 1)?;
                changed |= propagate_expr(right, None, known, ctx, label, depth + 1)?;
            }
        }
    }
    Ok(changed)
}

fn eval_expr_dim(
    expr: &Expr,
    known: &BTreeMap<String, DimensionVector>,
    ctx: &DimCtx<'_>,
    label: &str,
    depth: usize,
) -> SpiResult<Option<DimensionVector>> {
    check_depth(depth)?;
    match expr {
        Expr::Number { unit: Some(u), .. } => Ok(Some(u.clone())),
        Expr::Number { unit: None, .. } => Ok(Some(DimensionVector::dimensionless())),
        Expr::EntityRef(_) => Err(SpiError::ParseError(
            "bare entity alias only allowed inside count()".into(),
        )),
        Expr::Field { target, prop } => {
            if target == "aux" {
                Ok(ctx.known_aux.get(prop).cloned())
            } else if target == "delay" {
                Ok(None)
            } else {
                Ok(known.get(prop).cloned())
            }
        }
        Expr::Lookup { table, arg } => {
            let _ = eval_expr_dim(arg, known, ctx, label, depth + 1)?;
            ctx.lookup_tables
                .get(table)
                .and_then(|t| t.output_unit.as_deref())
                .map(DimensionVector::parse)
                .transpose()
        }
        Expr::UnaryNeg(inner) => eval_expr_dim(inner, known, ctx, label, depth + 1),
        Expr::Binary { op, left, right } => {
            let ld = eval_expr_dim(left, known, ctx, label, depth + 1)?;
            let rd = eval_expr_dim(right, known, ctx, label, depth + 1)?;
            match (op, ld, rd) {
                (BinOp::Add | BinOp::Sub, Some(l), Some(r)) => {
                    ensure_eq(&l, &r, label)?;
                    Ok(Some(l))
                }
                (BinOp::Add | BinOp::Sub, Some(x), None)
                | (BinOp::Add | BinOp::Sub, None, Some(x)) => Ok(Some(x)),
                (BinOp::Mul, Some(l), Some(r)) => Ok(Some(l.mul(&r)?)),
                (BinOp::Div, Some(l), Some(r)) => Ok(Some(l.div(&r)?)),
                _ => Ok(None),
            }
        }
        Expr::Compare { left, right, .. } => {
            if let (Some(l), Some(r)) = (
                eval_expr_dim(left, known, ctx, label, depth + 1)?,
                eval_expr_dim(right, known, ctx, label, depth + 1)?,
            ) {
                ensure_eq(&l, &r, label)?;
            }
            Ok(Some(DimensionVector::dimensionless()))
        }
        Expr::Call {
            func: FuncName::Min | FuncName::Max | FuncName::Sum | FuncName::Avg,
            args,
        } => {
            let mut agreed: Option<DimensionVector> = None;
            for a in args {
                if let Some(d) = eval_expr_dim(a, known, ctx, label, depth + 1)? {
                    if let Some(prev) = &agreed {
                        ensure_eq(prev, &d, label)?;
                    } else {
                        agreed = Some(d);
                    }
                }
            }
            Ok(agreed)
        }
        Expr::Call {
            func: FuncName::Count,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError("count() requires 1 argument".into()));
            }
            if !matches!(&args[0], Expr::EntityRef(_)) {
                let _ = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            }
            Ok(Some(DimensionVector::dimensionless()))
        }
        Expr::Call {
            func: FuncName::Delay1 | FuncName::Delay3,
            args,
        } => {
            if args.len() != 2 && args.len() != 3 {
                return Err(SpiError::ParseError(
                    "delay1/delay3 requires 2 or 3 arguments".into(),
                ));
            }
            let d0 = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            let _ = eval_expr_dim(&args[1], known, ctx, label, depth + 1)?;
            let d2 = args
                .get(2)
                .map(|a| eval_expr_dim(a, known, ctx, label, depth + 1))
                .transpose()?
                .flatten();
            if let (Some(l), Some(r)) = (&d0, &d2) {
                ensure_eq(l, r, label)?;
            }
            Ok(d0.or(d2))
        }
        Expr::Call {
            func: FuncName::IfElse,
            args,
        } => {
            if args.len() != 3 {
                return Err(SpiError::ParseError(
                    "if_else() requires 3 arguments".into(),
                ));
            }
            let _ = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            let td = eval_expr_dim(&args[1], known, ctx, label, depth + 1)?;
            let ed = eval_expr_dim(&args[2], known, ctx, label, depth + 1)?;
            match (td, ed) {
                (Some(t), Some(e)) => {
                    ensure_eq(&t, &e, label)?;
                    Ok(Some(t))
                }
                (x, None) | (None, x) => Ok(x),
            }
        }
        Expr::Call {
            func: FuncName::Step,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError("step() requires 1 argument".into()));
            }
            let _ = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            Ok(Some(DimensionVector::dimensionless()))
        }
        Expr::Call {
            func: FuncName::Exp | FuncName::Ln,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError(
                    "exp/ln requires exactly 1 argument".into(),
                ));
            }
            let unit_one = DimensionVector::dimensionless();
            if let Some(d) = eval_expr_dim(&args[0], known, ctx, label, depth + 1)? {
                ensure_eq(&unit_one, &d, label)?;
            }
            Ok(Some(unit_one))
        }
        Expr::Call {
            func: FuncName::Sqrt,
            args,
        } => {
            if args.len() != 1 {
                return Err(SpiError::ParseError(
                    "sqrt requires exactly 1 argument".into(),
                ));
            }
            eval_expr_dim(&args[0], known, ctx, label, depth + 1)?
                .map(|d| d.sqrt())
                .transpose()
        }
        Expr::Call {
            func: FuncName::Pow,
            args,
        } => {
            if args.len() != 2 {
                return Err(SpiError::ParseError(
                    "pow requires exactly 2 arguments (base, exponent)".into(),
                ));
            }
            let unit_one = DimensionVector::dimensionless();
            if let Some(ed) = eval_expr_dim(&args[1], known, ctx, label, depth + 1)? {
                ensure_eq(&unit_one, &ed, &format!("{label} pow exponent"))?;
            }
            let base_dim = eval_expr_dim(&args[0], known, ctx, label, depth + 1)?;
            let int_exp = match &args[1] {
                Expr::Number { value, unit: None }
                    if value.is_finite()
                        && (value - value.round()).abs() <= 1e-12
                        && value.round().abs() <= i16::MAX as f64 =>
                {
                    Some(value.round() as i16)
                }
                _ => None,
            };
            match (base_dim, int_exp) {
                (Some(bd), Some(n)) => Ok(Some(bd.pow(n)?)),
                (Some(bd), None) => {
                    if !bd.is_dimensionless() {
                        return Err(SpiError::InvalidDimension(format!(
                            "{label}: pow with non-integer or non-constant exponent requires dimensionless base, got {bd}"
                        )));
                    }
                    Ok(Some(unit_one))
                }
                (None, _) => Ok(None),
            }
        }
        Expr::Call { args, .. } => args
            .first()
            .map(|a| eval_expr_dim(a, known, ctx, label, depth + 1))
            .transpose()
            .map(|o| o.flatten()),
    }
}

fn ensure_eq(expected: &DimensionVector, actual: &DimensionVector, label: &str) -> SpiResult<()> {
    if expected != actual {
        return Err(SpiError::UnitMismatch {
            expected: expected.to_string(),
            actual: actual.to_string(),
            context: label.to_string(),
        });
    }
    Ok(())
}
