//! `#154` 冷压缩段文件命名、4 KiB 双摘要、段组装与孤儿/过期文件清理辅助

use crate::cold::format::{
    read_and_validate_rcic_meta, read_graph_summary_entries, RcicMeta, SectionKind,
    FLAG_CHECKPOINT_BOUND,
};
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::tiered_graph::FrozenGraphRun;
use crate::cold::tiered_triple::FrozenTripleRun;
use crate::cold::view::{ColdSection24, ColdSection32};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::page::{PageStore, PAGE_SIZE};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

pub struct MountedColdBaseline {
    pub default_ix: TripleIndex,
    pub named_ix: GraphIndexes,
    pub path: PathBuf,
    pub handle: Arc<ColdSegmentHandle>,
}

pub fn checkpoint_rci_paths(dir: &Path, super_gen: u64, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_ix_c{super_gen}_{seq}.rci");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

pub(super) fn runtime_rci_paths(dir: &Path, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_ix_e{seq}.rci");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

fn parse_c_filename(name: &str) -> Option<(u64, u64)> {
    let stem = name.strip_prefix("cold_ix_c")?.strip_suffix(".rci")?;
    let (g, s) = stem.split_once('_')?;
    Some((g.parse().ok()?, s.parse().ok()?))
}

fn is_e_filename(name: &str) -> bool {
    name.starts_with("cold_ix_e") && name.ends_with(".rci")
}

fn is_rci_tmp(name: &str) -> bool {
    name.starts_with("cold_ix_") && name.ends_with(".rci.tmp")
}

/// 用单份 4 KiB 栈缓冲逐页校检并计算 `(fnv_fold32 << 32) | crc32` 双摘要；
/// 任何权威页越界、页号错位或 CRC 不匹配立即返回 `Err(Corruption)`。
pub fn compute_page_store_digest(ps: &PageStore, page_count: u32) -> Result<u64, StorageError> {
    let mut buf = [0u8; PAGE_SIZE];
    let mut crc_hasher = crc32fast::Hasher::new();
    let mut fnv: u64 = 0xcbf2_9ce4_8422_2325;
    for pid in 0..u64::from(page_count) {
        ps.read_page_into(pid, &mut buf)?;
        crc_hasher.update(&buf);
        for chunk in buf.chunks_exact(8) {
            let w = u64::from_le_bytes(chunk.try_into().unwrap());
            fnv ^= w;
            fnv = fnv.wrapping_mul(0x0100_0000_01b3);
        }
    }
    let fnv_fold32 = ((fnv >> 32) ^ fnv) as u32;
    let crc32 = crc_hasher.finalize();
    Ok((u64::from(fnv_fold32) << 32) | u64::from(crc32))
}

pub(crate) fn build_triple_run(
    handle: &Arc<ColdSegmentHandle>,
    meta: &RcicMeta,
    ctr: &Arc<AtomicU64>,
) -> FrozenTripleRun {
    FrozenTripleRun {
        handle: Arc::clone(handle),
        spo: ColdSection24::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Spo as usize],
            Arc::clone(ctr),
        ),
        pos: ColdSection24::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Pos as usize],
            Arc::clone(ctr),
        ),
        osp: ColdSection24::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Osp as usize],
            Arc::clone(ctr),
        ),
        cold_len: meta.default_count as usize,
    }
}

pub(crate) fn build_graph_run(
    handle: &Arc<ColdSegmentHandle>,
    meta: &RcicMeta,
    ctr: &Arc<AtomicU64>,
) -> FrozenGraphRun {
    FrozenGraphRun {
        handle: Arc::clone(handle),
        gspo: ColdSection32::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Gspo as usize],
            Arc::clone(ctr),
        ),
        gosp: ColdSection32::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Gosp as usize],
            Arc::clone(ctr),
        ),
        gpos: ColdSection32::new(
            Arc::clone(handle),
            meta.sections[SectionKind::Gpos as usize],
            Arc::clone(ctr),
        ),
        cold_len: meta.named_count as usize,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open_single_segment_pair(
    path: &Path,
    is_checkpoint_bound: bool,
    super_gen: u64,
    seq: u64,
    retire_on_drop: bool,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    ctr: &Arc<AtomicU64>,
    block_cache: Option<&Arc<crate::cold::block_cache::ColdBlockCache>>,
    expected_ckpt: Option<(u32, u64, u32, u32, u64, u64)>,
) -> Result<MountedColdBaseline, StorageError> {
    let region = ColdRegion::open(path, read_mode, cache_max_bytes)?;
    let meta = read_and_validate_rcic_meta(&region)?;
    if let Some((tenant, base_txid, spo_pages, gspo_pages, spo_digest, gspo_digest)) = expected_ckpt
    {
        if (meta.flags & FLAG_CHECKPOINT_BOUND) == 0
            || meta.tenant != tenant
            || meta.super_gen != super_gen
            || meta.last_ckpt_txid != base_txid
            || meta.spo_pages != spo_pages
            || meta.gspo_pages != gspo_pages
            || meta.spo_digest != spo_digest
            || meta.gspo_digest != gspo_digest
            || (spo_pages == 0 && meta.default_count != 0)
            || (gspo_pages == 0 && meta.named_count != 0)
        {
            return Err(StorageError::Corruption(
                "checkpoint rci metadata or page digest mismatch".into(),
            ));
        }
    }
    let summary = read_graph_summary_entries(&region, meta.graph_summary_count)?;
    let cold_counts: BTreeMap<u64, usize> = summary.into_iter().collect();
    let file_bytes = region.len();
    let mut raw_handle = ColdSegmentHandle::new(
        path.to_path_buf(),
        region,
        file_bytes,
        is_checkpoint_bound,
        super_gen,
        seq,
        retire_on_drop,
    );
    if let Some(cache) = block_cache {
        raw_handle = raw_handle.with_block_cache(Arc::clone(cache));
    }
    let handle = Arc::new(raw_handle);
    let mut default_ix = TripleIndex::default();
    if meta.default_count > 0 {
        default_ix.install_cold_runs(vec![build_triple_run(&handle, &meta, ctr)]);
    }
    let mut named_ix = GraphIndexes::default();
    let nam_runs = if meta.named_count > 0 {
        vec![build_graph_run(&handle, &meta, ctr)]
    } else {
        Vec::new()
    };
    named_ix.install_cold_runs(nam_runs, cold_counts);
    Ok(MountedColdBaseline {
        default_ix,
        named_ix,
        path: path.to_path_buf(),
        handle,
    })
}

pub(super) fn find_checkpoint_rci_candidates(dir: &Path, super_gen: u64) -> Vec<(u64, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if let Some((g, seq)) = parse_c_filename(name) {
                if g == super_gen {
                    out.push((seq, p));
                }
            }
        }
    }
    out.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    out
}

pub fn max_cold_seq_in_dir(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for ent in rd.flatten() {
        let fname = ent.file_name();
        if let Some(name) = fname.to_str() {
            if let Some((_, s)) = parse_c_filename(name) {
                max_seq = max_seq.max(s);
            } else if let Some(s) = name
                .strip_prefix("cold_ix_e")
                .and_then(|r| r.strip_suffix(".rci"))
            {
                if let Ok(v) = s.parse::<u64>() {
                    max_seq = max_seq.max(v);
                }
            }
        }
    }
    max_seq
}

/// 仅读写模式调用：`open_readonly` 绝不调用本清理函数
pub fn cleanup_orphan_cold_files(
    dir: &Path,
    active_gen: u64,
    mounted_path: Option<&Path>,
    cold_tier_enabled: bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_rci_tmp(name) || is_e_filename(name) {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        if let Some((g, _)) = parse_c_filename(name) {
            let keep = mounted_path.is_some_and(|m| m == p) && g == active_gen;
            if !keep && (g != active_gen || cold_tier_enabled) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// 在 checkpoint 新代次完全落盘并释放旧句柄后，最佳努力清理残余过期文件
pub fn cleanup_obsolete_checkpoint_rci(dir: &Path, current_gen: u64) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_rci_tmp(name) || is_e_filename(name) {
            let _ = std::fs::remove_file(&p);
        } else if let Some((g, _)) = parse_c_filename(name) {
            if g != current_gen {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}
