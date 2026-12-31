//! `#155` 三值 SIMD `VecFilter`（`True` / `ValueErr` / `Fallback`）
//!
//! - `UNBOUND(0)` 严格进 `ValueErr`：`!(UNBOUND = 1)` 恒为 `ValueErr -> False`；
//! - `And`/`Or` 对含 `has_static_risk` 分支保留 `Fallback`，保证 `false && UnknownFn()` / `true || UnknownFn()`
//!   必上抛静态错，而 `false && (1/0)` / `true || (1/0)` 正确吸收；
//! - `eq`/`ne` SIMD 仅在双侧非 `0`、非 `0xF`、非 `HASH/TRIPLE/0xD` 且无跨数值族混合时启用，其余置 `Fallback`。

mod eval;

use crate::algebra::Expr;
use crate::error::ExprError;
use crate::exec::physical::{ebv, term_has_lang};
use crate::exec::simd_ops::{cmp_ge_u64_const, cmp_lt_u64_const, not_unbound_mask, CmpOp};
use crate::exec::slot::{
    slot_is_blank_fast, slot_is_iri_fast, slot_is_literal_fast, slot_is_triple_fast, SlotVal,
    VarLayout,
};
use crate::exec::vec_batch::{tail_mask, MASK_WORDS};
use rena_rdf::dict::{
    is_dict_term_id, is_inline_term_id, term_id_top_nibble, term_id_type, INLINE_TAG_BOOLEAN,
    INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE, INLINE_TAG_INTEGER,
};
use rena_rdf::encoded::{TAG_BLANK_NODE, TAG_LITERAL_INLINE, TAG_NAMED_NODE};
use rena_rdf::inline_term::encode_inline_term_id;
use rena_rdf::term::Term;
use rena_storage::NativeReadHandle;

const SIMPLE_DICT_UPPER: u64 = 0x6000_0000_0000_0000;
const INLINE_NON_DBL_MIN: u64 = (INLINE_TAG_BOOLEAN as u64) << 60;
const INLINE_DBL_BASE: u64 = (INLINE_TAG_DOUBLE as u64) << 60;
const INLINE_DBL_END: u64 = ((INLINE_TAG_DOUBLE as u64) + 1) << 60;
const INLINE_END: u64 = 0xF000_0000_0000_0000;

/// 三路互斥掩码结果（`true_bits`、`value_err_bits`、`fallback_bits` 互不相交）。
#[derive(Clone)]
pub(crate) struct TriMask {
    pub(crate) true_bits: [u64; MASK_WORDS],
    pub(crate) value_err_bits: [u64; MASK_WORDS],
    pub(crate) fallback_bits: [u64; MASK_WORDS],
}

#[derive(Clone, Copy)]
pub(super) enum TypeKind {
    Iri,
    Blank,
    Literal,
    Triple,
}

#[derive(Clone)]
pub(super) enum VecPredNode {
    ConstBool(bool),
    And(Box<VecPredNode>, Box<VecPredNode>, bool, bool),
    Or(Box<VecPredNode>, Box<VecPredNode>, bool, bool),
    Not(Box<VecPredNode>),
    Bound(usize),
    TypeCheck(usize, TypeKind),
    EqConst {
        slot: usize,
        val: u64,
        invert: bool,
    },
    EqVars {
        a: usize,
        b: usize,
        invert: bool,
    },
    OrdConst {
        slot: usize,
        op: CmpOp,
        val: u64,
    },
    InConsts {
        slot: usize,
        set: Vec<u64>,
        all_simple_dict: bool,
        only_tag: Option<u8>,
        invert: bool,
    },
    OpaqueFallback(bool),
}

/// 预编译纯值向量过滤器（无 `&G`、无 `&mut SlotEnvState`，可跨 Worker 共享）。
#[derive(Clone)]
pub(crate) struct VecPredicate {
    pub(crate) expr: Expr,
    pub(super) root: VecPredNode,
    worker_safe: bool,
}

#[inline]
fn is_simple_dict_id(id: u64) -> bool {
    is_dict_term_id(id)
        && matches!(
            term_id_type(id),
            TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_INLINE
        )
}

#[inline]
pub(super) fn is_pure_canon_const_id(id: u64) -> bool {
    is_simple_dict_id(id) || (is_inline_term_id(id) && term_id_top_nibble(id) != INLINE_TAG_DOUBLE)
}

#[inline]
pub(super) fn cross_numeric_inline(a: u64, b: u64) -> bool {
    let (na, nb) = (term_id_top_nibble(a), term_id_top_nibble(b));
    matches!(na, INLINE_TAG_INTEGER | INLINE_TAG_DECIMAL)
        && matches!(nb, INLINE_TAG_INTEGER | INLINE_TAG_DECIMAL)
        && na != nb
}

#[inline]
pub(super) fn eval_type_kind(v: SlotVal, k: TypeKind) -> bool {
    match k {
        TypeKind::Iri => slot_is_iri_fast(v) == Some(true),
        TypeKind::Blank => slot_is_blank_fast(v) == Some(true),
        TypeKind::Literal => slot_is_literal_fast(v) == Some(true),
        TypeKind::Triple => slot_is_triple_fast(v) == Some(true),
    }
}

#[inline]
fn term_to_native_const_id(
    term: &Term,
    handle: Option<&dyn NativeReadHandle>,
) -> Result<Option<Option<u64>>, ExprError> {
    if term_has_lang(term) {
        return Ok(None);
    }
    if let Some(id) = encode_inline_term_id(term) {
        return Ok((term_id_top_nibble(id) != INLINE_TAG_DOUBLE).then_some(Some(id)));
    }
    if let Term::Literal(l) = term {
        if l.datatype.is_some() || l.dir.is_some() {
            return Ok(None);
        }
    } else if matches!(term, Term::Triple(_)) {
        return Ok(None);
    }
    let Some(h) = handle else {
        return Ok(None);
    };
    match h.resolve_term_id(term).map_err(ExprError::from_storage)? {
        Some(id) => Ok(is_pure_canon_const_id(id).then_some(Some(id))),
        None => Ok(Some(None)),
    }
}

impl VecPredNode {
    fn has_static_risk(&self) -> bool {
        match self {
            Self::And(_, _, a, b) | Self::Or(_, _, a, b) => *a || *b,
            Self::Not(i) => i.has_static_risk(),
            Self::OpaqueFallback(r) => *r,
            _ => false,
        }
    }

    fn is_pure_without_fallback_node(&self) -> bool {
        match self {
            Self::And(a, b, _, _) | Self::Or(a, b, _, _) => {
                a.is_pure_without_fallback_node() && b.is_pure_without_fallback_node()
            }
            Self::Not(i) => i.is_pure_without_fallback_node(),
            Self::OpaqueFallback(_) => false,
            _ => !self.has_static_risk(),
        }
    }
}

pub(crate) fn expr_may_static_error(expr: &Expr) -> bool {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::FunctionCall { iri, args } => {
                if !matches!(
                    iri.0.as_str(),
                    "BOUND"
                        | "ISIRI"
                        | "ISURI"
                        | "ISBLANK"
                        | "ISLITERAL"
                        | "ISTRIPLE"
                        | "IN"
                        | "NOT_IN"
                ) {
                    return true;
                }
                stack.extend(args.iter());
            }
            Expr::Not(i) => stack.push(i),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

fn collect_non_inline_static_terms<'a>(expr: &'a Expr, out: &mut Vec<&'a Term>) {
    let mut stack = vec![expr];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) | Expr::Variable(_) => {}
            Expr::Term(t) => {
                if encode_inline_term_id(t).is_none() {
                    out.push(t);
                }
            }
            Expr::FunctionCall { args, .. } => stack.extend(args.iter()),
            Expr::Not(i) => stack.push(i),
            Expr::And(a, b)
            | Expr::Or(a, b)
            | Expr::Eq(a, b)
            | Expr::Ne(a, b)
            | Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Div(a, b) => {
                stack.push(a);
                stack.push(b);
            }
        }
    }
}

fn precheck_handle_const_terms(
    expr: &Expr,
    handle: &dyn NativeReadHandle,
) -> Result<(), ExprError> {
    let mut terms = Vec::new();
    collect_non_inline_static_terms(expr, &mut terms);
    for t in terms {
        let _ = handle.resolve_term_id(t).map_err(ExprError::from_storage)?;
    }
    Ok(())
}

/// 在执行过滤器或带条件左连接前，集中预检非内联常量项，防止短路或跳过时吞掉冷层损坏。
pub(crate) fn precheck_filter_const_terms<G: rena_storage::Graph>(
    expr: &Expr,
    env: &mut crate::exec::slot::SlotEvalEnv<'_, G>,
) -> Result<(), ExprError> {
    if !env.graph.supports_native_term_ids() {
        return Ok(());
    }
    let mut terms = Vec::new();
    collect_non_inline_static_terms(expr, &mut terms);
    for t in terms {
        let _ = env.graph.resolve_term_id(t);
        env.check_graph_error()?;
    }
    Ok(())
}

fn compile_node(
    expr: &Expr,
    layout: &VarLayout,
    handle: Option<&dyn NativeReadHandle>,
) -> Result<VecPredNode, ExprError> {
    let node = match expr {
        Expr::Term(t) => ebv(t).map_or(VecPredNode::OpaqueFallback(false), VecPredNode::ConstBool),
        Expr::And(a, b) => {
            let na = compile_node(a, layout, handle)?;
            let nb = compile_node(b, layout, handle)?;
            let sa = expr_may_static_error(a) || na.has_static_risk();
            let sb = expr_may_static_error(b) || nb.has_static_risk();
            VecPredNode::And(Box::new(na), Box::new(nb), sa, sb)
        }
        Expr::Or(a, b) => {
            let na = compile_node(a, layout, handle)?;
            let nb = compile_node(b, layout, handle)?;
            let sa = expr_may_static_error(a) || na.has_static_risk();
            let sb = expr_may_static_error(b) || nb.has_static_risk();
            VecPredNode::Or(Box::new(na), Box::new(nb), sa, sb)
        }
        Expr::Not(i) => VecPredNode::Not(Box::new(compile_node(i, layout, handle)?)),
        Expr::Eq(a, b) | Expr::Ne(a, b) => {
            let invert = matches!(expr, Expr::Ne(..));
            match (a.as_ref(), b.as_ref()) {
                (Expr::Variable(v), Expr::Term(t)) | (Expr::Term(t), Expr::Variable(v)) => {
                    if let (Some(slot), Some(opt_id)) =
                        (layout.slot_of(&v.0), term_to_native_const_id(t, handle)?)
                    {
                        return Ok(VecPredNode::EqConst {
                            slot,
                            val: opt_id.unwrap_or(u64::MAX),
                            invert,
                        });
                    }
                }
                (Expr::Variable(va), Expr::Variable(vb)) => {
                    if let (Some(sa), Some(sb)) = (layout.slot_of(&va.0), layout.slot_of(&vb.0)) {
                        return Ok(VecPredNode::EqVars {
                            a: sa,
                            b: sb,
                            invert,
                        });
                    }
                }
                _ => {}
            }
            VecPredNode::OpaqueFallback(expr_may_static_error(expr))
        }
        Expr::Lt(a, b) | Expr::Le(a, b) | Expr::Gt(a, b) | Expr::Ge(a, b) => {
            let (op, rev_op) = match expr {
                Expr::Lt(..) => (CmpOp::Lt, CmpOp::Gt),
                Expr::Le(..) => (CmpOp::Le, CmpOp::Ge),
                Expr::Gt(..) => (CmpOp::Gt, CmpOp::Lt),
                _ => (CmpOp::Ge, CmpOp::Le),
            };
            let check_ord = |id: u64| {
                is_inline_term_id(id)
                    && matches!(
                        term_id_top_nibble(id),
                        INLINE_TAG_INTEGER | INLINE_TAG_DECIMAL | INLINE_TAG_DATETIME
                    )
            };
            match (a.as_ref(), b.as_ref()) {
                (Expr::Variable(v), Expr::Term(t)) => {
                    if let (Some(slot), Some(Some(id))) =
                        (layout.slot_of(&v.0), term_to_native_const_id(t, handle)?)
                    {
                        if check_ord(id) {
                            return Ok(VecPredNode::OrdConst { slot, op, val: id });
                        }
                    }
                }
                (Expr::Term(t), Expr::Variable(v)) => {
                    if let (Some(slot), Some(Some(id))) =
                        (layout.slot_of(&v.0), term_to_native_const_id(t, handle)?)
                    {
                        if check_ord(id) {
                            return Ok(VecPredNode::OrdConst {
                                slot,
                                op: rev_op,
                                val: id,
                            });
                        }
                    }
                }
                _ => {}
            }
            VecPredNode::OpaqueFallback(expr_may_static_error(expr))
        }
        Expr::FunctionCall { iri, args } => match (iri.0.as_str(), args.as_slice()) {
            ("BOUND", [Expr::Variable(v)]) => layout
                .slot_of(&v.0)
                .map_or(VecPredNode::OpaqueFallback(false), VecPredNode::Bound),
            ("ISIRI" | "ISURI", [Expr::Variable(v)]) => layout
                .slot_of(&v.0)
                .map_or(VecPredNode::OpaqueFallback(false), |s| {
                    VecPredNode::TypeCheck(s, TypeKind::Iri)
                }),
            ("ISBLANK", [Expr::Variable(v)]) => layout
                .slot_of(&v.0)
                .map_or(VecPredNode::OpaqueFallback(false), |s| {
                    VecPredNode::TypeCheck(s, TypeKind::Blank)
                }),
            ("ISLITERAL", [Expr::Variable(v)]) => layout
                .slot_of(&v.0)
                .map_or(VecPredNode::OpaqueFallback(false), |s| {
                    VecPredNode::TypeCheck(s, TypeKind::Literal)
                }),
            ("ISTRIPLE", [Expr::Variable(v)]) => layout
                .slot_of(&v.0)
                .map_or(VecPredNode::OpaqueFallback(false), |s| {
                    VecPredNode::TypeCheck(s, TypeKind::Triple)
                }),
            ("IN" | "NOT_IN", [Expr::Variable(v), rest @ ..]) => {
                if let Some(slot) = layout.slot_of(&v.0) {
                    let (mut set, mut ok, mut saw_dict, mut tag_opt) =
                        (Vec::new(), true, false, None);
                    for item in rest {
                        let Expr::Term(t) = item else {
                            ok = false;
                            break;
                        };
                        let Some(opt_id) = term_to_native_const_id(t, handle)? else {
                            ok = false;
                            break;
                        };
                        if let Some(id) = opt_id {
                            if is_inline_term_id(id) {
                                let tn = term_id_top_nibble(id);
                                if tag_opt.is_some_and(|p| p != tn) {
                                    ok = false;
                                    break;
                                }
                                tag_opt = Some(tn);
                            } else {
                                saw_dict = true;
                            }
                            if saw_dict && tag_opt.is_some() {
                                ok = false;
                                break;
                            }
                            set.push(id);
                        } else {
                            saw_dict = true;
                            if tag_opt.is_some() {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if ok && !(saw_dict && tag_opt.is_some()) {
                        set.sort_unstable();
                        set.dedup();
                        return Ok(VecPredNode::InConsts {
                            slot,
                            set,
                            all_simple_dict: saw_dict || tag_opt.is_none(),
                            only_tag: tag_opt,
                            invert: iri.0.as_str() == "NOT_IN",
                        });
                    }
                }
                VecPredNode::OpaqueFallback(expr_may_static_error(expr))
            }
            _ => VecPredNode::OpaqueFallback(expr_may_static_error(expr)),
        },
        _ => VecPredNode::OpaqueFallback(expr_may_static_error(expr)),
    };
    Ok(node)
}

#[inline]
pub(super) fn mask_and_not(a: &[u64; MASK_WORDS], b: &[u64; MASK_WORDS]) -> [u64; MASK_WORDS] {
    std::array::from_fn(|i| a[i] & !b[i])
}
#[inline]
pub(super) fn mask_or(a: &[u64; MASK_WORDS], b: &[u64; MASK_WORDS]) -> [u64; MASK_WORDS] {
    std::array::from_fn(|i| a[i] | b[i])
}
#[inline]
pub(super) fn mask_and(a: &[u64; MASK_WORDS], b: &[u64; MASK_WORDS]) -> [u64; MASK_WORDS] {
    std::array::from_fn(|i| a[i] & b[i])
}

#[inline]
pub(super) fn pure_domain_mask_for_const(
    col: &[u64],
    c: u64,
    len: usize,
) -> ([u64; MASK_WORDS], [u64; MASK_WORDS]) {
    let not_zero = not_unbound_mask(col, len);
    let unbound = mask_and_not(&tail_mask(len), &not_zero);
    let dict_part = mask_and(&not_zero, &cmp_lt_u64_const(col, SIMPLE_DICT_UPPER, len));
    let ge_inline = cmp_ge_u64_const(col, INLINE_NON_DBL_MIN, len);
    let lt_inline_end = cmp_lt_u64_const(col, INLINE_END, len);
    let inline_all = mask_and(&ge_inline, &lt_inline_end);
    let is_dbl = mask_and(
        &cmp_ge_u64_const(col, INLINE_DBL_BASE, len),
        &cmp_lt_u64_const(col, INLINE_DBL_END, len),
    );
    let inline_non_dbl = mask_and_not(&inline_all, &is_dbl);

    let pure_ok = if c == u64::MAX
        || is_simple_dict_id(c)
        || matches!(
            term_id_top_nibble(c),
            INLINE_TAG_BOOLEAN | INLINE_TAG_DATETIME
        ) {
        mask_or(&dict_part, &inline_non_dbl)
    } else {
        let tn = term_id_top_nibble(c);
        let same_tn = mask_and(
            &cmp_ge_u64_const(col, (tn as u64) << 60, len),
            &cmp_lt_u64_const(col, ((tn as u64) + 1) << 60, len),
        );
        let bool_only = mask_and(
            &ge_inline,
            &cmp_lt_u64_const(col, ((INLINE_TAG_BOOLEAN as u64) + 1) << 60, len),
        );
        let dt_only = mask_and(
            &cmp_ge_u64_const(col, (INLINE_TAG_DATETIME as u64) << 60, len),
            &lt_inline_end,
        );
        mask_or(
            &mask_or(&dict_part, &same_tn),
            &mask_or(&bool_only, &dt_only),
        )
    };
    (unbound, pure_ok)
}

impl VecPredicate {
    pub(crate) fn compile(
        expr: &Expr,
        layout: &VarLayout,
        handle: Option<&dyn NativeReadHandle>,
    ) -> Result<Self, ExprError> {
        if let Some(h) = handle {
            precheck_handle_const_terms(expr, h)?;
        }
        let root = compile_node(expr, layout, handle)?;
        let worker_safe = root.is_pure_without_fallback_node();
        Ok(Self {
            expr: expr.clone(),
            root,
            worker_safe,
        })
    }

    #[inline]
    pub(crate) fn is_worker_safe(&self) -> bool {
        self.worker_safe
    }

    pub(crate) fn is_strictly_zero_fallback(&self) -> bool {
        fn ok(n: &VecPredNode) -> bool {
            match n {
                VecPredNode::ConstBool(_) | VecPredNode::Bound(_) | VecPredNode::TypeCheck(..) => {
                    true
                }
                VecPredNode::Not(i) => ok(i),
                VecPredNode::And(a, b, false, false) | VecPredNode::Or(a, b, false, false) => {
                    ok(a) && ok(b)
                }
                _ => false,
            }
        }
        ok(&self.root)
    }
}
