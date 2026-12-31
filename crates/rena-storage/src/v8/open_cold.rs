//! `#194` `v8` 冷启 Manifest 段挂载与 `!cold_tier_enabled` 热态解包辅助

use crate::cold::format::{
    read_and_validate_rcic_meta, read_graph_summary_entries, FLAG_CHECKPOINT_BOUND,
    FLAG_V8_AUTHORITATIVE,
};
use crate::cold::lifecycle::{build_graph_run, build_triple_run};
use crate::cold::merge::TieredRangeIter;
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::tiered_graph::FrozenGraphRun;
use crate::cold::tiered_triple::FrozenTripleRun;
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::ifa::dense_cold::ColdDenseSubjects;
use crate::ifa::rds_format::{RDS_FLAG_CHECKPOINT_BOUND, RDS_FLAG_V8_NO_VOT};
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::{Rec24, Rec32, RecSet};
use crate::node::dict_cold::format::FLAG_CHECKPOINT_BOUND as RDI_FLAG_CKPT;
use crate::node::dict_cold::format_v2::{FLAG_ALLOW_TOMBSTONES, RDIC_VERSION_V2};
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::node::rdf12_cold::reader::{FrozenRixRun, FrozenTtRun};
use crate::v8::cold_del::{read_cold_del_file, ColdDelSets};
use crate::v8::compute_segment_hdr_ftr_crc32;
use crate::v8::manifest::{
    parse_checkpoint_segment_name, SegmentKind, V8Manifest, COLD_IX_FLAG_DEFAULT,
    COLD_IX_FLAG_NAMED,
};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

pub(crate) struct V8MountedSegments {
    pub(crate) def_runs: Vec<FrozenTripleRun>,
    pub(crate) nam_runs: Vec<FrozenGraphRun>,
    pub(crate) raw_cold_counts: BTreeMap<u64, usize>,
    pub(crate) cold_del: Option<ColdDelSets>,
    pub(crate) ckpt_rdis: Vec<Arc<FrozenDictRun>>,
    pub(crate) premounted_rtt: Option<Arc<FrozenTtRun>>,
    pub(crate) premounted_rrx: Option<Arc<FrozenRixRun>>,
    pub(crate) cold_dense: Option<Arc<ColdDenseSubjects>>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn mount_v8_manifest_segments(
    dir: &Path,
    tenant: u32,
    salt_fp: [u8; 16],
    manifest: &V8Manifest,
    opts: &crate::disk::DiskOptions,
    cold_counters: &Arc<crate::cold::ColdRuntimeCounters>,
    active_cold_read_mode: ColdReadMode,
) -> Result<V8MountedSegments, StorageError> {
    let mut def_runs = Vec::new();
    let mut nam_runs = Vec::new();
    let mut raw_cold_counts = BTreeMap::new();
    let mut cold_del = None;
    let mut ckpt_rdis = Vec::new();
    let mut premounted_rtt = None;
    let mut premounted_rrx = None;
    let mut cold_dense = None;
    let dummy_bloom = Arc::new(AtomicU64::new(0));
    let dummy_blk = Arc::new(AtomicU64::new(0));

    for entry in &manifest.entries {
        let seg_path = dir.join(&entry.file_name);
        let (fbytes, hcrc, fcrc) =
            compute_segment_hdr_ftr_crc32(&seg_path, entry.kind.hdr_crc_len())?;
        if fbytes != entry.file_bytes || hcrc != entry.hdr_crc32 || fcrc != entry.ftr_crc32 {
            return Err(StorageError::Corruption(format!(
                "MANIFEST 段 {} 尺寸/头/尾 CRC32 校验失败",
                entry.file_name
            )));
        }
        match entry.kind {
            SegmentKind::ColdIx => {
                let (rci_region_cache_bytes, _) = crate::cold::split_cold_cache_budget(
                    active_cold_read_mode,
                    opts.cold_cache_max_bytes,
                );
                let region =
                    ColdRegion::open(&seg_path, active_cold_read_mode, rci_region_cache_bytes)?;
                let meta = read_and_validate_rcic_meta(&region)?;
                if (meta.flags & FLAG_V8_AUTHORITATIVE) == 0
                    || (meta.flags & FLAG_CHECKPOINT_BOUND) == 0
                    || meta.tenant != tenant
                    || meta.super_gen > manifest.manifest_gen
                {
                    return Err(StorageError::Corruption(format!(
                        "v8 .rci {} 元信息非法或越界",
                        entry.file_name
                    )));
                }
                for (gid, cnt) in read_graph_summary_entries(&region, meta.graph_summary_count)? {
                    if cnt > 0 {
                        *raw_cold_counts.entry(gid).or_insert(0) += cnt;
                    }
                }
                let handle = Arc::new(
                    ColdSegmentHandle::new(
                        seg_path,
                        region,
                        fbytes,
                        true,
                        meta.super_gen,
                        entry.seq,
                        false,
                    )
                    .with_block_cache(Arc::clone(&cold_counters.block_cache)),
                );
                if (entry.flags & COLD_IX_FLAG_DEFAULT) != 0 && meta.default_count > 0 {
                    def_runs.push(build_triple_run(
                        &handle,
                        &meta,
                        &cold_counters.block_decode_count,
                    ));
                }
                if (entry.flags & COLD_IX_FLAG_NAMED) != 0 && meta.named_count > 0 {
                    nam_runs.push(build_graph_run(
                        &handle,
                        &meta,
                        &cold_counters.block_decode_count,
                    ));
                }
            }
            SegmentKind::ColdDel => {
                cold_del = Some(read_cold_del_file(
                    &seg_path,
                    tenant,
                    manifest.manifest_gen,
                )?);
            }
            SegmentKind::ColdDict => {
                let rdi = Arc::new(FrozenDictRun::open_file(
                    &seg_path,
                    active_cold_read_mode,
                    opts.cold_cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                    Arc::clone(&dummy_bloom),
                    Arc::clone(&dummy_blk),
                )?);
                if rdi.version != RDIC_VERSION_V2
                    || (rdi.header.flags & RDI_FLAG_CKPT) == 0
                    || ((rdi.header.flags & crate::node::dict_cold::format::FLAG_INLINE_SCALARS)
                        != 0)
                        != manifest.inline_scalars()
                    || rdi.header.super_gen > manifest.manifest_gen
                    || rdi.header.salt_fingerprint != salt_fp
                {
                    return Err(StorageError::Corruption(format!(
                        "v8 .rdi {} 版本或校验不匹配",
                        entry.file_name
                    )));
                }
                if ckpt_rdis.is_empty() && (rdi.header.flags & FLAG_ALLOW_TOMBSTONES) != 0 {
                    return Err(StorageError::Corruption(
                        "v8 底部冷词典 run 严禁携带 FLAG_ALLOW_TOMBSTONES".into(),
                    ));
                }
                ckpt_rdis.push(rdi);
            }
            SegmentKind::ColdTt => {
                let rtt = Arc::new(FrozenTtRun::open_file(
                    &seg_path,
                    active_cold_read_mode,
                    opts.rdf12_cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                    Arc::clone(&dummy_blk),
                    Arc::clone(&dummy_bloom),
                )?);
                if rtt.header.covered_len != manifest.covered_tt_len
                    || rtt.header.salt_fingerprint != salt_fp
                    || rtt.header.super_gen > manifest.manifest_gen
                {
                    return Err(StorageError::Corruption(format!(
                        "v8 .rtt {} 元信息与 MANIFEST 不一致",
                        entry.file_name
                    )));
                }
                premounted_rtt = Some(rtt);
            }
            SegmentKind::ColdRix => {
                let rrx = Arc::new(FrozenRixRun::open_file(
                    &seg_path,
                    active_cold_read_mode,
                    opts.rdf12_cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                    Arc::clone(&dummy_blk),
                    Arc::clone(&dummy_bloom),
                )?);
                if rrx.header.covered_len != manifest.covered_rix_len
                    || rrx.header.salt_fingerprint != salt_fp
                    || rrx.header.super_gen > manifest.manifest_gen
                {
                    return Err(StorageError::Corruption(format!(
                        "v8 .rrx {} 元信息与 MANIFEST 不一致",
                        entry.file_name
                    )));
                }
                premounted_rrx = Some(rrx);
            }
            SegmentKind::ColdDense => {
                let rds = Arc::new(ColdDenseSubjects::open_file(
                    &seg_path,
                    active_cold_read_mode,
                    opts.ifa_cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                )?);
                if (rds.header.flags & RDS_FLAG_V8_NO_VOT) == 0
                    || (rds.header.flags & RDS_FLAG_CHECKPOINT_BOUND) == 0
                    || rds.header.tenant != tenant
                    || rds.header.super_gen > manifest.manifest_gen
                {
                    return Err(StorageError::Corruption(format!(
                        "v8 .rds {} flags/tenant/gen 校验失败",
                        entry.file_name
                    )));
                }
                cold_dense = Some(rds);
            }
        }
    }

    Ok(V8MountedSegments {
        def_runs,
        nam_runs,
        raw_cold_counts,
        cold_del,
        ckpt_rdis,
        premounted_rtt,
        premounted_rrx,
        cold_dense,
    })
}

pub(crate) fn unpack_cold_indexes_to_hot(
    def_runs: &[FrozenTripleRun],
    nam_runs: &[FrozenGraphRun],
    cold_del: Option<&ColdDelSets>,
) -> Result<(TripleIndex, GraphIndexes), StorageError> {
    let mut def_ix = TripleIndex::default();
    let (lo24, hi24) = (
        Rec24::new(0, 0, 0),
        Rec24::new(u64::MAX, u64::MAX, u64::MAX),
    );
    let del_spo = cold_del.map(|d| d.del_spo.clone()).unwrap_or_default();
    let mut batch24: Vec<(bool, u64, u32, u64)> = Vec::new();
    for item in TieredRangeIter::new(
        def_runs
            .iter()
            .map(|r| r.spo.iter_range(lo24, hi24, false))
            .collect(),
        RecSet::new(),
        del_spo,
        lo24,
        hi24,
        false,
    ) {
        let r = item?;
        let p = u32::try_from(r.b)
            .map_err(|_| StorageError::Corruption("v8 cold spo predicate exceeds u32".into()))?;
        batch24.push((true, r.a, p, r.c));
        if batch24.len() >= 65_536 {
            def_ix.core.try_apply_batch(&batch24, true)?;
            batch24.clear();
        }
    }
    if !batch24.is_empty() {
        def_ix.core.try_apply_batch(&batch24, true)?;
    }

    let mut nam_ix = GraphIndexes::default();
    let (lo32, hi32) = (
        Rec32::new(0, 0, 0, 0),
        Rec32::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    );
    let del_gspo = cold_del.map(|d| d.del_gspo.clone()).unwrap_or_default();
    let mut batch32: Vec<(bool, u64, u64, u32, u64)> = Vec::new();
    for item in TieredRangeIter::new(
        nam_runs
            .iter()
            .map(|r| r.gspo.iter_range(lo32, hi32, false))
            .collect(),
        RecSet::new(),
        del_gspo,
        lo32,
        hi32,
        false,
    ) {
        let r = item?;
        let p = u32::try_from(r.b)
            .map_err(|_| StorageError::Corruption("v8 cold gspo predicate exceeds u32".into()))?;
        batch32.push((true, r.g, r.a, p, r.c));
        if batch32.len() >= 65_536 {
            nam_ix.core.try_apply_batch(&batch32, true)?;
            batch32.clear();
        }
    }
    if !batch32.is_empty() {
        nam_ix.core.try_apply_batch(&batch32, true)?;
    }
    Ok((def_ix, nam_ix))
}

pub(crate) fn max_v8_extra_seq_in_dir(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut m = 0u64;
    for ent in rd.flatten() {
        if let Some(n) = ent.file_name().to_str() {
            if let Some((_, s)) = parse_checkpoint_segment_name(SegmentKind::ColdDel, n) {
                m = m.max(s);
            }
        }
    }
    m
}
