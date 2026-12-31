//! `#224` Stage 1/3 `local_pred_id: u16` 谓词快路径、`chunk_preds` 与 O(1) 扁平散射重组。
//!
//! - 高频/常规谓词（`< 4,096` 个）分配 16-bit `lpid`，彻底跳过 `slot_refs` 与 `quad_join` 33% 体积；
//! - 超出 `4,096` 的谓词返回 `PRED_ID_OVERFLOW` 无损回退 `slot_refs`；
//! - Stage 3 预算充足时分配 `32 B × total_triples` 扁平槽阵直写 `SPO`/`GSPO`（零 `slot` / `reifier` 排序）；
//! - 紧预算回退路径经 `emit_fallback_pred_slots` 解包回标准 17 B `(tidx, 1, pid)` 走既有外部归并。

use super::ext_sort::{spill_sorted_run_par, BatchedBinReader, BatchedBinWriter, ShardRunsOutput};
use super::{open_buf_reader, read_exact_or_eof};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, DEFAULT_GRAPH};
use rena_rdf::dict::term_id_ordinal;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub(crate) const MAX_FAST_PREDS: usize = 4_096;
pub(crate) const PRED_ID_OVERFLOW: u16 = u16::MAX;
pub(crate) const FLAT_QUAD_BYTES: usize = 32;

const MASK_S: u8 = 0x01;
const MASK_P: u8 = 0x02;
const MASK_O: u8 = 0x04;
const MASK_G: u8 = 0x08;

#[derive(Clone, Copy, Default)]
struct FlatQuad {
    s: u64,
    o: u64,
    g: u64,
    p_ord: u32,
    mask: u8,
}

const _: () = assert!(std::mem::size_of::<FlatQuad>() == FLAT_QUAD_BYTES);

pub(crate) struct SharedPredTable {
    map: HashMap<String, u16>,
    entries: Vec<([u8; 23], usize)>,
}

impl SharedPredTable {
    pub(crate) fn new() -> Self {
        Self {
            map: HashMap::new(),
            entries: Vec::new(),
        }
    }

    pub(crate) fn intern(&mut self, iri: &str, eb: &[u8; 40], bucket: usize) -> u16 {
        if let Some(&lpid) = self.map.get(iri) {
            return lpid;
        }
        if self.entries.len() >= MAX_FAST_PREDS {
            return PRED_ID_OVERFLOW;
        }
        let lpid = self.entries.len() as u16;
        let mut k23 = [0u8; 23];
        k23[0] = eb[0];
        k23[1..23].copy_from_slice(&eb[8..30]);
        self.entries.push((k23, bucket));
        self.map.insert(iri.to_owned(), lpid);
        lpid
    }

    pub(crate) fn into_entries(self) -> Vec<([u8; 23], usize)> {
        self.entries
    }
}

pub(crate) fn write_chunk_preds_frame(
    dst: &mut impl Write,
    cseq: u64,
    lpids: &[u16],
) -> Result<(), StorageError> {
    if lpids.is_empty() {
        return Ok(());
    }
    let cnt = u32::try_from(lpids.len())
        .map_err(|_| StorageError::Corruption("chunk_preds count overflows u32".into()))?;
    dst.write_all(&cseq.to_le_bytes())?;
    dst.write_all(&cnt.to_le_bytes())?;
    let mut scratch = [0u8; 512];
    for chunk in lpids.chunks(256) {
        let byte_len = chunk.len() * 2;
        for (i, &id) in chunk.iter().enumerate() {
            scratch[i * 2..i * 2 + 2].copy_from_slice(&id.to_le_bytes());
        }
        dst.write_all(&scratch[..byte_len])?;
    }
    Ok(())
}

pub(crate) struct ChunkPredMeta {
    pub(crate) cseq: u64,
    pub(crate) base: usize,
    pub(crate) count: usize,
}

/// 仅扫描每帧 `12 B` 头跳过 payload，统计总三元组数与密集切片表。
pub(crate) fn scan_chunk_preds_header(
    path: &Path,
) -> Result<(u64, Vec<ChunkPredMeta>), StorageError> {
    let file_len = std::fs::metadata(path).map_or(0, |m| m.len());
    if file_len == 0 {
        return Ok((0, Vec::new()));
    }
    let mut f = File::open(path)?;
    let mut cur_pos = 0u64;
    let mut total = 0u64;
    let mut seen = HashSet::<u64>::new();
    let mut metas = Vec::new();
    let mut hdr = [0u8; 12];
    while cur_pos < file_len {
        if file_len - cur_pos < 12 {
            return Err(StorageError::Corruption(
                "bulk-load chunk_preds header truncated".into(),
            ));
        }
        f.read_exact(&mut hdr)?;
        let cseq = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let cnt = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as u64;
        if cnt == 0 {
            return Err(StorageError::Corruption(
                "bulk-load chunk_preds empty frame".into(),
            ));
        }
        if !seen.insert(cseq) {
            return Err(StorageError::Corruption(format!(
                "bulk-load chunk_preds duplicate cseq={cseq}"
            )));
        }
        let payload = cnt
            .checked_mul(2)
            .ok_or_else(|| StorageError::Corruption("chunk_preds payload overflow".into()))?;
        let next_pos = cur_pos
            .checked_add(12)
            .and_then(|p| p.checked_add(payload))
            .ok_or_else(|| StorageError::Corruption("chunk_preds pos overflow".into()))?;
        if next_pos > file_len {
            return Err(StorageError::Corruption(
                "bulk-load chunk_preds frame truncated".into(),
            ));
        }
        let base = usize::try_from(total)
            .map_err(|_| StorageError::Corruption("chunk_preds base overflow usize".into()))?;
        let count = usize::try_from(cnt)
            .map_err(|_| StorageError::Corruption("chunk_preds count overflow usize".into()))?;
        total = total
            .checked_add(cnt)
            .ok_or_else(|| StorageError::Corruption("chunk_preds total overflow".into()))?;
        metas.push(ChunkPredMeta { cseq, base, count });
        f.seek(SeekFrom::Start(next_pos))?;
        cur_pos = next_pos;
    }
    Ok((total, metas))
}

#[inline]
fn resolve_pred_ord(pred_id_table: &[u64], lpid: u16) -> Result<u64, StorageError> {
    let pid = *pred_id_table.get(usize::from(lpid)).ok_or_else(|| {
        StorageError::Corruption(format!("chunk_preds lpid out of bounds: {lpid}"))
    })?;
    if pid == 0 {
        return Err(StorageError::DictMiss(format!(
            "chunk_preds unresolved lpid={lpid}"
        )));
    }
    Ok(pid)
}

/// 紧预算回退：将 `chunk_preds` 解包为标准 `17 B` `(tidx, 1, pid)` 供外部归并。
pub(crate) fn emit_fallback_pred_slots(
    path: &Path,
    pred_id_table: &[u64],
    out_path: &Path,
) -> Result<(), StorageError> {
    if std::fs::metadata(path).map_or(0, |m| m.len()) == 0 {
        return Ok(());
    }
    let mut rdr = open_buf_reader(path, 256 * 1024)?;
    let mut writer = BatchedBinWriter::<(u64, u8, u64)>::open(out_path, 256 * 1024)?;
    let mut hdr = [0u8; 12];
    let mut lb = [0u8; 2];
    while read_exact_or_eof(&mut rdr, &mut hdr)? {
        let cseq = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let cnt = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as u64;
        for lidx in 0..cnt {
            rdr.read_exact(&mut lb)?;
            let lpid = u16::from_le_bytes(lb);
            if lpid != PRED_ID_OVERFLOW {
                let pid = resolve_pred_ord(pred_id_table, lpid)?;
                writer.write_rec(&((cseq << 32) | lidx, 1u8, pid))?;
            }
        }
    }
    writer.flush()?;
    Ok(())
}

#[inline]
fn lookup_chunk_slot(
    map: &HashMap<u64, (usize, usize)>,
    last: &mut Option<(u64, usize, usize)>,
    tidx: u64,
) -> Result<usize, StorageError> {
    let cseq = tidx >> 32;
    let lidx = (tidx & 0xFFFF_FFFF) as usize;
    let (base, cnt) = if let Some((lc, lb, lcnt)) = *last {
        if lc == cseq {
            (lb, lcnt)
        } else {
            let pair = *map.get(&cseq).ok_or_else(|| {
                StorageError::Corruption(format!("unknown cseq={cseq} in scatter"))
            })?;
            *last = Some((cseq, pair.0, pair.1));
            pair
        }
    } else {
        let pair = *map
            .get(&cseq)
            .ok_or_else(|| StorageError::Corruption(format!("unknown cseq={cseq} in scatter")))?;
        *last = Some((cseq, pair.0, pair.1));
        pair
    };
    if lidx >= cnt {
        return Err(StorageError::Corruption(format!(
            "slot lidx={lidx} >= chunk count={cnt} (cseq={cseq})"
        )));
    }
    Ok(base + lidx)
}

/// O(1) 扁平散射重组：零 `slot_refs` 排序、零 `reifier_refs` 排序，直接生成有序 `SPO`/`GSPO` run。
#[allow(clippy::too_many_arguments)]
pub(crate) fn reassemble_shard_flat_scatter(
    shard: usize,
    total_triples: usize,
    metas: Vec<ChunkPredMeta>,
    chunk_pred_path: &Path,
    pred_id_table: &[u64],
    join_path: &Path,
    inline_path: &Path,
    reifier_path: &Path,
    tmp_dir: &Path,
    sort_cap_24: usize,
    sort_cap_32: usize,
) -> Result<ShardRunsOutput, StorageError> {
    let mut cseq_map = HashMap::<u64, (usize, usize)>::with_capacity(metas.len());
    for m in metas {
        cseq_map.insert(m.cseq, (m.base, m.count));
    }
    let mut slots: Vec<FlatQuad> = vec![FlatQuad::default(); total_triples];

    // 1. 顺序填充 chunk_preds 中的 fast pred ordinal
    if std::fs::metadata(chunk_pred_path).map_or(0, |m| m.len()) > 0 {
        let mut rdr = open_buf_reader(chunk_pred_path, 256 * 1024)?;
        let mut hdr = [0u8; 12];
        let mut lb = [0u8; 2];
        while read_exact_or_eof(&mut rdr, &mut hdr)? {
            let cseq = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
            let cnt = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
            let (base, exp_cnt) = *cseq_map
                .get(&cseq)
                .ok_or_else(|| StorageError::Corruption("chunk_preds cseq drift".into()))?;
            if cnt != exp_cnt {
                return Err(StorageError::Corruption("chunk_preds count drift".into()));
            }
            for lidx in 0..cnt {
                rdr.read_exact(&mut lb)?;
                let lpid = u16::from_le_bytes(lb);
                if lpid != PRED_ID_OVERFLOW {
                    let pid = resolve_pred_ord(pred_id_table, lpid)?;
                    let slot = &mut slots[base + lidx];
                    if (slot.mask & MASK_P) != 0 {
                        return Err(StorageError::Corruption("duplicate pred slot".into()));
                    }
                    slot.p_ord = term_id_ordinal(pid);
                    slot.mask |= MASK_P;
                }
            }
        }
    }

    // 2. 顺序散射 quad_join 与 inline_slots（零排序）
    let mut last_cseq: Option<(u64, usize, usize)> = None;
    for path in [join_path, inline_path] {
        if std::fs::metadata(path).map_or(0, |m| m.len()) == 0 {
            continue;
        }
        let mut rdr = BatchedBinReader::<(u64, u8, u64)>::open(path, 256 * 1024)?;
        while let Some((tidx, role, id)) = rdr.next_rec()? {
            let idx = lookup_chunk_slot(&cseq_map, &mut last_cseq, tidx)?;
            let slot = &mut slots[idx];
            match role {
                0 => {
                    if (slot.mask & MASK_S) != 0 {
                        return Err(StorageError::Corruption("duplicate subject slot".into()));
                    }
                    slot.s = id;
                    slot.mask |= MASK_S;
                }
                1 => {
                    if (slot.mask & MASK_P) != 0 {
                        return Err(StorageError::Corruption("duplicate pred slot".into()));
                    }
                    slot.p_ord = term_id_ordinal(id);
                    slot.mask |= MASK_P;
                }
                2 => {
                    if (slot.mask & MASK_O) != 0 {
                        return Err(StorageError::Corruption("duplicate object slot".into()));
                    }
                    slot.o = id;
                    slot.mask |= MASK_O;
                }
                3 => {
                    if (slot.mask & MASK_G) != 0 {
                        return Err(StorageError::Corruption("duplicate graph slot".into()));
                    }
                    slot.g = id;
                    slot.mask |= MASK_G;
                }
                r => return Err(StorageError::Corruption(format!("invalid slot role {r}"))),
            }
        }
    }

    // 3. 顺序读取 reifier_refs 并 O(1) 关联（零排序）
    let mut rix_list = Vec::new();
    if std::fs::metadata(reifier_path).map_or(0, |m| m.len()) > 0 {
        let mut rr = BatchedBinReader::<(u64, u128)>::open(reifier_path, 64 * 1024)?;
        while let Some((tidx, th)) = rr.next_rec()? {
            let idx = lookup_chunk_slot(&cseq_map, &mut last_cseq, tidx)?;
            let slot = &slots[idx];
            if (slot.mask & MASK_S) == 0 {
                return Err(StorageError::Corruption(
                    "reifier references incomplete subject slot".into(),
                ));
            }
            let g = if (slot.mask & MASK_G) != 0 {
                slot.g
            } else {
                DEFAULT_GRAPH
            };
            rix_list.push((th, slot.s, g));
        }
    }

    let _ = std::fs::remove_file(chunk_pred_path);
    let _ = std::fs::remove_file(join_path);
    let _ = std::fs::remove_file(inline_path);
    let _ = std::fs::remove_file(reifier_path);

    let mut spo_buf = Vec::<Rec24>::with_capacity(sort_cap_24.min(65_536));
    let mut gspo_buf = Vec::<Rec32>::with_capacity(sort_cap_32.min(16_384));
    let mut spo_runs = Vec::new();
    let mut gspo_runs = Vec::new();
    for slot in &slots {
        if (slot.mask & (MASK_S | MASK_P | MASK_O)) != (MASK_S | MASK_P | MASK_O) {
            return Err(StorageError::Corruption(
                "incomplete quad slot in flat scatter".into(),
            ));
        }
        if (slot.mask & MASK_G) == 0 {
            spo_buf.push(Rec24::new(slot.s, u64::from(slot.p_ord), slot.o));
            if spo_buf.len() >= sort_cap_24 {
                let rp = tmp_dir.join(format!("spo_s{shard}_r{}.bin", spo_runs.len()));
                spill_sorted_run_par(&mut spo_buf, true, &rp, 1)?;
                spo_runs.push(rp);
            }
        } else {
            gspo_buf.push(Rec32::new(slot.g, slot.s, u64::from(slot.p_ord), slot.o));
            if gspo_buf.len() >= sort_cap_32 {
                let rp = tmp_dir.join(format!("gspo_s{shard}_r{}.bin", gspo_runs.len()));
                spill_sorted_run_par(&mut gspo_buf, true, &rp, 1)?;
                gspo_runs.push(rp);
            }
        }
    }
    drop(slots);
    if !spo_buf.is_empty() {
        let rp = tmp_dir.join(format!("spo_s{shard}_r{}.bin", spo_runs.len()));
        spill_sorted_run_par(&mut spo_buf, true, &rp, 1)?;
        spo_runs.push(rp);
    }
    if !gspo_buf.is_empty() {
        let rp = tmp_dir.join(format!("gspo_s{shard}_r{}.bin", gspo_runs.len()));
        spill_sorted_run_par(&mut gspo_buf, true, &rp, 1)?;
        gspo_runs.push(rp);
    }
    Ok((spo_runs, gspo_runs, rix_list))
}

/// 分派空分片 / O(1) 扁平散射快路径 / 紧预算回退路径。
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_or_emit_fallback(
    shard: usize,
    join_path: &Path,
    inline_path: &Path,
    reifier_path: &Path,
    chunk_pred_path: &Path,
    pred_id_table: &[u64],
    flat_scatter_budget_bytes: usize,
    tmp_dir: &Path,
    sort_cap_24: usize,
    sort_cap_32: usize,
) -> Result<Result<ShardRunsOutput, PathBuf>, StorageError> {
    let (total_triples, metas) = scan_chunk_preds_header(chunk_pred_path)?;
    if total_triples == 0 {
        for p in [join_path, inline_path, reifier_path] {
            if std::fs::metadata(p).map_or(0, |m| m.len()) > 0 {
                return Err(StorageError::Corruption("empty chunk_preds".into()));
            }
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(chunk_pred_path);
        return Ok(Ok((Vec::new(), Vec::new(), Vec::new())));
    }
    if total_triples.saturating_mul(FLAT_QUAD_BYTES as u64) <= flat_scatter_budget_bytes as u64 {
        return reassemble_shard_flat_scatter(
            shard,
            total_triples as usize,
            metas,
            chunk_pred_path,
            pred_id_table,
            join_path,
            inline_path,
            reifier_path,
            tmp_dir,
            sort_cap_24,
            sort_cap_32,
        )
        .map(Ok);
    }
    let fb = tmp_dir.join(format!("pred_fb_{shard}.bin"));
    emit_fallback_pred_slots(chunk_pred_path, pred_id_table, &fb)?;
    let _ = std::fs::remove_file(chunk_pred_path);
    Ok(Err(fb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_preds_rejects_duplicate_cseq_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cp.bin");
        let mut buf = Vec::new();
        write_chunk_preds_frame(&mut buf, 1, &[0, 1]).unwrap();
        write_chunk_preds_frame(&mut buf, 1, &[0]).unwrap();
        std::fs::write(&p, &buf).unwrap();
        assert!(matches!(
            scan_chunk_preds_header(&p),
            Err(StorageError::Corruption(_))
        ));
        let p2 = dir.path().join("cp_trunc.bin");
        std::fs::write(&p2, &buf[..13]).unwrap();
        assert!(matches!(
            scan_chunk_preds_header(&p2),
            Err(StorageError::Corruption(_))
        ));
    }
}
