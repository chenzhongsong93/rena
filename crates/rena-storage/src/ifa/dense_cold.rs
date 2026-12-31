#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` 独立不可变伴生 `RDS v1` 冷稠密主体集（`cold_dense_c<gen>_<seq>.rds`）

pub use super::rds_format::*;

use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::node::dict_cold::bloom::{hash_u64_key, region_may_contain};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct ColdDenseSubjects {
    pub handle: Arc<ColdSegmentHandle>,
    pub header: RdsHeader,
}

pub struct DenseColdCursor {
    run: Arc<ColdDenseSubjects>,
    block_idx: u32,
    in_block_idx: usize,
    cur_block: Vec<u64>,
}

pub fn checkpoint_rds_paths(dir: &Path, super_gen: u64, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_dense_c{super_gen}_{seq}.rds");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

pub fn runtime_rds_paths(dir: &Path, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_dense_e{seq}.rds");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

pub fn parse_checkpoint_rds_name(name: &str) -> Option<(u64, u64)> {
    let (g, s) = name
        .strip_prefix("cold_dense_c")?
        .strip_suffix(".rds")?
        .split_once('_')?;
    Some((g.parse().ok()?, s.parse().ok()?))
}

pub fn parse_runtime_rds_name(name: &str) -> Option<u64> {
    name.strip_prefix("cold_dense_e")?
        .strip_suffix(".rds")?
        .parse()
        .ok()
}

pub fn max_rds_seq_in_dir(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for ent in rd.flatten() {
        if let Some(n) = ent.file_name().to_str() {
            if let Some((_, s)) = parse_checkpoint_rds_name(n) {
                max_seq = max_seq.max(s);
            } else if let Some(s) = parse_runtime_rds_name(n) {
                max_seq = max_seq.max(s);
            }
        }
    }
    max_seq
}

impl ColdDenseSubjects {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_file(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
        is_checkpoint_bound: bool,
        super_gen: u64,
        seq: u64,
        retire_on_drop: bool,
    ) -> Result<Self, StorageError> {
        let region = ColdRegion::open(path, mode, cache_max_bytes)?;
        let header = validate_meta(&region)?;
        let len = region.len();
        let handle = Arc::new(ColdSegmentHandle::new(
            path.to_path_buf(),
            region,
            len,
            is_checkpoint_bound,
            super_gen,
            seq,
            retire_on_drop,
        ));
        Ok(Self { handle, header })
    }

    pub fn subject_count(&self) -> u64 {
        self.header.subject_count
    }

    pub fn try_contains(&self, s: u64) -> Result<bool, StorageError> {
        if self.header.subject_count == 0 || s == 0 {
            return Ok(false);
        }
        let region = self.handle.region()?;
        let mut scratch = Vec::new();
        let (lo_h, hi_h) = hash_u64_key(s);
        if !region_may_contain(
            region,
            self.header.bloom_off,
            self.header.bloom_blocks,
            lo_h,
            hi_h,
            &mut scratch,
        )? {
            return Ok(false);
        }
        let (mut lo, mut hi) = (0u32, self.header.block_count);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let doff = self.header.dir_off + (mid as u64) * (RDS_DIR_ENTRY_SIZE as u64);
            let d = region.read_slice_or(doff, RDS_DIR_ENTRY_SIZE, &mut scratch)?;
            let (first, last, boff) = (u64_at(d, 0), u64_at(d, 8), u64_at(d, 16));
            if s < first {
                hi = mid;
            } else if s > last {
                lo = mid + 1;
            } else {
                let cnt = (self.header.subject_count - (mid as u64) * (RDS_BLOCK_CAP as u64))
                    .min(RDS_BLOCK_CAP as u64) as usize;
                let blk = region.read_slice_or(boff, RDS_BLOCK_HDR_SIZE + cnt * 8, &mut scratch)?;
                let subs = decode_subject_block(blk, cnt)?;
                return Ok(subs.binary_search(&s).is_ok());
            }
        }
        Ok(false)
    }

    pub fn try_iter(self: &Arc<Self>) -> DenseColdCursor {
        DenseColdCursor {
            run: Arc::clone(self),
            block_idx: 0,
            in_block_idx: 0,
            cur_block: Vec::new(),
        }
    }
}

impl DenseColdCursor {
    pub fn next_subject(&mut self) -> Result<Option<u64>, StorageError> {
        while self.in_block_idx >= self.cur_block.len() {
            if self.block_idx >= self.run.header.block_count {
                return Ok(None);
            }
            let bidx = self.block_idx;
            self.block_idx += 1;
            let region = self.run.handle.region()?;
            let mut scratch = Vec::new();
            let doff = self.run.header.dir_off + (bidx as u64) * (RDS_DIR_ENTRY_SIZE as u64);
            let d = region.read_slice_or(doff, RDS_DIR_ENTRY_SIZE, &mut scratch)?;
            let boff = u64_at(d, 16);
            let cnt = (self.run.header.subject_count - (bidx as u64) * (RDS_BLOCK_CAP as u64))
                .min(RDS_BLOCK_CAP as u64) as usize;
            let blk = region.read_slice_or(boff, RDS_BLOCK_HDR_SIZE + cnt * 8, &mut scratch)?;
            self.cur_block = decode_subject_block(blk, cnt)?;
            self.in_block_idx = 0;
        }
        let s = self.cur_block[self.in_block_idx];
        self.in_block_idx += 1;
        Ok(Some(s))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_rds(
    dir: &Path,
    tenant: u32,
    super_gen: u64,
    expected_vot_pages: u32,
    expected_vot_digest: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
) -> Option<Arc<ColdDenseSubjects>> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut cands: Vec<(u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_str()?;
            let (g, seq) = parse_checkpoint_rds_name(name)?;
            (g == super_gen).then_some((seq, p))
        })
        .collect();
    cands.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    for (seq, p) in cands {
        match ColdDenseSubjects::open_file(
            &p,
            read_mode,
            cache_max_bytes,
            true,
            super_gen,
            seq,
            false,
        ) {
            Ok(rds) => {
                let h = &rds.header;
                if (h.flags & RDS_FLAG_CHECKPOINT_BOUND) != 0
                    && h.tenant == tenant
                    && h.super_gen == super_gen
                    && h.vot_pages == expected_vot_pages
                    && h.vot_digest == expected_vot_digest
                {
                    return Some(Arc::new(rds));
                }
                tracing::warn!(file = %p.display(), "checkpoint .rds 元信息或 vot_digest 失配，回退流式重建");
            }
            Err(e) => {
                tracing::warn!(file = %p.display(), error = %e, "checkpoint .rds 校验失败，回退流式重建")
            }
        }
    }
    None
}

pub fn cleanup_rds_files(
    dir: &Path,
    current_gen: u64,
    keep_path: Option<&Path>,
    keep_runtime: bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(n) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if n.starts_with("cold_dense_") && n.ends_with(".tmp") {
            let _ = std::fs::remove_file(&p);
        } else if parse_runtime_rds_name(n).is_some() {
            if !keep_runtime && keep_path.is_none_or(|k| k != p) {
                let _ = std::fs::remove_file(&p);
            }
        } else if let Some((g, _)) = parse_checkpoint_rds_name(n) {
            let keep = keep_path.is_some_and(|k| k == p) && g == current_gen;
            if !keep && g <= current_gen {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}
