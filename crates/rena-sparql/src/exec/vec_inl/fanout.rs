//! Issue `#213` (`RENA-QUERY-I213-02`)：`VecInlStream` 锁解耦根批次驱动与无死锁单层中段扇出并行。

use super::probe::{decode_id_cached, populate_matched_chunk, process_stage_slice};
use super::{CursorSlot, ReadyBatch, StagePlan};
use crate::error::ExprError;
use crate::exec::guard::QueryMemoryLease;
use crate::exec::morsel::{self, worker_checkpoint, MorselPool};
use crate::exec::physical::canonical_term_for_key;
use crate::exec::slot::{slot_val_needs_canon_lookup, SlotVal};
use crate::exec::vec_batch::{ColumnBatch, BATCH_CAP};
use rena_rdf::term::Term;
use rena_storage::MORSEL_BATCH_CAP;
use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(test)]
static FANOUT_PARALLEL_HITS: AtomicUsize = AtomicUsize::new(0);

pub(super) struct SingleWaveScratch {
    pub(super) l1: HashMap<u64, Term>,
    pub(super) buf: Box<[(u64, u32, u64); MORSEL_BATCH_CAP]>,
    pub(super) batch: ColumnBatch,
}

/// 仅围绕 `exhausted` 检测与 `fill_batch` 短持 `CursorSlot` 锁，随即释放再进入扇出处理。
/// 返回该 cursor 是否已耗尽（`exhausted`）。
#[allow(clippy::too_many_arguments)]
pub(super) fn run_cursor_batches(
    plan: &Arc<StagePlan>,
    slot: &Mutex<CursorSlot>,
    per_wave: usize,
    count_empty: bool,
    l1: &mut HashMap<u64, Term>,
    buf: &mut [(u64, u32, u64); MORSEL_BATCH_CAP],
    batch: &mut ColumnBatch,
    lease: Option<&Arc<QueryMemoryLease>>,
    abort: &AtomicBool,
    pre_slots: &[Option<usize>],
    allow_stage_parallel: bool,
    prod: &mut Vec<ReadyBatch>,
) -> Result<bool, ExprError> {
    let mut emitted = 0usize;
    let mut exhausted = false;
    while emitted < per_wave {
        worker_checkpoint(abort)?;
        let n = {
            let mut guard = slot
                .lock()
                .map_err(|_| ExprError::Value("cursor lock poisoned".into()))?;
            if guard.exhausted {
                return Ok(true);
            }
            let read = guard
                .cursor
                .fill_batch(buf)
                .map_err(ExprError::from_storage)?;
            if read == 0 {
                guard.exhausted = true;
            }
            read
        };
        if n == 0 {
            exhausted = true;
            break;
        }
        batch.clear_all_unbound(n);
        let mut valid = 0usize;
        for &(s, _, o) in &buf[..n] {
            if plan.root.same_so && s != o {
                if !slot_val_needs_canon_lookup(SlotVal(s))
                    && !slot_val_needs_canon_lookup(SlotVal(o))
                {
                    continue;
                }
                let ts = canonical_term_for_key(
                    &decode_id_cached(s, plan.handle.as_ref(), l1)?.expect("s"),
                );
                let to = canonical_term_for_key(
                    &decode_id_cached(o, plan.handle.as_ref(), l1)?.expect("o"),
                );
                if ts != to {
                    continue;
                }
            }
            if let Some(ss) = plan.root.s_slot {
                batch.cols[ss].0[valid] = s;
            }
            if let Some(os) = plan.root.o_slot {
                batch.cols[os].0[valid] = o;
            }
            valid += 1;
        }
        if valid == 0 {
            continue;
        }
        batch.reset_len(valid);
        for rf in &plan.root.filters {
            batch.sel.apply_mask(&rf.eval_batch(batch).true_bits);
        }
        if batch.is_empty() {
            if count_empty {
                emitted += 1;
            }
            continue;
        }
        let before = prod.len();
        process_stage_slice(
            plan,
            0,
            batch,
            l1,
            lease,
            abort,
            pre_slots,
            allow_stage_parallel,
            prod,
        )?;
        if prod.len() > before || count_empty {
            emitted += 1;
        }
    }
    Ok(exhausted)
}

/// 将单次 `probe_stage_pairs` 产出的 `>= 2 * BATCH_CAP` 满块经 `MorselPool::run_wave`
/// 单层并行展开，严格按 `chunk_idx` 保序归并；worker 内恒传 `allow_stage_parallel = false`。
#[allow(clippy::too_many_arguments)]
pub(super) fn parallel_fanout_chunks(
    plan: &Arc<StagePlan>,
    stage_idx: usize,
    in_batch: &ColumnBatch,
    pairs: Vec<(u16, u64)>,
    lease: Option<&Arc<QueryMemoryLease>>,
    predecode_slots: &[Option<usize>],
    out_batches: &mut Vec<ReadyBatch>,
) -> Result<(), ExprError> {
    #[cfg(test)]
    FANOUT_PARALLEL_HITS.fetch_add(1, Ordering::Relaxed);
    let chunk_count = pairs.len().div_ceil(BATCH_CAP);
    let workers = morsel::configured_parallel_workers().min(chunk_count);
    let plan_w = Arc::clone(plan);
    let in_arc = Arc::new(in_batch.clone());
    let pairs_arc = Arc::new(pairs);
    let pre_arc: Arc<[Option<usize>]> = Arc::from(predecode_slots);
    let lease_w = lease.cloned();
    let out_slots: Arc<Vec<Mutex<Vec<ReadyBatch>>>> =
        Arc::new((0..chunk_count).map(|_| Mutex::new(Vec::new())).collect());
    let out_w = Arc::clone(&out_slots);

    MorselPool::global().run_wave(chunk_count, workers, move |ci, abort| {
        worker_checkpoint(abort)?;
        let start = ci * BATCH_CAP;
        let end = (start + BATCH_CAP).min(pairs_arc.len());
        let chunk = &pairs_arc[start..end];
        let st = &plan_w.stages[stage_idx];
        let mut child = ColumnBatch::with_row_len(plan_w.total_slots);
        populate_matched_chunk(&mut child, &in_arc, st, chunk, plan_w.total_slots);
        for pf in &st.post_filters {
            child.sel.apply_mask(&pf.eval_batch(&child).true_bits);
        }
        if child.is_empty() {
            return Ok(());
        }
        let mut l1 = HashMap::new();
        let mut prod = Vec::new();
        process_stage_slice(
            &plan_w,
            stage_idx + 1,
            &child,
            &mut l1,
            lease_w.as_ref(),
            abort,
            &pre_arc,
            false,
            &mut prod,
        )?;
        if !prod.is_empty() {
            out_w[ci]
                .lock()
                .map_err(|_| ExprError::Value("fanout out lock poisoned".into()))?
                .extend(prod);
        }
        Ok(())
    })?;

    for slot in out_slots.iter() {
        out_batches.extend(
            slot.lock()
                .map_err(|_| ExprError::Value("fanout out lock poisoned".into()))?
                .drain(..),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::algebra;
    use crate::exec::guard::{set_query_guard, GlobalQueryMemoryPool, QueryGuard};
    use crate::exec::morsel::ScopedEnvOverride;
    use crate::exec::physical::WallInstant;
    use crate::exec::{execute_query_with_config, explain_plan, ExecConfig, QueryResult};
    use crate::optimize::StatisticsProvider;
    use crate::parser::parse_query;
    use rena_rdf::term::{Literal, NamedNode, Quad};
    use rena_storage::{Dataset, DiskDataset, MemoryDataset, WriteTx};
    use std::collections::BTreeMap;
    use std::time::Duration;
    use tempfile::tempdir;

    const EX: &str = "http://ex.dev/fanout/";
    const XSD_INT: &str = "http://www.w3.org/2001/XMLSchema#integer";

    fn nn(s: &str) -> NamedNode {
        NamedNode::new(s.to_string())
    }
    fn iri(s: &str) -> Term {
        Term::NamedNode(nn(s))
    }
    fn int_lit(v: i64) -> Term {
        Term::Literal(Literal {
            lexical: v.to_string(),
            datatype: Some(nn(XSD_INT)),
            lang: None,
            dir: None,
        })
    }
    fn canon(rows: &[crate::exec::Bindings]) -> Vec<BTreeMap<String, String>> {
        let mut out: Vec<_> = rows
            .iter()
            .map(|b| {
                b.iter()
                    .map(|(k, v)| (k.clone(), format!("{v:?}")))
                    .collect()
            })
            .collect();
        out.sort();
        out
    }

    #[test]
    fn parallel_fanout_hits_guards_and_zero_leak() {
        let _env = ScopedEnvOverride::set(Some(true), Some(4));
        let dir = tempdir().unwrap();
        let ds = DiskDataset::open(dir.path(), 21399).unwrap();
        let mem = MemoryDataset::new(21399);
        {
            let mut dt = ds.begin_write().unwrap();
            let mut mt = mem.begin_write().unwrap();
            let mut ins = |s: Term, p: &str, o: Term| {
                let q = Quad::triple(s, nn(p), o);
                dt.insert(&q).unwrap();
                mt.insert(&q).unwrap();
            };
            for s_idx in 0..10i64 {
                let s = iri(&format!("{EX}s/{s_idx}"));
                ins(
                    s.clone(),
                    &format!("{EX}seed"),
                    iri(&format!("{EX}SeedTag")),
                );
                for m_idx in 0..250i64 {
                    let id = s_idx * 250 + m_idx;
                    let m = iri(&format!("{EX}m/{id}"));
                    ins(s.clone(), &format!("{EX}mid"), m.clone());
                    ins(m.clone(), &format!("{EX}val"), int_lit(id * 2));
                    ins(m.clone(), &format!("{EX}val"), int_lit(id * 2 + 1));
                    if id % 5 == 0 {
                        ins(m, &format!("{EX}opt"), int_lit(id % 11));
                    }
                }
            }
            dt.commit().unwrap();
            mt.commit().unwrap();
        }
        ds.checkpoint().unwrap();

        struct FanoutStats;
        impl StatisticsProvider for FanoutStats {
            fn predicate_total(&self, p: &NamedNode) -> Option<u64> {
                match p.0.as_str() {
                    s if s.ends_with("/seed") => Some(10),
                    s if s.ends_with("/mid") => Some(2_500),
                    s if s.ends_with("/val") || s.ends_with("/opt") => Some(500_000),
                    _ => None,
                }
            }
            fn predicate_distinct_subject(&self, p: &NamedNode) -> Option<u64> {
                match p.0.as_str() {
                    s if s.ends_with("/seed") || s.ends_with("/mid") => Some(10),
                    s if s.ends_with("/val") || s.ends_with("/opt") => Some(500_000),
                    _ => None,
                }
            }
            fn predicate_distinct_object(&self, p: &NamedNode) -> Option<u64> {
                match p.0.as_str() {
                    s if s.ends_with("/seed") => Some(1),
                    s if s.ends_with("/mid") => Some(2_500),
                    s if s.ends_with("/val") || s.ends_with("/opt") => Some(500_000),
                    _ => None,
                }
            }
            fn pair_count(&self, p1: &NamedNode, p2: &NamedNode) -> Option<u64> {
                let (a, b) = (p1.0.as_str(), p2.0.as_str());
                if (a.ends_with("/seed") && b.ends_with("/mid"))
                    || (a.ends_with("/mid") && b.ends_with("/seed"))
                {
                    Some(10)
                } else {
                    None
                }
            }
            fn epoch(&self) -> u64 {
                1
            }
        }
        let stats: Arc<dyn StatisticsProvider + Send + Sync> = Arc::new(FanoutStats);
        let cfg = ExecConfig {
            stats: Some(stats),
            ..Default::default()
        };
        let pool = Arc::new(GlobalQueryMemoryPool::from_mb(32));

        let run_checked = |sparql: &str, cancel: bool| {
            let alg = algebra::translate(&parse_query(sparql).unwrap()).unwrap();
            let _g = set_query_guard(QueryGuard {
                deadline: WallInstant::now() + Duration::from_secs(30),
                timeout_ms: 30_000,
                cancel: cancel.then(|| Arc::new(AtomicBool::new(true))),
                max_records: 200_000,
                memory_lease: pool.try_acquire_lease().unwrap(),
            });
            let before = FANOUT_PARALLEL_HITS.load(Ordering::Relaxed);
            let res = execute_query_with_config(&ds, &alg, &cfg);
            let after = FANOUT_PARALLEL_HITS.load(Ordering::Relaxed);
            drop(_g);
            assert_eq!(pool.used_bytes(), 0, "pool leaked on {sparql}");
            (res, after - before, alg)
        };

        // 1. 主路径：纯 IndexScan + 2x IndexNestedLoop（seed -> mid -> val），必须真实命中并行扇出。
        let q_main = format!(
            "SELECT ?s ?m ?v WHERE {{ \
                ?s <{EX}seed> <{EX}SeedTag> . \
                ?s <{EX}mid> ?m . \
                ?m <{EX}val> ?v . \
                FILTER(?v != 99999) \
            }}"
        );
        let plan_json = explain_plan(
            &ds,
            &algebra::translate(&parse_query(&q_main).unwrap()).unwrap(),
            &cfg,
        )
        .unwrap();
        assert!(
            !plan_json.contains("IndexRangeScan"),
            "unexpected range scan: {plan_json}"
        );
        assert!(
            !plan_json.contains("HashBuildLeftProbeRight"),
            "unexpected hash join: {plan_json}"
        );
        assert!(
            plan_json.contains("IndexNestedLoop"),
            "expected INL: {plan_json}"
        );
        let (res_main, hits_main, alg_main) = run_checked(&q_main, false);
        assert!(
            hits_main > 0,
            "expected parallel_fanout_chunks hit, got 0; plan={plan_json}"
        );
        let got_main = match res_main.unwrap() {
            QueryResult::Select(r) => canon(&r),
            other => panic!("unexpected {other:?}"),
        };
        let exp_main = match execute_query_with_config(&mem, &alg_main, &cfg).unwrap() {
            QueryResult::Select(r) => canon(&r),
            other => panic!("unexpected {other:?}"),
        };
        assert_eq!(got_main.len(), 5_000);
        assert_eq!(got_main, exp_main);

        // 2. limit_hint、2 段末阶段、LeftJoin 与带 left_expr 的 LeftJoin 必须 0 次误入并行。
        let (res_lim, hits_lim, _) = run_checked(&format!("{q_main} LIMIT 50"), false);
        assert_eq!(hits_lim, 0, "limit_hint must skip parallel fanout");
        assert!(matches!(res_lim.unwrap(), QueryResult::Select(r) if r.len() == 50));

        let q_last =
            format!("SELECT ?s ?m WHERE {{ ?s <{EX}seed> <{EX}SeedTag> . ?s <{EX}mid> ?m . }}");
        let (res_last, hits_last, alg_last) = run_checked(&q_last, false);
        assert_eq!(hits_last, 0, "last stage must skip parallel fanout");
        assert_eq!(
            match res_last.unwrap() {
                QueryResult::Select(r) => canon(&r),
                other => panic!("{other:?}"),
            },
            match execute_query_with_config(&mem, &alg_last, &cfg).unwrap() {
                QueryResult::Select(r) => canon(&r),
                other => panic!("{other:?}"),
            }
        );

        let q_lj = format!(
            "SELECT ?s ?m ?o WHERE {{ \
                ?s <{EX}seed> <{EX}SeedTag> . \
                ?s <{EX}mid> ?m . \
                OPTIONAL {{ ?m <{EX}opt> ?o . FILTER(?o != 999) }} \
            }}"
        );
        let (res_lj, hits_lj, alg_lj) = run_checked(&q_lj, false);
        assert_eq!(hits_lj, 0, "LeftJoin/left_expr must skip parallel fanout");
        assert_eq!(
            match res_lj.unwrap() {
                QueryResult::Select(r) => canon(&r),
                other => panic!("{other:?}"),
            },
            match execute_query_with_config(&mem, &alg_lj, &cfg).unwrap() {
                QueryResult::Select(r) => canon(&r),
                other => panic!("{other:?}"),
            }
        );

        // 3. 取消中止路径必须干净退出且租约归零。
        let (res_abort, _, _) = run_checked(&q_main, true);
        assert!(res_abort.is_err(), "cancelled query must abort");
    }
}
