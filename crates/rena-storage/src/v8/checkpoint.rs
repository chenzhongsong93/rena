//! `#194` `v8` 统一检查点编排（`Incremental` vs `FullCompact`，无锁外清理）

use crate::cold::region::ColdSegmentHandle;
use crate::error::StorageError;
use crate::ifa::dense_cold::{checkpoint_rds_paths, ColdDenseSubjects};
use crate::ifa::rds_format::{write_rds_with_flags, RDS_FLAG_CHECKPOINT_BOUND, RDS_FLAG_V8_NO_VOT};
use crate::ifa::tiered::SortedDenseCursor;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::node::dict_cold::format::compute_salt_fingerprint;
use crate::node::dict_cold::freeze::flush_and_collect_cut_opts;
use crate::node::rdf12_cold::builder::build_rrx_file;
use crate::node::rdf12_cold::format::compute_head_tail_64k_digests;
use crate::node::rdf12_cold::lifecycle::{
    build_checkpoint_rtt_tmp, checkpoint_rrx_paths, clear_tt_hot_before,
};
use crate::node::rdf12_cold::reader::{FrozenRixRun, FrozenTtRun};
use crate::node::rdf12_cold::TtColdState;
use crate::v8::checkpoint_dict::{commit_v8_dict_checkpoint, prepare_v8_dict_checkpoint};
use crate::v8::checkpoint_ix::{
    collect_manifest_rci_flags, commit_v8_ix_checkpoint, prepare_v8_ix_checkpoint,
};
use crate::v8::manifest::{
    cleanup_v8_orphans, write_graphs_cow, write_manifest_atomic, ManifestEntry, SegmentKind,
    V8Manifest, RMNF_FLAG_COLD_TIER_ENABLED, RMNF_FLAG_ENABLE_IFA, RMNF_FLAG_INLINE_SCALARS,
    RMNF_FLAG_INVENTORY_COMPLETE,
};
use crate::v8::{
    compute_head_tail_64k_crc32, compute_segment_hdr_ftr_crc32, sync_dir, CheckpointMode,
    SuperblockV8, SUPER_FMT_VERSION_V8,
};
use crate::wal::WalOp;
use rena_rdf::encoded::tenant_salt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

struct Stage1FileGuard(Vec<PathBuf>);
impl Stage1FileGuard {
    fn push(&mut self, p: PathBuf) {
        self.0.push(p);
    }
    fn disarm(&mut self) {
        self.0.clear();
    }
}
impl Drop for Stage1FileGuard {
    fn drop(&mut self) {
        for p in self.0.drain(..) {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn lock<'a, T>(m: &'a Mutex<T>) -> Result<MutexGuard<'a, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

fn file_name_string(p: &Path) -> Result<String, StorageError> {
    p.file_name()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .ok_or_else(|| StorageError::Corruption(format!("非法段路径：{}", p.display())))
}

fn write_v8_rds_stage1(
    dir: &Path,
    dense_hot: &im::OrdSet<u64>,
    dense_cold: Option<&Arc<ColdDenseSubjects>>,
    tenant: u32,
    new_manifest_gen: u64,
    cold_seq: &std::sync::atomic::AtomicU64,
) -> Result<Option<(u64, PathBuf)>, StorageError> {
    if dense_hot.is_empty() && dense_cold.as_ref().is_none_or(|c| c.subject_count() == 0) {
        return Ok(None);
    }
    let seq = cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let (tmp_p, fin_p) = checkpoint_rds_paths(dir, new_manifest_gen, seq);
    let mut cur = SortedDenseCursor::new(dense_hot, dense_cold)?;
    let iter = std::iter::from_fn(move || cur.next_subject().transpose());
    let cnt = write_rds_with_flags(
        &tmp_p,
        Some(&fin_p),
        RDS_FLAG_CHECKPOINT_BOUND | RDS_FLAG_V8_NO_VOT,
        true,
        tenant,
        new_manifest_gen,
        0,
        0,
        iter,
    )?;
    if cnt == 0 {
        let _ = std::fs::remove_file(&fin_p);
        return Ok(None);
    }
    Ok(Some((seq, fin_p)))
}

fn push_manifest_entry(
    entries: &mut Vec<ManifestEntry>,
    kind: SegmentKind,
    flags: u8,
    seq: u64,
    path: &Path,
) -> Result<(), StorageError> {
    let (file_bytes, hdr_crc32, ftr_crc32) =
        compute_segment_hdr_ftr_crc32(path, kind.hdr_crc_len())?;
    entries.push(ManifestEntry {
        kind,
        flags,
        seq,
        file_bytes,
        hdr_crc32,
        ftr_crc32,
        file_name: file_name_string(path)?,
    });
    Ok(())
}

pub(crate) fn checkpoint_v8_locked(
    ds: &crate::disk::DiskDataset,
    mode: CheckpointMode,
    _serialize: &MutexGuard<'_, ()>,
) -> Result<(), StorageError> {
    if ds.read_only {
        return Err(StorageError::Unsupported);
    }
    let _freeze = lock(&ds.freeze_lock)?;
    let _commit = ds.mvcc.lock_commit()?;
    let _dict_freeze = lock(&ds.nodes.dict_freeze_lock)?;
    let _tt_freeze = lock(&ds.nodes.tt_freeze_lock)?;
    ds.wal.require_recovered()?;
    #[cfg(feature = "owned-io-fault-tests")]
    ds.owned_commit_fault.require_live()?;

    let last = ds.mvcc.last_committed_txid.load(Ordering::SeqCst);
    let prev_sb_gen = ds.super_gen.load(Ordering::SeqCst);
    let new_sb_gen = prev_sb_gen
        .checked_add(1)
        .ok_or_else(|| StorageError::Corruption("superblock generation overflow".into()))?;
    let prev_mf_gen = ds.manifest_gen.load(Ordering::SeqCst);
    let new_mf_gen = prev_mf_gen
        .checked_add(1)
        .ok_or_else(|| StorageError::Corruption("manifest generation overflow".into()))?;
    let new_mf_seq = ds.manifest_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let full_compact = matches!(mode, CheckpointMode::FullCompact);

    let mut stage1_guard = Stage1FileGuard(Vec::new());
    let dict_cut = flush_and_collect_cut_opts(&ds.nodes, &_dict_freeze, false)?;
    let covered_nodes_pages = dict_cut.covered_nodes_pages;
    let covered_next_ordinal = dict_cut.covered_next_ordinal;
    let covered_node_gen = dict_cut.covered_generation;
    let covered_str_len = dict_cut.covered_str_len;

    let snap = ds.mvcc.snapshot()?;
    let covered_rix_len = ds.nodes.rix_sync_and_durable_len()?;
    let has_rix = snap
        .reifier_ix
        .try_iter_all()?
        .next()
        .transpose()?
        .is_some();

    // 1. 词典 RDIC v2
    let prep_dict = prepare_v8_dict_checkpoint(
        &ds.nodes,
        dict_cut,
        new_mf_gen,
        full_compact,
        ds.opts.cold_tier_enabled,
        &_dict_freeze,
    )?;
    if let Some((_, ref fin)) = prep_dict.new_run_path {
        stage1_guard.push(fin.clone());
    }

    // 2. 主体三索引 / 命名图冷段 RCIC v1 + 增量墓碑 RCDL v1
    let prep_ix = prepare_v8_ix_checkpoint(
        &ds.dir,
        ds.tenant,
        new_mf_gen,
        last,
        &snap.default_ix.core,
        &snap.named_ix.core,
        full_compact,
        ds.opts.cold_tier_enabled,
        ds.opts.cold_freeze_threshold,
        &ds.cold_seq,
    )?;
    if let Some((_, ref fin, _, _)) = prep_ix.new_rci {
        stage1_guard.push(fin.clone());
    }
    if let Some((_, ref fin, _, _, _, _)) = prep_ix.new_rcd {
        stage1_guard.push(fin.clone());
    }

    // 3. RDF 1.2 RTT v1 + RRX v1
    let pending_rtt = build_checkpoint_rtt_tmp(&ds.nodes, new_mf_gen, &_tt_freeze)?;
    let (covered_tt_len, rtt_final) = if let Some(ref pr) = pending_rtt {
        std::fs::rename(&pr.tmp_path, &pr.final_path).map_err(|e| {
            let _ = std::fs::remove_file(&pr.tmp_path);
            StorageError::Io(e)
        })?;
        stage1_guard.push(pr.final_path.clone());
        (pr.covered_len, Some((pr.seq, pr.final_path.clone())))
    } else {
        let len = lock(&ds.nodes.tt)?.sync_and_durable_len()?;
        (len, None)
    };
    let salt = tenant_salt(ds.tenant);
    let salt_fp = compute_salt_fingerprint(&salt);
    let salt_fp_lo = u64::from_le_bytes(salt_fp[0..8].try_into().unwrap());
    let pending_rrx = if has_rix {
        let rrx_seq = ds.nodes.rdf12_cold_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let (tmp_rrx, fin_rrx) = checkpoint_rrx_paths(&ds.dir, new_mf_gen, rrx_seq);
        let (hc, tc) = compute_head_tail_64k_digests(&ds.nodes.rix_path()?, covered_rix_len)?;
        build_rrx_file(
            &tmp_rrx,
            Some(&fin_rrx),
            true,
            true,
            new_mf_gen,
            salt_fp,
            covered_rix_len,
            hc,
            tc,
            snap.reifier_ix.try_iter_all()?,
        )?;
        stage1_guard.push(fin_rrx.clone());
        Some((rrx_seq, fin_rrx))
    } else {
        None
    };

    // 4. IFA 稠密主体 RDS v1 (RDS_FLAG_V8_NO_VOT)
    let pending_rds = if snap.enable_ifa {
        let rds = write_v8_rds_stage1(
            &ds.dir,
            snap.ifa.dense_hot(),
            snap.ifa.dense_cold(),
            ds.tenant,
            new_mf_gen,
            &ds.cold_seq,
        )?;
        if let Some((_, ref fin)) = rds {
            stage1_guard.push(fin.clone());
        }
        rds
    } else {
        None
    };

    // 5. CoW graphs_c<gen>.dat + RMNF v1 MANIFEST
    let (graphs_page_count, graphs_crc32, graphs_path) = write_graphs_cow(
        &ds.dir,
        new_mf_gen,
        &snap.named_registry,
        snap.inventory_complete,
    )?;
    stage1_guard.push(graphs_path);

    let (str_head_crc32, str_tail_crc32) =
        compute_head_tail_64k_crc32(&ds.dir.join("str_store.dat"), covered_str_len)?;
    let (tt_head_crc32, tt_tail_crc32) =
        compute_head_tail_64k_crc32(&ds.dir.join("tt.dat"), covered_tt_len)?;
    let (rix_head_crc32, rix_tail_crc32) =
        compute_head_tail_64k_crc32(&ds.nodes.rix_path()?, covered_rix_len)?;

    let mut entries = Vec::new();
    for (seq, path, f) in collect_manifest_rci_flags(&prep_ix, &ds.dir) {
        push_manifest_entry(&mut entries, SegmentKind::ColdIx, f, seq, &path)?;
    }
    if let Some((seq, ref path, file_bytes, hdr_crc32, ftr_crc32, _)) = prep_ix.new_rcd {
        entries.push(ManifestEntry {
            kind: SegmentKind::ColdDel,
            flags: 0,
            seq,
            file_bytes,
            hdr_crc32,
            ftr_crc32,
            file_name: file_name_string(path)?,
        });
    }
    for (seq, path) in prep_dict.target_files() {
        push_manifest_entry(&mut entries, SegmentKind::ColdDict, 0, seq, &path)?;
    }
    if let Some((seq, ref path)) = rtt_final {
        push_manifest_entry(&mut entries, SegmentKind::ColdTt, 0, seq, path)?;
    }
    if let Some((seq, ref path)) = pending_rrx {
        push_manifest_entry(&mut entries, SegmentKind::ColdRix, 0, seq, path)?;
    }
    if let Some((seq, ref path)) = pending_rds {
        push_manifest_entry(&mut entries, SegmentKind::ColdDense, 0, seq, path)?;
    }

    let mut mf_flags = 0u32;
    if snap.inventory_complete {
        mf_flags |= RMNF_FLAG_INVENTORY_COMPLETE;
    }
    if snap.enable_ifa {
        mf_flags |= RMNF_FLAG_ENABLE_IFA;
    }
    if ds.nodes.inline_scalars() {
        mf_flags |= RMNF_FLAG_INLINE_SCALARS;
    }
    if ds.opts.cold_tier_enabled {
        mf_flags |= RMNF_FLAG_COLD_TIER_ENABLED;
    }
    let manifest = V8Manifest {
        flags: mf_flags,
        tenant: ds.tenant,
        manifest_gen: new_mf_gen,
        manifest_seq: new_mf_seq,
        last_ckpt_txid: last,
        salt_fp_lo,
        graphs_page_count,
        graphs_crc32,
        nodes_pages: covered_nodes_pages,
        nodes_next_ordinal: covered_next_ordinal,
        nodes_generation: covered_node_gen,
        covered_str_len,
        str_head_crc32,
        str_tail_crc32,
        covered_tt_len,
        tt_head_crc32,
        tt_tail_crc32,
        covered_rix_len,
        rix_head_crc32,
        rix_tail_crc32,
        entries,
        prefixes: ds.nodes.snapshot_prefixes()?,
    };
    let (mf_path, manifest_crc32) = write_manifest_atomic(&ds.dir, &manifest)?;
    stage1_guard.push(mf_path);

    // 6. Stage 2 原子提交点：写入 96B 超块对侧槽位并 sync()
    let floor = ds.alloc_floor.load(Ordering::SeqCst).max(last);
    let sb = SuperblockV8 {
        fmt: SUPER_FMT_VERSION_V8,
        generation: new_sb_gen,
        tenant: ds.tenant,
        last_ckpt: last,
        alloc_floor: floor,
        manifest_gen: new_mf_gen,
        manifest_seq: new_mf_seq,
        manifest_crc32,
        sb_flags: 0,
    };
    let prev_fail = ds
        .fail_checkpoint_after_intent_renames
        .load(Ordering::SeqCst);
    if prev_fail > 0 {
        ds.fail_checkpoint_after_intent_renames
            .store(prev_fail - 1, Ordering::SeqCst);
        return Err(StorageError::Corruption(
            "TEST_FAIL_AFTER_INTENT_RENAMES: injected stage1 failure before superblock commit"
                .into(),
        ));
    }
    ds.superblock.write_page(new_sb_gen % 2, &sb.encode())?;
    ds.superblock.sync()?;
    sync_dir(&ds.dir)?;
    stage1_guard.disarm();

    ds.super_gen.store(new_sb_gen, Ordering::SeqCst);
    ds.last_ckpt.store(last, Ordering::SeqCst);
    ds.alloc_floor.fetch_max(floor, Ordering::SeqCst);
    ds.manifest_gen.store(new_mf_gen, Ordering::SeqCst);
    ds.manifest_seq.store(new_mf_seq, Ordering::SeqCst);
    crate::graph_gen::write_shadow(&ds.dir, last, &snap.graph_generations)?;

    let retired_dirty = prep_dict.retired_dirty_runs.clone();
    let (old_dict_state, retired_dict_handles) =
        commit_v8_dict_checkpoint(&ds.nodes, prep_dict, new_mf_gen, &_dict_freeze)?;

    let (old_tt_handles, mut retired_cold_handles): (
        Vec<Arc<ColdSegmentHandle>>,
        Vec<Arc<ColdSegmentHandle>>,
    ) = if ds.opts.cold_tier_enabled {
        let old_tt = {
            let mut w = ds
                .nodes
                .tt_cold
                .write()
                .map_err(|_| StorageError::Corruption("tt_cold poisoned".into()))?;
            let prev = Arc::clone(&*w);
            if let Some(ref pr) = pending_rtt {
                let run = Arc::new(FrozenTtRun::open_file(
                    &pr.final_path,
                    ds.active_cold_read_mode,
                    ds.opts.rdf12_cache_max_bytes,
                    true,
                    new_mf_gen,
                    pr.seq,
                    false,
                    Arc::clone(&ds.nodes.rdf12_counters.block_reads),
                    Arc::clone(&ds.nodes.rdf12_counters.bloom_rejects),
                )?);
                *w = Arc::new(TtColdState {
                    base_run: Some(run),
                    runtime_runs: Vec::new(),
                });
                clear_tt_hot_before(&ds.nodes, pr.covered_len, &pr.snap_seqs)?;
            } else {
                *w = Arc::new(TtColdState::default());
            }
            prev.collect_handles()
        };
        if pending_rtt.is_some() {
            ds.nodes.tt_cold_epoch.fetch_add(1, Ordering::SeqCst);
            for c in &ds.nodes.tt_cache {
                if let Ok(mut cw) = c.write() {
                    cw.clear();
                }
            }
        }
        for h in &old_tt {
            h.set_retire_on_drop(true);
            h.mark_retired();
        }

        let old_def_core = snap.default_ix.core.clone();
        let old_nam_core = snap.named_ix.core.clone();
        let old_rds = snap.ifa.dense_cold().map(|r| Arc::clone(&r.handle));
        let old_rrx = snap.reifier_ix.cold_handles();

        let (ix_res, mut ix_retired) = commit_v8_ix_checkpoint(
            prep_ix,
            &old_def_core,
            &old_nam_core,
            new_mf_gen,
            ds.active_cold_read_mode,
            ds.opts.cold_cache_max_bytes,
            &ds.cold_counters,
        )?;
        let (new_def_ix, new_nam_ix) =
            ix_res.unwrap_or_else(|| (TripleIndex::default(), GraphIndexes::default()));
        let new_dense_cold = if let Some((seq, ref fin_rds)) = pending_rds {
            let rds = Arc::new(ColdDenseSubjects::open_file(
                fin_rds,
                ds.active_cold_read_mode,
                ds.opts.ifa_cache_max_bytes,
                true,
                new_mf_gen,
                seq,
                false,
            )?);
            Some(Some(rds))
        } else if snap.enable_ifa && (old_rds.is_some() || !snap.ifa.dense_hot().is_empty()) {
            Some(None)
        } else {
            None
        };
        let new_rix_cold = if let Some((seq, ref fin_rrx)) = pending_rrx {
            let rrx = Arc::new(FrozenRixRun::open_file(
                fin_rrx,
                ds.active_cold_read_mode,
                ds.opts.rdf12_cache_max_bytes,
                true,
                new_mf_gen,
                seq,
                false,
                Arc::clone(&ds.nodes.rdf12_counters.block_reads),
                Arc::clone(&ds.nodes.rdf12_counters.bloom_rejects),
            )?);
            Some(vec![rrx])
        } else if !old_rrx.is_empty() || snap.reifier_ix.hot_len() > 0 {
            Some(Vec::new())
        } else {
            None
        };

        let installed = ds.mvcc.install_cold_baseline(
            snap.last_txid,
            snap.cold_epoch,
            new_def_ix,
            new_nam_ix,
            new_dense_cold,
            new_rix_cold,
        )?;
        if !installed {
            return Err(StorageError::Corruption(
                "V8_CHECKPOINT_COLD_BASELINE_REBASE_REJECTED".into(),
            ));
        }
        if let Some(ref rh) = old_rds {
            rh.set_retire_on_drop(true);
            rh.mark_retired();
            ix_retired.push(Arc::clone(rh));
        }
        for rh in &old_rrx {
            rh.set_retire_on_drop(true);
            rh.mark_retired();
            ix_retired.push(Arc::clone(rh));
        }
        (old_tt, ix_retired)
    } else {
        (Vec::new(), Vec::new())
    };

    ds.wal
        .append(last, &WalOp::Checkpoint { last_txid: last })?;
    ds.wal.sync()?;
    ds.wal.truncate()?;
    ds.clear_dict_logged()?;
    ds.mvcc.reset_pending_commits();
    ds.checkpoint_count.fetch_add(1, Ordering::SeqCst);

    drop(snap);
    drop(_tt_freeze);
    drop(_dict_freeze);
    drop(_commit);
    drop(_freeze);

    drop(retired_dirty);
    drop(retired_dict_handles);
    drop(old_dict_state);
    retired_cold_handles.extend(old_tt_handles);
    drop(retired_cold_handles);
    cleanup_v8_orphans(&ds.dir, &manifest);
    Ok(())
}
