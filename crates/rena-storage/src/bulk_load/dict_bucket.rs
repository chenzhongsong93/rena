//! `#223` Stage 2a 流式哈希去重、零拷贝 ADR-A3 帧核验、跨平台 `pwrite_all` 直写与热表融合回填。

use super::dict_lookup::emit_inline_slot_refs;
use super::prefix_sketch::FastPrefixMap;
use super::slot_codec::TermDefSliceReader;
pub(crate) use super::worker_cache::pwrite_all;
use super::{lock_or_corrupt, open_buf_writer};
use crate::error::StorageError;
use crate::node::slot_codec::{
    encode_slot, NodeSlotVersion, NODE_RECORD_SIZE_V2, SLOTS_PER_PAGE_V2, V2_PAGE_TRAILER_OFFSET,
};
use crate::node::str_prefix::{encode_v8_string_frame_into, parse_v8_frame_header, V8HeaderParse};
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};
use rena_rdf::dict::make_dict_term_id;
use rena_rdf::encoded::{EncodedTerm, TAG_LITERAL_INLINE, TAG_TRIPLE_TERM};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Mutex;

pub(crate) const MAX_U48: u64 = (1u64 << 48) - 1;
pub(crate) const SKEW_SLICE_THRESHOLD: u64 = 64 * 1024 * 1024;
pub(crate) const B_FWD_REC_SIZE: usize = 31;
const NODE_BATCH_PAGES: usize = 64;

pub(crate) type BoundarySlot = (u32, u64, [u8; 40], u64);

/// 托管 `config.dir` 下本轮新建目标文件，任意 `Err` 路径析构清理确保零脏残留。
pub(crate) struct DictOutputGuard {
    paths: Vec<PathBuf>,
    armed: bool,
}

impl DictOutputGuard {
    pub(crate) fn new(dir: &Path) -> Self {
        Self {
            paths: vec![
                dir.join("str_store.dat"),
                dir.join("nodes.dat"),
                dir.join("cold_dict_c1_1.rdi"),
                dir.join("cold_dict_c1_1.rdi.tmp"),
                dir.join("tt.dat"),
                dir.join("cold_tt_c1_1.rtt"),
                dir.join("cold_tt_c1_1.rtt.tmp"),
            ],
            armed: true,
        }
    }

    pub(crate) fn extend_stage3(&mut self, dir: &Path) {
        let manifest_name = crate::v8::manifest::manifest_file_name(1, 1);
        self.paths.extend([
            dir.join("cold_ix_c1_1.rci"),
            dir.join("cold_ix_c1_1.rci.tmp"),
            dir.join("cold_ix_c1_1.rci.dir.tmp"),
            dir.join("rix.dat"),
            dir.join("cold_rix_c1_1.rrx"),
            dir.join("cold_rix_c1_1.rrx.tmp"),
            dir.join("cold_dense_c1_1.rds"),
            dir.join("cold_dense_c1_1.rds.tmp"),
            dir.join("graphs_c1.dat"),
            dir.join("graphs_c1.dat.tmp"),
            dir.join("wal.log"),
            dir.join(&manifest_name),
            dir.join(format!("{manifest_name}.tmp")),
            dir.join("superblock.dat"),
        ]);
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DictOutputGuard {
    fn drop(&mut self) {
        if self.armed {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// 零拷贝 ADR-A3 核验：直接对照 `arena` 中已编 `RST8` 帧与原始 UTF-8 字节（零堆分配、零重算 CRC）。
pub(crate) fn verify_rst8_frame_matches_raw(
    frame: &[u8],
    raw: &[u8],
    prefixes: &[String],
) -> Result<(), StorageError> {
    match parse_v8_frame_header(frame)? {
        V8HeaderParse::Plain {
            total_len,
            data_off,
        } => {
            if frame.len() != total_len || data_off > total_len {
                return Err(StorageError::Corruption(
                    "bulk-load arena RST8 plain frame invalid".into(),
                ));
            }
            if &frame[data_off..total_len] != raw {
                return Err(StorageError::HashCollision);
            }
            Ok(())
        }
        V8HeaderParse::Prefixed {
            total_len,
            prefix_id,
            data_off,
        } => {
            if frame.len() != total_len || data_off > total_len {
                return Err(StorageError::Corruption(
                    "bulk-load arena RST8 prefixed frame invalid".into(),
                ));
            }
            let pfx = prefixes
                .get(usize::from(prefix_id))
                .ok_or_else(|| StorageError::Corruption("bulk-load RST8 prefix_id missing".into()))?
                .as_bytes();
            let sfx_len = total_len - data_off;
            if pfx.len().checked_add(sfx_len) != Some(raw.len())
                || !raw.starts_with(pfx)
                || raw[pfx.len()..] != frame[data_off..total_len]
            {
                return Err(StorageError::HashCollision);
            }
            Ok(())
        }
        V8HeaderParse::Incomplete | V8HeaderParse::PrefixDef { .. } => Err(
            StorageError::Corruption("bulk-load arena contains unexpected RST8 header".into()),
        ),
    }
}

/// 桶内哈希（混用高/低 64 位与 `tag`，规避范围分桶导致 `k23[1]` 高位聚集）。
#[inline]
pub(crate) fn hash_k23_intra_bucket(k23: &[u8; 23]) -> usize {
    let a = u64::from_le_bytes(k23[1..9].try_into().unwrap());
    let b = u64::from_le_bytes(k23[9..17].try_into().unwrap());
    let c = u64::from_le_bytes(k23[15..23].try_into().unwrap());
    let mut z = b ^ a.rotate_left(17) ^ c.rotate_right(11) ^ u64::from(k23[0]).rotate_left(53);
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) as usize
}

#[inline]
pub(crate) fn h2_tag(hash: usize) -> u8 {
    0x80 | (((hash as u64) >> (usize::BITS - 7)) as u8 & 0x7F)
}

enum ProbeSlot {
    Found(usize),
    Empty(usize),
}

/// H2 指纹单次探测 + SoA 拆分桶哈希表（`keys_ids` `32 B`/条热表；`str_locs` 写完即释）。
pub(crate) struct BucketHashTable {
    keys_ids: Vec<([u8; 23], u64)>,
    str_locs: Vec<(u64, u32)>,
    ctrl: Vec<u8>,
    slots: Vec<u32>,
}

impl BucketHashTable {
    fn with_capacity(cap_hint: usize) -> Self {
        let cap = (cap_hint.saturating_mul(2)).next_power_of_two().max(64);
        Self {
            keys_ids: Vec::with_capacity(cap_hint),
            str_locs: Vec::with_capacity(cap_hint),
            ctrl: vec![0u8; cap],
            slots: vec![u32::MAX; cap],
        }
    }

    fn rehash(&mut self) -> Result<(), StorageError> {
        let new_cap = self.slots.len().checked_mul(2).ok_or_else(|| {
            StorageError::Corruption("bucket hash table capacity overflow".into())
        })?;
        let mask = new_cap - 1;
        let mut new_ctrl = vec![0u8; new_cap];
        let mut new_slots = vec![u32::MAX; new_cap];
        for (idx, (k23, _)) in self.keys_ids.iter().enumerate() {
            let h = hash_k23_intra_bucket(k23);
            let mut pos = h & mask;
            while new_ctrl[pos] != 0 {
                pos = (pos + 1) & mask;
            }
            new_ctrl[pos] = h2_tag(h);
            new_slots[pos] = idx as u32;
        }
        self.ctrl = new_ctrl;
        self.slots = new_slots;
        Ok(())
    }

    #[inline]
    fn probe_with_hash(&self, k23: &[u8; 23], hash: usize) -> ProbeSlot {
        let mask = self.slots.len() - 1;
        let tag = h2_tag(hash);
        let mut pos = hash & mask;
        loop {
            let c = self.ctrl[pos];
            if c == 0 {
                return ProbeSlot::Empty(pos);
            }
            if c == tag {
                let idx = self.slots[pos] as usize;
                if &self.keys_ids[idx].0 == k23 {
                    return ProbeSlot::Found(idx);
                }
            }
            pos = (pos + 1) & mask;
        }
    }

    #[inline]
    fn find_idx_with_hash(&self, k23: &[u8; 23], hash: usize) -> Option<usize> {
        if self.slots.is_empty() {
            return None;
        }
        match self.probe_with_hash(k23, hash) {
            ProbeSlot::Found(i) => Some(i),
            ProbeSlot::Empty(_) => None,
        }
    }

    fn insert_at_empty(
        &mut self,
        mut empty_pos: usize,
        hash: usize,
        k23: [u8; 23],
        rel_off: u64,
        str_len: u32,
    ) -> Result<usize, StorageError> {
        if self.keys_ids.len() >= u32::MAX as usize {
            return Err(StorageError::Corruption(
                "bulk-load bucket hash table exceeds u32 index capacity".into(),
            ));
        }
        if self.keys_ids.len() + 1 > (self.slots.len() / 5) * 3 {
            self.rehash()?;
            let mask = self.slots.len() - 1;
            empty_pos = hash & mask;
            while self.ctrl[empty_pos] != 0 {
                empty_pos = (empty_pos + 1) & mask;
            }
        }
        let idx = self.keys_ids.len();
        self.ctrl[empty_pos] = h2_tag(hash);
        self.slots[empty_pos] = idx as u32;
        self.keys_ids.push((k23, 0));
        self.str_locs.push((rel_off, str_len));
        Ok(idx)
    }

    #[inline]
    pub(crate) fn drop_str_locs(&mut self) {
        self.str_locs = Vec::new();
    }

    #[inline]
    pub(crate) fn get_id_with_hash(&self, k23: &[u8; 23], hash: usize) -> Option<u64> {
        self.find_idx_with_hash(k23, hash)
            .map(|i| self.keys_ids[i].1)
    }

    #[inline]
    fn get_id(&self, k23: &[u8; 23]) -> Option<u64> {
        self.find_idx_with_hash(k23, hash_k23_intra_bucket(k23))
            .map(|i| self.keys_ids[i].1)
    }
}

#[inline]
pub(crate) fn k23_to_eb(k23: &[u8; 23]) -> [u8; 40] {
    let mut eb = [0u8; 40];
    eb[0] = k23[0];
    eb[8..30].copy_from_slice(&k23[1..23]);
    eb
}

#[inline]
fn encode_node_page_v2(page_id: u64, body: &[u8; PAGE_SIZE - PAGE_HEADER_SIZE]) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    buf[0..8].copy_from_slice(&page_id.to_le_bytes());
    buf[PAGE_HEADER_SIZE..].copy_from_slice(body);
    let crc = crc32fast::hash(&buf[PAGE_HEADER_SIZE..]);
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn flush_node_batch(
    nodes_file: &File,
    first_pid: u64,
    batch: &mut Vec<u8>,
) -> Result<(), StorageError> {
    if !batch.is_empty() {
        pwrite_all(nodes_file, first_pid * (PAGE_SIZE as u64), batch)?;
        batch.clear();
    }
    Ok(())
}

pub(crate) struct BucketEmitCtx<'a> {
    pub(crate) term_def_path: &'a Path,
    pub(crate) slot_ref_path: &'a Path,
    pub(crate) b_fwd_path: &'a Path,
    pub(crate) str_writer: &'a Mutex<(File, u64)>,
    pub(crate) nodes_file: &'a File,
    pub(crate) next_ord_atomic: &'a AtomicU64,
    pub(crate) prefixes: &'a [String],
    pub(crate) pfx_map: &'a FastPrefixMap,
    pub(crate) extra_named_keys: &'a [[u8; 23]],
    pub(crate) pred_keys: &'a [(u16, [u8; 23])],
    pub(crate) pred_id_acc: &'a Mutex<Vec<u64>>,
    pub(crate) boundary_slots: &'a Mutex<Vec<BoundarySlot>>,
    pub(crate) named_reg_acc: &'a Mutex<im::OrdSet<u64>>,
    pub(crate) join_writers: &'a [Mutex<super::worker_cache::SinkWriter>],
    pub(crate) join_shards: usize,
    pub(crate) local_shard_init: usize,
    pub(crate) local_shard_flush: usize,
    pub(crate) skew_threshold: u64,
    pub(crate) max_est_unique: usize,
    pub(crate) max_arena_cap: usize,
}

pub(crate) struct BucketEmitResult {
    pub(crate) tag_slices: [(u64, u64); 5],
    pub(crate) skewed: bool,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn process_bucket_fused(
    ctx: &BucketEmitCtx<'_>,
) -> Result<BucketEmitResult, StorageError> {
    let fsize = std::fs::metadata(ctx.term_def_path)?.len();
    let est_unique = ((fsize as usize) / 160).clamp(256, ctx.max_est_unique);
    let mut btable = BucketHashTable::with_capacity(est_unique);
    let mut arena = Vec::<u8>::with_capacity(((fsize as usize) / 2).clamp(4096, ctx.max_arena_cap));
    if fsize > 0 {
        let mut rdr = TermDefSliceReader::open(ctx.term_def_path, 512 * 1024)?;
        while let Some((k23, raw)) = rdr.next_record()? {
            let tag = k23[0];
            let h = hash_k23_intra_bucket(&k23);
            let empty_pos = match btable.probe_with_hash(&k23, h) {
                ProbeSlot::Found(idx) => {
                    if tag != TAG_LITERAL_INLINE && tag != TAG_TRIPLE_TERM {
                        let (rel_off, str_len) = btable.str_locs[idx];
                        let off = rel_off as usize;
                        let end = off + str_len as usize;
                        verify_rst8_frame_matches_raw(&arena[off..end], raw, ctx.prefixes)?;
                    }
                    continue;
                }
                ProbeSlot::Empty(pos) => pos,
            };
            let (rel_off, str_len) = if tag == TAG_LITERAL_INLINE || tag == TAG_TRIPLE_TERM {
                (u64::MAX, 0u32)
            } else {
                let text = std::str::from_utf8(raw)
                    .map_err(|_| StorageError::Corruption("bulk-load dict utf-8 invalid".into()))?;
                let pfx_match = ctx.pfx_map.match_text(text);
                let start = arena.len();
                encode_v8_string_frame_into(&mut arena, pfx_match, text)?;
                let flen = u32::try_from(arena.len() - start)
                    .map_err(|_| StorageError::Corruption("RST8 frame > u32".into()))?;
                (start as u64, flen)
            };
            btable.insert_at_empty(empty_pos, h, k23, rel_off, str_len)?;
        }
    }
    let _ = std::fs::remove_file(ctx.term_def_path);

    let unique_cnt = btable.keys_ids.len() as u64;
    if unique_cnt == 0 {
        if !ctx.pred_keys.is_empty() {
            return Err(StorageError::DictMiss(
                "bulk-load fast pred key missing in empty bucket".into(),
            ));
        }
        let mut fw = open_buf_writer(ctx.b_fwd_path, 4096)?;
        fw.flush()?;
        let sr_len = std::fs::metadata(ctx.slot_ref_path).map_or(0, |m| m.len());
        if sr_len > 0 {
            return Err(StorageError::DictMiss(
                "bulk-load slot_ref present in empty bucket".into(),
            ));
        }
        let _ = std::fs::remove_file(ctx.slot_ref_path);
        return Ok(BucketEmitResult {
            tag_slices: [(0, 0); 5],
            skewed: false,
        });
    }

    let arena_len = arena.len() as u64;
    let my_base_str = if arena_len > 0 {
        let mut sw = lock_or_corrupt(ctx.str_writer, "str_writer")?;
        let base = sw.1;
        let end = base
            .checked_add(arena_len)
            .filter(|&e| e <= MAX_U48)
            .ok_or_else(|| StorageError::Corruption("str_store offset exceeds u48".into()))?;
        sw.0.write_all(&arena)?;
        sw.1 = end;
        base
    } else {
        0
    };
    drop(arena);

    let mut order: Vec<(u64, u32)> = btable
        .keys_ids
        .iter()
        .enumerate()
        .map(|(i, (k23, _))| (u64::from_be_bytes(k23[0..8].try_into().unwrap()), i as u32))
        .collect();
    order.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0).then_with(|| {
            btable.keys_ids[a.1 as usize]
                .0
                .cmp(&btable.keys_ids[b.1 as usize].0)
        })
    });

    let my_base_ord = ctx
        .next_ord_atomic
        .fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |cur| {
                cur.checked_add(unique_cnt)
                    .filter(|&end| end <= u32::MAX as u64)
            },
        )
        .map_err(|_| StorageError::Corruption("bulk-load ordinal overflow u32".into()))?;

    let mut fw = open_buf_writer(ctx.b_fwd_path, 256 * 1024)?;
    let mut tag_slices = [(0u64, 0u64); 5];
    let mut tag_seen = [false; 5];
    let mut byte_off = 0u64;
    let mut local_boundary = Vec::<BoundarySlot>::new();
    let mut page_body = [0u8; PAGE_SIZE - PAGE_HEADER_SIZE];
    let mut cur_full_pid: Option<u64> = None;
    let mut batch_first_pid = 0u64;
    let mut page_batch = Vec::<u8>::with_capacity(PAGE_SIZE * NODE_BATCH_PAGES);
    let trailer_rel = V2_PAGE_TRAILER_OFFSET - PAGE_HEADER_SIZE;
    let spp = SLOTS_PER_PAGE_V2;
    let hi_ord_excl = my_base_ord + unique_cnt;
    let first_full_start = {
        let rem = (my_base_ord - 1) % spp;
        if rem == 0 {
            my_base_ord
        } else {
            my_base_ord + (spp - rem)
        }
    };
    let last_full_end = 1 + ((hi_ord_excl - 1) / spp) * spp;

    for (i, &(_, orig_idx)) in order.iter().enumerate() {
        let ord = (my_base_ord + i as u64) as u32;
        let idx = orig_idx as usize;
        let k23 = btable.keys_ids[idx].0;
        let tag = k23[0];
        let id = make_dict_term_id(tag, 0, ord)?;
        btable.keys_ids[idx].1 = id;
        let rel_off = btable.str_locs[idx].0;
        let abs_str_off = if rel_off == u64::MAX {
            0
        } else {
            my_base_str + rel_off
        };
        let eb = k23_to_eb(&k23);
        let mut fwd_rec = [0u8; B_FWD_REC_SIZE];
        fwd_rec[..23].copy_from_slice(&k23);
        fwd_rec[23..31].copy_from_slice(&id.to_le_bytes());
        fw.write_all(&fwd_rec)?;
        let ti = usize::from(tag);
        if !tag_seen[ti] {
            tag_seen[ti] = true;
            tag_slices[ti] = (byte_off, 1);
        } else {
            tag_slices[ti].1 += 1;
        }
        byte_off += B_FWD_REC_SIZE as u64;

        let ord_u64 = u64::from(ord);
        if ord_u64 < first_full_start
            || ord_u64 >= last_full_end
            || first_full_start >= last_full_end
        {
            local_boundary.push((ord, id, eb, abs_str_off));
        } else {
            let pid = 1 + (ord_u64 - 1) / spp;
            let slot_in_page = ((ord_u64 - 1) % spp) as usize;
            if cur_full_pid != Some(pid) {
                page_body.fill(0);
                cur_full_pid = Some(pid);
            }
            let off_in_body = slot_in_page * NODE_RECORD_SIZE_V2;
            let enc = EncodedTerm::from_bytes(&eb);
            encode_slot(
                NodeSlotVersion::V2,
                ord,
                id,
                0,
                &enc,
                abs_str_off,
                &mut page_body[off_in_body..off_in_body + NODE_RECORD_SIZE_V2],
            )?;
            if slot_in_page + 1 == spp as usize {
                page_body[trailer_rel..].fill(0);
                let page_bytes = encode_node_page_v2(pid, &page_body);
                if page_batch.is_empty() {
                    batch_first_pid = pid;
                }
                page_batch.extend_from_slice(&page_bytes);
                if page_batch.len() >= PAGE_SIZE * NODE_BATCH_PAGES {
                    flush_node_batch(ctx.nodes_file, batch_first_pid, &mut page_batch)?;
                }
            }
        }
    }
    flush_node_batch(ctx.nodes_file, batch_first_pid, &mut page_batch)?;
    fw.flush()?;
    drop(fw);
    drop(order);
    btable.drop_str_locs();
    if !local_boundary.is_empty() {
        lock_or_corrupt(ctx.boundary_slots, "boundary_slots")?.extend(local_boundary);
    }
    if !ctx.extra_named_keys.is_empty() {
        let mut ng = lock_or_corrupt(ctx.named_reg_acc, "named_reg_acc")?;
        for k23 in ctx.extra_named_keys {
            if let Some(id) = btable.get_id(k23) {
                ng.insert(id);
            }
        }
    }
    if !ctx.pred_keys.is_empty() {
        let mut pacc = lock_or_corrupt(ctx.pred_id_acc, "pred_id_acc")?;
        for &(lpid, ref k23) in ctx.pred_keys {
            let id = btable.get_id(k23).ok_or_else(|| {
                StorageError::DictMiss("bulk-load fast pred key missing in BucketHashTable".into())
            })?;
            pacc[usize::from(lpid)] = id;
        }
    }
    let sr_bytes = std::fs::metadata(ctx.slot_ref_path).map_or(0, |m| m.len());
    if sr_bytes > ctx.skew_threshold {
        drop(btable);
        return Ok(BucketEmitResult {
            tag_slices,
            skewed: true,
        });
    }
    emit_inline_slot_refs(ctx, &btable)?;
    Ok(BucketEmitResult {
        tag_slices,
        skewed: false,
    })
}

#[cfg(test)]
#[path = "dict_bucket_tests.rs"]
mod tests;
