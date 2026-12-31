//! Stage 2a & 2b 词典构建编排：预写前缀头 -> Phase 2.1 流式融合 -> 串行 TT 叶子 -> Phase 2.2（支持与 Stage 3 重叠）。

use super::dict_bg::{
    cleanup_bfwd, combine_dict_final, ArmAWork, ArmBWork, ArmCWork, DictStage3Inputs,
};
use super::dict_bucket::{
    process_bucket_fused, BoundarySlot, BucketEmitCtx, DictOutputGuard, SKEW_SLICE_THRESHOLD,
};
use super::dict_files::emit_tt_pinned_leaves_at;
use super::ingest::IngestOutput;
use super::prefix_sketch::FastPrefixMap;
use super::worker_cache::SinkWriter;
use super::{
    bucket_for_tag_key22, into_inner_or_corrupt, lock_or_corrupt, run_parallel_pool,
    BulkLoadConfig, BulkLoadPhaseTimings,
};
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{compute_bloom_block_count, BLOOM_BLOCK_BYTES};
use crate::node::str_prefix::{
    encode_rst8_header, encode_v8_prefix_def_into, MAX_PREFIXES, MIN_PREFIX_LEN,
};
use crate::v8::manifest::ManifestEntry;
use rena_rdf::encoded::TenantSalt;
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

pub(crate) struct DictOutput {
    pub(crate) unique_dict_terms: u64,
    pub(crate) triple_terms: u64,
    pub(crate) named_registry: im::OrdSet<u64>,
    pub(crate) prefixes: Vec<String>,
    pub(crate) covered_nodes_pages: u32,
    pub(crate) covered_next_ordinal: u32,
    pub(crate) covered_str_len: u64,
    pub(crate) str_head_crc32: u32,
    pub(crate) str_tail_crc32: u32,
    pub(crate) covered_tt_len: u64,
    pub(crate) tt_head_crc32: u32,
    pub(crate) tt_tail_crc32: u32,
    pub(crate) dict_manifest_entries: Vec<ManifestEntry>,
    pub(crate) quad_join_paths: Vec<PathBuf>,
    pub(crate) inline_slot_paths: Vec<PathBuf>,
    pub(crate) reifier_ref_paths: Vec<PathBuf>,
    pub(crate) chunk_pred_paths: Vec<PathBuf>,
    pub(crate) pred_id_table: Vec<u64>,
}

fn select_global_prefixes(raw_counts: HashMap<String, u64>) -> (Vec<String>, FastPrefixMap) {
    let mut ranked: Vec<(String, u64)> = raw_counts
        .into_iter()
        .filter(|(p, c)| *c >= 2 && p.len() >= MIN_PREFIX_LEN && p.len() <= 255)
        .collect();
    ranked.sort_unstable_by(|a, b| {
        let sa = a.1.saturating_mul((a.0.len().saturating_sub(2)) as u64);
        let sb = b.1.saturating_mul((b.0.len().saturating_sub(2)) as u64);
        sb.cmp(&sa).then_with(|| a.0.cmp(&b.0))
    });
    ranked.truncate(MAX_PREFIXES);
    let prefixes: Vec<String> = ranked.into_iter().map(|(p, _)| p).collect();
    let pfx_map = FastPrefixMap::from_prefixes(&prefixes);
    (prefixes, pfx_map)
}

fn compute_skew_threshold(slot_ref_paths: &[PathBuf]) -> u64 {
    let total: u64 = slot_ref_paths
        .iter()
        .map(|p| std::fs::metadata(p).map_or(0, |m| m.len()))
        .sum();
    let mean = total / (slot_ref_paths.len().max(1) as u64);
    mean.saturating_mul(2).max(SKEW_SLICE_THRESHOLD)
}

pub(crate) struct PreparedDict {
    pub(crate) can_overlap: bool,
    guard: DictOutputGuard,
    bg_reserved_bytes: u64,
    prefixes: Vec<String>,
    unique_dict_terms: u64,
    next_ord: u32,
    covered_str_len: u64,
    quad_join_paths: Vec<PathBuf>,
    inline_slot_paths: Vec<PathBuf>,
    reifier_ref_paths: Vec<PathBuf>,
    chunk_pred_paths: Vec<PathBuf>,
    pred_id_table: Vec<u64>,
    b_fwd_cleanup: Vec<PathBuf>,
    arm_a: ArmAWork,
    arm_b: ArmBWork,
    arm_c: ArmCWork,
}

impl PreparedDict {
    pub(crate) fn split_serial(
        self,
    ) -> (
        DictOutputGuard,
        ArmAWork,
        ArmBWork,
        ArmCWork,
        Vec<PathBuf>,
        DictStage3Inputs,
    ) {
        let s3 = DictStage3Inputs {
            unique_dict_terms: self.unique_dict_terms,
            named_registry: im::OrdSet::new(),
            prefixes: self.prefixes,
            covered_next_ordinal: self.next_ord,
            covered_str_len: self.covered_str_len,
            quad_join_paths: self.quad_join_paths,
            inline_slot_paths: self.inline_slot_paths,
            reifier_ref_paths: self.reifier_ref_paths,
            chunk_pred_paths: self.chunk_pred_paths,
            pred_id_table: self.pred_id_table,
            bg_reserved_bytes: self.bg_reserved_bytes,
        };
        (
            self.guard,
            self.arm_a,
            self.arm_b,
            self.arm_c,
            self.b_fwd_cleanup,
            s3,
        )
    }
}

pub(crate) fn prepare_pipelined(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    ingest: IngestOutput,
    join_shards: usize,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<PreparedDict, StorageError> {
    let skew_threshold = compute_skew_threshold(&ingest.slot_ref_paths);
    prepare_dict_phase21(
        config,
        tmp_dir,
        salt,
        ingest,
        join_shards,
        skew_threshold,
        timings,
    )
}

fn prepare_dict_phase21(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    ingest: IngestOutput,
    join_shards: usize,
    skew_threshold: u64,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<PreparedDict, StorageError> {
    let dir = &config.dir;
    let buckets = ingest.term_def_paths.len();
    let budget_bytes = (config.memory_budget_mb as u64) * 1024 * 1024;
    let tight_budget = config.memory_budget_mb <= 128;
    let mid_budget = config.memory_budget_mb <= 512;
    let (
        fwd_rdr_cap,
        join_w_cap,
        local_shard_init,
        local_shard_flush,
        max_est_unique,
        max_arena_cap,
    ) = if tight_budget {
        (
            32 * 1024,
            32 * 1024,
            4 * 1024,
            8 * 1024,
            32_768,
            4 * 1024 * 1024,
        )
    } else if mid_budget {
        (
            64 * 1024,
            64 * 1024,
            8 * 1024,
            64 * 1024,
            65_536,
            8 * 1024 * 1024,
        )
    } else {
        (
            128 * 1024,
            256 * 1024,
            16 * 1024,
            256 * 1024,
            262_144,
            64 * 1024 * 1024,
        )
    };
    let direct_join = !tight_budget && local_shard_flush >= 64 * 1024;

    let guard = DictOutputGuard::new(dir);

    let t_str = Instant::now();
    let (prefixes, pfx_map) = select_global_prefixes(ingest.prefix_counts);
    let str_path = dir.join("str_store.dat");
    let mut str_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(&str_path)?;
    let mut hdr_init = Vec::with_capacity(16 + prefixes.len() * 64);
    hdr_init.extend_from_slice(&encode_rst8_header(salt));
    for (pid, pfx) in prefixes.iter().enumerate() {
        encode_v8_prefix_def_into(&mut hdr_init, pid as u16, pfx);
    }
    str_file.write_all(&hdr_init)?;
    let str_init_len = hdr_init.len() as u64;
    let str_writer = Mutex::new((str_file, str_init_len));
    drop(hdr_init);

    let nodes_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(dir.join("nodes.dat"))?;
    let mut str_ms_acc = t_str.elapsed().as_millis() as u64;

    let quad_join_paths: Vec<PathBuf> = (0..join_shards)
        .map(|j| tmp_dir.join(format!("quad_join_{j}.bin")))
        .collect();
    let join_writers: Vec<Mutex<SinkWriter>> = quad_join_paths
        .iter()
        .map(|p| SinkWriter::open(p, direct_join, join_w_cap).map(Mutex::new))
        .collect::<Result<Vec<_>, StorageError>>()?;
    let b_fwd_paths: Vec<PathBuf> = (0..buckets)
        .map(|b| tmp_dir.join(format!("b_fwd_{b}.bin")))
        .collect();

    let mut extra_by_bucket: Vec<Vec<[u8; 23]>> = vec![Vec::new(); buckets];
    for (tag, key22) in &ingest.extra_named_graph_keys {
        let b = bucket_for_tag_key22(*tag, key22, buckets);
        let mut k23 = [0u8; 23];
        k23[0] = *tag;
        k23[1..23].copy_from_slice(key22);
        extra_by_bucket[b].push(k23);
    }
    let mut pred_keys_by_bucket: Vec<Vec<(u16, [u8; 23])>> = vec![Vec::new(); buckets];
    let pred_entry_len = ingest.fast_pred_entries.len();
    for (idx, (k23, bucket)) in ingest.fast_pred_entries.into_iter().enumerate() {
        pred_keys_by_bucket[bucket].push((idx as u16, k23));
    }
    let pred_id_acc = Mutex::new(vec![0u64; pred_entry_len]);

    let t_dedup = Instant::now();
    let mut bucket_meta: Vec<(usize, u64, u64)> = (0..buckets)
        .map(|b| {
            let td_sz = std::fs::metadata(&ingest.term_def_paths[b]).map_or(0, |m| m.len());
            let sr_sz = std::fs::metadata(&ingest.slot_ref_paths[b]).map_or(0, |m| m.len());
            let weight = td_sz.saturating_add(if sr_sz <= skew_threshold { sr_sz } else { 0 });
            (b, td_sz, weight)
        })
        .collect();
    let mut td_desc: Vec<u64> = bucket_meta.iter().map(|x| x.1).collect();
    td_desc.sort_unstable_by_key(|&sz| std::cmp::Reverse(sz));
    let join_w_buf = if direct_join {
        0
    } else {
        (join_shards as u64).saturating_mul(join_w_cap as u64)
    };
    let per_worker_shards = (join_shards as u64).saturating_mul(local_shard_flush as u64);
    let stage2_budget = (budget_bytes.saturating_mul(3)) / 5;
    let mut top_sum = join_w_buf;
    let mut stage2_threads = 1usize;
    for (i, &sz) in td_desc.iter().take(config.threads).enumerate() {
        let peak = (sz.saturating_mul(5) / 2)
            .saturating_add(1024 * 1024)
            .max(4 * 1024 * 1024)
            .saturating_add(per_worker_shards);
        let cand = top_sum.saturating_add(peak);
        if i == 0 || cand <= stage2_budget {
            top_sum = cand;
            stage2_threads = i + 1;
        } else {
            break;
        }
    }
    bucket_meta.sort_unstable_by_key(|x| std::cmp::Reverse(x.2));
    let lpt_order: Vec<usize> = bucket_meta.into_iter().map(|(b, _, _)| b).collect();

    let next_ord_atomic = AtomicU64::new(1);
    let boundary_slots = Mutex::new(Vec::<BoundarySlot>::new());
    let named_reg_acc = Mutex::new(im::OrdSet::<u64>::new());
    let tag_slices_acc = Mutex::new(vec![[(0u64, 0u64); 5]; buckets]);
    let skewed_acc = Mutex::new(Vec::<usize>::new());
    run_parallel_pool(stage2_threads, lpt_order, |b| {
        let ctx = BucketEmitCtx {
            term_def_path: &ingest.term_def_paths[b],
            slot_ref_path: &ingest.slot_ref_paths[b],
            b_fwd_path: &b_fwd_paths[b],
            str_writer: &str_writer,
            nodes_file: &nodes_file,
            next_ord_atomic: &next_ord_atomic,
            prefixes: &prefixes,
            pfx_map: &pfx_map,
            extra_named_keys: &extra_by_bucket[b],
            pred_keys: &pred_keys_by_bucket[b],
            pred_id_acc: &pred_id_acc,
            boundary_slots: &boundary_slots,
            named_reg_acc: &named_reg_acc,
            join_writers: &join_writers,
            join_shards,
            local_shard_init,
            local_shard_flush,
            skew_threshold,
            max_est_unique,
            max_arena_cap,
        };
        let res = process_bucket_fused(&ctx)?;
        lock_or_corrupt(&tag_slices_acc, "tag_slices_acc")?[b] = res.tag_slices;
        if res.skewed {
            lock_or_corrupt(&skewed_acc, "skewed_acc")?.push(b);
        }
        Ok(())
    })?;
    timings.dict_dedup_ms = t_dedup.elapsed().as_millis() as u64;
    let pred_id_table = into_inner_or_corrupt(pred_id_acc, "pred_id_acc")?;
    if pred_id_table.contains(&0) {
        return Err(StorageError::DictMiss(
            "bulk-load fast pred_id_table contains unresolved entry".into(),
        ));
    }

    let next_ord = u32::try_from(next_ord_atomic.load(Ordering::SeqCst))
        .map_err(|_| StorageError::Corruption("bulk-load next_ord overflow u32".into()))?;
    let unique_dict_terms = u64::from(next_ord - 1);
    let boundary_slots = into_inner_or_corrupt(boundary_slots, "boundary_slots")?;
    let tag_slices = into_inner_or_corrupt(tag_slices_acc, "tag_slices_acc")?;
    let skewed_buckets = into_inner_or_corrupt(skewed_acc, "skewed_acc")?;

    let t_tt_str = Instant::now();
    let (str_file, mut str_cursor_val) = into_inner_or_corrupt(str_writer, "str_writer")?;
    let tt_pinned_locs = emit_tt_pinned_leaves_at(
        &ingest.tt_leaves_path,
        &pfx_map,
        &str_file,
        &mut str_cursor_val,
    )?;
    let _ = std::fs::remove_file(&ingest.tt_leaves_path);
    let covered_str_len = str_cursor_val;
    str_ms_acc = str_ms_acc.saturating_add(t_tt_str.elapsed().as_millis() as u64);
    timings.dict_str_ms = str_ms_acc;

    let covered_nodes_pages_est = 1 + if unique_dict_terms == 0 {
        0u32
    } else {
        u32::try_from(unique_dict_terms.div_ceil(crate::node::slot_codec::SLOTS_PER_PAGE_V2))
            .map_err(|_| StorageError::Corruption("nodes pages overflow u32".into()))?
    };

    let non_empty_fwd = b_fwd_paths
        .iter()
        .filter(|p| std::fs::metadata(p).is_ok_and(|m| m.len() > 0))
        .count() as u64;
    let tt_defs_bytes = std::fs::metadata(&ingest.tt_defs_path).map_or(0, |m| m.len());
    let arm_b_bloom_cap = (budget_bytes / 16).min(64 * 1024 * 1024);
    let est_bloom_bytes = (compute_bloom_block_count(unique_dict_terms)? as u64)
        .saturating_mul(BLOOM_BLOCK_BYTES as u64);
    let bloom_cap_for_rdic = if !tight_budget && est_bloom_bytes <= arm_b_bloom_cap {
        arm_b_bloom_cap as usize
    } else {
        0
    };
    let reserved_bloom = if bloom_cap_for_rdic > 0 {
        est_bloom_bytes
    } else {
        8 * 1024 * 1024
    };
    let skewed_max_map_bytes = skewed_buckets
        .iter()
        .filter_map(|&b| {
            std::fs::metadata(&b_fwd_paths[b])
                .ok()
                .map(|m| m.len().saturating_mul(5) / 3)
        })
        .max()
        .unwrap_or(0);
    let arm_a_buf = 1024 * 1024u64;
    let arm_b_buf = reserved_bloom
        .saturating_add(non_empty_fwd.saturating_mul(fwd_rdr_cap as u64))
        .saturating_add(tt_defs_bytes.saturating_mul(2));
    let per_slice_buf = (256 * 1024u64).saturating_add(per_worker_shards);
    let rem_for_c = (budget_bytes / 2)
        .saturating_sub(arm_a_buf + arm_b_buf + join_w_buf + skewed_max_map_bytes);
    let can_overlap = !tight_budget && rem_for_c >= per_slice_buf;
    let lookup_threads = if can_overlap {
        (rem_for_c / per_slice_buf.max(1)).clamp(1, config.threads.max(1) as u64) as usize
    } else {
        ((budget_bytes / 2).saturating_sub(join_w_buf + skewed_max_map_bytes)
            / per_slice_buf.max(1))
        .clamp(1, config.threads.max(1) as u64) as usize
    };
    let salt_fp = crate::node::dict_cold::format::compute_salt_fingerprint(salt);

    Ok(PreparedDict {
        guard,
        can_overlap,
        bg_reserved_bytes: arm_a_buf.saturating_add(arm_b_buf),
        prefixes,
        unique_dict_terms,
        next_ord,
        covered_str_len,
        quad_join_paths,
        inline_slot_paths: ingest.inline_slot_paths,
        reifier_ref_paths: ingest.reifier_ref_paths,
        chunk_pred_paths: ingest.chunk_pred_paths,
        pred_id_table,
        b_fwd_cleanup: b_fwd_paths.clone(),
        arm_a: ArmAWork {
            str_file,
            nodes_file,
            str_path,
            boundary_slots,
            unique_dict_terms,
            next_ord,
            covered_str_len,
        },
        arm_b: ArmBWork {
            dir: dir.to_path_buf(),
            unique_dict_terms,
            tt_pinned_locs,
            b_fwd_paths: b_fwd_paths.clone(),
            tag_slices,
            fwd_rdr_cap,
            inline_scalars: config.inline_scalars,
            salt: *salt,
            salt_fp,
            covered_nodes_pages_est,
            next_ord,
            covered_str_len,
            bloom_cap_for_rdic,
            has_triple_terms: ingest.has_triple_terms,
            tt_defs_bytes,
            tt_defs_path: ingest.tt_defs_path,
        },
        arm_c: ArmCWork {
            skewed_buckets,
            b_fwd_paths,
            slot_ref_paths: ingest.slot_ref_paths,
            fwd_rdr_cap,
            lookup_threads,
            join_shards,
            local_shard_init,
            local_shard_flush,
            join_writers,
            named_reg_acc,
        },
    })
}

pub(crate) fn run_dict_emit_guarded(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    ingest: IngestOutput,
    join_shards: usize,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<(DictOutput, DictOutputGuard), StorageError> {
    let skew_threshold = compute_skew_threshold(&ingest.slot_ref_paths);
    run_dict_emit_with_threshold_guarded(
        config,
        tmp_dir,
        salt,
        ingest,
        join_shards,
        skew_threshold,
        timings,
    )
}

#[cfg(test)]
pub(crate) fn run_dict_emit_with_threshold(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    ingest: IngestOutput,
    join_shards: usize,
    skew_threshold: u64,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<DictOutput, StorageError> {
    let (out, mut guard) = run_dict_emit_with_threshold_guarded(
        config,
        tmp_dir,
        salt,
        ingest,
        join_shards,
        skew_threshold,
        timings,
    )?;
    guard.disarm();
    Ok(out)
}

pub(crate) fn run_dict_emit_with_threshold_guarded(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    ingest: IngestOutput,
    join_shards: usize,
    skew_threshold: u64,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<(DictOutput, DictOutputGuard), StorageError> {
    let prep = prepare_dict_phase21(
        config,
        tmp_dir,
        salt,
        ingest,
        join_shards,
        skew_threshold,
        timings,
    )?;
    let (ra, rb, rc) = if prep.can_overlap {
        let arm_a = prep.arm_a;
        let arm_b = prep.arm_b;
        let arm_c = prep.arm_c;
        std::thread::scope(|s| {
            let ha = s.spawn(|| arm_a.run());
            let hb = s.spawn(|| arm_b.run());
            let rc = arm_c.run();
            let ra = ha
                .join()
                .unwrap_or_else(|_| Err(StorageError::Corruption("arm A panicked".into())));
            let rb = hb
                .join()
                .unwrap_or_else(|_| Err(StorageError::Corruption("arm B panicked".into())));
            (ra, rb, rc)
        })
    } else {
        let ra = prep.arm_a.run();
        let rb = prep.arm_b.run();
        let rc = prep.arm_c.run();
        (ra, rb, rc)
    };
    cleanup_bfwd(&prep.b_fwd_cleanup);
    let final_meta = combine_dict_final(ra?, rb?);
    let (named_registry, lookup_ms) = rc?;
    timings.dict_nodes_ms = final_meta.nodes_ms;
    timings.dict_rdic_ms = final_meta.rdic_ms;
    timings.dict_lookup_ms = lookup_ms;
    Ok((
        DictOutput {
            unique_dict_terms: prep.unique_dict_terms,
            triple_terms: final_meta.triple_terms,
            named_registry,
            prefixes: prep.prefixes,
            covered_nodes_pages: final_meta.covered_nodes_pages,
            covered_next_ordinal: prep.next_ord,
            covered_str_len: prep.covered_str_len,
            str_head_crc32: final_meta.str_head_crc32,
            str_tail_crc32: final_meta.str_tail_crc32,
            covered_tt_len: final_meta.covered_tt_len,
            tt_head_crc32: final_meta.tt_head_crc32,
            tt_tail_crc32: final_meta.tt_tail_crc32,
            dict_manifest_entries: final_meta.dict_manifest_entries,
            quad_join_paths: prep.quad_join_paths,
            inline_slot_paths: prep.inline_slot_paths,
            reifier_ref_paths: prep.reifier_ref_paths,
            chunk_pred_paths: prep.chunk_pred_paths,
            pred_id_table: prep.pred_id_table,
        },
        prep.guard,
    ))
}
