//! Stage 3 单缓冲原地旋转（`SPO->POS->OSP` / `GSPO->GOSP->GPOS`）、`RcicStreamingWriter` 直切面编码、
//! 外部溢写无缝回退、`rix`/`rrx`、`RDS v1`、`graphs_c1.dat`、`RMNF v1` 与双槽 `SuperblockV8`。

use super::dict_bg::{DictFinalMeta, DictStage3Inputs};
use super::dict_emit::DictOutput;
use super::ext_sort::{open_merged_stream, reassemble_shard_to_runs};
use super::index_collect::{collect_default_spo, collect_named_gspo, DefaultMode, NamedMode};
use super::par_sort::par_sort_with_scratch;
use super::{
    into_inner_or_corrupt, lock_or_corrupt, open_buf_writer, run_parallel_pool, BulkLoadConfig,
    BulkLoadPhaseTimings,
};
use crate::cold::format::{RcicWriteParams, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE};
use crate::cold::writer_par::RcicStreamingWriter;
use crate::error::StorageError;
use crate::ifa::rds_format::{write_rds_with_flags, RDS_FLAG_CHECKPOINT_BOUND, RDS_FLAG_V8_NO_VOT};
use crate::index::{Rec24, Rec32};
use crate::node::rdf12_cold::builder::build_rrx_file;
use crate::node::rdf12_cold::format::compute_head_tail_64k_digests;
use crate::node::rix_store::RIX_OP_ATTACH;
use crate::page::PageStore;
use crate::v8::manifest::{
    write_graphs_cow, write_manifest_atomic, ManifestEntry, SegmentKind, V8Manifest,
    COLD_IX_FLAG_DEFAULT, COLD_IX_FLAG_NAMED, COLD_IX_FLAG_SHARED, RMNF_FLAG_COLD_TIER_ENABLED,
    RMNF_FLAG_ENABLE_IFA, RMNF_FLAG_INLINE_SCALARS, RMNF_FLAG_INVENTORY_COMPLETE,
};
use crate::v8::{
    compute_head_tail_64k_crc32, compute_segment_hdr_ftr_crc32, sync_dir, SuperblockV8,
    SUPER_FMT_VERSION_V8,
};
use crate::wal::Wal;
use rena_rdf::encoded::TenantSalt;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

pub(crate) struct IndexOutput {
    pub(crate) unique_default_triples: u64,
    pub(crate) unique_named_quads: u64,
}

pub(crate) fn run_index_emit(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    dict: DictOutput,
    timings: &mut BulkLoadPhaseTimings,
) -> Result<IndexOutput, StorageError> {
    let final_meta = DictFinalMeta {
        covered_nodes_pages: dict.covered_nodes_pages,
        str_head_crc32: dict.str_head_crc32,
        str_tail_crc32: dict.str_tail_crc32,
        triple_terms: dict.triple_terms,
        covered_tt_len: dict.covered_tt_len,
        tt_head_crc32: dict.tt_head_crc32,
        tt_tail_crc32: dict.tt_tail_crc32,
        dict_manifest_entries: dict.dict_manifest_entries,
        nodes_ms: timings.dict_nodes_ms,
        rdic_ms: timings.dict_rdic_ms,
    };
    let s3 = DictStage3Inputs {
        unique_dict_terms: dict.unique_dict_terms,
        named_registry: dict.named_registry,
        prefixes: dict.prefixes,
        covered_next_ordinal: dict.covered_next_ordinal,
        covered_str_len: dict.covered_str_len,
        quad_join_paths: dict.quad_join_paths,
        inline_slot_paths: dict.inline_slot_paths,
        reifier_ref_paths: dict.reifier_ref_paths,
        chunk_pred_paths: dict.chunk_pred_paths,
        pred_id_table: dict.pred_id_table,
        bg_reserved_bytes: 0,
    };
    run_index_emit_with_finalize(config, tmp_dir, salt, s3, timings, || Ok(final_meta))
}

pub(crate) fn run_index_emit_with_finalize<F>(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    mut s3: DictStage3Inputs,
    timings: &mut BulkLoadPhaseTimings,
    finalize_dict: F,
) -> Result<IndexOutput, StorageError>
where
    F: FnOnce() -> Result<DictFinalMeta, StorageError>,
{
    let dir = &config.dir;
    let shards = s3.quad_join_paths.len();
    let budget_bytes = (config.memory_budget_mb as u64) * 1024 * 1024;
    let n_workers = config.threads.clamp(1, shards.max(1));
    let worker_budget = (budget_bytes / 2 / n_workers as u64).max(4 * 1024 * 1024) as usize;
    let slot_run_cap = ((worker_budget / 2) / 17).max(32_768);
    let sort_cap_24 = ((worker_budget / 4) / 24).max(16_384);
    let sort_cap_32 = ((worker_budget / 4) / 32).max(16_384);

    let t_reasm = Instant::now();
    let all_spo_runs = Mutex::new(Vec::<PathBuf>::new());
    let all_gspo_runs = Mutex::new(Vec::<PathBuf>::new());
    let all_rix = Mutex::new(Vec::<(u128, u64, u64)>::new());
    run_parallel_pool(n_workers, (0..shards).collect(), |j| {
        let (sr, gr, rx) = reassemble_shard_to_runs(
            j,
            &s3.quad_join_paths[j],
            &s3.inline_slot_paths[j],
            &s3.reifier_ref_paths[j],
            &s3.chunk_pred_paths[j],
            &s3.pred_id_table,
            worker_budget / 2,
            tmp_dir,
            sort_cap_24,
            sort_cap_32,
            slot_run_cap,
        )?;
        lock_or_corrupt(&all_spo_runs, "all_spo_runs")?.extend(sr);
        lock_or_corrupt(&all_gspo_runs, "all_gspo_runs")?.extend(gr);
        lock_or_corrupt(&all_rix, "all_rix")?.extend(rx);
        Ok(())
    })?;
    let all_spo_runs = into_inner_or_corrupt(all_spo_runs, "all_spo_runs")?;
    let all_gspo_runs = into_inner_or_corrupt(all_gspo_runs, "all_gspo_runs")?;
    let mut rix_entries = into_inner_or_corrupt(all_rix, "all_rix")?;
    timings.index_reassemble_ms = t_reasm.elapsed().as_millis() as u64;

    let t_merge = Instant::now();
    let single_buf_budget = ((budget_bytes / 2).saturating_sub(s3.bg_reserved_bytes)) as usize;
    let ext_budget = (budget_bytes / 3).saturating_sub(s3.bg_reserved_bytes / 2) as usize;
    let single_cap_24 = (single_buf_budget / 24).max(32_768);
    let ext_cap_24 = ((ext_budget / 2) / 24).max(32_768);
    let (def_mode, dense_subjs, default_count) = collect_default_spo(
        all_spo_runs,
        tmp_dir,
        single_cap_24,
        ext_cap_24,
        config.enable_ifa,
        config.threads,
    )?;
    let spo_resident = match &def_mode {
        DefaultMode::InMem(v) => v.capacity().saturating_mul(24),
        _ => 0,
    };
    let rem_32 = single_buf_budget.saturating_sub(spo_resident);
    let single_cap_32 = (rem_32 / 32).max(16_384);
    let ext_cap_32 = ((ext_budget / 2) / 32).max(16_384);
    let mut graph_counts: BTreeMap<u64, u64> = BTreeMap::new();
    let (named_mode, named_count) = collect_named_gspo(
        all_gspo_runs,
        tmp_dir,
        single_cap_32,
        ext_cap_32,
        config.threads,
        &mut s3.named_registry,
        &mut graph_counts,
    )?;
    let mut sort_ms_acc = t_merge.elapsed().as_millis() as u64;

    let salt_fp = crate::node::dict_cold::format::compute_salt_fingerprint(salt);
    let mut ix_entries = Vec::new();
    let mut rcic_ms_acc = 0u64;
    if default_count > 0 || named_count > 0 {
        let ix_flags = match (default_count > 0, named_count > 0) {
            (true, true) => COLD_IX_FLAG_SHARED,
            (true, false) => COLD_IX_FLAG_DEFAULT,
            (false, true) => COLD_IX_FLAG_NAMED,
            (false, false) => unreachable!(),
        };
        let graph_summaries: Vec<(u64, u64)> =
            graph_counts.into_iter().filter(|&(_, c)| c > 0).collect();
        let params = RcicWriteParams {
            flags: FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE,
            tenant: config.tenant,
            super_gen: 1,
            last_ckpt_txid: 1,
            spo_pages: 0,
            gspo_pages: 0,
            spo_digest: 0,
            gspo_digest: 0,
        };
        let rci_name = "cold_ix_c1_1.rci".to_string();
        let rci_fin = dir.join(&rci_name);
        let t_w = Instant::now();
        let mut w = RcicStreamingWriter::create(
            &dir.join("cold_ix_c1_1.rci.tmp"),
            &rci_fin,
            &params,
            default_count,
            named_count,
            &graph_summaries,
            config.threads,
        )?;
        rcic_ms_acc += t_w.elapsed().as_millis() as u64;
        match def_mode {
            DefaultMode::Empty => {
                w.write_section_slice_24(0, &[])?;
                w.write_section_slice_24(1, &[])?;
                w.write_section_slice_24(2, &[])?;
            }
            DefaultMode::InMem(mut buf24) => {
                let scratch = single_buf_budget.saturating_sub(buf24.capacity().saturating_mul(24));
                let tw0 = Instant::now();
                w.write_section_slice_24(0, &buf24)?;
                rcic_ms_acc += tw0.elapsed().as_millis() as u64;
                let ts1 = Instant::now();
                for r in &mut buf24 {
                    *r = Rec24::new(r.b, r.c, r.a);
                }
                par_sort_with_scratch(&mut buf24, config.threads, scratch);
                sort_ms_acc += ts1.elapsed().as_millis() as u64;
                let tw1 = Instant::now();
                w.write_section_slice_24(1, &buf24)?;
                rcic_ms_acc += tw1.elapsed().as_millis() as u64;
                let ts2 = Instant::now();
                for r in &mut buf24 {
                    *r = Rec24::new(r.b, r.c, r.a);
                }
                par_sort_with_scratch(&mut buf24, config.threads, scratch);
                sort_ms_acc += ts2.elapsed().as_millis() as u64;
                let tw2 = Instant::now();
                w.write_section_slice_24(2, &buf24)?;
                rcic_ms_acc += tw2.elapsed().as_millis() as u64;
                drop(buf24);
            }
            DefaultMode::External {
                spo_dedup,
                pos_runs,
                osp_runs,
            } => {
                let tw = Instant::now();
                w.write_section_iter_24(
                    0,
                    open_merged_stream::<Rec24>(
                        std::slice::from_ref(&spo_dedup),
                        false,
                        512 * 1024,
                    )?,
                )?;
                let _ = std::fs::remove_file(&spo_dedup);
                w.write_section_iter_24(
                    1,
                    open_merged_stream::<Rec24>(&pos_runs, false, 256 * 1024)?,
                )?;
                for p in &pos_runs {
                    let _ = std::fs::remove_file(p);
                }
                w.write_section_iter_24(
                    2,
                    open_merged_stream::<Rec24>(&osp_runs, false, 256 * 1024)?,
                )?;
                for p in &osp_runs {
                    let _ = std::fs::remove_file(p);
                }
                rcic_ms_acc += tw.elapsed().as_millis() as u64;
            }
        }
        match named_mode {
            NamedMode::Empty => {
                w.write_section_slice_32(3, &[])?;
                w.write_section_slice_32(4, &[])?;
                w.write_section_slice_32(5, &[])?;
            }
            NamedMode::InMem(mut buf32) => {
                let scratch = single_buf_budget.saturating_sub(buf32.capacity().saturating_mul(32));
                let tw3 = Instant::now();
                w.write_section_slice_32(3, &buf32)?;
                rcic_ms_acc += tw3.elapsed().as_millis() as u64;
                let ts4 = Instant::now();
                for r in &mut buf32 {
                    *r = Rec32::new(r.g, r.c, r.a, r.b);
                }
                par_sort_with_scratch(&mut buf32, config.threads, scratch);
                sort_ms_acc += ts4.elapsed().as_millis() as u64;
                let tw4 = Instant::now();
                w.write_section_slice_32(4, &buf32)?;
                rcic_ms_acc += tw4.elapsed().as_millis() as u64;
                let ts5 = Instant::now();
                for r in &mut buf32 {
                    *r = Rec32::new(r.g, r.c, r.a, r.b);
                }
                par_sort_with_scratch(&mut buf32, config.threads, scratch);
                sort_ms_acc += ts5.elapsed().as_millis() as u64;
                let tw5 = Instant::now();
                w.write_section_slice_32(5, &buf32)?;
                rcic_ms_acc += tw5.elapsed().as_millis() as u64;
                drop(buf32);
            }
            NamedMode::External {
                gspo_dedup,
                gosp_runs,
                gpos_runs,
            } => {
                let tw = Instant::now();
                w.write_section_iter_32(
                    3,
                    open_merged_stream::<Rec32>(
                        std::slice::from_ref(&gspo_dedup),
                        false,
                        256 * 1024,
                    )?,
                )?;
                let _ = std::fs::remove_file(&gspo_dedup);
                w.write_section_iter_32(
                    4,
                    open_merged_stream::<Rec32>(&gosp_runs, false, 128 * 1024)?,
                )?;
                for p in &gosp_runs {
                    let _ = std::fs::remove_file(p);
                }
                w.write_section_iter_32(
                    5,
                    open_merged_stream::<Rec32>(&gpos_runs, false, 128 * 1024)?,
                )?;
                for p in &gpos_runs {
                    let _ = std::fs::remove_file(p);
                }
                rcic_ms_acc += tw.elapsed().as_millis() as u64;
            }
        }
        let tw_fin = Instant::now();
        w.finish()?;
        let (file_bytes, hdr_crc32, ftr_crc32) = compute_segment_hdr_ftr_crc32(&rci_fin, 128)?;
        rcic_ms_acc += tw_fin.elapsed().as_millis() as u64;
        ix_entries.push(ManifestEntry {
            kind: SegmentKind::ColdIx,
            flags: ix_flags,
            seq: 1,
            file_bytes,
            hdr_crc32,
            ftr_crc32,
            file_name: rci_name,
        });
    }
    timings.index_merge_sort_ms = sort_ms_acc;
    timings.index_rcic_ms = rcic_ms_acc;

    let t_fin = Instant::now();
    rix_entries.sort_unstable();
    rix_entries.dedup();
    let (covered_rix_len, rix_head_crc32, rix_tail_crc32) = if !rix_entries.is_empty() {
        let rix_path = dir.join("rix.dat");
        let mut rw = open_buf_writer(&rix_path, 128 * 1024)?;
        let mut rec = [0u8; 37];
        for &(th, rid, gid) in &rix_entries {
            rec[4] = RIX_OP_ATTACH;
            rec[5..21].copy_from_slice(&th.to_le_bytes());
            rec[21..29].copy_from_slice(&rid.to_le_bytes());
            rec[29..37].copy_from_slice(&gid.to_le_bytes());
            let crc = crc32fast::hash(&rec[4..37]);
            rec[0..4].copy_from_slice(&crc.to_le_bytes());
            rw.write_all(&rec)?;
        }
        rw.flush()?;
        rw.get_ref().sync_all()?;
        let cov = (rix_entries.len() as u64) * 37;
        let (rhc, rtc) = compute_head_tail_64k_crc32(&rix_path, cov)?;
        let (hc, tc) = compute_head_tail_64k_digests(&rix_path, cov)?;
        let rrx_name = "cold_rix_c1_1.rrx".to_string();
        let rrx_fin = dir.join(&rrx_name);
        build_rrx_file(
            &dir.join("cold_rix_c1_1.rrx.tmp"),
            Some(&rrx_fin),
            true,
            true,
            1,
            salt_fp,
            cov,
            hc,
            tc,
            rix_entries.iter().copied().map(Ok),
        )?;
        let (file_bytes, hdr_crc32, ftr_crc32) = compute_segment_hdr_ftr_crc32(&rrx_fin, 64)?;
        ix_entries.push(ManifestEntry {
            kind: SegmentKind::ColdRix,
            flags: 0,
            seq: 1,
            file_bytes,
            hdr_crc32,
            ftr_crc32,
            file_name: rrx_name,
        });
        (cov, rhc, rtc)
    } else {
        (0, 0, 0)
    };

    if config.enable_ifa && !dense_subjs.is_empty() {
        let rds_name = "cold_dense_c1_1.rds".to_string();
        let rds_fin = dir.join(&rds_name);
        let cnt = write_rds_with_flags(
            &dir.join("cold_dense_c1_1.rds.tmp"),
            Some(&rds_fin),
            RDS_FLAG_CHECKPOINT_BOUND | RDS_FLAG_V8_NO_VOT,
            true,
            config.tenant,
            1,
            0,
            0,
            dense_subjs.iter().copied().map(Ok),
        )?;
        if cnt > 0 {
            let (file_bytes, hdr_crc32, ftr_crc32) = compute_segment_hdr_ftr_crc32(&rds_fin, 96)?;
            ix_entries.push(ManifestEntry {
                kind: SegmentKind::ColdDense,
                flags: 0,
                seq: 1,
                file_bytes,
                hdr_crc32,
                ftr_crc32,
                file_name: rds_name,
            });
        }
    }

    let (graphs_page_count, graphs_crc32, _) = write_graphs_cow(dir, 1, &s3.named_registry, true)?;
    {
        let (wal, _, _) = Wal::open(&dir.join("wal.log"))?;
        drop(wal);
    }

    // Step 7 前汇合 Phase 2.2 后台 Arm A/B
    let dict_final = finalize_dict()?;
    timings.dict_nodes_ms = dict_final.nodes_ms;
    timings.dict_rdic_ms = dict_final.rdic_ms;
    let mut entries = dict_final.dict_manifest_entries;
    entries.extend(ix_entries);

    let mut mf_flags = RMNF_FLAG_INVENTORY_COMPLETE | RMNF_FLAG_COLD_TIER_ENABLED;
    if config.inline_scalars {
        mf_flags |= RMNF_FLAG_INLINE_SCALARS;
    }
    if config.enable_ifa {
        mf_flags |= RMNF_FLAG_ENABLE_IFA;
    }
    let manifest = V8Manifest {
        flags: mf_flags,
        tenant: config.tenant,
        manifest_gen: 1,
        manifest_seq: 1,
        last_ckpt_txid: 1,
        salt_fp_lo: u64::from_le_bytes(salt_fp[0..8].try_into().unwrap()),
        graphs_page_count,
        graphs_crc32,
        nodes_pages: dict_final.covered_nodes_pages,
        nodes_next_ordinal: s3.covered_next_ordinal,
        nodes_generation: 0,
        covered_str_len: s3.covered_str_len,
        str_head_crc32: dict_final.str_head_crc32,
        str_tail_crc32: dict_final.str_tail_crc32,
        covered_tt_len: dict_final.covered_tt_len,
        tt_head_crc32: dict_final.tt_head_crc32,
        tt_tail_crc32: dict_final.tt_tail_crc32,
        covered_rix_len,
        rix_head_crc32,
        rix_tail_crc32,
        entries,
        prefixes: s3.prefixes,
    };
    let (_, manifest_crc32) = write_manifest_atomic(dir, &manifest)?;
    let sb = SuperblockV8 {
        fmt: SUPER_FMT_VERSION_V8,
        generation: 1,
        tenant: config.tenant,
        last_ckpt: 1,
        alloc_floor: 1,
        manifest_gen: 1,
        manifest_seq: 1,
        manifest_crc32,
        sb_flags: 0,
    };
    let sb_bytes = sb.encode();
    let sb_store = PageStore::create_or_open(&dir.join("superblock.dat"))?;
    sb_store.write_page(0, &sb_bytes)?;
    sb_store.write_page(1, &sb_bytes)?;
    sb_store.sync()?;
    sync_dir(dir)?;
    timings.index_finalize_ms = t_fin.elapsed().as_millis() as u64;

    Ok(IndexOutput {
        unique_default_triples: default_count,
        unique_named_quads: named_count,
    })
}
