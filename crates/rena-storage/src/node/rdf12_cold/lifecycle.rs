//! `#192` RDF 1.2 冷段生命周期：安全挂载（`actual_len >= covered_len` + 首尾 64K 摘要）、运行期 `tt_hot` 微冻结与检查点构建/清理

use crate::cold::region::ColdSegmentHandle;
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::node::dict_cold::format::compute_salt_fingerprint;
use crate::node::rdf12_cold::builder::{build_rtt_file, RttMergeInput};
use crate::node::rdf12_cold::format::{compute_head_tail_64k_digests, FLAG_CHECKPOINT_BOUND};
use crate::node::rdf12_cold::reader::{FrozenRixRun, FrozenTtRun};
use crate::node::rdf12_cold::{TtColdState, MAX_TT_COLD_RUNS, RDF12_SHARDS};
use crate::node::tt_store::{TtRecord, RIX_RECORD_V7_SIZE, TT_RECORD_SIZE};
use crate::node::NodeStore;
use rena_rdf::encoded::TenantSalt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, MutexGuard};

pub fn checkpoint_rtt_paths(dir: &Path, super_gen: u64, seq: u64) -> (PathBuf, PathBuf) {
    let n = format!("cold_tt_c{super_gen}_{seq}.rtt");
    (dir.join(format!("{n}.tmp")), dir.join(n))
}
pub fn runtime_rtt_paths(dir: &Path, seq: u64) -> (PathBuf, PathBuf) {
    let n = format!("cold_tt_e{seq}.rtt");
    (dir.join(format!("{n}.tmp")), dir.join(n))
}
pub fn checkpoint_rrx_paths(dir: &Path, super_gen: u64, seq: u64) -> (PathBuf, PathBuf) {
    let n = format!("cold_rix_c{super_gen}_{seq}.rrx");
    (dir.join(format!("{n}.tmp")), dir.join(n))
}
pub fn parse_checkpoint_rtt_name(name: &str) -> Option<(u64, u64)> {
    let (g, s) = name
        .strip_prefix("cold_tt_c")?
        .strip_suffix(".rtt")?
        .split_once('_')?;
    Some((g.parse().ok()?, s.parse().ok()?))
}
pub fn parse_runtime_rtt_name(name: &str) -> Option<u64> {
    name.strip_prefix("cold_tt_e")?
        .strip_suffix(".rtt")?
        .parse()
        .ok()
}
pub fn parse_checkpoint_rrx_name(name: &str) -> Option<(u64, u64)> {
    let (g, s) = name
        .strip_prefix("cold_rix_c")?
        .strip_suffix(".rrx")?
        .split_once('_')?;
    Some((g.parse().ok()?, s.parse().ok()?))
}
pub fn parse_runtime_rrx_name(name: &str) -> Option<u64> {
    name.strip_prefix("cold_rix_e")?
        .strip_suffix(".rrx")?
        .parse()
        .ok()
}

pub fn max_rdf12_seq_in_dir(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut m = 0u64;
    for ent in rd.flatten() {
        if let Some(n) = ent.file_name().to_str() {
            if let Some((_, s)) = parse_checkpoint_rtt_name(n) {
                m = m.max(s);
            } else if let Some(s) = parse_runtime_rtt_name(n) {
                m = m.max(s);
            } else if let Some((_, s)) = parse_checkpoint_rrx_name(n) {
                m = m.max(s);
            } else if let Some(s) = parse_runtime_rrx_name(n) {
                m = m.max(s);
            }
        }
    }
    m
}

pub struct PendingCheckpointRtt {
    pub seq: u64,
    pub tmp_path: PathBuf,
    pub final_path: PathBuf,
    pub super_gen: u64,
    pub covered_len: u64,
    pub snap_seqs: [u64; RDF12_SHARDS],
}

#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_rtt(
    dir: &Path,
    salt: &TenantSalt,
    super_gen: u64,
    tt_path: &Path,
    actual_tt_len: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_reads: &Arc<AtomicU64>,
    bloom_rejects: &Arc<AtomicU64>,
) -> Option<Arc<FrozenTtRun>> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut cands: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let (g, s) = parse_checkpoint_rtt_name(p.file_name()?.to_str()?)?;
            (g == super_gen).then_some((s, p))
        })
        .collect();
    cands.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    let expected_fp = compute_salt_fingerprint(salt);
    for (seq, p) in cands {
        let Ok(run) = FrozenTtRun::open_file(
            &p,
            read_mode,
            cache_max_bytes,
            true,
            super_gen,
            seq,
            false,
            Arc::clone(block_reads),
            Arc::clone(bloom_rejects),
        ) else {
            tracing::warn!(file = %p.display(), "checkpoint .rtt 打开或校验失败，回退 tt.dat 全量扫描");
            continue;
        };
        let h = &run.header;
        if (h.flags & FLAG_CHECKPOINT_BOUND) == 0
            || h.super_gen != super_gen
            || h.salt_fingerprint != expected_fp
            || h.covered_len > actual_tt_len
            || !h.covered_len.is_multiple_of(TT_RECORD_SIZE)
        {
            continue;
        }
        if let Ok((hc, tc)) = compute_head_tail_64k_digests(tt_path, h.covered_len) {
            if hc == h.head64k_crc && tc == h.tail64k_crc {
                return Some(Arc::new(run));
            }
        }
        tracing::warn!(file = %p.display(), "checkpoint .rtt 64K 首尾摘要失配，回退 tt.dat 全量扫描");
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_rrx(
    dir: &Path,
    salt: &TenantSalt,
    super_gen: u64,
    rix_path: &Path,
    actual_rix_len: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    block_reads: &Arc<AtomicU64>,
    bloom_rejects: &Arc<AtomicU64>,
) -> Option<Arc<FrozenRixRun>> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut cands: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let (g, s) = parse_checkpoint_rrx_name(p.file_name()?.to_str()?)?;
            (g == super_gen).then_some((s, p))
        })
        .collect();
    cands.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    let expected_fp = compute_salt_fingerprint(salt);
    for (seq, p) in cands {
        let Ok(run) = FrozenRixRun::open_file(
            &p,
            read_mode,
            cache_max_bytes,
            true,
            super_gen,
            seq,
            false,
            Arc::clone(block_reads),
            Arc::clone(bloom_rejects),
        ) else {
            tracing::warn!(file = %p.display(), "checkpoint .rrx 打开或校验失败，回退 rix.dat 全量扫描");
            continue;
        };
        let h = &run.header;
        if (h.flags & FLAG_CHECKPOINT_BOUND) == 0
            || h.super_gen != super_gen
            || h.salt_fingerprint != expected_fp
            || h.covered_len > actual_rix_len
            || !h.covered_len.is_multiple_of(RIX_RECORD_V7_SIZE)
        {
            continue;
        }
        if let Ok((hc, tc)) = compute_head_tail_64k_digests(rix_path, h.covered_len) {
            if hc == h.head64k_crc && tc == h.tail64k_crc {
                return Some(Arc::new(run));
            }
        }
        tracing::warn!(file = %p.display(), "checkpoint .rrx 64K 首尾摘要失配，回退 rix.dat 全量扫描");
    }
    None
}

type TtHotEntries = Vec<(u128, TtRecord)>;

fn collect_tt_hot_snapshot(
    nodes: &NodeStore,
    covered_len: u64,
) -> Result<(TtHotEntries, [u64; RDF12_SHARDS]), StorageError> {
    let mut entries = Vec::new();
    let mut seqs = [0u64; RDF12_SHARDS];
    for (i, shard_lock) in nodes.tt_hot.shards.iter().enumerate() {
        let shard = shard_lock
            .read()
            .map_err(|_| StorageError::Corruption("tt_hot lock poisoned".into()))?;
        seqs[i] = shard.seq;
        for (&th, &(rec, _, rec_end)) in &shard.map {
            if rec_end <= covered_len {
                entries.push((th, rec));
            }
        }
    }
    entries.sort_unstable_by_key(|r| r.0);
    Ok((entries, seqs))
}

pub(crate) fn clear_tt_hot_before(
    nodes: &NodeStore,
    covered_len: u64,
    snap_seqs: &[u64; RDF12_SHARDS],
) -> Result<(), StorageError> {
    let mut removed = 0usize;
    for (i, shard_lock) in nodes.tt_hot.shards.iter().enumerate() {
        let mut shard = shard_lock
            .write()
            .map_err(|_| StorageError::Corruption("tt_hot lock poisoned".into()))?;
        let before = shard.map.len();
        shard
            .map
            .retain(|_, &mut (_, s, rec_end)| !(rec_end <= covered_len && s <= snap_seqs[i]));
        removed += before - shard.map.len();
        crate::node::dict_cold::freeze::shrink_map_if_sparse(&mut shard.map);
    }
    if removed > 0 {
        nodes.tt_hot.count.fetch_sub(removed, Ordering::Relaxed);
    }
    Ok(())
}

/// 运行期 `tt_hot` 微冻结/合并：锁序严格遵守 `tt_freeze_lock -> self.tt (drop!) -> tt_hot[0..64]`，退休句柄严格于锁外 Drop
pub fn maybe_freeze_tt_hot(nodes: &NodeStore) -> Result<(), StorageError> {
    let thr = nodes.dict_cold_opts.tt_freeze_threshold;
    if thr == 0 || !nodes.dict_cold_opts.cold_tier_enabled || nodes.readonly || nodes.legacy_v4 {
        return Ok(());
    }
    if nodes.tt_hot.count.load(Ordering::Relaxed) < thr {
        return Ok(());
    }
    let Ok(guard) = nodes.tt_freeze_lock.try_lock() else {
        return Ok(());
    };
    if nodes.tt_hot.count.load(Ordering::Relaxed) < thr {
        return Ok(());
    }
    // Carbon P2 Guardrail: 持 tt 互斥锁先 sync 并取边界，立刻 DROP tt，然后才扫 tt_hot[0..64]
    let (tt_path, covered_len) = {
        let mut tt = nodes
            .tt
            .lock()
            .map_err(|_| StorageError::Corruption("tt lock poisoned".into()))?;
        let len = tt.sync_and_durable_len()?;
        (tt.path().to_path_buf(), len)
    };
    let (hc, tc) = compute_head_tail_64k_digests(&tt_path, covered_len)?;
    let (hot_entries, snap_seqs) = collect_tt_hot_snapshot(nodes, covered_len)?;
    let cold_snap = Arc::clone(
        &*nodes
            .tt_cold
            .read()
            .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?,
    );
    let compact = cold_snap.runtime_runs.len() >= MAX_TT_COLD_RUNS;
    if hot_entries.is_empty() && !compact {
        return Ok(());
    }
    let seq = nodes.rdf12_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_p, fin_p) = runtime_rtt_paths(&nodes.dict_dir, seq);
    let salt_fp = compute_salt_fingerprint(&nodes.salt);
    let mut inputs = Vec::new();
    if !hot_entries.is_empty() {
        inputs.push(RttMergeInput::Slice(&hot_entries));
    }
    let mut retired: Vec<Arc<ColdSegmentHandle>> = Vec::new();
    if compact {
        for r in &cold_snap.runtime_runs {
            inputs.push(RttMergeInput::Cold(r.cursor()));
            retired.push(Arc::clone(&r.handle));
        }
    }
    build_rtt_file(
        &tmp_p,
        Some(&fin_p),
        false,
        false,
        0,
        salt_fp,
        covered_len,
        hc,
        tc,
        inputs,
    )?;
    let run = Arc::new(FrozenTtRun::open_file(
        &fin_p,
        nodes.dict_cold_opts.cold_read_mode,
        nodes.dict_cold_opts.rdf12_cache_max_bytes,
        false,
        0,
        seq,
        true,
        Arc::clone(&nodes.rdf12_counters.block_reads),
        Arc::clone(&nodes.rdf12_counters.bloom_rejects),
    )?);
    let new_state = TtColdState {
        base_run: cold_snap.base_run.clone(),
        runtime_runs: if compact {
            vec![run]
        } else {
            let mut v = cold_snap.runtime_runs.clone();
            v.push(run);
            v
        },
    };
    drop(cold_snap);
    {
        let mut w = nodes
            .tt_cold
            .write()
            .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?;
        *w = Arc::new(new_state);
    }
    nodes.tt_cold_epoch.fetch_add(1, Ordering::SeqCst);
    for c in &nodes.tt_cache {
        if let Ok(mut w) = c.write() {
            w.clear();
        }
    }
    clear_tt_hot_before(nodes, covered_len, &snap_seqs)?;
    if compact {
        nodes
            .rdf12_counters
            .compactions
            .fetch_add(1, Ordering::Relaxed);
    } else {
        nodes.rdf12_counters.freezes.fetch_add(1, Ordering::Relaxed);
    }
    // 严格在 tt_freeze_lock 之外标退休并 Drop 旧句柄
    drop(guard);
    if compact {
        for h in &retired {
            h.set_retire_on_drop(true);
            h.mark_retired();
        }
        drop(retired);
    }
    Ok(())
}

/// checkpoint Phase 1: 持 `tt_freeze_lock` 写 `cold_tt_c<gen>_<seq>.rtt.tmp`
pub fn build_checkpoint_rtt_tmp(
    nodes: &NodeStore,
    super_gen: u64,
    _guard: &MutexGuard<'_, ()>,
) -> Result<Option<PendingCheckpointRtt>, StorageError> {
    let (tt_path, covered_len) = {
        let mut tt = nodes
            .tt
            .lock()
            .map_err(|_| StorageError::Corruption("tt lock poisoned".into()))?;
        let len = tt.sync_and_durable_len()?;
        (tt.path().to_path_buf(), len)
    };
    let cold_snap = Arc::clone(
        &*nodes
            .tt_cold
            .read()
            .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?,
    );
    let (hot_entries, snap_seqs) = collect_tt_hot_snapshot(nodes, covered_len)?;
    if hot_entries.is_empty() && !cold_snap.has_mounted_runs() {
        return Ok(None);
    }
    let (hc, tc) = compute_head_tail_64k_digests(&tt_path, covered_len)?;
    let seq = nodes.rdf12_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_path, final_path) = checkpoint_rtt_paths(&nodes.dict_dir, super_gen, seq);
    let mut inputs = Vec::new();
    if !hot_entries.is_empty() {
        inputs.push(RttMergeInput::Slice(&hot_entries));
    }
    if let Some(ref b) = cold_snap.base_run {
        inputs.push(RttMergeInput::Cold(b.cursor()));
    }
    for r in &cold_snap.runtime_runs {
        inputs.push(RttMergeInput::Cold(r.cursor()));
    }
    build_rtt_file(
        &tmp_path,
        None,
        true,
        true,
        super_gen,
        compute_salt_fingerprint(&nodes.salt),
        covered_len,
        hc,
        tc,
        inputs,
    )?;
    Ok(Some(PendingCheckpointRtt {
        seq,
        tmp_path,
        final_path,
        super_gen,
        covered_len,
        snap_seqs,
    }))
}

/// checkpoint Phase 4 (`superblock.sync()` 之后)：原子启用 `.rtt` 并返回旧句柄（由调用方于锁外退休）
pub fn mount_checkpoint_rtt_after_sync(
    nodes: &NodeStore,
    pending: PendingCheckpointRtt,
    _guard: &MutexGuard<'_, ()>,
) -> Result<(Vec<Arc<ColdSegmentHandle>>, PathBuf), StorageError> {
    std::fs::rename(&pending.tmp_path, &pending.final_path)?;
    let run = Arc::new(FrozenTtRun::open_file(
        &pending.final_path,
        nodes.dict_cold_opts.cold_read_mode,
        nodes.dict_cold_opts.rdf12_cache_max_bytes,
        true,
        pending.super_gen,
        pending.seq,
        false,
        Arc::clone(&nodes.rdf12_counters.block_reads),
        Arc::clone(&nodes.rdf12_counters.bloom_rejects),
    )?);
    let old = Arc::clone(
        &*nodes
            .tt_cold
            .read()
            .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?,
    );
    let retired = old.collect_handles();
    {
        let mut w = nodes
            .tt_cold
            .write()
            .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?;
        *w = Arc::new(TtColdState {
            base_run: Some(run),
            runtime_runs: Vec::new(),
        });
    }
    nodes.tt_cold_epoch.fetch_add(1, Ordering::SeqCst);
    for c in &nodes.tt_cache {
        if let Ok(mut w) = c.write() {
            w.clear();
        }
    }
    clear_tt_hot_before(nodes, pending.covered_len, &pending.snap_seqs)?;
    for h in &retired {
        h.set_retire_on_drop(true);
        h.mark_retired();
    }
    Ok((retired, pending.final_path))
}

pub fn cleanup_orphan_rdf12_cold_files(
    dir: &Path,
    active_gen: u64,
    keep_rtt: Option<&Path>,
    keep_rrx: Option<&Path>,
    cold_tier_enabled: bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(n) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if (n.starts_with("cold_tt_") || n.starts_with("cold_rix_")) && n.ends_with(".tmp")
            || parse_runtime_rtt_name(n).is_some()
            || parse_runtime_rrx_name(n).is_some()
        {
            let _ = std::fs::remove_file(&p);
        } else if let Some((g, _)) = parse_checkpoint_rtt_name(n) {
            let keep = keep_rtt.is_some_and(|k| k == p) && g == active_gen;
            if !keep && (g != active_gen || !cold_tier_enabled || g <= active_gen) {
                let _ = std::fs::remove_file(&p);
            }
        } else if let Some((g, _)) = parse_checkpoint_rrx_name(n) {
            let keep = keep_rrx.is_some_and(|k| k == p) && g == active_gen;
            if !keep && (g != active_gen || !cold_tier_enabled || g <= active_gen) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::rdf12_cold::tt_shard_idx;
    use crate::node::tt_store::{TtRecord, TT_MEMBER_NN};
    use crate::node::{write, NodeStore};
    use rena_rdf::encoded::tenant_salt;
    use rena_rdf::term::{NamedNode, Term};
    use rena_rdf::triple_term::TripleTerm;

    #[test]
    fn rtt_cut_guard_skips_entries_with_record_end_beyond_covered_len() {
        let dir = tempfile::tempdir().unwrap();
        let ns = NodeStore::open_v7(dir.path(), tenant_salt(192)).unwrap();
        let t1 = TripleTerm::new(
            Term::NamedNode(NamedNode::new("urn:cut:s1")),
            NamedNode::new("urn:cut:p"),
            Term::NamedNode(NamedNode::new("urn:cut:o1")),
        );
        let h1 = ns.register_triple(&t1).unwrap();

        // 模拟并发写入在 sync_and_durable_len 后追加到 BufWriter（record_end > covered_len）
        let h_race = 0xCAFE_BABE_0001_u128;
        let rec_race = TtRecord {
            s_hash: 1,
            p_hash: 2,
            o_hash: 3,
            flags: (TT_MEMBER_NN << 8) | (TT_MEMBER_NN << 10),
        };
        {
            let mut sh = write(&ns.tt_hot.shards[tt_shard_idx(h_race)]).unwrap();
            sh.seq += 1;
            let seq = sh.seq;
            sh.map.insert(h_race, (rec_race, seq, TT_RECORD_SIZE * 10));
            ns.tt_hot.count.fetch_add(1, Ordering::Relaxed);
        }

        let guard = ns.tt_freeze_lock.lock().unwrap();
        let pending = build_checkpoint_rtt_tmp(&ns, 1, &guard)
            .unwrap()
            .expect("h1 covered_len should produce checkpoint rtt");
        assert_eq!(pending.covered_len, TT_RECORD_SIZE);
        let (retired, _) = mount_checkpoint_rtt_after_sync(&ns, pending, &guard).unwrap();
        drop(guard);
        drop(retired);

        let cold_snap = ns.tt_cold.read().unwrap().clone();
        let base = cold_snap.base_run.as_ref().expect("base_run mounted");
        assert!(
            base.lookup(h1).unwrap().is_some(),
            "covered h1 must enter .rtt"
        );
        assert!(
            base.lookup(h_race).unwrap().is_none(),
            "record_end > covered_len must NOT enter .rtt"
        );
        assert!(
            ns.lookup_tt_record(h_race).unwrap().is_some(),
            "uncovered record must stay in tt_hot"
        );
    }
}
