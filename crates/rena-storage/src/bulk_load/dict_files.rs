//! Stage 2 词典盘文件辅助：`TagRangeFwdIter`、边界页归并写回、TT 叶子显式偏移写、`.rtt` 与倾斜桶只读查表。

use super::dict_bucket::{
    h2_tag, hash_k23_intra_bucket, k23_to_eb, pwrite_all, BoundarySlot, B_FWD_REC_SIZE, MAX_U48,
};
use super::prefix_sketch::FastPrefixMap;
use super::{open_buf_reader, open_buf_writer, read_exact_or_eof, read_u32_le};
use crate::error::StorageError;
use crate::node::rdf12_cold::builder::{build_rtt_file, RttMergeInput};
use crate::node::rdf12_cold::format::compute_head_tail_64k_digests;
use crate::node::slot_codec::{
    encode_slot, NodeSlotVersion, NODE_MAGIC, NODE_RECORD_SIZE_V2, NODE_VERSION_V2,
    SLOTS_PER_PAGE_V2, V2_PAGE_TRAILER_OFFSET,
};
use crate::node::str_prefix::{
    encode_v8_string_frame_into, extract_candidate_prefix, MAX_STR_RECORD_BYTES,
};
use crate::node::str_store::StrLoc;
use crate::node::tt_store::TtRecord;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};
use crate::v8::manifest::{ManifestEntry, SegmentKind};
use crate::v8::{compute_head_tail_64k_crc32, compute_segment_hdr_ftr_crc32};
use rena_rdf::dict::TermId;
use rena_rdf::encoded::{EncodedTerm, TAG_LITERAL_INLINE};
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Stage 2a 完成后串行追加 `TripleTerm` 叶子至 `str_store.dat`（经 `pwrite_all`，严守 `MAX_U48`）。
pub(crate) fn emit_tt_pinned_leaves_at(
    path: &Path,
    pfx_map: &FastPrefixMap,
    str_file: &File,
    str_cursor: &mut u64,
) -> Result<Vec<(u128, StrLoc)>, StorageError> {
    let leaf_len = std::fs::metadata(path)?.len();
    if leaf_len == 0 {
        return Ok(Vec::new());
    }
    let mut leaves: Vec<(u128, String)> = Vec::new();
    let mut lr = open_buf_reader(path, 64 * 1024)?;
    loop {
        let mut hb = [0u8; 16];
        if !read_exact_or_eof(&mut lr, &mut hb)? {
            break;
        }
        let h = u128::from_le_bytes(hb);
        let slen = read_u32_le(&mut lr)?
            .ok_or_else(|| StorageError::Corruption("truncated tt leaf".into()))?
            as usize;
        if slen > MAX_STR_RECORD_BYTES {
            return Err(StorageError::Corruption(
                "tt leaf payload exceeds 64 MiB".into(),
            ));
        }
        let mut sb = vec![0u8; slen];
        if slen > 0 {
            lr.read_exact(&mut sb)?;
        }
        let s = String::from_utf8(sb)
            .map_err(|_| StorageError::Corruption("invalid utf-8 in tt leaf".into()))?;
        leaves.push((h, s));
    }
    leaves.sort_unstable_by_key(|a| a.0);

    let mut tt_pinned_locs = Vec::with_capacity(leaves.len());
    let mut frame = Vec::with_capacity(256);
    let mut out_buf = Vec::with_capacity(leaf_len.min(1024 * 1024) as usize);
    let base_off = *str_cursor;
    let mut i = 0usize;
    while i < leaves.len() {
        let h = leaves[i].0;
        let txt = &leaves[i].1;
        let mut j = i + 1;
        while j < leaves.len() && leaves[j].0 == h {
            if leaves[j].1 != *txt {
                return Err(StorageError::HashCollision);
            }
            j += 1;
        }
        let pfx_match =
            extract_candidate_prefix(txt).and_then(|c| pfx_map.get(c).map(|pid| (pid, c.len())));
        frame.clear();
        encode_v8_string_frame_into(&mut frame, pfx_match, txt)?;
        let flen = u32::try_from(frame.len())
            .map_err(|_| StorageError::Corruption("tt leaf frame > u32".into()))?;
        let next_cursor = str_cursor
            .checked_add(u64::from(flen))
            .ok_or_else(|| StorageError::Corruption("tt leaf str_store offset overflow".into()))?;
        if next_cursor > MAX_U48 {
            return Err(StorageError::Corruption(
                "tt leaf str_store offset exceeds u48".into(),
            ));
        }
        out_buf.extend_from_slice(&frame);
        tt_pinned_locs.push((
            h,
            StrLoc {
                offset: *str_cursor,
                len: flen,
            },
        ));
        *str_cursor = next_cursor;
        i = j;
    }
    if !out_buf.is_empty() {
        pwrite_all(str_file, base_off, &out_buf)?;
    }
    tt_pinned_locs.sort_unstable_by_key(|a| a.0.to_be_bytes());
    Ok(tt_pinned_locs)
}

#[inline]
fn encode_page_v2_raw(page_id: u64, body: &[u8; PAGE_SIZE - PAGE_HEADER_SIZE]) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    buf[0..8].copy_from_slice(&page_id.to_le_bytes());
    buf[PAGE_HEADER_SIZE..].copy_from_slice(body);
    let crc = crc32fast::hash(&buf[PAGE_HEADER_SIZE..]);
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    buf
}

/// 归并写回 `nodes.dat` 跨桶边界页与 Page 0 头，严格校验无重叠/无缺口及终态字节长度。
pub(crate) fn write_nodes_boundary_pages_and_hdr(
    nodes_file: &File,
    mut boundary_slots: Vec<BoundarySlot>,
    unique_dict_terms: u64,
    next_ord: u32,
) -> Result<u32, StorageError> {
    let data_pages = if unique_dict_terms == 0 {
        0u32
    } else {
        u32::try_from(unique_dict_terms.div_ceil(SLOTS_PER_PAGE_V2))
            .map_err(|_| StorageError::Corruption("nodes pages overflow u32".into()))?
    };
    let spp = SLOTS_PER_PAGE_V2;
    let trailer_rel = V2_PAGE_TRAILER_OFFSET - PAGE_HEADER_SIZE;
    let expected_last_slots = if unique_dict_terms == 0 {
        0usize
    } else {
        (((unique_dict_terms - 1) % spp) + 1) as usize
    };

    if !boundary_slots.is_empty() {
        boundary_slots.sort_unstable_by_key(|s| s.0);
        let mut i = 0usize;
        let mut body = [0u8; PAGE_SIZE - PAGE_HEADER_SIZE];
        while i < boundary_slots.len() {
            let first_ord = u64::from(boundary_slots[i].0);
            if first_ord == 0 || first_ord > unique_dict_terms {
                return Err(StorageError::Corruption(
                    "bulk-load boundary slot ordinal out of range".into(),
                ));
            }
            let pid = 1 + (first_ord - 1) / spp;
            let page_start_ord = (pid - 1) * spp + 1;
            let exp_cnt = if pid == u64::from(data_pages) {
                expected_last_slots
            } else {
                spp as usize
            };
            body.fill(0);
            let mut j = i;
            let mut prev_ord = 0u64;
            while j < boundary_slots.len() {
                let (ord, id, eb, abs_str_off) = boundary_slots[j];
                let ord_u = u64::from(ord);
                if 1 + (ord_u - 1) / spp != pid {
                    break;
                }
                if ord_u == prev_ord || ord_u != page_start_ord + (j - i) as u64 {
                    return Err(StorageError::Corruption(format!(
                        "bulk-load boundary page {pid} slot gap or duplicate at ord={ord}"
                    )));
                }
                prev_ord = ord_u;
                let slot_in_page = ((ord_u - 1) % spp) as usize;
                let off_in_body = slot_in_page * NODE_RECORD_SIZE_V2;
                let enc = EncodedTerm::from_bytes(&eb);
                encode_slot(
                    NodeSlotVersion::V2,
                    ord,
                    id,
                    0,
                    &enc,
                    abs_str_off,
                    &mut body[off_in_body..off_in_body + NODE_RECORD_SIZE_V2],
                )?;
                j += 1;
            }
            if j - i != exp_cnt {
                return Err(StorageError::Corruption(format!(
                    "bulk-load boundary page {pid} expected {exp_cnt} slots, got {}",
                    j - i
                )));
            }
            body[trailer_rel..].fill(0);
            let page_bytes = encode_page_v2_raw(pid, &body);
            pwrite_all(nodes_file, pid * (PAGE_SIZE as u64), &page_bytes)?;
            i = j;
        }
    }

    let expected_bytes = (1u64 + u64::from(data_pages)) * (PAGE_SIZE as u64);
    let mut hdr_body = [0u8; PAGE_SIZE - PAGE_HEADER_SIZE];
    hdr_body[0..4].copy_from_slice(NODE_MAGIC);
    hdr_body[4..6].copy_from_slice(&NODE_VERSION_V2.to_le_bytes());
    hdr_body[8..12].copy_from_slice(&next_ord.to_le_bytes());
    let hdr_page = encode_page_v2_raw(0, &hdr_body);
    pwrite_all(nodes_file, 0, &hdr_page)?;
    let actual_bytes = nodes_file.metadata()?.len();
    if actual_bytes != expected_bytes {
        return Err(StorageError::Corruption(format!(
            "bulk-load nodes.dat size mismatch: actual={actual_bytes} expected={expected_bytes}"
        )));
    }
    nodes_file.sync_all()?;
    Ok(1 + data_pages)
}

pub(crate) fn process_tt_defs_and_rtt(
    dir: &Path,
    tt_defs_path: &Path,
    salt_fp: [u8; 16],
) -> Result<(u64, u64, u32, u32, Option<ManifestEntry>), StorageError> {
    let fsize = std::fs::metadata(tt_defs_path)?.len();
    if fsize == 0 {
        return Ok((0, 0, 0, 0, None));
    }
    let rec_sz = 16usize + 56;
    let mut items: Vec<(u128, TtRecord)> = Vec::with_capacity((fsize as usize) / rec_sz);
    let mut rdr = open_buf_reader(tt_defs_path, 64 * 1024)?;
    let mut buf = [0u8; 72];
    while read_exact_or_eof(&mut rdr, &mut buf)? {
        let th = u128::from_le_bytes(buf[..16].try_into().unwrap());
        let rec = TtRecord::from_bytes(buf[16..72].try_into().unwrap());
        items.push((th, rec));
    }
    items.sort_unstable_by_key(|a| a.0);

    let tt_path = dir.join("tt.dat");
    let mut tw = open_buf_writer(&tt_path, 256 * 1024)?;
    let mut dedup: Vec<(u128, TtRecord)> = Vec::with_capacity(items.len());
    let mut frame = [0u8; 76];
    let mut i = 0usize;
    while i < items.len() {
        let (th, rec) = items[i];
        let mut j = i + 1;
        while j < items.len() && items[j].0 == th {
            if items[j].1 != rec {
                return Err(StorageError::HashCollision);
            }
            j += 1;
        }
        frame[4..20].copy_from_slice(&th.to_le_bytes());
        frame[20..76].copy_from_slice(&rec.to_bytes());
        let crc = crc32fast::hash(&frame[4..76]);
        frame[0..4].copy_from_slice(&crc.to_le_bytes());
        tw.write_all(&frame)?;
        dedup.push((th, rec));
        i = j;
    }
    tw.flush()?;
    tw.get_ref().sync_all()?;
    let covered_tt_len = (dedup.len() as u64) * 76;
    let (tt_head_crc32, tt_tail_crc32) = compute_head_tail_64k_crc32(&tt_path, covered_tt_len)?;
    let (hc, tc) = compute_head_tail_64k_digests(&tt_path, covered_tt_len)?;

    let rtt_name = "cold_tt_c1_1.rtt".to_string();
    let rtt_tmp = dir.join("cold_tt_c1_1.rtt.tmp");
    let rtt_fin = dir.join(&rtt_name);
    let mut it = dedup.iter().copied().map(Ok);
    let _ = build_rtt_file(
        &rtt_tmp,
        Some(&rtt_fin),
        true,
        true,
        1,
        salt_fp,
        covered_tt_len,
        hc,
        tc,
        vec![RttMergeInput::Iter(&mut it)],
    )?;
    let (file_bytes, hdr_crc32, ftr_crc32) =
        compute_segment_hdr_ftr_crc32(&rtt_fin, SegmentKind::ColdTt.hdr_crc_len())?;
    Ok((
        dedup.len() as u64,
        covered_tt_len,
        tt_head_crc32,
        tt_tail_crc32,
        Some(ManifestEntry {
            kind: SegmentKind::ColdTt,
            flags: 0,
            seq: 1,
            file_bytes,
            hdr_crc32,
            ftr_crc32,
            file_name: rtt_name,
        }),
    ))
}

struct SliceReader {
    rdr: BufReader<File>,
    rem: u64,
}

impl SliceReader {
    fn open(path: &Path, byte_off: u64, count: u64, buf_cap: usize) -> Result<Self, StorageError> {
        let len = std::fs::metadata(path)?.len();
        let need = count
            .checked_mul(B_FWD_REC_SIZE as u64)
            .and_then(|n| byte_off.checked_add(n))
            .ok_or_else(|| StorageError::Corruption("b_fwd slice offset overflow".into()))?;
        if need > len {
            return Err(StorageError::Corruption(format!(
                "b_fwd slice out of bounds: need={need} len={len}"
            )));
        }
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(byte_off))?;
        Ok(Self {
            rdr: BufReader::with_capacity(buf_cap.max(4096), f),
            rem: count,
        })
    }

    fn next_entry(&mut self) -> Result<Option<([u8; 40], TermId)>, StorageError> {
        if self.rem == 0 {
            return Ok(None);
        }
        let mut buf = [0u8; B_FWD_REC_SIZE];
        if !read_exact_or_eof(&mut self.rdr, &mut buf)? {
            return Err(StorageError::Corruption(
                "b_fwd slice hit unexpected EOF".into(),
            ));
        }
        self.rem -= 1;
        let k23: [u8; 23] = buf[..23].try_into().unwrap();
        let id = u64::from_le_bytes(buf[23..31].try_into().unwrap());
        Ok(Some((k23_to_eb(&k23), id)))
    }
}

struct InlineHeapItem {
    key: [u8; 40],
    id: TermId,
    src_idx: usize,
}
impl PartialEq for InlineHeapItem {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}
impl Eq for InlineHeapItem {}
impl PartialOrd for InlineHeapItem {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for InlineHeapItem {
    fn cmp(&self, o: &Self) -> Ordering {
        o.key.cmp(&self.key)
    }
}

/// 按 `tag = 0, 1, 2, 3, 4` 严格升序输出全部 `b_fwd` 条目（哈希标签单 FD 直拼；`tag == 2` 有界归并）。
pub(crate) struct TagRangeFwdIter {
    b_fwd_paths: Vec<PathBuf>,
    tag_slices: Vec<[(u64, u64); 5]>,
    fwd_rdr_cap: usize,
    cur_tag: usize,
    cur_bucket: usize,
    single_rdr: Option<SliceReader>,
    inline_rdrs: Vec<SliceReader>,
    inline_heap: BinaryHeap<InlineHeapItem>,
}

impl TagRangeFwdIter {
    pub(crate) fn new(
        b_fwd_paths: Vec<PathBuf>,
        tag_slices: Vec<[(u64, u64); 5]>,
        fwd_rdr_cap: usize,
    ) -> Self {
        Self {
            b_fwd_paths,
            tag_slices,
            fwd_rdr_cap,
            cur_tag: 0,
            cur_bucket: 0,
            single_rdr: None,
            inline_rdrs: Vec::new(),
            inline_heap: BinaryHeap::new(),
        }
    }

    fn init_inline_merge(&mut self) -> Result<(), StorageError> {
        let mut rdrs = Vec::new();
        let mut heap = BinaryHeap::new();
        for b in 0..self.b_fwd_paths.len() {
            let (off, cnt) = self.tag_slices[b][usize::from(TAG_LITERAL_INLINE)];
            if cnt == 0 {
                continue;
            }
            let mut r = SliceReader::open(&self.b_fwd_paths[b], off, cnt, self.fwd_rdr_cap)?;
            if let Some((key, id)) = r.next_entry()? {
                let idx = rdrs.len();
                rdrs.push(r);
                heap.push(InlineHeapItem {
                    key,
                    id,
                    src_idx: idx,
                });
            }
        }
        self.inline_rdrs = rdrs;
        self.inline_heap = heap;
        Ok(())
    }
}

impl Iterator for TagRangeFwdIter {
    type Item = Result<([u8; 40], TermId), StorageError>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.cur_tag >= 5 {
                return None;
            }
            if self.cur_tag == usize::from(TAG_LITERAL_INLINE) {
                if self.inline_rdrs.is_empty() && self.cur_bucket == 0 {
                    self.cur_bucket = 1;
                    if let Err(e) = self.init_inline_merge() {
                        return Some(Err(e));
                    }
                }
                if let Some(top) = self.inline_heap.pop() {
                    match self.inline_rdrs[top.src_idx].next_entry() {
                        Ok(Some((key, id))) => self.inline_heap.push(InlineHeapItem {
                            key,
                            id,
                            src_idx: top.src_idx,
                        }),
                        Ok(None) => {}
                        Err(e) => return Some(Err(e)),
                    }
                    return Some(Ok((top.key, top.id)));
                }
                self.inline_rdrs.clear();
                self.inline_heap.clear();
                self.cur_tag += 1;
                self.cur_bucket = 0;
                continue;
            }
            if let Some(r) = self.single_rdr.as_mut() {
                match r.next_entry() {
                    Ok(Some(item)) => return Some(Ok(item)),
                    Ok(None) => self.single_rdr = None,
                    Err(e) => return Some(Err(e)),
                }
            }
            if self.cur_bucket >= self.b_fwd_paths.len() {
                self.cur_tag += 1;
                self.cur_bucket = 0;
                continue;
            }
            let b = self.cur_bucket;
            self.cur_bucket += 1;
            let (off, cnt) = self.tag_slices[b][self.cur_tag];
            if cnt == 0 {
                continue;
            }
            match SliceReader::open(&self.b_fwd_paths[b], off, cnt, self.fwd_rdr_cap) {
                Ok(r) => self.single_rdr = Some(r),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

/// 只读载入紧凑 `31 B` `b_fwd_{b}.bin` 构建 H2 指纹开放寻址桶查表结构（供倾斜桶并发切片共享）。
pub(crate) struct BucketLookupTable {
    table: Vec<([u8; 23], u64)>,
    ctrl: Vec<u8>,
    slots: Vec<u32>,
}

impl BucketLookupTable {
    pub(crate) fn load_readonly(path: &Path, buf_cap: usize) -> Result<Self, StorageError> {
        let fbytes = std::fs::metadata(path)?.len() as usize;
        if !fbytes.is_multiple_of(B_FWD_REC_SIZE) {
            return Err(StorageError::Corruption(format!(
                "bulk-load b_fwd 字节长 {fbytes} 非 {B_FWD_REC_SIZE} 整数倍"
            )));
        }
        let mut table: Vec<([u8; 23], u64)> = Vec::with_capacity(fbytes / B_FWD_REC_SIZE);
        if fbytes > 0 {
            let mut fr = open_buf_reader(path, buf_cap)?;
            let mut rec = [0u8; B_FWD_REC_SIZE];
            while read_exact_or_eof(&mut fr, &mut rec)? {
                let k23: [u8; 23] = rec[..23].try_into().unwrap();
                table.push((k23, u64::from_le_bytes(rec[23..31].try_into().unwrap())));
            }
        }
        if table.len() >= u32::MAX as usize {
            return Err(StorageError::Corruption(
                "bulk-load bucket map exceeds u32 index capacity".into(),
            ));
        }
        let (ctrl, slots) = if table.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let cap = (table.len().saturating_mul(2)).next_power_of_two().max(16);
            let mask = cap - 1;
            let mut c = vec![0u8; cap];
            let mut s = vec![u32::MAX; cap];
            for (idx, (k23, _)) in table.iter().enumerate() {
                let h = hash_k23_intra_bucket(k23);
                let mut pos = h & mask;
                while c[pos] != 0 {
                    pos = (pos + 1) & mask;
                }
                c[pos] = h2_tag(h);
                s[pos] = idx as u32;
            }
            (c, s)
        };
        Ok(Self { table, ctrl, slots })
    }

    #[inline]
    pub(crate) fn get_with_hash(&self, key: &[u8; 23], hash: usize) -> Option<u64> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let tag = h2_tag(hash);
        let mut pos = hash & mask;
        loop {
            let c = self.ctrl[pos];
            if c == 0 {
                return None;
            }
            if c == tag {
                let idx = self.slots[pos] as usize;
                let entry = &self.table[idx];
                if &entry.0 == key {
                    return Some(entry.1);
                }
            }
            pos = (pos + 1) & mask;
        }
    }
}
