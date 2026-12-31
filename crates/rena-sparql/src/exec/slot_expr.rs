//! 槽位级表达式与过滤器求值（Issue `#147`）：整数快速路径 + 单源精确语义回退。
//!
//! 严格对齐 [`crate::exec::physical`]（值等与项等分轨、三值 `And`/`Or`、EBV §17.2.2、
//! 静态错误向上传播、`IN`/`NOT_IN` 词法项等判定、规范 `ORDER BY` 序）。

use crate::algebra::{Expr, GraphName};
use crate::error::ExprError;
use crate::exec::physical::{cmp_terms, ebv, eval_expr, sparql_term_cmp, term_value_eq, value_err};
use crate::exec::slot::{
    slot_inline_tag, slot_is_blank_fast, slot_is_iri_fast, slot_is_literal_fast,
    slot_is_triple_fast, SlotEvalEnv, SlotRow, SlotVal, VarLayout, EPHEM_BLANK_NODE,
    EPHEM_NAMED_NODE, EPHEM_PLAIN_LITERAL,
};
use rena_rdf::dict::{
    term_id_type, INLINE_TAG_BOOLEAN, INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE,
    INLINE_TAG_INTEGER,
};
use rena_rdf::encoded::{TAG_BLANK_NODE, TAG_LITERAL_INLINE, TAG_NAMED_NODE};
use rena_rdf::inline_term::{
    decode_inline_decimal_scaled, decode_inline_f64, decode_inline_i64, decode_inline_term_id,
    encode_inline_i64, INLINE_BOOL_FALSE_ID, INLINE_BOOL_TRUE_ID,
};
use rena_rdf::term::Term;
use rena_storage::Graph;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TriState {
    True,
    False,
    Err,
}

#[derive(Clone, Debug)]
pub(crate) enum SlotOrderKey {
    Unbound,
    Inline(SlotVal),
    Decoded(Term),
}

/// 过滤器求值：EBV 语义与 `physical::eval_filter` 一致（静态错误向上传播，值错误返回 `false`）。
pub(crate) fn eval_slot_filter<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    env.tick_checkpoint()?;
    match eval_slot_expr(expr, row, active_graph, env) {
        Ok(val) => match slot_ebv(val, env) {
            Ok(b) => Ok(b),
            Err(e) if e.is_static() => Err(e),
            Err(_) => Ok(false),
        },
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(false),
    }
}

/// 三值逻辑真值态求值（严格复用 `physical::eval_tri` 真值表）。
pub(crate) fn eval_slot_tri<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<TriState, ExprError> {
    match eval_slot_expr(expr, row, active_graph, env) {
        Ok(val) => match slot_ebv(val, env) {
            Ok(true) => Ok(TriState::True),
            Ok(false) => Ok(TriState::False),
            Err(e) if e.is_static() => Err(e),
            Err(_) => Ok(TriState::Err),
        },
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(TriState::Err),
    }
}

#[inline]
pub(crate) fn slot_ebv<G: Graph>(
    val: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    if val.is_unbound() {
        return Err(value_err("EBV requires a bound literal"));
    }
    if val.is_inline() {
        return match slot_inline_tag(val) {
            Some(INLINE_TAG_BOOLEAN) => Ok(val.0 == INLINE_BOOL_TRUE_ID),
            Some(INLINE_TAG_INTEGER) => {
                let v = decode_inline_i64(val.0)
                    .ok_or_else(|| value_err("invalid inline integer for EBV"))?;
                Ok(v != 0)
            }
            Some(INLINE_TAG_DECIMAL) => {
                let scaled = decode_inline_decimal_scaled(val.0)
                    .ok_or_else(|| value_err("invalid inline decimal for EBV"))?;
                Ok(scaled != 0)
            }
            Some(INLINE_TAG_DOUBLE) => {
                let v = decode_inline_f64(val.0).map_err(|e| ExprError::Storage(e.to_string()))?;
                Ok(v != 0.0 && !v.is_nan())
            }
            Some(INLINE_TAG_DATETIME) => Err(value_err("EBV type error (dateTime)")),
            _ => Err(value_err("EBV type error")),
        };
    }
    if slot_is_iri_fast(val) == Some(true)
        || slot_is_blank_fast(val) == Some(true)
        || slot_is_triple_fast(val) == Some(true)
    {
        return Err(value_err("EBV requires a literal"));
    }
    let term = env.decode_slot(val)?;
    ebv(&term)
}

#[inline]
fn is_simple_eq_domain(val: SlotVal) -> bool {
    if val.is_unbound() {
        return false;
    }
    if val.is_inline() {
        return true;
    }
    if val.is_ephemeral() {
        return matches!(
            val.ephemeral_subtag(),
            EPHEM_NAMED_NODE | EPHEM_BLANK_NODE | EPHEM_PLAIN_LITERAL
        );
    }
    if val.is_dict() {
        return matches!(
            term_id_type(val.0),
            TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_INLINE
        );
    }
    false
}

/// 严格对齐 `physical::term_value_eq` 的槽位值等判定：
/// 仅在绝不跨值域/绝不含 `NaN`/非规范词法时走整数直判，其余经 `DecodeL1Cache` 回退 `term_value_eq`。
pub(crate) fn slot_value_eq<G: Graph>(
    a: SlotVal,
    b: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    if a.is_unbound() || b.is_unbound() {
        return Err(value_err("equality comparison on unbound term"));
    }
    if a.0 == b.0 {
        if a.is_inline() || is_simple_eq_domain(a) {
            return Ok(true);
        }
        if a.is_ephemeral() && matches!(a.ephemeral_subtag(), crate::exec::slot::EPHEM_LANG_LITERAL)
        {
            return Ok(true);
        }
    } else {
        // 两者同属非数值简单项域（且不含 EPHEM_SPECIAL / HASH / TRIPLE）：同快照 resolve 后绝不会跨项相等
        if !a.is_inline() && !b.is_inline() && is_simple_eq_domain(a) && is_simple_eq_domain(b) {
            return Ok(false);
        }
        // 非字面量与确定字面量值域互不相交
        if (slot_is_iri_fast(a) == Some(true) && slot_is_iri_fast(b) == Some(false))
            || (slot_is_iri_fast(b) == Some(true) && slot_is_iri_fast(a) == Some(false))
            || (slot_is_blank_fast(a) == Some(true) && slot_is_blank_fast(b) == Some(false))
            || (slot_is_blank_fast(b) == Some(true) && slot_is_blank_fast(a) == Some(false))
        {
            return Ok(false);
        }
        if a.is_inline() && b.is_inline() {
            let ta = a.top_nibble();
            let tb = b.top_nibble();
            if ta == tb {
                // 同一 inline 值域全双射唯一，!= 即不相等
                return Ok(false);
            }
            // Boolean(0xA) / DateTime(0xE) 与其他 inline 值域绝不跨族相等
            if ta == INLINE_TAG_BOOLEAN
                || tb == INLINE_TAG_BOOLEAN
                || ta == INLINE_TAG_DATETIME
                || tb == INLINE_TAG_DATETIME
            {
                return Ok(false);
            }
            // 0xB vs 0xC 跨族精确相等快速判定
            if let (Some(ia), Some(db)) = (
                if ta == INLINE_TAG_INTEGER {
                    decode_inline_i64(a.0)
                } else {
                    decode_inline_i64(b.0)
                },
                if tb == INLINE_TAG_DECIMAL {
                    decode_inline_decimal_scaled(b.0)
                } else if ta == INLINE_TAG_DECIMAL {
                    decode_inline_decimal_scaled(a.0)
                } else {
                    None
                },
            ) {
                if (ta == INLINE_TAG_INTEGER && tb == INLINE_TAG_DECIMAL)
                    || (ta == INLINE_TAG_DECIMAL && tb == INLINE_TAG_INTEGER)
                {
                    return Ok((ia as i128) * 1_000_000 == (db as i128));
                }
            }
        }
        // 简单无数据类型/简单 dict 字面量 vs #151 内联字面量绝不相等
        if (a.is_inline() && b.is_dict() && term_id_type(b.0) == TAG_LITERAL_INLINE)
            || (b.is_inline() && a.is_dict() && term_id_type(a.0) == TAG_LITERAL_INLINE)
        {
            return Ok(false);
        }
    }

    let ta = env.decode_slot(a)?;
    let tb = env.decode_slot(b)?;
    Ok(term_value_eq(&ta, &tb))
}

/// 严格对齐 `physical::term_same_term` 的槽位 `sameTerm` 判定（处理 `@lang` 大小写折叠）。
#[inline]
pub(crate) fn slot_same_term<G: Graph>(
    a: SlotVal,
    b: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<bool, ExprError> {
    if a.is_unbound() || b.is_unbound() {
        return Err(value_err("sameTerm on unbound term"));
    }
    if a.0 == b.0 {
        return Ok(true);
    }
    let ka = env.canon_key(a)?;
    let kb = env.canon_key(b)?;
    Ok(ka == kb)
}

/// 严格对齐 `physical::cmp_terms` 的序比较：相同保序内联标记直比 u64，其余解码走 `cmp_terms`。
pub(crate) fn slot_cmp_terms<G: Graph>(
    a: SlotVal,
    b: SlotVal,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<std::cmp::Ordering, ExprError> {
    if a.is_unbound() || b.is_unbound() {
        return Err(value_err("comparison on unbound term"));
    }
    if a.is_inline() && b.is_inline() {
        let ta = a.top_nibble();
        let tb = b.top_nibble();
        if ta == tb {
            return match ta {
                INLINE_TAG_BOOLEAN => {
                    // physical::cmp_terms 对 boolean 按词汇 "false" < "true" 比较，与 0 < 1 一致
                    Ok(a.0.cmp(&b.0))
                }
                INLINE_TAG_INTEGER | INLINE_TAG_DECIMAL | INLINE_TAG_DOUBLE
                | INLINE_TAG_DATETIME => Ok(a.0.cmp(&b.0)),
                _ => {
                    let xa = env.decode_slot(a)?;
                    let xb = env.decode_slot(b)?;
                    cmp_terms(&xa, &xb).ok_or_else(|| value_err("incomparable terms"))
                }
            };
        }
        if (ta == INLINE_TAG_INTEGER && tb == INLINE_TAG_DECIMAL)
            || (ta == INLINE_TAG_DECIMAL && tb == INLINE_TAG_INTEGER)
        {
            if ta == INLINE_TAG_INTEGER {
                let ia = decode_inline_i64(a.0).ok_or_else(|| value_err("bad 0xB"))?;
                let db = decode_inline_decimal_scaled(b.0).ok_or_else(|| value_err("bad 0xC"))?;
                return Ok(((ia as i128) * 1_000_000).cmp(&(db as i128)));
            } else {
                let da = decode_inline_decimal_scaled(a.0).ok_or_else(|| value_err("bad 0xC"))?;
                let ib = decode_inline_i64(b.0).ok_or_else(|| value_err("bad 0xB"))?;
                return Ok((da as i128).cmp(&((ib as i128) * 1_000_000)));
            }
        }
    }
    let ta = env.decode_slot(a)?;
    let tb = env.decode_slot(b)?;
    cmp_terms(&ta, &tb).ok_or_else(|| value_err("incomparable terms"))
}

/// 表达式求值主入口（内联快速路径 + 选择性变量解码回退）。
pub(crate) fn eval_slot_expr<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<SlotVal, ExprError> {
    use crate::algebra::Expr as E;
    match expr {
        E::Variable(v) => {
            let slot = env
                .state
                .var_layout
                .slot_of(&v.0)
                .ok_or_else(|| value_err(format!("unbound variable ?{}", v.0)))?;
            let val = row.get(slot);
            if val.is_unbound() {
                Err(value_err(format!("unbound variable ?{}", v.0)))
            } else {
                Ok(val)
            }
        }
        E::Term(t) => env.resolve_or_intern(t),
        E::Eq(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let eq = slot_value_eq(va, vb, env)?;
            Ok(SlotVal(if eq {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Ne(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let eq = slot_value_eq(va, vb, env)?;
            Ok(SlotVal(if !eq {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Lt(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let ord = slot_cmp_terms(va, vb, env)?;
            Ok(SlotVal(if ord == std::cmp::Ordering::Less {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Le(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let ord = slot_cmp_terms(va, vb, env)?;
            Ok(SlotVal(if ord != std::cmp::Ordering::Greater {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Gt(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let ord = slot_cmp_terms(va, vb, env)?;
            Ok(SlotVal(if ord == std::cmp::Ordering::Greater {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Ge(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            let ord = slot_cmp_terms(va, vb, env)?;
            Ok(SlotVal(if ord != std::cmp::Ordering::Less {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::And(a, b) => {
            let ta = eval_slot_tri(a, row, active_graph, env)?;
            if matches!(ta, TriState::False) && !crate::exec::vec_filter::expr_may_static_error(b) {
                return Ok(SlotVal(INLINE_BOOL_FALSE_ID));
            }
            let tb = eval_slot_tri(b, row, active_graph, env)?;
            match (ta, tb) {
                (TriState::False, _) | (_, TriState::False) => Ok(SlotVal(INLINE_BOOL_FALSE_ID)),
                (TriState::True, TriState::True) => Ok(SlotVal(INLINE_BOOL_TRUE_ID)),
                _ => Err(value_err("AND operand evaluation error")),
            }
        }
        E::Or(a, b) => {
            let ta = eval_slot_tri(a, row, active_graph, env)?;
            if matches!(ta, TriState::True) && !crate::exec::vec_filter::expr_may_static_error(b) {
                return Ok(SlotVal(INLINE_BOOL_TRUE_ID));
            }
            let tb = eval_slot_tri(b, row, active_graph, env)?;
            match (ta, tb) {
                (TriState::True, _) | (_, TriState::True) => Ok(SlotVal(INLINE_BOOL_TRUE_ID)),
                (TriState::False, TriState::False) => Ok(SlotVal(INLINE_BOOL_FALSE_ID)),
                _ => Err(value_err("OR operand evaluation error")),
            }
        }
        E::Not(a) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let b = slot_ebv(va, env)?;
            Ok(SlotVal(if !b {
                INLINE_BOOL_TRUE_ID
            } else {
                INLINE_BOOL_FALSE_ID
            }))
        }
        E::Add(a, b) | E::Sub(a, b) | E::Mul(a, b) => {
            let va = eval_slot_expr(a, row, active_graph, env)?;
            let vb = eval_slot_expr(b, row, active_graph, env)?;
            if slot_inline_tag(va) == Some(INLINE_TAG_INTEGER)
                && slot_inline_tag(vb) == Some(INLINE_TAG_INTEGER)
            {
                if let (Some(ia), Some(ib)) = (decode_inline_i64(va.0), decode_inline_i64(vb.0)) {
                    let res = match expr {
                        E::Add(..) => ia.checked_add(ib),
                        E::Sub(..) => ia.checked_sub(ib),
                        E::Mul(..) => ia.checked_mul(ib),
                        _ => unreachable!(),
                    };
                    if let Some(inline_id) = res.and_then(encode_inline_i64) {
                        return Ok(SlotVal(inline_id));
                    }
                }
            }
            let ta = env.decode_slot(va)?;
            let tb = env.decode_slot(vb)?;
            let op_expr = match expr {
                E::Add(..) => E::Add(Box::new(E::Term(ta)), Box::new(E::Term(tb))),
                E::Sub(..) => E::Sub(Box::new(E::Term(ta)), Box::new(E::Term(tb))),
                E::Mul(..) => E::Mul(Box::new(E::Term(ta)), Box::new(E::Term(tb))),
                _ => unreachable!(),
            };
            eval_fallback_expr(&op_expr, row, active_graph, env)
        }
        E::FunctionCall { iri, args } => match iri.0.as_str() {
            "BOUND" => match args.first() {
                Some(E::Variable(v)) => {
                    let bound = env
                        .state
                        .var_layout
                        .slot_of(&v.0)
                        .is_some_and(|s| !row.get(s).is_unbound());
                    Ok(SlotVal(if bound {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                }
                _ => Err(value_err("BOUND requires a variable")),
            },
            "ISIRI" | "ISURI" => {
                let a0 = args
                    .first()
                    .ok_or_else(|| value_err("ISIRI requires 1 argument"))?;
                let v = eval_slot_expr(a0, row, active_graph, env)?;
                if let Some(b) = slot_is_iri_fast(v) {
                    Ok(SlotVal(if b {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                } else {
                    let t = env.decode_slot(v)?;
                    Ok(SlotVal(if matches!(t, Term::NamedNode(_)) {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                }
            }
            "ISBLANK" => {
                let a0 = args
                    .first()
                    .ok_or_else(|| value_err("ISBLANK requires 1 argument"))?;
                let v = eval_slot_expr(a0, row, active_graph, env)?;
                if let Some(b) = slot_is_blank_fast(v) {
                    Ok(SlotVal(if b {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                } else {
                    let t = env.decode_slot(v)?;
                    Ok(SlotVal(if matches!(t, Term::BlankNode(_)) {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                }
            }
            "ISLITERAL" => {
                let a0 = args
                    .first()
                    .ok_or_else(|| value_err("ISLITERAL requires 1 argument"))?;
                let v = eval_slot_expr(a0, row, active_graph, env)?;
                if let Some(b) = slot_is_literal_fast(v) {
                    Ok(SlotVal(if b {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                } else {
                    let t = env.decode_slot(v)?;
                    Ok(SlotVal(if matches!(t, Term::Literal(_)) {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                }
            }
            "ISTRIPLE" => {
                let a0 = args
                    .first()
                    .ok_or_else(|| value_err("ISTRIPLE requires 1 argument"))?;
                let v = eval_slot_expr(a0, row, active_graph, env)?;
                if let Some(b) = slot_is_triple_fast(v) {
                    Ok(SlotVal(if b {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                } else {
                    let t = env.decode_slot(v)?;
                    Ok(SlotVal(if matches!(t, Term::Triple(_)) {
                        INLINE_BOOL_TRUE_ID
                    } else {
                        INLINE_BOOL_FALSE_ID
                    }))
                }
            }
            "SAMETERM" => {
                let a0 = args
                    .first()
                    .ok_or_else(|| value_err("SAMETERM requires 2 arguments"))?;
                let a1 = args
                    .get(1)
                    .ok_or_else(|| value_err("SAMETERM requires 2 arguments"))?;
                let va = eval_slot_expr(a0, row, active_graph, env)?;
                let vb = eval_slot_expr(a1, row, active_graph, env)?;
                let eq = slot_same_term(va, vb, env)?;
                Ok(SlotVal(if eq {
                    INLINE_BOOL_TRUE_ID
                } else {
                    INLINE_BOOL_FALSE_ID
                }))
            }
            "IN" | "NOT_IN" => {
                let lhs_expr = args
                    .first()
                    .ok_or_else(|| ExprError::Value("IN requires an argument".into()))?;
                let lhs = eval_slot_expr(lhs_expr, row, active_graph, env)?;
                let lhs_key = env.canon_key(lhs)?;
                let mut found = false;
                for item in &args[1..] {
                    match eval_slot_expr(item, row, active_graph, env) {
                        Ok(rhs) => {
                            if rhs.0 == lhs.0 || env.canon_key(rhs)? == lhs_key {
                                found = true;
                                break;
                            }
                        }
                        Err(e) if e.is_static() => return Err(e),
                        Err(_) => {}
                    }
                }
                let out = if iri.0.as_str() == "IN" {
                    found
                } else {
                    !found
                };
                Ok(SlotVal(if out {
                    INLINE_BOOL_TRUE_ID
                } else {
                    INLINE_BOOL_FALSE_ID
                }))
            }
            "COALESCE" => {
                for a in args {
                    match eval_slot_expr(a, row, active_graph, env) {
                        Ok(v) => return Ok(v),
                        Err(e) if e.is_static() => return Err(e),
                        Err(_) => {}
                    }
                }
                Err(value_err("COALESCE: no successful argument"))
            }
            "IF" => {
                if args.len() < 3 {
                    return Err(value_err("IF requires 3 arguments"));
                }
                let cond_v = eval_slot_expr(&args[0], row, active_graph, env)?;
                if slot_ebv(cond_v, env)? {
                    eval_slot_expr(&args[1], row, active_graph, env)
                } else {
                    eval_slot_expr(&args[2], row, active_graph, env)
                }
            }
            _ => eval_fallback_expr(expr, row, active_graph, env),
        },
        E::Div(..) | E::Exists(..) | E::NotExists(..) => {
            eval_fallback_expr(expr, row, active_graph, env)
        }
    }
}

/// 回退至单源 `physical::eval_expr`：仅对表达式实际引用的变量做选择性解码。
fn eval_fallback_expr<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<SlotVal, ExprError> {
    let bindings = if expr_has_exists(expr) {
        env.decode_row_to_bindings(row)?
    } else {
        let slots = collect_expr_slots(expr, &env.state.var_layout);
        env.decode_vars_to_bindings(row, &slots)?
    };
    let term = env.with_temp_exec_ctx(active_graph, |ctx| eval_expr(expr, &bindings, ctx))?;
    env.resolve_or_intern(&term)
}

/// 直接以 `Result<Option<Term>, ExprError>` 输出聚合输入表达式（供聚合累加器消除不必要的 `resolve_or_intern`）。
pub(crate) fn eval_slot_expr_to_term_opt<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<Option<Term>, ExprError> {
    if let Expr::Variable(v) = expr {
        let Some(slot) = env.state.var_layout.slot_of(&v.0) else {
            return Ok(None);
        };
        let val = row.get(slot);
        if val.is_unbound() {
            return Ok(None);
        }
        return env.decode_slot(val).map(Some);
    }
    match eval_slot_expr(expr, row, active_graph, env) {
        Ok(val) => env.decode_slot(val).map(Some),
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(None),
    }
}

/// 求 `ORDER BY` 单列排序键（`None`/值错误映射为 [`SlotOrderKey::Unbound`]，静态错误传播）。
pub(crate) fn eval_slot_order_key<G: Graph>(
    expr: &Expr,
    row: &SlotRow,
    active_graph: &GraphName,
    env: &mut SlotEvalEnv<'_, G>,
) -> Result<SlotOrderKey, ExprError> {
    match eval_slot_expr(expr, row, active_graph, env) {
        Ok(val) => {
            if val.is_unbound() {
                Ok(SlotOrderKey::Unbound)
            } else if val.is_inline() {
                Ok(SlotOrderKey::Inline(val))
            } else {
                Ok(SlotOrderKey::Decoded(env.decode_slot(val)?))
            }
        }
        Err(e) if e.is_static() => Err(e),
        Err(_) => Ok(SlotOrderKey::Unbound),
    }
}

/// 严格对齐 `physical::sparql_order_cmp` 的排序键比较（内联标量直比 `u64`）。
pub(crate) fn cmp_slot_order_keys(
    a: &SlotOrderKey,
    b: &SlotOrderKey,
) -> Result<std::cmp::Ordering, ExprError> {
    use std::cmp::Ordering;
    match (a, b) {
        (SlotOrderKey::Unbound, SlotOrderKey::Unbound) => Ok(Ordering::Equal),
        (SlotOrderKey::Unbound, _) => Ok(Ordering::Less),
        (_, SlotOrderKey::Unbound) => Ok(Ordering::Greater),
        (SlotOrderKey::Inline(va), SlotOrderKey::Inline(vb)) => {
            let ta = va.top_nibble();
            let tb = vb.top_nibble();
            if ta == tb {
                return Ok(va.0.cmp(&vb.0));
            }
            if (ta == INLINE_TAG_INTEGER && tb == INLINE_TAG_DECIMAL)
                || (ta == INLINE_TAG_DECIMAL && tb == INLINE_TAG_INTEGER)
            {
                if ta == INLINE_TAG_INTEGER {
                    let ia = decode_inline_i64(va.0).ok_or_else(|| value_err("bad 0xB"))?;
                    let db =
                        decode_inline_decimal_scaled(vb.0).ok_or_else(|| value_err("bad 0xC"))?;
                    return Ok(((ia as i128) * 1_000_000).cmp(&(db as i128)));
                } else {
                    let da =
                        decode_inline_decimal_scaled(va.0).ok_or_else(|| value_err("bad 0xC"))?;
                    let ib = decode_inline_i64(vb.0).ok_or_else(|| value_err("bad 0xB"))?;
                    return Ok((da as i128).cmp(&((ib as i128) * 1_000_000)));
                }
            }
            let xa = decode_inline_term_id(va.0).map_err(|e| ExprError::Storage(e.to_string()))?;
            let xb = decode_inline_term_id(vb.0).map_err(|e| ExprError::Storage(e.to_string()))?;
            Ok(sparql_term_cmp(&xa, &xb))
        }
        (SlotOrderKey::Inline(va), SlotOrderKey::Decoded(xb)) => {
            let xa = decode_inline_term_id(va.0).map_err(|e| ExprError::Storage(e.to_string()))?;
            Ok(sparql_term_cmp(&xa, xb))
        }
        (SlotOrderKey::Decoded(xa), SlotOrderKey::Inline(vb)) => {
            let xb = decode_inline_term_id(vb.0).map_err(|e| ExprError::Storage(e.to_string()))?;
            Ok(sparql_term_cmp(xa, &xb))
        }
        (SlotOrderKey::Decoded(xa), SlotOrderKey::Decoded(xb)) => Ok(sparql_term_cmp(xa, xb)),
    }
}

pub(crate) fn cmp_slot_order_rows(
    keys_a: &[SlotOrderKey],
    keys_b: &[SlotOrderKey],
    dirs: &[bool],
) -> Result<std::cmp::Ordering, ExprError> {
    use std::cmp::Ordering;
    for ((ka, kb), &asc) in keys_a.iter().zip(keys_b.iter()).zip(dirs.iter()) {
        let ord = cmp_slot_order_keys(ka, kb)?;
        if ord != Ordering::Equal {
            return Ok(if asc { ord } else { ord.reverse() });
        }
    }
    Ok(Ordering::Equal)
}

#[inline]
pub(crate) fn expr_has_exists(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::Not(inner) => stack.push(inner),
            Expr::And(l, r)
            | Expr::Or(l, r)
            | Expr::Eq(l, r)
            | Expr::Ne(l, r)
            | Expr::Lt(l, r)
            | Expr::Le(l, r)
            | Expr::Gt(l, r)
            | Expr::Ge(l, r)
            | Expr::Add(l, r)
            | Expr::Sub(l, r)
            | Expr::Mul(l, r)
            | Expr::Div(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            Expr::FunctionCall { args, .. } => {
                for a in args {
                    stack.push(a);
                }
            }
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

/// 迭代收集表达式实际引用的变量槽位（用于局部回退按需解码）。
pub(crate) fn collect_expr_slots(expr: &Expr, layout: &VarLayout) -> Vec<usize> {
    let mut out = Vec::new();
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Variable(v) => {
                if let Some(slot) = layout.slot_of(&v.0) {
                    if !out.contains(&slot) {
                        out.push(slot);
                    }
                }
            }
            Expr::Not(inner) => stack.push(inner),
            Expr::And(l, r)
            | Expr::Or(l, r)
            | Expr::Eq(l, r)
            | Expr::Ne(l, r)
            | Expr::Lt(l, r)
            | Expr::Le(l, r)
            | Expr::Gt(l, r)
            | Expr::Ge(l, r)
            | Expr::Add(l, r)
            | Expr::Sub(l, r)
            | Expr::Mul(l, r)
            | Expr::Div(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            Expr::FunctionCall { args, .. } => {
                for a in args {
                    stack.push(a);
                }
            }
            Expr::Term(_) | Expr::Exists(_) | Expr::NotExists(_) => {}
        }
    }
    out
}
