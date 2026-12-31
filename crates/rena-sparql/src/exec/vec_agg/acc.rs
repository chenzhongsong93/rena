//! `#155` `VecAgg` 累加器并行喂入、批级 `0xF`/`@lang` 守卫与无分组纯规约合并

use crate::error::ExprError;
use crate::exec::guard::{estimate_term_bytes, QueryMemoryLease};
use crate::exec::physical::{cmp_terms, exact_of, probe_num, term_has_lang, NumFamily, NumProbe};
use crate::exec::slot::{slot_val_needs_canon_lookup, CanonLangKey, SlotVal};
use crate::exec::stream::{try_inline_num, AggAcc};
use crate::exec::vec_batch::ColumnBatch;
use rena_rdf::inline_term::decode_inline_term_id;
use rena_rdf::term::Term;
use rena_storage::NativeReadHandle;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU64;

#[inline]
pub(super) fn mix_hash_u64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
pub(super) fn decode_with_handle(
    raw: u64,
    handle: &dyn NativeReadHandle,
    cache: &mut HashMap<u64, Term>,
) -> Result<Term, ExprError> {
    if SlotVal(raw).is_inline() {
        return decode_inline_term_id(raw).map_err(|e| ExprError::Storage(e.to_string()));
    }
    if let Some(t) = cache.get(&raw) {
        return Ok(t.clone());
    }
    let t = handle
        .decode_term_id(raw)
        .map_err(ExprError::from_storage)?
        .ok_or_else(|| ExprError::Storage(format!("missing dictionary TermId {raw:#x}")))?;
    if cache.len() < 4096 {
        cache.insert(raw, t.clone());
    }
    Ok(t)
}

pub(super) fn wave_needs_parent_fallback(
    wave: &[ColumnBatch],
    active_slots: &[usize],
    handle: Option<&dyn NativeReadHandle>,
) -> Result<bool, ExprError> {
    for b in wave {
        if b.any_ephemeral_in_cols(active_slots) {
            return Ok(true);
        }
    }
    let Some(h) = handle else {
        return Ok(true);
    };
    let mut checked_non_lang = HashSet::new();
    for b in wave {
        for &slot in active_slots {
            if let Some(col) = b.cols.get(slot) {
                let mut hit_lang = false;
                let mut err: Option<ExprError> = None;
                b.sel.for_each_idx(|phys| {
                    if hit_lang || err.is_some() {
                        return;
                    }
                    let raw = col.0[phys];
                    let sv = SlotVal(raw);
                    if !sv.is_unbound()
                        && slot_val_needs_canon_lookup(sv)
                        && !checked_non_lang.contains(&raw)
                    {
                        match h.decode_term_id(raw).map_err(ExprError::from_storage) {
                            Ok(Some(term)) => {
                                if term_has_lang(&term) {
                                    hit_lang = true;
                                } else {
                                    checked_non_lang.insert(raw);
                                }
                            }
                            Ok(None) => {
                                err = Some(ExprError::Storage(format!(
                                    "missing dictionary TermId {raw:#x}"
                                )))
                            }
                            Err(e) => err = Some(e),
                        }
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
                if hit_lang {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

pub(super) fn feed_acc_with_handle(
    acc: &mut AggAcc,
    val_opt: Option<SlotVal>,
    handle: &dyn NativeReadHandle,
    dec: &mut HashMap<u64, Term>,
    lease: Option<&QueryMemoryLease>,
    charged: &AtomicU64,
) -> Result<(), ExprError> {
    let do_charge = |delta: u64| -> Result<(), ExprError> {
        if let Some(l) = lease {
            if delta > 0 {
                l.charge(delta)?;
                charged.fetch_add(delta, std::sync::atomic::Ordering::SeqCst);
            }
        }
        Ok(())
    };
    match acc {
        AggAcc::CountStar(c) => *c = c.saturating_add(1),
        AggAcc::CountExpr {
            distinct,
            count,
            seen,
            ..
        } => {
            let Some(v) = val_opt.filter(|v| !v.is_unbound()) else {
                return Ok(());
            };
            if *distinct {
                if seen
                    .as_mut()
                    .expect("seen")
                    .insert(CanonLangKey::Direct(v.0))
                {
                    do_charge(24)?;
                    *count = count.saturating_add(1);
                }
            } else {
                *count = count.saturating_add(1);
            }
        }
        AggAcc::Sum {
            distinct,
            seen,
            count,
            max_fam,
            exact_acc,
            f64_acc,
            poisoned,
            ..
        } => {
            let Some(v) = val_opt.filter(|v| !v.is_unbound()) else {
                return Ok(());
            };
            if *distinct {
                if !seen
                    .as_mut()
                    .expect("seen")
                    .insert(CanonLangKey::Direct(v.0))
                {
                    return Ok(());
                }
                do_charge(24)?;
            }
            if *poisoned {
                return Ok(());
            }
            let num = if let Some(n) = try_inline_num(v) {
                n
            } else {
                let t = decode_with_handle(v.0, handle, dec)?;
                match probe_num(&t) {
                    NumProbe::Num(n) => n,
                    _ => {
                        *poisoned = true;
                        return Ok(());
                    }
                }
            };
            *count += 1;
            if num.family > *max_fam {
                *max_fam = num.family;
            }
            *f64_acc += num.value.as_f64();
            if num.family != NumFamily::Dbl && *max_fam != NumFamily::Dbl {
                *exact_acc = exact_acc.clone().add(exact_of(&num.value));
            }
        }
        AggAcc::Avg {
            distinct,
            seen,
            count,
            has_dbl,
            exact_acc,
            f64_acc,
            poisoned,
            ..
        } => {
            let Some(v) = val_opt.filter(|v| !v.is_unbound()) else {
                return Ok(());
            };
            if *distinct {
                if !seen
                    .as_mut()
                    .expect("seen")
                    .insert(CanonLangKey::Direct(v.0))
                {
                    return Ok(());
                }
                do_charge(24)?;
            }
            if *poisoned {
                return Ok(());
            }
            let num = if let Some(n) = try_inline_num(v) {
                n
            } else {
                let t = decode_with_handle(v.0, handle, dec)?;
                match probe_num(&t) {
                    NumProbe::Num(n) => n,
                    _ => {
                        *poisoned = true;
                        return Ok(());
                    }
                }
            };
            *count += 1;
            if num.family == NumFamily::Dbl {
                *has_dbl = true;
            }
            *f64_acc += num.value.as_f64();
            if !*has_dbl {
                *exact_acc = exact_acc.clone().add(exact_of(&num.value));
            }
        }
        AggAcc::MinMax { is_min, best, .. } => {
            let Some(v) = val_opt.filter(|v| !v.is_unbound()) else {
                return Ok(());
            };
            match best {
                None => *best = Some((v, None)),
                Some((cur_v, cur_term_opt)) => {
                    let cand_t = decode_with_handle(v.0, handle, dec)?;
                    let best_t = match cur_term_opt {
                        Some(t) => t,
                        None => {
                            let bt = decode_with_handle(cur_v.0, handle, dec)?;
                            do_charge(estimate_term_bytes(&bt).saturating_add(16))?;
                            cur_term_opt.insert(bt)
                        }
                    };
                    let ord = cmp_terms(&cand_t, best_t).unwrap_or(std::cmp::Ordering::Equal);
                    if if *is_min {
                        ord == std::cmp::Ordering::Less
                    } else {
                        ord == std::cmp::Ordering::Greater
                    } {
                        *cur_v = v;
                        *cur_term_opt = Some(cand_t);
                    }
                }
            }
        }
        AggAcc::GroupConcat {
            distinct,
            sep,
            seen,
            buf,
            any,
            ..
        } => {
            let Some(v) = val_opt.filter(|v| !v.is_unbound()) else {
                return Ok(());
            };
            if *distinct {
                if !seen
                    .as_mut()
                    .expect("seen")
                    .insert(CanonLangKey::Direct(v.0))
                {
                    return Ok(());
                }
                do_charge(24)?;
            }
            let t = decode_with_handle(v.0, handle, dec)?;
            let before = buf.len();
            if *any {
                buf.push_str(sep);
            }
            *any = true;
            match t {
                Term::Literal(l) => buf.push_str(&l.lexical),
                Term::NamedNode(n) => buf.push_str(&n.0),
                Term::BlankNode(b) => buf.push_str(&b),
                Term::Triple(_) => {}
            }
            do_charge(buf.len().saturating_sub(before) as u64)?;
        }
        AggAcc::Sample { first, .. } => {
            if first.is_none() {
                if let Some(v) = val_opt.filter(|v| !v.is_unbound()) {
                    *first = Some(v);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn merge_ungrouped_pure(
    dst: &mut AggAcc,
    src: AggAcc,
    handle: &dyn NativeReadHandle,
    dec: &mut HashMap<u64, Term>,
) -> Result<(), ExprError> {
    match (dst, src) {
        (AggAcc::CountStar(d), AggAcc::CountStar(s)) => *d = d.saturating_add(s),
        (AggAcc::CountExpr { count: d, .. }, AggAcc::CountExpr { count: s, .. }) => {
            *d = d.saturating_add(s)
        }
        (
            AggAcc::MinMax { is_min, best, .. },
            AggAcc::MinMax {
                best: Some((sv, st_opt)),
                ..
            },
        ) => match best {
            None => *best = Some((sv, st_opt)),
            Some((dv, dt_opt)) => {
                let st = match st_opt {
                    Some(t) => t,
                    None => decode_with_handle(sv.0, handle, dec)?,
                };
                let dt = match dt_opt {
                    Some(t) => t.clone(),
                    None => decode_with_handle(dv.0, handle, dec)?,
                };
                let ord = cmp_terms(&st, &dt).unwrap_or(std::cmp::Ordering::Equal);
                if if *is_min {
                    ord == std::cmp::Ordering::Less
                } else {
                    ord == std::cmp::Ordering::Greater
                } {
                    *dv = sv;
                    *dt_opt = Some(st);
                }
            }
        },
        _ => {}
    }
    Ok(())
}
