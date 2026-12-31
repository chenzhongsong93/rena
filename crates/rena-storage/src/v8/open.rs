//! `#194` `v8` `O(1)` Fast / Full 冷启挂载、首次初始化、IFA 升级重算与增量 Stage C 校验

#[path = "open_cold.rs"]
mod open_cold;

use crate::cold::lifecycle::max_cold_seq_in_dir;
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::ifa::dense_cold::{max_rds_seq_in_dir, runtime_rds_paths, ColdDenseSubjects};
use crate::ifa::rds_format::{write_rds_with_flags, RDS_FLAG_V8_NO_VOT};
use crate::ifa::tiered::DenseSubjectsFromSpoIter;
use crate::ifa::IfaSnapshot;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::{RecSet, DEFAULT_GRAPH};
use crate::node::dict_cold::format::compute_salt_fingerprint;
use crate::node::dict_cold::lifecycle::max_dict_cold_seq_in_dir;
use crate::node::open_v8::V8NodeOpenSpec;
use crate::node::rdf12_cold::lifecycle::max_rdf12_seq_in_dir;
use crate::node::rdf12_cold::TieredReifierIndex;
use crate::node::NodeStore;
use crate::page::PageStore;
use crate::v8::manifest::{
    cleanup_v8_orphans, read_and_verify_graphs_cow, read_and_verify_manifest, write_graphs_cow,
    write_manifest_atomic, V8Manifest, RMNF_FLAG_COLD_TIER_ENABLED, RMNF_FLAG_ENABLE_IFA,
    RMNF_FLAG_INLINE_SCALARS, RMNF_FLAG_INVENTORY_COMPLETE,
};
use crate::v8::verify::verify_v8_opened_full;
use crate::v8::{
    compute_head_tail_64k_crc32, sync_dir, SuperblockV8, VerifyOnOpenMode, SUPER_FMT_VERSION_V8,
};
use crate::wal::{QuadRec, Wal, WalOp};
use open_cold::{max_v8_extra_seq_in_dir, mount_v8_manifest_segments, unpack_cold_indexes_to_hot};
use rena_rdf::encoded::tenant_salt;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

pub(crate) struct V8OpenOutput {
    pub(crate) superblock: PageStore,
    pub(crate) nodes: NodeStore,
    pub(crate) wal: Wal,
    pub(crate) default_ix: TripleIndex,
    pub(crate) named_ix: GraphIndexes,
    pub(crate) ifa: IfaSnapshot,
    pub(crate) named_registry: im::OrdSet<u64>,
    pub(crate) inventory_complete: bool,
    pub(crate) graph_generations: im::OrdMap<u64, u64>,
    pub(crate) reifier_ix: TieredReifierIndex,
    pub(crate) super_gen: u64,
    pub(crate) base_txid: u64,
    pub(crate) committed_txid: u64,
    pub(crate) effective_alloc_floor: u64,
    pub(crate) manifest_gen: u64,
    pub(crate) manifest_seq: u64,
    pub(crate) manifest_verify_ms: u64,
    pub(crate) init_cold_seq: u64,
}

fn init_fresh_v8_dir(
    dir: &Path,
    tenant: u32,
    opts: &crate::disk::DiskOptions,
    superblock: PageStore,
) -> Result<V8OpenOutput, StorageError> {
    let salt = tenant_salt(tenant);
    let salt_fp = compute_salt_fingerprint(&salt);
    let salt_fp_lo = u64::from_le_bytes(salt_fp[0..8].try_into().unwrap());
    let nodes = NodeStore::open_v8_with_cold_dict(
        dir,
        salt,
        false,
        false,
        opts.node_cache_options(),
        opts.dict_cold_options(),
        V8NodeOpenSpec::default(),
    )?;
    nodes.flush_str_store_buf()?;
    nodes.sync_str_store()?;

    let (graphs_page_count, graphs_crc32, _) = write_graphs_cow(dir, 0, &im::OrdSet::new(), true)?;
    let (str_head_crc32, str_tail_crc32) =
        compute_head_tail_64k_crc32(&dir.join("str_store.dat"), 16)?;
    let mut flags = RMNF_FLAG_INVENTORY_COMPLETE | RMNF_FLAG_INLINE_SCALARS;
    if opts.enable_ifa {
        flags |= RMNF_FLAG_ENABLE_IFA;
    }
    if opts.cold_tier_enabled {
        flags |= RMNF_FLAG_COLD_TIER_ENABLED;
    }
    let manifest = V8Manifest {
        flags,
        tenant,
        manifest_gen: 0,
        manifest_seq: 0,
        last_ckpt_txid: 0,
        salt_fp_lo,
        graphs_page_count,
        graphs_crc32,
        nodes_pages: 1,
        nodes_next_ordinal: 1,
        nodes_generation: 0,
        covered_str_len: 16,
        str_head_crc32,
        str_tail_crc32,
        covered_tt_len: 0,
        tt_head_crc32: 0,
        tt_tail_crc32: 0,
        covered_rix_len: 0,
        rix_head_crc32: 0,
        rix_tail_crc32: 0,
        entries: Vec::new(),
        prefixes: Vec::new(),
    };
    let (_, manifest_crc32) = write_manifest_atomic(dir, &manifest)?;
    let sb = SuperblockV8 {
        fmt: SUPER_FMT_VERSION_V8,
        generation: 0,
        tenant,
        last_ckpt: 0,
        alloc_floor: 0,
        manifest_gen: 0,
        manifest_seq: 0,
        manifest_crc32,
        sb_flags: 0,
    };
    let sb_bytes = sb.encode();
    superblock.write_page(0, &sb_bytes)?;
    superblock.write_page(1, &sb_bytes)?;
    superblock.sync()?;
    sync_dir(dir)?;

    let (wal, _, _) = Wal::open(&dir.join("wal.log"))?;
    let default_ix = TripleIndex::default();
    let ifa = if opts.enable_ifa {
        IfaSnapshot::new_tiered(default_ix.clone(), im::OrdSet::new(), None)
    } else {
        IfaSnapshot::default()
    };
    Ok(V8OpenOutput {
        superblock,
        nodes,
        wal,
        default_ix,
        named_ix: GraphIndexes::default(),
        ifa,
        named_registry: im::OrdSet::new(),
        inventory_complete: true,
        graph_generations: im::OrdMap::new(),
        reifier_ix: TieredReifierIndex::default(),
        super_gen: 0,
        base_txid: 0,
        committed_txid: 0,
        effective_alloc_floor: 0,
        manifest_gen: 0,
        manifest_seq: 0,
        manifest_verify_ms: 0,
        init_cold_seq: 0,
    })
}

pub(crate) fn verify_v8_head_tail_prechecks(
    dir: &Path,
    manifest: &V8Manifest,
) -> Result<(), StorageError> {
    if manifest.covered_str_len < crate::node::str_prefix::RST8_HEADER_SIZE {
        return Err(StorageError::Corruption(format!(
            "RMNF covered_str_len {} < RST8 header",
            manifest.covered_str_len
        )));
    }
    let (shc, stc) =
        compute_head_tail_64k_crc32(&dir.join("str_store.dat"), manifest.covered_str_len)?;
    if shc != manifest.str_head_crc32 || stc != manifest.str_tail_crc32 {
        return Err(StorageError::Corruption(
            "v8 str_store.dat 首尾 64 KiB CRC32 与 MANIFEST 不匹配".into(),
        ));
    }
    let (thc, ttc) = compute_head_tail_64k_crc32(&dir.join("tt.dat"), manifest.covered_tt_len)?;
    if thc != manifest.tt_head_crc32 || ttc != manifest.tt_tail_crc32 {
        return Err(StorageError::Corruption(
            "v8 tt.dat 首尾 64 KiB CRC32 与 MANIFEST 不匹配".into(),
        ));
    }
    let (rhc, rtc) = compute_head_tail_64k_crc32(&dir.join("rix.dat"), manifest.covered_rix_len)?;
    if rhc != manifest.rix_head_crc32 || rtc != manifest.rix_tail_crc32 {
        return Err(StorageError::Corruption(
            "v8 rix.dat 首尾 64 KiB CRC32 与 MANIFEST 不匹配".into(),
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn open_v8_dataset(
    dir: &Path,
    tenant: u32,
    effective_read_only: bool,
    opts: &crate::disk::DiskOptions,
    superblock: PageStore,
    sb_opt: Option<SuperblockV8>,
    fresh: bool,
    cold_counters: &Arc<crate::cold::ColdRuntimeCounters>,
    active_cold_read_mode: ColdReadMode,
) -> Result<V8OpenOutput, StorageError> {
    if fresh {
        return init_fresh_v8_dir(dir, tenant, opts, superblock);
    }
    let sb = sb_opt.ok_or_else(|| StorageError::Corruption("missing v8 superblock".into()))?;
    let verify_start = std::time::Instant::now();
    let salt = tenant_salt(tenant);
    let salt_fp = compute_salt_fingerprint(&salt);
    let salt_fp_lo = u64::from_le_bytes(salt_fp[0..8].try_into().unwrap());
    let manifest = read_and_verify_manifest(dir, &sb, salt_fp_lo)?;
    let (mut named_registry, inventory_complete) = read_and_verify_graphs_cow(
        dir,
        manifest.manifest_gen,
        manifest.graphs_page_count,
        manifest.graphs_crc32,
    )?;
    verify_v8_head_tail_prechecks(dir, &manifest)?;

    let mut mounted = mount_v8_manifest_segments(
        dir,
        tenant,
        salt_fp,
        &manifest,
        opts,
        cold_counters,
        active_cold_read_mode,
    )?;
    let manifest_verify_ms = verify_start.elapsed().as_millis() as u64;

    let mut nodes_cold_opts = opts.dict_cold_options();
    nodes_cold_opts.cold_read_mode = active_cold_read_mode;
    let require_nodes_file =
        manifest.nodes_pages > 1 || !named_registry.is_empty() || !mounted.def_runs.is_empty();
    let ckpt_rdis = std::mem::take(&mut mounted.ckpt_rdis);
    let premounted_rtt = mounted.premounted_rtt.take();
    let premounted_rrx = mounted.premounted_rrx.take();
    let nodes = NodeStore::open_v8_with_cold_dict(
        dir,
        salt,
        effective_read_only,
        require_nodes_file,
        opts.node_cache_options(),
        nodes_cold_opts,
        V8NodeOpenSpec {
            covered_str_len: manifest.covered_str_len,
            manifest_prefixes: manifest.prefixes.clone(),
            ckpt_rdis,
            premounted_rtt,
            premounted_rrx,
            expected_ckpt_nodes_pages: Some(manifest.nodes_pages),
            covered_rix_len: manifest.covered_rix_len,
            unpack_rdis_to_hot: !opts.cold_tier_enabled,
            inline_scalars: manifest.inline_scalars(),
        },
    )?;

    let mut reifier_ix = TieredReifierIndex::default();
    let base_rrx = nodes.take_mounted_base_rrx()?;
    let mut cold_dense = mounted.cold_dense.take();
    let (mut default_ix, mut named_ix, mut ifa_dense_hot, mut ifa_dense_cold) =
        if !opts.cold_tier_enabled {
            let (d, n) = unpack_cold_indexes_to_hot(
                &mounted.def_runs,
                &mounted.nam_runs,
                mounted.cold_del.as_ref(),
            )?;
            if let Some(rrx) = base_rrx {
                let mut cur = rrx.cursor();
                while let Some((h, rid, gid)) = cur.next_entry()? {
                    reifier_ix.try_insert(h, rid, gid)?;
                }
            }
            let mut d_hot = im::OrdSet::new();
            if opts.enable_ifa && manifest.enable_ifa() {
                if let Some(ref rds) = cold_dense {
                    let mut cur = rds.try_iter();
                    while let Some(s) = cur.next_subject()? {
                        d_hot.insert(s);
                    }
                }
            }
            (d, n, d_hot, None)
        } else {
            let mut d = TripleIndex::default();
            let mut n = GraphIndexes::default();
            let (ds, dp, do_) = mounted
                .cold_del
                .as_ref()
                .map(|c| (c.del_spo.clone(), c.del_pos.clone(), c.del_osp.clone()))
                .unwrap_or_else(|| (RecSet::new(), RecSet::new(), RecSet::new()));
            d.core.replace_cold_and_hot(
                std::mem::take(&mut mounted.def_runs),
                RecSet::new(),
                RecSet::new(),
                RecSet::new(),
                ds,
                dp,
                do_,
            );
            let (dg, dgo, dgp) = mounted
                .cold_del
                .as_ref()
                .map(|c| (c.del_gspo.clone(), c.del_gosp.clone(), c.del_gpos.clone()))
                .unwrap_or_else(|| (RecSet::new(), RecSet::new(), RecSet::new()));
            n.core.replace_cold_and_hot(
                std::mem::take(&mut mounted.nam_runs),
                std::mem::take(&mut mounted.raw_cold_counts),
                RecSet::new(),
                RecSet::new(),
                RecSet::new(),
                dg,
                dgo,
                dgp,
            );
            if let Some(rrx) = base_rrx {
                reifier_ix.replace_cold_and_clear_hot(vec![rrx]);
            }
            let d_cold = if opts.enable_ifa && manifest.enable_ifa() {
                cold_dense.take()
            } else {
                None
            };
            (d, n, im::OrdSet::new(), d_cold)
        };
    drop(cold_dense);
    drop(mounted);

    for op in nodes.take_initial_rix_v7()? {
        if op.attach {
            reifier_ix.try_insert(op.tt_hash, op.reifier_id, op.graph_id)?;
        } else {
            reifier_ix.try_remove(op.tt_hash, op.reifier_id, op.graph_id)?;
        }
    }

    let (wal, txs, max_committed) = if effective_read_only {
        Wal::open_readonly(&dir.join("wal.log"))?
    } else {
        Wal::open(&dir.join("wal.log"))?
    };

    for (txid, ops) in &txs {
        if *txid <= sb.last_ckpt {
            continue;
        }
        for op in ops {
            if let WalOp::DictEntry { id, encoded, text } = op {
                nodes.replay_dict_entry(*id, encoded, text.as_deref())?;
            }
        }
    }

    if opts.enable_ifa && !manifest.enable_ifa() {
        if !effective_read_only && opts.cold_tier_enabled {
            let seq = max_rds_seq_in_dir(dir) + 1;
            let (tmp_p, fin_p) = runtime_rds_paths(dir, seq);
            let cnt = write_rds_with_flags(
                &tmp_p,
                Some(&fin_p),
                RDS_FLAG_V8_NO_VOT,
                false,
                tenant,
                manifest.manifest_gen,
                0,
                0,
                DenseSubjectsFromSpoIter::new(default_ix.try_iter_spo()),
            )?;
            if cnt > 0 {
                ifa_dense_cold = Some(Arc::new(ColdDenseSubjects::open_file(
                    &fin_p,
                    active_cold_read_mode,
                    opts.ifa_cache_max_bytes,
                    false,
                    manifest.manifest_gen,
                    seq,
                    true,
                )?));
            } else {
                let _ = std::fs::remove_file(&fin_p);
            }
        } else {
            for s in DenseSubjectsFromSpoIter::new(default_ix.try_iter_spo()) {
                ifa_dense_hot.insert(s?);
            }
        }
    }

    let mut ifa = if opts.enable_ifa {
        IfaSnapshot::new_tiered(default_ix.clone(), ifa_dense_hot, ifa_dense_cold)
    } else {
        IfaSnapshot::default()
    };

    let base_txid = sb.last_ckpt;
    let mut graph_generations =
        if let Some(loaded) = crate::graph_gen::try_load_matching(dir, base_txid) {
            loaded
        } else if base_txid > 0 {
            let mut baseline = im::OrdMap::new();
            if !default_ix.is_empty() {
                baseline.insert(DEFAULT_GRAPH, base_txid);
            }
            for &gid in &named_registry {
                baseline.insert(gid, base_txid);
            }
            for gid in named_ix.named_graphs() {
                baseline.insert(gid, base_txid);
            }
            baseline
        } else {
            im::OrdMap::new()
        };

    let mut wal_delta_ops: Vec<(bool, QuadRec)> = Vec::new();
    let mut wal_delta_graphs: HashMap<u64, bool> = HashMap::new();
    for (txid, ops) in &txs {
        if *txid <= sb.last_ckpt {
            continue;
        }
        for op in ops {
            match op {
                WalOp::DictEntry { .. } | WalOp::Commit | WalOp::Checkpoint { .. } => {}
                WalOp::GraphState { graph, exists } => {
                    wal_delta_graphs.insert(*graph, *exists);
                    let changed = if *exists {
                        named_registry.insert(*graph).is_none()
                    } else {
                        named_registry.remove(graph).is_some()
                    };
                    if changed {
                        graph_generations.insert(*graph, *txid);
                    }
                }
                WalOp::InsertBatch(qs) => {
                    for &q in qs {
                        if q.0 != DEFAULT_GRAPH {
                            named_registry.insert(q.0);
                        }
                        graph_generations.insert(q.0, *txid);
                        wal_delta_ops.push((true, q));
                    }
                    crate::disk::apply_insert(
                        &mut default_ix,
                        &mut named_ix,
                        &mut ifa,
                        opts.enable_ifa,
                        qs,
                    )?;
                    crate::disk::apply_rix_from_quads(&nodes, &mut reifier_ix, qs, true)?;
                }
                WalOp::RemoveBatch(qs) => {
                    for &q in qs {
                        graph_generations.insert(q.0, *txid);
                        wal_delta_ops.push((false, q));
                    }
                    crate::disk::apply_remove(
                        &mut default_ix,
                        &mut named_ix,
                        &mut ifa,
                        opts.enable_ifa,
                        qs,
                    )?;
                    crate::disk::apply_rix_from_quads(&nodes, &mut reifier_ix, qs, false)?;
                }
            }
        }
    }

    match opts.verify_on_open {
        VerifyOnOpenMode::Fast => {
            crate::disk::validate_delta_references(&nodes, &wal_delta_ops, &wal_delta_graphs)?;
        }
        VerifyOnOpenMode::Full => {
            verify_v8_opened_full(
                dir,
                &salt,
                &manifest,
                active_cold_read_mode,
                opts.cold_cache_max_bytes,
                &nodes,
                &default_ix,
                &named_ix,
                &named_registry,
                &reifier_ix,
            )?;
        }
    }

    if !effective_read_only {
        if !txs.is_empty() {
            nodes.flush_str_store_buf()?;
        }
        nodes.commit_pending_tt_rix_tail_truncate()?;
        cleanup_v8_orphans(dir, &manifest);
    }

    let init_cold_seq = max_cold_seq_in_dir(dir)
        .max(max_rds_seq_in_dir(dir))
        .max(max_rdf12_seq_in_dir(dir))
        .max(max_dict_cold_seq_in_dir(dir))
        .max(max_v8_extra_seq_in_dir(dir));

    let effective_alloc_floor = sb
        .alloc_floor
        .max(base_txid)
        .max(wal.recovered_allocation_floor());
    let committed_txid = base_txid.max(max_committed);

    Ok(V8OpenOutput {
        superblock,
        nodes,
        wal,
        default_ix,
        named_ix,
        ifa,
        named_registry,
        inventory_complete,
        graph_generations,
        reifier_ix,
        super_gen: sb.generation,
        base_txid,
        committed_txid,
        effective_alloc_floor,
        manifest_gen: manifest.manifest_gen,
        manifest_seq: manifest.manifest_seq,
        manifest_verify_ms,
        init_cold_seq,
    })
}
