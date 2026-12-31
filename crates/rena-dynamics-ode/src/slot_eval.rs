use crate::aux_dag::eval_lookup_table;
use crate::det_math::{det_exp, det_ln, det_pow};
use crate::expr::{BinOp, CmpOp, FuncName};
use crate::expr_eval::safe_clamp;
use crate::slot_ir::{SlotExpr, SlotProgram};
use rena_world_spi::{BoundaryKind, SpiError, SpiResult, StockKey};
use std::collections::BTreeMap;

pub(crate) struct SlotWorkspace {
    pub tmp: Vec<f64>,
    pub aux: Vec<f64>,
    pub delays: Vec<f64>,
    pub derivs: Vec<f64>,
    pub modes: Vec<bool>,
    pub all_uncond: Vec<bool>,
    pub margins: Vec<f64>,
    pub prev_margins: Vec<f64>,
    pub k1: Vec<f64>,
    pub k2: Vec<f64>,
    pub k3: Vec<f64>,
    pub k4: Vec<f64>,
    pub k5: Vec<f64>,
    pub k6: Vec<f64>,
    pub k7: Vec<f64>,
}

impl SlotWorkspace {
    pub(crate) fn new(prog: &SlotProgram) -> Self {
        let ns = prog.init_stocks.len();
        let na = prog.aux.len();
        let nd = prog.delays.len();
        let nf = prog.flows.len();
        let nt = prog.thresholds.len();
        let all_uncond = prog.flows.iter().map(|f| f.active_when.is_none()).collect();
        Self {
            tmp: vec![0.0; ns],
            aux: vec![0.0; na],
            delays: vec![0.0; nd],
            derivs: vec![0.0; ns],
            modes: vec![false; nf],
            all_uncond,
            margins: vec![0.0; nt],
            prev_margins: vec![0.0; nt],
            k1: vec![0.0; ns],
            k2: vec![0.0; ns],
            k3: vec![0.0; ns],
            k4: vec![0.0; ns],
            k5: vec![0.0; ns],
            k6: vec![0.0; ns],
            k7: vec![0.0; ns],
        }
    }
}

pub(crate) fn slots_to_map(keys: &[StockKey], vals: &[f64]) -> BTreeMap<StockKey, f64> {
    keys.iter().cloned().zip(vals.iter().copied()).collect()
}

pub(crate) fn eval_expr(
    expr: &SlotExpr,
    stocks: &[f64],
    aux: &[f64],
    delays: &[f64],
    prog: &SlotProgram,
) -> SpiResult<(f64, Option<f64>)> {
    match expr {
        SlotExpr::Number(v) => Ok((*v, None)),
        SlotExpr::Stock(i) => Ok((stocks[*i], None)),
        SlotExpr::Aux(i) => Ok((aux[*i], None)),
        SlotExpr::Delay(i) => Ok((delays[*i], None)),
        SlotExpr::Lookup {
            table_idx,
            arg,
            table_name,
        } => {
            let (x, _) = eval_expr(arg, stocks, aux, delays, prog)?;
            let y = eval_lookup_table(&prog.lookup_tables[*table_idx], x)?;
            if !y.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "lookup('{table_name}') produced non-finite value: {y}"
                )));
            }
            Ok((y, None))
        }
        SlotExpr::UnaryNeg(inner) => {
            let (v, _) = eval_expr(inner, stocks, aux, delays, prog)?;
            Ok((-v, None))
        }
        SlotExpr::Binary { op, left, right } => {
            let (l, _) = eval_expr(left, stocks, aux, delays, prog)?;
            let (r, _) = eval_expr(right, stocks, aux, delays, prog)?;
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
        SlotExpr::Compare { op, left, right } => {
            let (l, _) = eval_expr(left, stocks, aux, delays, prog)?;
            let (r, _) = eval_expr(right, stocks, aux, delays, prog)?;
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
        SlotExpr::IfElse {
            cond,
            then_e,
            else_e,
        } => {
            let (c, _) = eval_expr(cond, stocks, aux, delays, prog)?;
            let chosen = if c > 0.5 { then_e } else { else_e };
            let (out, _) = eval_expr(chosen, stocks, aux, delays, prog)?;
            if !out.is_finite() {
                return Err(SpiError::NonFiniteNumber(
                    "call to IfElse produced non-finite value".into(),
                ));
            }
            Ok((out, None))
        }
        SlotExpr::Aggregate { func, items } => {
            eval_aggregate(*func, items, stocks, aux, delays, prog)
        }
        SlotExpr::Call { func, args } => eval_builtin(*func, args, stocks, aux, delays, prog),
        SlotExpr::Error { kind, msg } => Err(kind.into_error(msg)),
    }
}

fn eval_aggregate(
    func: FuncName,
    items: &[SlotExpr],
    stocks: &[f64],
    aux: &[f64],
    delays: &[f64],
    prog: &SlotProgram,
) -> SpiResult<(f64, Option<f64>)> {
    if func == FuncName::Count {
        for item in items {
            let _ = eval_expr(item, stocks, aux, delays, prog)?;
        }
        return Ok((items.len() as f64, None));
    }
    let mut vals = Vec::with_capacity(items.len());
    for item in items {
        vals.push(eval_expr(item, stocks, aux, delays, prog)?.0);
    }
    let out = match func {
        FuncName::Sum => vals.iter().copied().sum(),
        FuncName::Avg => vals.iter().copied().sum::<f64>() / (vals.len() as f64),
        FuncName::Min => vals.iter().copied().fold(f64::INFINITY, f64::min),
        FuncName::Max => vals.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        _ => unreachable!(),
    };
    if !out.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "call to {func:?} produced non-finite value"
        )));
    }
    Ok((out, None))
}

fn eval_builtin(
    func: FuncName,
    args: &[SlotExpr],
    stocks: &[f64],
    aux: &[f64],
    delays: &[f64],
    prog: &SlotProgram,
) -> SpiResult<(f64, Option<f64>)> {
    let mut vals = [0.0_f64; 8];
    let out = if args.len() <= vals.len() {
        for (i, a) in args.iter().enumerate() {
            vals[i] = eval_expr(a, stocks, aux, delays, prog)?.0;
        }
        eval_func_slice(func, &vals[..args.len()])?
    } else {
        let mut heap_vals = Vec::with_capacity(args.len());
        for a in args {
            heap_vals.push(eval_expr(a, stocks, aux, delays, prog)?.0);
        }
        eval_func_slice(func, &heap_vals)?
    };
    if !out.is_finite() {
        return Err(SpiError::NonFiniteNumber(format!(
            "call to {func:?} produced non-finite value"
        )));
    }
    Ok((out, None))
}

fn eval_func_slice(func: FuncName, vals: &[f64]) -> SpiResult<f64> {
    match (func, vals) {
        (FuncName::Min, [a, b]) => Ok(a.min(*b)),
        (FuncName::Max, [a, b]) => Ok(a.max(*b)),
        (FuncName::Sum, vs) if !vs.is_empty() => Ok(vs.iter().copied().sum()),
        (FuncName::Avg, vs) if !vs.is_empty() => {
            Ok(vs.iter().copied().sum::<f64>() / (vs.len() as f64))
        }
        (FuncName::Abs, [a]) => Ok(a.abs()),
        (FuncName::Clamp, [x, lo, hi]) => safe_clamp(*x, *lo, *hi, "clamp"),
        (FuncName::Step, [x]) => Ok(if *x >= 0.0 { 1.0 } else { 0.0 }),
        (FuncName::Exp, [x]) => {
            let v = det_exp(*x);
            if !v.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "exp({x}) overflowed to non-finite value"
                )));
            }
            Ok(v)
        }
        (FuncName::Ln, [x]) => {
            if *x <= 0.0 {
                return Err(SpiError::NonFiniteNumber(format!(
                    "ln({x}) domain error: argument must be strictly positive"
                )));
            }
            Ok(det_ln(*x))
        }
        (FuncName::Sqrt, [x]) => {
            if *x < 0.0 {
                return Err(SpiError::NonFiniteNumber(format!(
                    "sqrt({x}) domain error: argument must be non-negative"
                )));
            }
            Ok(x.sqrt())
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
            let v = det_pow(*base, *exp);
            if !v.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "pow({base}, {exp}) produced non-finite value"
                )));
            }
            Ok(v)
        }
        _ => Err(SpiError::ParseError(format!(
            "wrong argument count for {func:?}"
        ))),
    }
}

pub(crate) fn eval_stage_aux_and_delays_slots(
    prog: &SlotProgram,
    stocks: &[f64],
    delays_out: &mut [f64],
    aux_out: &mut [f64],
) -> SpiResult<()> {
    for (idx, d) in prog.delays.iter().enumerate() {
        let (tau, _) = eval_expr(&d.tau_output, stocks, &[], &[], prog)?;
        if !tau.is_finite() || tau <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "delay '{}' delay_time must be finite > 0, got {tau}",
                d.chain_id
            )));
        }
        let last_slot = d
            .last_stage_slot
            .ok_or_else(|| SpiError::ParseError(format!("delay '{}' has 0 stages", d.chain_id)))?;
        let out = stocks[last_slot] * d.order / tau;
        if !out.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "delay '{}' output overflowed to {out}",
                d.chain_id
            )));
        }
        delays_out[idx] = out;
    }
    for (idx, a) in prog.aux.iter().enumerate() {
        let (val, _) = eval_expr(&a.expr, stocks, &aux_out[..idx], delays_out, prog)?;
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "aux '{}' evaluated to non-finite value {val}",
                a.aux_id
            )));
        }
        aux_out[idx] = val;
    }
    Ok(())
}

pub(crate) fn eval_all_margins_slots(
    prog: &SlotProgram,
    stocks: &[f64],
    delays_buf: &mut [f64],
    aux_buf: &mut [f64],
    margins_out: &mut [f64],
) -> SpiResult<()> {
    if prog.thresholds.is_empty() {
        return Ok(());
    }
    eval_stage_aux_and_delays_slots(prog, stocks, delays_buf, aux_buf)?;
    for (idx, th) in prog.thresholds.iter().enumerate() {
        let (_, m_opt) = eval_expr(&th.condition, stocks, aux_buf, delays_buf, prog)?;
        margins_out[idx] = m_opt.ok_or_else(|| {
            SpiError::ParseError(format!(
                "threshold condition '{}' must be a comparison expression",
                th.raw_condition
            ))
        })?;
    }
    Ok(())
}

pub(crate) fn eval_derivatives_slots(
    prog: &SlotProgram,
    stocks: &[f64],
    active_mask: &[bool],
    delays_buf: &mut [f64],
    aux_buf: &mut [f64],
    derivs_out: &mut [f64],
) -> SpiResult<()> {
    derivs_out.fill(0.0);
    eval_stage_aux_and_delays_slots(prog, stocks, delays_buf, aux_buf)?;
    for (idx, flow) in prog.flows.iter().enumerate() {
        if !active_mask[idx] {
            continue;
        }
        let (rate, _) = eval_expr(&flow.rate, stocks, aux_buf, delays_buf, prog)?;
        if !rate.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "flow '{}' produced non-finite rate",
                flow.template_id
            )));
        }
        if let Some(s) = flow.outflow_slot {
            derivs_out[s] -= rate;
        }
        if let Some(s) = flow.inflow_slot {
            derivs_out[s] += rate;
        }
    }
    for d in &prog.delays {
        let (input, _) = eval_expr(&d.input, stocks, aux_buf, delays_buf, prog)?;
        let (tau, _) = eval_expr(&d.tau_deriv, stocks, aux_buf, delays_buf, prog)?;
        if !tau.is_finite() || tau <= 0.0 {
            return Err(SpiError::InvalidDimension(format!(
                "delay '{}' delay_time must be finite > 0, got {tau}",
                d.chain_id
            )));
        }
        let rate_factor = d.order / tau;
        let mut prev_rate = input;
        for &slot in &d.stage_slots {
            let level = stocks[slot];
            let out_rate = level * rate_factor;
            let dk = prev_rate - out_rate;
            if !dk.is_finite() {
                return Err(SpiError::NonFiniteNumber(format!(
                    "delay '{}' derivative is non-finite",
                    d.chain_id
                )));
            }
            derivs_out[slot] += dk;
            prev_rate = out_rate;
        }
    }
    for b in &prog.boundaries {
        if b.kind != BoundaryKind::DepletionOrSaturation {
            continue;
        }
        let val = stocks[b.slot];
        let dy = &mut derivs_out[b.slot];
        if b.min.is_some_and(|lo| val <= lo + 1e-12) && *dy < 0.0 {
            *dy = 0.0;
        }
        if b.max.is_some_and(|hi| val >= hi - 1e-12) && *dy > 0.0 {
            *dy = 0.0;
        }
    }
    Ok(())
}

pub(crate) fn determine_right_limit_modes_slots(
    prog: &SlotProgram,
    y0: &[f64],
    h: f64,
    ws: &mut SlotWorkspace,
) -> SpiResult<()> {
    if !prog.has_active_when {
        ws.modes.fill(true);
        return Ok(());
    }
    let probe_eps = (h * 1e-6).max(1e-9);
    eval_derivatives_slots(
        prog,
        y0,
        &ws.all_uncond,
        &mut ws.delays,
        &mut ws.aux,
        &mut ws.derivs,
    )?;
    for (i, &y) in y0.iter().enumerate() {
        ws.tmp[i] = y + probe_eps * ws.derivs[i];
    }
    eval_stage_aux_and_delays_slots(prog, &ws.tmp, &mut ws.delays, &mut ws.aux)?;
    for (idx, flow) in prog.flows.iter().enumerate() {
        ws.modes[idx] = match &flow.active_when {
            None => true,
            Some(act) => eval_expr(act, &ws.tmp, &ws.aux, &ws.delays, prog)?.0 > 0.5,
        };
    }
    Ok(())
}

#[inline]
pub(crate) fn clamp_depletion_slots(prog: &SlotProgram, stocks: &mut [f64]) -> SpiResult<bool> {
    if !prog.has_depletion_boundary {
        return Ok(false);
    }
    let mut clamped = false;
    for b in &prog.boundaries {
        if b.kind != BoundaryKind::DepletionOrSaturation {
            continue;
        }
        let val = &mut stocks[b.slot];
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "{:?} stock {}.{} is non-finite: {}",
                b.kind, b.entity, b.property, *val
            )));
        }
        let prev = *val;
        match (b.min, b.max) {
            (Some(lo), Some(hi)) => *val = safe_clamp(*val, lo, hi, "DepletionOrSaturation")?,
            (Some(lo), None) if !lo.is_finite() => {
                return Err(SpiError::NonFiniteNumber("non-finite min bound".into()))
            }
            (Some(lo), None) => *val = val.max(lo),
            (None, Some(hi)) if !hi.is_finite() => {
                return Err(SpiError::NonFiniteNumber("non-finite max bound".into()))
            }
            (None, Some(hi)) => *val = val.min(hi),
            (None, None) => {}
        }
        clamped |= *val != prev;
    }
    Ok(clamped)
}

pub(crate) fn clamp_and_check_slots(prog: &SlotProgram, stocks: &mut [f64]) -> SpiResult<bool> {
    let mut clamped = false;
    for b in &prog.boundaries {
        let val = &mut stocks[b.slot];
        if !val.is_finite() {
            return Err(SpiError::NonFiniteNumber(format!(
                "{:?} stock {}.{} is non-finite: {}",
                b.kind, b.entity, b.property, *val
            )));
        }
        match b.kind {
            BoundaryKind::DepletionOrSaturation => {
                let prev = *val;
                match (b.min, b.max) {
                    (Some(lo), Some(hi)) => {
                        *val = safe_clamp(*val, lo, hi, "DepletionOrSaturation")?
                    }
                    (Some(lo), None) if !lo.is_finite() => {
                        return Err(SpiError::NonFiniteNumber("non-finite min bound".into()))
                    }
                    (Some(lo), None) => *val = val.max(lo),
                    (None, Some(hi)) if !hi.is_finite() => {
                        return Err(SpiError::NonFiniteNumber("non-finite max bound".into()))
                    }
                    (None, Some(hi)) => *val = val.min(hi),
                    (None, None) => {}
                }
                clamped |= *val != prev;
            }
            BoundaryKind::StrictInvariant => {
                if let Some(lo) = b.min.filter(|&lo| *val < lo) {
                    return Err(SpiError::AdmissionDenied(format!(
                        "StrictInvariant violation on {}.{}: value {} < min {lo}",
                        b.entity, b.property, *val
                    )));
                }
                if let Some(hi) = b.max.filter(|&hi| *val > hi) {
                    return Err(SpiError::AdmissionDenied(format!(
                        "StrictInvariant violation on {}.{}: value {} > max {hi}",
                        b.entity, b.property, *val
                    )));
                }
            }
        }
    }
    Ok(clamped)
}

pub(crate) fn rk4_step_slots(
    prog: &SlotProgram,
    y0: &[f64],
    h: f64,
    out: &mut [f64],
    ws: &mut SlotWorkspace,
) -> SpiResult<()> {
    determine_right_limit_modes_slots(prog, y0, h, ws)?;
    let SlotWorkspace {
        tmp,
        modes,
        delays,
        aux,
        k1,
        k2,
        k3,
        k4,
        ..
    } = ws;
    eval_derivatives_slots(prog, y0, modes, delays, aux, k1)?;
    let half_h = 0.5 * h;
    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + half_h * k1[i];
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_derivatives_slots(prog, tmp, modes, delays, aux, k2)?;
    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + half_h * k2[i];
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_derivatives_slots(prog, tmp, modes, delays, aux, k3)?;
    for (i, &y) in y0.iter().enumerate() {
        tmp[i] = y + h * k3[i];
    }
    clamp_depletion_slots(prog, tmp)?;
    eval_derivatives_slots(prog, tmp, modes, delays, aux, k4)?;

    let scale = h / 6.0;
    for (i, &y) in y0.iter().enumerate() {
        let next_val = y + scale * (k1[i] + 2.0 * k2[i] + 2.0 * k3[i] + k4[i]);
        if !next_val.is_finite() {
            let key = &prog.stock_keys[i];
            return Err(SpiError::NonFiniteNumber(format!(
                "non-finite stock value after RK4 step on {}.{}",
                key.entity, key.property
            )));
        }
        out[i] = next_val;
    }
    let _ = clamp_and_check_slots(prog, out)?;
    Ok(())
}
