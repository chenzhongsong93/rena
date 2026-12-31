//! 确定性显式栈迭代 QuickXplain + 联合 UNSAT 自检 + 不动点留一见证 MUS 提取器（`0 HashMap/HashSet`）。

pub use crate::hypergraph_cut::{
    BottleneckAtomKey, BottleneckCutBudget, CutBudgetTrigger, RigidityTier, TruncationAbort,
};
use rena_lo_spi::explorer::MinimalityGuarantee;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// 单步一致性 / 可达性核验 Oracle（纯同步、确定性、无副作用、零依赖 `rena-lo-verify`）。
pub trait FeasibilityOracle {
    fn check_feasible(
        &mut self,
        active_indices: &BTreeSet<u32>,
    ) -> Result<Option<String>, TruncationAbort>;
}

/// 规划器层 MUS 求解结论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MusSearchVerdict {
    AllSatisfiable,
    BackgroundCoreUnsat { reason_code: String },
    VerifiedOneMinimalCut { cut_size: usize },
    TruncatedBudget(TruncationAbort),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedCutAtom {
    pub atom: BottleneckAtomKey,
    pub rigidity: RigidityTier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leave_one_out_witness_digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusExtractionOutcome {
    pub guarantee: MinimalityGuarantee,
    pub is_verified_one_minimal: bool,
    pub atoms: Vec<VerifiedCutAtom>,
    pub oracle_calls_used: usize,
    pub verdict: MusSearchVerdict,
}

enum WorkItem {
    CheckAndSplit {
        bg: BTreeSet<u32>,
        delta_non_empty: bool,
        cands: Vec<u32>,
    },
    MergeRightAfterLeft {
        base_bg: BTreeSet<u32>,
        c2: Vec<u32>,
        c1: Vec<u32>,
    },
}

fn probe_oracle(
    oracle: &mut dyn FeasibilityOracle,
    immutable_bg: &BTreeSet<u32>,
    subset: &BTreeSet<u32>,
    oracle_calls: &mut usize,
    budget: &BottleneckCutBudget,
    start: &Instant,
    remaining_work: usize,
) -> Result<Option<String>, TruncationAbort> {
    let elapsed = start.elapsed().as_millis() as u64;
    if elapsed > budget.max_elapsed_ms {
        return Err(TruncationAbort {
            trigger: CutBudgetTrigger::MaxElapsedMs,
            consumed: elapsed,
            limit: budget.max_elapsed_ms,
            remaining_work: remaining_work as u64,
        });
    }
    if *oracle_calls >= budget.max_mus_oracle_calls {
        return Err(TruncationAbort {
            trigger: CutBudgetTrigger::MaxMusOracleCalls,
            consumed: *oracle_calls as u64,
            limit: budget.max_mus_oracle_calls as u64,
            remaining_work: remaining_work as u64,
        });
    }
    *oracle_calls += 1;
    let combined: BTreeSet<u32> = immutable_bg.union(subset).copied().collect();
    let res = oracle.check_feasible(&combined)?;
    let post_elapsed = start.elapsed().as_millis() as u64;
    if post_elapsed > budget.max_elapsed_ms {
        return Err(TruncationAbort {
            trigger: CutBudgetTrigger::MaxElapsedMs,
            consumed: post_elapsed,
            limit: budget.max_elapsed_ms,
            remaining_work: remaining_work as u64,
        });
    }
    Ok(res)
}

/// 显式栈迭代 QuickXplain + 刚性背景隔离 + Step 2.5 联合 `UNSAT` 复核 + Step 3 不动点留一见证循环。
pub fn extract_deterministic_mus(
    ordered_candidates: &[(BottleneckAtomKey, RigidityTier)],
    contains_non_monotone_strata: bool,
    budget: &BottleneckCutBudget,
    oracle: &mut dyn FeasibilityOracle,
) -> MusExtractionOutcome {
    let start = Instant::now();
    let mut immutable_bg: BTreeSet<u32> = BTreeSet::new();
    let mut relaxable: Vec<u32> = Vec::new();
    for (idx, (_, rigidity)) in ordered_candidates.iter().enumerate() {
        if *rigidity == RigidityTier::ImmutableBackground {
            immutable_bg.insert(idx as u32);
        } else {
            relaxable.push(idx as u32);
        }
    }
    let full_relax: BTreeSet<u32> = relaxable.iter().copied().collect();
    let mut oracle_calls = 0usize;

    // Step 0: 检测刚性背景 B（含所有 ImmutableBackground）自身是否已 UNSAT。
    let empty_relax = BTreeSet::new();
    match probe_oracle(
        oracle,
        &immutable_bg,
        &empty_relax,
        &mut oracle_calls,
        budget,
        &start,
        relaxable.len(),
    ) {
        Err(abort) => {
            return truncated_mus_outcome(ordered_candidates, abort, &full_relax, oracle_calls)
        }
        Ok(None) => {
            return MusExtractionOutcome {
                guarantee: MinimalityGuarantee::ExactOneMinimalMus,
                is_verified_one_minimal: true,
                atoms: Vec::new(),
                oracle_calls_used: oracle_calls,
                verdict: MusSearchVerdict::BackgroundCoreUnsat {
                    reason_code: "IMMUTABLE_BACKGROUND_UNSAT".into(),
                },
            };
        }
        Ok(Some(_)) if relaxable.is_empty() => {
            return MusExtractionOutcome {
                guarantee: MinimalityGuarantee::ExactOneMinimalMus,
                is_verified_one_minimal: true,
                atoms: Vec::new(),
                oracle_calls_used: oracle_calls,
                verdict: MusSearchVerdict::AllSatisfiable,
            };
        }
        Ok(Some(_)) => {}
    }

    // Step 1: 确认全集 B ∪ U_relax 确为 UNSAT（同时作为非单调剪枝失真时的安全上界保底集）。
    match probe_oracle(
        oracle,
        &immutable_bg,
        &full_relax,
        &mut oracle_calls,
        budget,
        &start,
        relaxable.len(),
    ) {
        Err(abort) => {
            return truncated_mus_outcome(ordered_candidates, abort, &full_relax, oracle_calls)
        }
        Ok(Some(_)) => {
            return MusExtractionOutcome {
                guarantee: MinimalityGuarantee::ExactOneMinimalMus,
                is_verified_one_minimal: true,
                atoms: Vec::new(),
                oracle_calls_used: oracle_calls,
                verdict: MusSearchVerdict::AllSatisfiable,
            };
        }
        Ok(None) => {}
    }

    // Step 2: 显式工作栈执行迭代版 QuickXplain（仅在 relaxable 上切分，immutable_bg 恒常驻）。
    let mut conflict_core: BTreeSet<u32> = BTreeSet::new();
    let mut stack = vec![WorkItem::CheckAndSplit {
        bg: BTreeSet::new(),
        delta_non_empty: false,
        cands: relaxable,
    }];

    while let Some(item) = stack.pop() {
        match item {
            WorkItem::CheckAndSplit {
                bg,
                delta_non_empty,
                cands,
            } => {
                if delta_non_empty {
                    let mut upper: BTreeSet<u32> = conflict_core.union(&bg).copied().collect();
                    upper.extend(cands.iter().copied());
                    let safe_upper = if contains_non_monotone_strata {
                        &full_relax
                    } else {
                        &upper
                    };
                    match probe_oracle(
                        oracle,
                        &immutable_bg,
                        &bg,
                        &mut oracle_calls,
                        budget,
                        &start,
                        safe_upper.len(),
                    ) {
                        Err(abort) => {
                            return truncated_mus_outcome(
                                ordered_candidates,
                                abort,
                                safe_upper,
                                oracle_calls,
                            );
                        }
                        Ok(None) => continue,
                        Ok(Some(_)) => {}
                    }
                }
                if cands.len() == 1 {
                    conflict_core.insert(cands[0]);
                    continue;
                }
                if cands.is_empty() {
                    continue;
                }
                let mid = cands.len() / 2;
                let c1 = cands[..mid].to_vec();
                let c2 = cands[mid..].to_vec();
                stack.push(WorkItem::MergeRightAfterLeft {
                    base_bg: bg.clone(),
                    c2: c2.clone(),
                    c1: c1.clone(),
                });
                let mut bg_with_c1 = bg;
                bg_with_c1.extend(c1.iter().copied());
                stack.push(WorkItem::CheckAndSplit {
                    bg: bg_with_c1,
                    delta_non_empty: !c1.is_empty(),
                    cands: c2,
                });
            }
            WorkItem::MergeRightAfterLeft { base_bg, c2, c1 } => {
                let c2_set: BTreeSet<u32> = c2.into_iter().collect();
                let delta2: Vec<u32> = conflict_core.intersection(&c2_set).copied().collect();
                let mut bg_with_delta2 = base_bg;
                bg_with_delta2.extend(delta2.iter().copied());
                stack.push(WorkItem::CheckAndSplit {
                    bg: bg_with_delta2,
                    delta_non_empty: !delta2.is_empty(),
                    cands: c1,
                });
            }
        }
    }

    // Step 2.5: 强制复核候选核自身联合 UNSAT（非单调层意外变 SAT 时安全回退 full_relax）。
    let mut verified_core = conflict_core;
    let safe_core = if contains_non_monotone_strata {
        &full_relax
    } else {
        &verified_core
    };
    match probe_oracle(
        oracle,
        &immutable_bg,
        &verified_core,
        &mut oracle_calls,
        budget,
        &start,
        safe_core.len(),
    ) {
        Err(abort) => {
            return truncated_mus_outcome(ordered_candidates, abort, safe_core, oracle_calls)
        }
        Ok(Some(_)) => verified_core = full_relax,
        Ok(None) => {}
    }

    // Step 3: 不动点留一删除与全核见证重验循环（每次剔除后清空旧见证并重验整轮）。
    let mut witnesses: BTreeMap<u32, String> = BTreeMap::new();
    loop {
        witnesses.clear();
        let candidates_in_core: Vec<u32> = verified_core.iter().copied().collect();
        let mut shrunk_in_round = false;

        for idx in candidates_in_core {
            let mut without_idx = verified_core.clone();
            without_idx.remove(&idx);
            match probe_oracle(
                oracle,
                &immutable_bg,
                &without_idx,
                &mut oracle_calls,
                budget,
                &start,
                verified_core.len(),
            ) {
                Err(abort) => {
                    return truncated_mus_outcome(
                        ordered_candidates,
                        abort,
                        &verified_core,
                        oracle_calls,
                    );
                }
                Ok(Some(witness_digest)) => {
                    witnesses.insert(idx, witness_digest);
                }
                Ok(None) => {
                    verified_core = without_idx;
                    shrunk_in_round = true;
                    break;
                }
            }
        }
        if !shrunk_in_round {
            break;
        }
    }

    let atoms: Vec<VerifiedCutAtom> = verified_core
        .iter()
        .map(|&idx| {
            let (atom, rigidity) = &ordered_candidates[idx as usize];
            VerifiedCutAtom {
                atom: atom.clone(),
                rigidity: *rigidity,
                leave_one_out_witness_digest: witnesses.get(&idx).cloned(),
            }
        })
        .collect();

    let all_have_witness = !atoms.is_empty()
        && atoms
            .iter()
            .all(|a| a.leave_one_out_witness_digest.is_some());
    let guarantee = if !all_have_witness {
        MinimalityGuarantee::UpperBoundConflictCore
    } else if contains_non_monotone_strata {
        MinimalityGuarantee::BoundedEnvelopeIrreducible
    } else {
        MinimalityGuarantee::ExactOneMinimalMus
    };

    MusExtractionOutcome {
        guarantee,
        is_verified_one_minimal: all_have_witness,
        atoms,
        oracle_calls_used: oracle_calls,
        verdict: MusSearchVerdict::VerifiedOneMinimalCut {
            cut_size: verified_core.len(),
        },
    }
}

fn truncated_mus_outcome(
    ordered_candidates: &[(BottleneckAtomKey, RigidityTier)],
    abort: TruncationAbort,
    upper_core: &BTreeSet<u32>,
    oracle_calls_used: usize,
) -> MusExtractionOutcome {
    let atoms = upper_core
        .iter()
        .filter_map(|&idx| {
            let (atom, rigidity) = ordered_candidates.get(idx as usize)?;
            if *rigidity == RigidityTier::ImmutableBackground {
                None
            } else {
                Some(VerifiedCutAtom {
                    atom: atom.clone(),
                    rigidity: *rigidity,
                    leave_one_out_witness_digest: None,
                })
            }
        })
        .collect();
    MusExtractionOutcome {
        guarantee: MinimalityGuarantee::UpperBoundConflictCore,
        is_verified_one_minimal: false,
        atoms,
        oracle_calls_used,
        verdict: MusSearchVerdict::TruncatedBudget(abort),
    }
}
