//! `#224` Stage 2 Phase 2.2 后台任务（Arm A `str/nodes` 收尾、Arm B `RDIC v2+.rtt`、Arm C 倾斜切片）
//! 与 Stage 3 流水线重叠交接契约。

use super::dict_files::{
    process_tt_defs_and_rtt, write_nodes_boundary_pages_and_hdr, TagRangeFwdIter,
};
use super::dict_lookup::sweep_skewed_bucket;
use super::worker_cache::SinkWriter;
use super::{into_inner_or_corrupt, lock_or_corrupt};
use crate::error::StorageError;
use crate::node::dict_cold::builder::{FwdMergeInput, RdicBuildMeta, StrMergeInput};
use crate::node::dict_cold::builder_v2::{build_rdic_v2_file_with_bloom_hint, RdicV2BuildOpts};
use crate::node::str_store::StrLoc;
use crate::v8::compute_head_tail_64k_crc32;
use crate::v8::manifest::{ManifestEntry, SegmentKind};
use rena_rdf::encoded::TenantSalt;
use std::fs::File;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

pub(crate) struct DictFinalMeta {
    pub(crate) covered_nodes_pages: u32,
    pub(crate) str_head_crc32: u32,
    pub(crate) str_tail_crc32: u32,
    pub(crate) triple_terms: u64,
    pub(crate) covered_tt_len: u64,
    pub(crate) tt_head_crc32: u32,
    pub(crate) tt_tail_crc32: u32,
    pub(crate) dict_manifest_entries: Vec<ManifestEntry>,
    pub(crate) nodes_ms: u64,
    pub(crate) rdic_ms: u64,
}

pub(crate) struct DictStage3Inputs {
    pub(crate) unique_dict_terms: u64,
    pub(crate) named_registry: im::OrdSet<u64>,
    pub(crate) prefixes: Vec<String>,
    pub(crate) covered_next_ordinal: u32,
    pub(crate) covered_str_len: u64,
    pub(crate) quad_join_paths: Vec<PathBuf>,
    pub(crate) inline_slot_paths: Vec<PathBuf>,
    pub(crate) reifier_ref_paths: Vec<PathBuf>,
    pub(crate) chunk_pred_paths: Vec<PathBuf>,
    pub(crate) pred_id_table: Vec<u64>,
    pub(crate) bg_reserved_bytes: u64,
}

pub(crate) struct ArmAWork {
    pub(crate) str_file: File,
    pub(crate) nodes_file: File,
    pub(crate) str_path: PathBuf,
    pub(crate) boundary_slots: Vec<super::dict_bucket::BoundarySlot>,
    pub(crate) unique_dict_terms: u64,
    pub(crate) next_ord: u32,
    pub(crate) covered_str_len: u64,
}

impl ArmAWork {
    pub(crate) fn run(self) -> Result<(u32, u32, u32, u64), StorageError> {
        let t = Instant::now();
        self.str_file.sync_all()?;
        let (shc, stc) = compute_head_tail_64k_crc32(&self.str_path, self.covered_str_len)?;
        let pages = write_nodes_boundary_pages_and_hdr(
            &self.nodes_file,
            self.boundary_slots,
            self.unique_dict_terms,
            self.next_ord,
        )?;
        Ok((pages, shc, stc, t.elapsed().as_millis() as u64))
    }
}

pub(crate) struct ArmBWork {
    pub(crate) dir: PathBuf,
    pub(crate) unique_dict_terms: u64,
    pub(crate) tt_pinned_locs: Vec<(u128, StrLoc)>,
    pub(crate) b_fwd_paths: Vec<PathBuf>,
    pub(crate) tag_slices: Vec<[(u64, u64); 5]>,
    pub(crate) fwd_rdr_cap: usize,
    pub(crate) inline_scalars: bool,
    pub(crate) salt: TenantSalt,
    pub(crate) salt_fp: [u8; 16],
    pub(crate) covered_nodes_pages_est: u32,
    pub(crate) next_ord: u32,
    pub(crate) covered_str_len: u64,
    pub(crate) bloom_cap_for_rdic: usize,
    pub(crate) has_triple_terms: bool,
    pub(crate) tt_defs_bytes: u64,
    pub(crate) tt_defs_path: PathBuf,
}

pub(crate) type ArmAResult = (u32, u32, u32, u64);
pub(crate) type ArmBResult = (u64, u64, u32, u32, Vec<ManifestEntry>, u64);

impl ArmBWork {
    pub(crate) fn run(self) -> Result<ArmBResult, StorageError> {
        let t = Instant::now();
        let mut local_entries = Vec::new();
        if self.unique_dict_terms > 0 || !self.tt_pinned_locs.is_empty() {
            let mut fwd_iter =
                TagRangeFwdIter::new(self.b_fwd_paths, self.tag_slices, self.fwd_rdr_cap);
            let fwd_inputs: Vec<(u16, FwdMergeInput<'_>)> = if self.unique_dict_terms > 0 {
                vec![(0u16, FwdMergeInput::Iter(&mut fwd_iter))]
            } else {
                Vec::new()
            };
            let mut tt_str_iter = self.tt_pinned_locs.iter().copied().map(Ok);
            let str_inputs: Vec<(u16, StrMergeInput<'_>)> = if self.tt_pinned_locs.is_empty() {
                Vec::new()
            } else {
                vec![(0u16, StrMergeInput::Iter(&mut tt_str_iter))]
            };
            let meta = RdicBuildMeta {
                checkpoint_bound: true,
                inline_scalars: self.inline_scalars,
                sync_file: true,
                super_gen: 1,
                salt: self.salt,
                covered_nodes_pages: self.covered_nodes_pages_est,
                covered_next_ordinal: self.next_ord,
                covered_generation: 0,
                covered_str_len: self.covered_str_len,
                nodes_digest: 0,
                str_digest: 0,
            };
            let rdic_opts = RdicV2BuildOpts {
                allow_tombstones: false,
                strip_tombstones: false,
                v8_no_digest: true,
                omit_str_index: true,
            };
            let rdi_name = "cold_dict_c1_1.rdi".to_string();
            let rdi_fin = self.dir.join(&rdi_name);
            let _ = build_rdic_v2_file_with_bloom_hint(
                &self.dir.join("cold_dict_c1_1.rdi.tmp"),
                &rdi_fin,
                &meta,
                rdic_opts,
                fwd_inputs,
                str_inputs,
                Some(self.unique_dict_terms),
                self.bloom_cap_for_rdic,
            )?;
            let (file_bytes, hdr_crc32, ftr_crc32) =
                crate::v8::compute_segment_hdr_ftr_crc32(&rdi_fin, 128)?;
            local_entries.push(ManifestEntry {
                kind: SegmentKind::ColdDict,
                flags: 0,
                seq: 1,
                file_bytes,
                hdr_crc32,
                ftr_crc32,
                file_name: rdi_name,
            });
        }
        let (triple_terms, covered_tt_len, tt_head_crc32, tt_tail_crc32, tt_entry) =
            if self.has_triple_terms || self.tt_defs_bytes > 0 {
                process_tt_defs_and_rtt(&self.dir, &self.tt_defs_path, self.salt_fp)?
            } else {
                (0, 0, 0, 0, None)
            };
        let _ = std::fs::remove_file(&self.tt_defs_path);
        if let Some(e) = tt_entry {
            local_entries.push(e);
        }
        Ok((
            triple_terms,
            covered_tt_len,
            tt_head_crc32,
            tt_tail_crc32,
            local_entries,
            t.elapsed().as_millis() as u64,
        ))
    }
}

pub(crate) struct ArmCWork {
    pub(crate) skewed_buckets: Vec<usize>,
    pub(crate) b_fwd_paths: Vec<PathBuf>,
    pub(crate) slot_ref_paths: Vec<PathBuf>,
    pub(crate) fwd_rdr_cap: usize,
    pub(crate) lookup_threads: usize,
    pub(crate) join_shards: usize,
    pub(crate) local_shard_init: usize,
    pub(crate) local_shard_flush: usize,
    pub(crate) join_writers: Vec<Mutex<SinkWriter>>,
    pub(crate) named_reg_acc: Mutex<im::OrdSet<u64>>,
}

impl ArmCWork {
    pub(crate) fn run(self) -> Result<(im::OrdSet<u64>, u64), StorageError> {
        let t = Instant::now();
        for &b in &self.skewed_buckets {
            sweep_skewed_bucket(
                b,
                &self.b_fwd_paths[b],
                &self.slot_ref_paths[b],
                self.fwd_rdr_cap,
                self.lookup_threads,
                self.join_shards,
                self.local_shard_init,
                self.local_shard_flush,
                &self.join_writers,
                &self.named_reg_acc,
            )?;
        }
        for m in &self.join_writers {
            lock_or_corrupt(m, "quad_join flush")?.flush()?;
        }
        let ng = into_inner_or_corrupt(self.named_reg_acc, "named_reg_acc")?;
        Ok((ng, t.elapsed().as_millis() as u64))
    }
}

pub(crate) fn cleanup_bfwd(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

pub(crate) fn combine_dict_final(a: ArmAResult, b: ArmBResult) -> DictFinalMeta {
    DictFinalMeta {
        covered_nodes_pages: a.0,
        str_head_crc32: a.1,
        str_tail_crc32: a.2,
        nodes_ms: a.3,
        triple_terms: b.0,
        covered_tt_len: b.1,
        tt_head_crc32: b.2,
        tt_tail_crc32: b.3,
        dict_manifest_entries: b.4,
        rdic_ms: b.5,
    }
}

/// `#224` 流水线编排：`memory_budget_mb >= 1024` 且可重叠时，将 Arm A/B 与 Arm C + Stage 3 并发重叠。
pub(crate) fn run_dict_and_index_pipelined(
    config: &super::BulkLoadConfig,
    tmp_dir: &std::path::Path,
    salt: &TenantSalt,
    ingest: super::ingest::IngestOutput,
    join_shards: usize,
    timings: &mut super::BulkLoadPhaseTimings,
) -> Result<(u64, u64, u64, super::index_emit::IndexOutput), StorageError> {
    if config.memory_budget_mb < 1024 {
        let t_dict = Instant::now();
        let (d, mut guard) = super::dict_emit::run_dict_emit_guarded(
            config,
            tmp_dir,
            salt,
            ingest,
            join_shards,
            timings,
        )?;
        timings.dict_emit_ms = t_dict.elapsed().as_millis() as u64;
        let (ut, tt, ng) = (
            d.unique_dict_terms,
            d.triple_terms,
            d.named_registry.len() as u64,
        );
        let t_idx = Instant::now();
        guard.extend_stage3(&config.dir);
        let idx = super::index_emit::run_index_emit(config, tmp_dir, salt, d, timings)?;
        timings.index_emit_ms = t_idx.elapsed().as_millis() as u64;
        guard.disarm();
        return Ok((ut, tt, ng, idx));
    }
    let t_dict = Instant::now();
    let prep =
        super::dict_emit::prepare_pipelined(config, tmp_dir, salt, ingest, join_shards, timings)?;
    if !prep.can_overlap {
        let (mut guard, ra, rb, rc, b_fwd, s3_base) = prep.split_serial();
        let res_a = ra.run();
        let res_b = rb.run();
        let res_c = rc.run();
        cleanup_bfwd(&b_fwd);
        let final_meta = combine_dict_final(res_a?, res_b?);
        let (ng, lookup_ms) = res_c?;
        timings.dict_nodes_ms = final_meta.nodes_ms;
        timings.dict_rdic_ms = final_meta.rdic_ms;
        timings.dict_lookup_ms = lookup_ms;
        timings.dict_emit_ms = t_dict.elapsed().as_millis() as u64;
        let (ut, tt, ng_cnt) = (
            s3_base.unique_dict_terms,
            final_meta.triple_terms,
            ng.len() as u64,
        );
        let mut s3 = s3_base;
        s3.named_registry = ng;
        s3.bg_reserved_bytes = 0;
        let t_idx = Instant::now();
        guard.extend_stage3(&config.dir);
        let idx = super::index_emit::run_index_emit_with_finalize(
            config,
            tmp_dir,
            salt,
            s3,
            timings,
            || Ok(final_meta),
        )?;
        timings.index_emit_ms = t_idx.elapsed().as_millis() as u64;
        guard.disarm();
        return Ok((ut, tt, ng_cnt, idx));
    }
    let (mut guard, arm_a, arm_b, arm_c, b_fwd_cleanup, s3_partial) = prep.split_serial();
    let unique_dict_terms = s3_partial.unique_dict_terms;
    let mut out_tt = 0u64;
    let mut out_ng = 0u64;
    let res = std::thread::scope(|s| {
        let mut ha = Some(s.spawn(|| arm_a.run()));
        let mut hb = Some(s.spawn(|| arm_b.run()));
        guard.extend_stage3(&config.dir);
        let body: Result<_, StorageError> = (|| {
            let (ng, lookup_ms) = arm_c.run()?;
            timings.dict_lookup_ms = lookup_ms;
            timings.dict_emit_ms = t_dict.elapsed().as_millis() as u64;
            out_ng = ng.len() as u64;
            let mut s3 = s3_partial;
            s3.named_registry = ng;
            let t_idx = Instant::now();
            let idx = super::index_emit::run_index_emit_with_finalize(
                config,
                tmp_dir,
                salt,
                s3,
                timings,
                || {
                    let ra = ha
                        .take()
                        .expect("arm A handle present")
                        .join()
                        .unwrap_or_else(|_| {
                            Err(StorageError::Corruption("arm A panicked".into()))
                        })?;
                    let rb = hb
                        .take()
                        .expect("arm B handle present")
                        .join()
                        .unwrap_or_else(|_| {
                            Err(StorageError::Corruption("arm B panicked".into()))
                        })?;
                    cleanup_bfwd(&b_fwd_cleanup);
                    let meta = combine_dict_final(ra, rb);
                    out_tt = meta.triple_terms;
                    Ok(meta)
                },
            )?;
            timings.index_emit_ms = t_idx.elapsed().as_millis() as u64;
            Ok(idx)
        })();
        if let Some(h) = ha.take() {
            let _ = h.join();
        }
        if let Some(h) = hb.take() {
            let _ = h.join();
        }
        body
    });
    cleanup_bfwd(&b_fwd_cleanup);
    let idx = res?;
    guard.disarm();
    Ok((unique_dict_terms, out_tt, out_ng, idx))
}
