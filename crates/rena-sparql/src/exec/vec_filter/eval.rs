//! `#155` `VecFilter` 行级回退与批级 SIMD 三值掩码求值

use super::{
    cross_numeric_inline, eval_type_kind, is_pure_canon_const_id, mask_and, mask_and_not, mask_or,
    pure_domain_mask_for_const, TriMask, VecPredNode, VecPredicate,
};
use crate::exec::simd_ops::{
    cmp_ge_u64_const, cmp_lt_u64_const, cmp_u64_const_mask, in_sorted_set_u64_mask,
    not_unbound_mask, CmpOp,
};
use crate::exec::slot::{SlotRow, SlotVal};
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP, MASK_WORDS};
use rena_rdf::dict::{
    is_inline_term_id, term_id_top_nibble, INLINE_TAG_DECIMAL, INLINE_TAG_INTEGER,
};

impl VecPredicate {
    pub(crate) fn eval_single_row(&self, row: &SlotRow) -> Option<bool> {
        fn eval(n: &VecPredNode, row: &SlotRow) -> Result<bool, bool> {
            match n {
                VecPredNode::ConstBool(b) => Ok(*b),
                VecPredNode::OpaqueFallback(_) => Err(false),
                VecPredNode::Bound(s) => Ok(!row.get(*s).is_unbound()),
                VecPredNode::TypeCheck(s, k) => {
                    let v = row.get(*s);
                    if v.is_unbound() {
                        Err(true)
                    } else {
                        Ok(eval_type_kind(v, *k))
                    }
                }
                VecPredNode::EqConst { slot, val, invert } => {
                    let v = row.get(*slot).0;
                    if v == 0 {
                        Err(true)
                    } else if !is_pure_canon_const_id(v) {
                        Err(false)
                    } else if *val == u64::MAX {
                        Ok(*invert)
                    } else if cross_numeric_inline(v, *val) {
                        Err(false)
                    } else {
                        Ok((v == *val) ^ *invert)
                    }
                }
                VecPredNode::EqVars { a, b, invert } => {
                    let (va, vb) = (row.get(*a).0, row.get(*b).0);
                    if va == 0 || vb == 0 {
                        Err(true)
                    } else if !is_pure_canon_const_id(va)
                        || !is_pure_canon_const_id(vb)
                        || cross_numeric_inline(va, vb)
                    {
                        Err(false)
                    } else {
                        Ok((va == vb) ^ *invert)
                    }
                }
                VecPredNode::OrdConst { slot, op, val } => {
                    let v = row.get(*slot).0;
                    if v == 0 {
                        Err(true)
                    } else if !is_inline_term_id(v)
                        || term_id_top_nibble(v) != term_id_top_nibble(*val)
                    {
                        Err(false)
                    } else {
                        Ok(match op {
                            CmpOp::Eq => v == *val,
                            CmpOp::Ne => v != *val,
                            CmpOp::Lt => v < *val,
                            CmpOp::Le => v <= *val,
                            CmpOp::Gt => v > *val,
                            CmpOp::Ge => v >= *val,
                        })
                    }
                }
                VecPredNode::InConsts {
                    slot,
                    set,
                    all_simple_dict,
                    only_tag,
                    invert,
                } => {
                    let v = row.get(*slot).0;
                    if v == 0 {
                        Err(true)
                    } else if !is_pure_canon_const_id(v)
                        || (!*all_simple_dict
                            && is_inline_term_id(v)
                            && matches!(
                                term_id_top_nibble(v),
                                INLINE_TAG_INTEGER | INLINE_TAG_DECIMAL
                            )
                            && Some(term_id_top_nibble(v)) != *only_tag)
                    {
                        Err(false)
                    } else {
                        let hit = if set.len() > 8 {
                            set.binary_search(&v).is_ok()
                        } else {
                            set.contains(&v)
                        };
                        Ok(hit ^ *invert)
                    }
                }
                VecPredNode::Not(i) => eval(i, row).map(|b| !b),
                VecPredNode::And(a, b, sa, sb) => {
                    if *sa || *sb {
                        Err(false)
                    } else {
                        match eval(a, row) {
                            Ok(false) => Ok(false),
                            ra => match (ra, eval(b, row)) {
                                (Ok(false), _) | (_, Ok(false)) => Ok(false),
                                (Ok(true), Ok(true)) => Ok(true),
                                (Err(false), _) | (_, Err(false)) => Err(false),
                                _ => Err(true),
                            },
                        }
                    }
                }
                VecPredNode::Or(a, b, sa, sb) => {
                    if *sa || *sb {
                        Err(false)
                    } else {
                        match eval(a, row) {
                            Ok(true) => Ok(true),
                            ra => match (ra, eval(b, row)) {
                                (Ok(true), _) | (_, Ok(true)) => Ok(true),
                                (Ok(false), Ok(false)) => Ok(false),
                                (Err(false), _) | (_, Err(false)) => Err(false),
                                _ => Err(true),
                            },
                        }
                    }
                }
            }
        }
        match eval(&self.root, row) {
            Ok(b) => Some(b),
            Err(true) => Some(false),
            Err(false) => None,
        }
    }

    pub(crate) fn eval_batch(&self, batch: &ColumnBatch) -> TriMask {
        let act = batch.sel.to_active_mask();
        Self::eval_node(&self.root, batch, &act)
    }

    fn eval_node(node: &VecPredNode, batch: &ColumnBatch, act: &[u64; MASK_WORDS]) -> TriMask {
        let (len, zero) = (batch.len.min(BATCH_CAP), [0u64; MASK_WORDS]);
        match node {
            VecPredNode::ConstBool(b) => TriMask {
                true_bits: if *b { *act } else { zero },
                value_err_bits: zero,
                fallback_bits: zero,
            },
            VecPredNode::OpaqueFallback(_) => TriMask {
                true_bits: zero,
                value_err_bits: zero,
                fallback_bits: *act,
            },
            VecPredNode::Bound(slot) => {
                let Some(col) = batch.cols.get(*slot) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: zero,
                        fallback_bits: zero,
                    };
                };
                TriMask {
                    true_bits: mask_and(&not_unbound_mask(col.as_slice(len), len), act),
                    value_err_bits: zero,
                    fallback_bits: zero,
                }
            }
            VecPredNode::TypeCheck(slot, kind) => {
                let Some(col) = batch.cols.get(*slot) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: *act,
                        fallback_bits: zero,
                    };
                };
                let (mut t, mut err) = (zero, zero);
                batch.sel.for_each_idx(|i| {
                    let v = SlotVal(col.0[i]);
                    if v.is_unbound() {
                        err[i >> 6] |= 1u64 << (i & 63);
                    } else if eval_type_kind(v, *kind) {
                        t[i >> 6] |= 1u64 << (i & 63);
                    }
                });
                TriMask {
                    true_bits: mask_and(&t, act),
                    value_err_bits: mask_and(&err, act),
                    fallback_bits: zero,
                }
            }
            VecPredNode::EqConst { slot, val, invert } => {
                let Some(col) = batch.cols.get(*slot) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: *act,
                        fallback_bits: zero,
                    };
                };
                let slice = col.as_slice(len);
                let (unbound, pure_ok) = pure_domain_mask_for_const(slice, *val, len);
                let cmp = if *val == u64::MAX {
                    if *invert {
                        pure_ok
                    } else {
                        zero
                    }
                } else {
                    mask_and(
                        &cmp_u64_const_mask(
                            if *invert { CmpOp::Ne } else { CmpOp::Eq },
                            slice,
                            *val,
                            len,
                        ),
                        &pure_ok,
                    )
                };
                TriMask {
                    true_bits: mask_and(&cmp, act),
                    value_err_bits: mask_and(&unbound, act),
                    fallback_bits: mask_and_not(act, &mask_or(&unbound, &pure_ok)),
                }
            }
            VecPredNode::EqVars { a, b, invert } => {
                let (Some(ca), Some(cb)) = (batch.cols.get(*a), batch.cols.get(*b)) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: *act,
                        fallback_bits: zero,
                    };
                };
                let (mut t, mut err, mut fb) = (zero, zero, zero);
                batch.sel.for_each_idx(|i| {
                    let (va, vb) = (ca.0[i], cb.0[i]);
                    if va == 0 || vb == 0 {
                        err[i >> 6] |= 1u64 << (i & 63);
                    } else if !is_pure_canon_const_id(va)
                        || !is_pure_canon_const_id(vb)
                        || cross_numeric_inline(va, vb)
                    {
                        fb[i >> 6] |= 1u64 << (i & 63);
                    } else if (va == vb) ^ *invert {
                        t[i >> 6] |= 1u64 << (i & 63);
                    }
                });
                TriMask {
                    true_bits: mask_and(&t, act),
                    value_err_bits: mask_and(&err, act),
                    fallback_bits: mask_and(&fb, act),
                }
            }
            VecPredNode::OrdConst { slot, op, val } => {
                let Some(col) = batch.cols.get(*slot) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: *act,
                        fallback_bits: zero,
                    };
                };
                let slice = col.as_slice(len);
                let unbound = mask_and_not(act, &not_unbound_mask(slice, len));
                let tn = term_id_top_nibble(*val);
                let same_tn = mask_and(
                    &cmp_ge_u64_const(slice, (tn as u64) << 60, len),
                    &cmp_lt_u64_const(slice, ((tn as u64) + 1) << 60, len),
                );
                TriMask {
                    true_bits: mask_and(
                        &mask_and(&cmp_u64_const_mask(*op, slice, *val, len), &same_tn),
                        act,
                    ),
                    value_err_bits: mask_and(&unbound, act),
                    fallback_bits: mask_and_not(act, &mask_or(&unbound, &same_tn)),
                }
            }
            VecPredNode::InConsts {
                slot,
                set,
                all_simple_dict,
                only_tag,
                invert,
            } => {
                let Some(col) = batch.cols.get(*slot) else {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: *act,
                        fallback_bits: zero,
                    };
                };
                let slice = col.as_slice(len);
                let (unbound, pure_ok) = pure_domain_mask_for_const(
                    slice,
                    if *all_simple_dict {
                        u64::MAX
                    } else {
                        (only_tag.unwrap_or(INLINE_TAG_INTEGER) as u64) << 60
                    },
                    len,
                );
                let eval_act = mask_and(act, &pure_ok);
                let hits = in_sorted_set_u64_mask(slice, &eval_act, len, set);
                let matched = if *invert {
                    mask_and_not(&pure_ok, &hits)
                } else {
                    hits
                };
                TriMask {
                    true_bits: mask_and(&matched, act),
                    value_err_bits: mask_and(&unbound, act),
                    fallback_bits: mask_and_not(act, &mask_or(&unbound, &pure_ok)),
                }
            }
            VecPredNode::Not(inner) => {
                let im = Self::eval_node(inner, batch, act);
                TriMask {
                    true_bits: mask_and_not(
                        act,
                        &mask_or(
                            &im.true_bits,
                            &mask_or(&im.value_err_bits, &im.fallback_bits),
                        ),
                    ),
                    value_err_bits: im.value_err_bits,
                    fallback_bits: im.fallback_bits,
                }
            }
            VecPredNode::And(a, b, sa, sb) => {
                if *sa || *sb {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: zero,
                        fallback_bits: *act,
                    };
                }
                let ma = Self::eval_node(a, batch, act);
                let fa = mask_and_not(
                    act,
                    &mask_or(
                        &ma.true_bits,
                        &mask_or(&ma.value_err_bits, &ma.fallback_bits),
                    ),
                );
                // Minor-02：`act_b` 保留 `true | value_err | fallback`，仅排除已证假 `fa`
                let act_b = mask_and_not(act, &fa);
                if act_b == zero {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: zero,
                        fallback_bits: zero,
                    };
                }
                let mb = Self::eval_node(b, batch, &act_b);
                let fb = mask_and_not(
                    &act_b,
                    &mask_or(
                        &mb.true_bits,
                        &mask_or(&mb.value_err_bits, &mb.fallback_bits),
                    ),
                );
                let known_false = mask_or(&fa, &fb);
                let fall =
                    mask_and_not(&mask_or(&ma.fallback_bits, &mb.fallback_bits), &known_false);
                TriMask {
                    true_bits: mask_and_not(&mask_and(&ma.true_bits, &mb.true_bits), &fall),
                    value_err_bits: mask_and_not(
                        &mask_or(&ma.value_err_bits, &mb.value_err_bits),
                        &mask_or(&known_false, &fall),
                    ),
                    fallback_bits: fall,
                }
            }
            VecPredNode::Or(a, b, sa, sb) => {
                if *sa || *sb {
                    return TriMask {
                        true_bits: zero,
                        value_err_bits: zero,
                        fallback_bits: *act,
                    };
                }
                let ma = Self::eval_node(a, batch, act);
                // Minor-02：`act_b` 保留 `false | value_err | fallback`，仅排除已证真 `ma.true_bits`
                let act_b = mask_and_not(act, &ma.true_bits);
                if act_b == zero {
                    return TriMask {
                        true_bits: ma.true_bits,
                        value_err_bits: zero,
                        fallback_bits: zero,
                    };
                }
                let mb = Self::eval_node(b, batch, &act_b);
                let known_true = mask_or(&ma.true_bits, &mb.true_bits);
                let fall =
                    mask_and_not(&mask_or(&ma.fallback_bits, &mb.fallback_bits), &known_true);
                TriMask {
                    true_bits: known_true,
                    value_err_bits: mask_and_not(
                        &mask_or(&ma.value_err_bits, &mb.value_err_bits),
                        &mask_or(&known_true, &fall),
                    ),
                    fallback_bits: fall,
                }
            }
        }
    }
}
