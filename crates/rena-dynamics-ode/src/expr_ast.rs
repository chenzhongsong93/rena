use crate::expr::{BinOp, CmpOp, Expr};
use rena_world_spi::{SpiError, SpiResult};
use std::collections::{BTreeMap, BTreeSet};

pub fn check_ast_depth_iter(expr: &Expr, limit: usize) -> SpiResult<()> {
    let mut stack = vec![(expr, 0usize)];
    while let Some((node, d)) = stack.pop() {
        if d > limit {
            return Err(SpiError::ParseError(format!(
                "expression nesting depth exceeds MAX_EXPR_DEPTH ({limit})"
            )));
        }
        match node {
            Expr::Number { .. } | Expr::Field { .. } | Expr::EntityRef(_) => {}
            Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => stack.push((arg, d + 1)),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push((right, d + 1));
                stack.push((left, d + 1));
            }
            Expr::Call { args, .. } => {
                for a in args {
                    stack.push((a, d + 1));
                }
            }
        }
    }
    Ok(())
}

pub fn format_expr(expr: &Expr) -> String {
    match expr {
        Expr::Number { value, unit } => {
            let num = if value.fract() == 0.0 {
                format!("{value:.1}")
            } else {
                format!("{value}")
            };
            match unit {
                Some(u) => format!("{num}[{u}]"),
                None => num,
            }
        }
        Expr::Field { target, prop } => format!("{target}.{prop}"),
        Expr::EntityRef(alias) => alias.clone(),
        Expr::Lookup { table, arg } => format!("lookup(\"{table}\", {})", format_expr(arg)),
        Expr::UnaryNeg(inner) => format!("(-{})", format_expr(inner)),
        Expr::Binary { op, left, right } => {
            let sym = match op {
                BinOp::Add => "+",
                BinOp::Sub => "-",
                BinOp::Mul => "*",
                BinOp::Div => "/",
            };
            format!("({} {sym} {})", format_expr(left), format_expr(right))
        }
        Expr::Compare { op, left, right } => {
            let sym = match op {
                CmpOp::Lt => "<",
                CmpOp::Le => "<=",
                CmpOp::Gt => ">",
                CmpOp::Ge => ">=",
                CmpOp::Eq => "==",
                CmpOp::Ne => "!=",
            };
            format!("({} {sym} {})", format_expr(left), format_expr(right))
        }
        Expr::Call { func, args } => {
            let parts: Vec<String> = args.iter().map(format_expr).collect();
            format!("{}({})", func.as_str(), parts.join(", "))
        }
    }
}

pub fn collect_aux_deps(expr: &Expr, out: &mut BTreeSet<String>) {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            Expr::Field { target, prop } if target == "aux" => {
                out.insert(prop.clone());
            }
            Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => stack.push(arg),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            Expr::Call { args, .. } => stack.extend(args.iter()),
            Expr::Number { .. } | Expr::Field { .. } | Expr::EntityRef(_) => {}
        }
    }
}

pub fn collect_lookup_tables(expr: &Expr, out: &mut BTreeSet<String>) {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            Expr::Lookup { table, arg } => {
                out.insert(table.clone());
                stack.push(arg);
            }
            Expr::UnaryNeg(inner) => stack.push(inner),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push(left);
                stack.push(right);
            }
            Expr::Call { args, .. } => stack.extend(args.iter()),
            Expr::Number { .. } | Expr::Field { .. } | Expr::EntityRef(_) => {}
        }
    }
}

/// Returns `(bare_targets, aggregate_targets)` appearing in an AST.
pub fn collect_target_usage(expr: &Expr) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut bare = BTreeSet::new();
    let mut agg = BTreeSet::new();
    let mut stack = vec![(expr, false)];
    while let Some((node, in_agg)) = stack.pop() {
        match node {
            Expr::Field { target, .. } | Expr::EntityRef(target) => {
                if target != "aux" && target != "delay" {
                    if in_agg {
                        agg.insert(target.clone());
                    } else {
                        bare.insert(target.clone());
                    }
                }
            }
            Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => stack.push((arg, in_agg)),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push((left, in_agg));
                stack.push((right, in_agg));
            }
            Expr::Call { func, args } => {
                let child_in_agg = in_agg || (func.is_aggregate() && args.len() == 1);
                for a in args {
                    stack.push((a, child_in_agg));
                }
            }
            Expr::Number { .. } => {}
        }
    }
    (bare, agg)
}

pub(crate) fn collect_multi_aliases<'a>(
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

pub(crate) fn first_field_target(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Field { target, .. } if target != "aux" && target != "delay" => Some(target.as_str()),
        Expr::Field { .. } | Expr::Number { .. } | Expr::EntityRef(_) => None,
        Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => first_field_target(arg),
        Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
            first_field_target(left).or_else(|| first_field_target(right))
        }
        Expr::Call { args, .. } => args.iter().find_map(first_field_target),
    }
}
