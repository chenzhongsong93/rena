//! scenario CoW 库面——命名图 scenario 隔离假设分析的纯函数核（批 CE，
//! P3 #11 回拉⑥；spec §0 表 P3 #11 行「CoW 分叉 + 三方合并回主图」）。
//!
//! ## 裁决落点（任务书授权）：合并算法归 **rena-action**
//!
//! rena-owl 的 EC 面（ec/ 区间物化）是「读侧叠加」消费方；diff/三方合并是
//! 通用 quad 集代数，与 Action 的 EditSet IR 同族（净编辑集 → 单事务应用
//! 管线已有先例），落本 crate 零新依赖（只用 rena-rdf 类型）。HTTP 端点面
//! （/scenario 合并 + /ec/intervals?scenario= 叠加读）归主会话收口挂线。
//!
//! ## 语义钉版（spec §0 表 + 任务书）
//!
//! - **scenario_diff(base, scenario)**：净差集——adds = scenario 有而 base
//!   无；dels = base 有而 scenario 无（集合语义，quad 含图名 g 参与判等）；
//! - **three_way_merge(base_at_fork, base_now, scenario)**：
//!   - 净新增 = scenario 有而 fork 基线无（scenario 侧 adds）；
//!   - **冲突 = base_now 相对 fork 变了（增或删）且 scenario 也改同一
//!     quad**（任务书原文口径——quad 粒度 conservative fail-closed：双侧
//!     同删/同增亦报冲突，不静默合并，409 清单决策留人）；
//!   - 无冲突 → MergePlan{adds, dels} = 把 scenario 相对 fork 的净编辑
//!     **应用到 base_now 之上**（base 侧 fork 后演进原样保留——dels 只含
//!     scenario 删且 base_now 仍在的 quad；adds 只含 scenario 增且
//!     base_now 仍缺的 quad——幂等应用语义）。
//!
//! 纯函数零 IO；输入序无关（内部集合归一 + 输出按 (g,s,p,o) 字典序确定性）。

use rena_rdf::term::Quad;
use std::collections::HashSet;
use std::convert::Infallible;

const CHECK_BATCH: usize = 1024;

fn infallible<T>(result: Result<T, Infallible>) -> T {
    match result {
        Ok(value) => value,
        Err(never) => match never {},
    }
}
fn unchecked() -> Result<(), Infallible> {
    Ok(())
}

fn norm_checked<E>(
    quads: &[Quad],
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<HashSet<Quad>, E> {
    let mut set = HashSet::with_capacity(quads.len());
    for (i, q) in quads.iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        set.insert(q.clone());
    }
    check()?;
    Ok(set)
}

/// Sort bounded chunks of indices, then merge with checkpoints. Moving the
/// final permutation avoids cloning quad payloads on each merge-sort pass.
fn sort_checked<T, E>(
    items: &mut Vec<T>,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<(), E> {
    check()?;
    let mut order = Vec::with_capacity(items.len());
    for i in 0..items.len() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        order.push(i);
    }
    for chunk in order.chunks_mut(CHECK_BATCH) {
        check()?;
        chunk.sort_unstable_by(|a, b| compare(&items[*a], &items[*b]));
    }
    let mut width = CHECK_BATCH;
    let mut scratch = Vec::with_capacity(order.len());
    while width < order.len() {
        scratch.clear();
        for start in (0..order.len()).step_by(width * 2) {
            let mid = (start + width).min(order.len());
            let end = (mid + width).min(order.len());
            let (mut left, mut right) = (start, mid);
            while left < mid || right < end {
                if scratch.len() % CHECK_BATCH == 0 {
                    check()?;
                }
                if right == end
                    || (left < mid && compare(&items[order[left]], &items[order[right]]).is_le())
                {
                    scratch.push(order[left]);
                    left += 1;
                } else {
                    scratch.push(order[right]);
                    right += 1;
                }
            }
        }
        std::mem::swap(&mut order, &mut scratch);
        width *= 2;
    }
    let mut slots = Vec::with_capacity(items.len());
    for (i, item) in std::mem::take(items).into_iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        slots.push(Some(item));
    }
    for (i, index) in order.into_iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        items.push(
            slots[index]
                .take()
                .expect("sort permutation contains each index once"),
        );
    }
    check()
}

fn quad_cmp(a: &Quad, b: &Quad) -> std::cmp::Ordering {
    (&a.g, &a.s, &a.p, &a.o).cmp(&(&b.g, &b.s, &b.p, &b.o))
}

fn diff_sorted_checked<E>(
    a: &HashSet<Quad>,
    b: &HashSet<Quad>,
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<Vec<Quad>, E> {
    let mut out = Vec::new();
    // Check before membership filtering, including when every row is discarded.
    for (i, q) in a.iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        if !b.contains(q) {
            out.push(q.clone());
        }
    }
    sort_checked(&mut out, quad_cmp, check)?;
    Ok(out)
}

/// Deterministic net difference between two graph states.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ScenarioDiff {
    pub adds: Vec<Quad>,
    pub dels: Vec<Quad>,
}

pub fn scenario_diff(base: &[Quad], scenario: &[Quad]) -> ScenarioDiff {
    infallible(scenario_diff_checked(base, scenario, &mut unchecked))
}

/// Fallible checkpoint form of the public deterministic diff.
pub fn scenario_diff_checked<E>(
    base: &[Quad],
    scenario: &[Quad],
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<ScenarioDiff, E> {
    let base = norm_checked(base, check)?;
    let scenario = norm_checked(scenario, check)?;
    Ok(ScenarioDiff {
        adds: diff_sorted_checked(&scenario, &base, check)?,
        dels: diff_sorted_checked(&base, &scenario, check)?,
    })
}

/// Effective CoW state E=(B-D) union A. Callers normalize graph identity.
pub fn effective_scenario(base: &[Quad], adds: &[Quad], deletes: &[Quad]) -> Vec<Quad> {
    infallible(effective_scenario_checked(
        base,
        adds,
        deletes,
        &mut unchecked,
    ))
}

/// Fallible checkpoint form of the same effective-state operation.
pub fn effective_scenario_checked<E>(
    base: &[Quad],
    adds: &[Quad],
    deletes: &[Quad],
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<Vec<Quad>, E> {
    let mut effective = norm_checked(base, check)?;
    for (i, quad) in deletes.iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        effective.remove(quad);
    }
    for (i, quad) in adds.iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        effective.insert(quad.clone());
    }
    let mut out = Vec::with_capacity(effective.len());
    for (i, quad) in effective.into_iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        out.push(quad);
    }
    sort_checked(&mut out, quad_cmp, check)?;
    Ok(out)
}

/// Net edits applied to the current base, preserving independent base changes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergePlan {
    pub adds: Vec<Quad>,
    pub dels: Vec<Quad>,
}

/// Conservative conflict: both branches changed the same quad.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeConflict {
    pub quad: Quad,
    pub base_added: bool,
    pub scenario_added: bool,
}

pub fn three_way_merge(
    base_at_fork: &[Quad],
    base_now: &[Quad],
    scenario: &[Quad],
) -> Result<MergePlan, Vec<MergeConflict>> {
    infallible(three_way_merge_checked(
        base_at_fork,
        base_now,
        scenario,
        &mut unchecked,
    ))
}

/// Outer error is cancellation/resource failure; inner error is the unchanged
/// public quad-level conservative merge conflict contract.
pub fn three_way_merge_checked<E>(
    base_at_fork: &[Quad],
    base_now: &[Quad],
    scenario: &[Quad],
    check: &mut impl FnMut() -> Result<(), E>,
) -> Result<Result<MergePlan, Vec<MergeConflict>>, E> {
    let now = norm_checked(base_now, check)?;
    let s_diff = scenario_diff_checked(base_at_fork, scenario, check)?;
    let b_diff = scenario_diff_checked(base_at_fork, base_now, check)?;
    let s_adds = norm_checked(&s_diff.adds, check)?;
    let s_dels = norm_checked(&s_diff.dels, check)?;
    let b_adds = norm_checked(&b_diff.adds, check)?;
    let b_dels = norm_checked(&b_diff.dels, check)?;
    let mut conflicts = Vec::new();
    for (changes, scenario_added) in [(&s_adds, true), (&s_dels, false)] {
        for (i, q) in changes.iter().enumerate() {
            if i % CHECK_BATCH == 0 {
                check()?;
            }
            for (base_changes, base_added) in [(&b_adds, true), (&b_dels, false)] {
                if base_changes.contains(q) {
                    conflicts.push(MergeConflict {
                        quad: q.clone(),
                        base_added,
                        scenario_added,
                    });
                }
            }
        }
    }
    if !conflicts.is_empty() {
        sort_checked(&mut conflicts, |a, b| quad_cmp(&a.quad, &b.quad), check)?;
        return Ok(Err(conflicts));
    }
    let adds = diff_sorted_checked(&s_adds, &now, check)?;
    let mut dels = Vec::new();
    for (i, q) in s_dels.iter().enumerate() {
        if i % CHECK_BATCH == 0 {
            check()?;
        }
        if now.contains(q) {
            dels.push(q.clone());
        }
    }
    sort_checked(&mut dels, quad_cmp, check)?;
    Ok(Ok(MergePlan { adds, dels }))
}

#[cfg(test)]
mod checked_tests {
    use super::*;
    use std::cell::Cell;

    fn data(n: usize) -> Vec<Quad> {
        (0..n)
            .map(|i| {
                Quad::triple(
                    rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(format!(
                        "urn:s:{i}"
                    ))),
                    rena_rdf::term::NamedNode::new("urn:p"),
                    rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new("urn:o")),
                )
            })
            .collect()
    }

    #[test]
    fn checked_set_stages_abort_from_real_callbacks() {
        let quads = data(8193);
        let mut calls = 0;
        let mut stop = || {
            calls += 1;
            if calls == 3 {
                Err("cancel")
            } else {
                Ok(())
            }
        };
        assert_eq!(
            effective_scenario_checked(&quads, &[], &[], &mut stop),
            Err("cancel")
        );
        assert_eq!(calls, 3);
        let mut calls = 0;
        assert_eq!(
            scenario_diff_checked(&quads, &quads, &mut || {
                calls += 1;
                if calls == 12 {
                    Err("cancel")
                } else {
                    Ok(())
                }
            }),
            Err("cancel")
        );
        let mut calls = 0;
        assert_eq!(
            three_way_merge_checked(&quads, &quads, &quads, &mut || {
                calls += 1;
                if calls == 20 {
                    Err("cancel")
                } else {
                    Ok(())
                }
            }),
            Err("cancel")
        );
    }

    #[test]
    fn checked_sort_can_abort_during_merge_pass_and_preserves_order_when_complete() {
        let mut values: Vec<_> = (0..4097).rev().collect();
        let compared = Cell::new(0);
        let result = sort_checked(
            &mut values,
            |a, b| {
                compared.set(compared.get() + 1);
                a.cmp(b)
            },
            &mut || {
                if compared.get() > 4097 {
                    Err("cancel merge pass")
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("cancel merge pass"));
        assert!(compared.get() < 8194);
        for len in [0, 1, 1023, 1024, 1025, 4097] {
            let mut values: Vec<_> = (0..len).rev().map(|i| i / 3).collect();
            let mut expected = values.clone();
            expected.sort();
            sort_checked(&mut values, Ord::cmp, &mut || Ok::<_, ()>(())).unwrap();
            assert_eq!(values, expected);
        }
    }
}
