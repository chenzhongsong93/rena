//! Issue `#195`（`RENA-STORE-I195-03`）`NodeStore` 批量偏移排序延迟解码。
//!
//! 流程：`0/内联/decode_memo` 过滤 -> 去重并按 `ordinal` 升序页合并读取 `nodes.dat`
//! （同步检查 `dirty_slots` / `dirty_cold_runs` 与 `dirty_cold_epoch` 屏障）->
//! 对 `v8` `RST8` 字符串偏移按 `str_off` 升序做 `<= 64 KiB` 窗口合并读取（跨窗/超长/未刷
//! 尾帧回退单条解析）-> 严格校验 ADR-A3 标量禁入典规则与损坏传播后写回 `decode_memo` 并散射。

use super::slot_codec::{self, MIN_VALID_STR_OFF_V8};
use super::str_prefix::{
    decode_verified_v8_frame, parse_v8_frame_header, PrefixTable, V8HeaderParse,
};
use super::{hash_shard, ordinal_shard, read, NodeStore, FLAG_TOMBSTONE};
use crate::error::StorageError;
use crate::page::PAGE_HEADER_SIZE;
use rena_rdf::dict::{is_dict_term_id, is_inline_term_id, term_id_ordinal, TermId};
use rena_rdf::encoded::{
    EncodedTerm, TenantSalt, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_TRIPLE_TERM,
};
use rena_rdf::inline_term::{decode_inline_term_id, is_canonical_inline_scalar};
use rena_rdf::term::Term;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::Ordering;
use std::sync::Arc;

const SINGLETON_READ_CAP: usize = 256;
const COALESCE_WINDOW_MAX: usize = 64 * 1024;
const COALESCE_MAX_GAP: u64 = 8 * 1024;
const COALESCE_TAIL_MARGIN: u64 = 256;

#[derive(Default)]
struct FastU64Hasher(u64);

impl Hasher for FastU64Hasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = self.0.rotate_left(5) ^ u64::from(b);
            self.0 = self.0.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        let mut z = i.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        self.0 = z ^ (z >> 31);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
}

type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<FastU64Hasher>>;

struct SlotLookupMiss {
    uniq_idx: usize,
    ordinal: u32,
    id: TermId,
}

struct ColdV8StrReq {
    uniq_idx: usize,
    id: TermId,
    enc: EncodedTerm,
    hash: u128,
    str_off: u64,
}

struct FallbackDecodeReq {
    uniq_idx: usize,
    id: TermId,
    enc: EncodedTerm,
    str_off: u64,
}

fn fill_strings_cache_best_effort(node: &NodeStore, hash: u128, s: &Arc<str>) {
    let sc = &node.strings_cache[hash_shard(hash)].0;
    if let Ok(mut guard) = sc.try_write() {
        guard.insert(hash, Arc::clone(s));
    }
}

fn lookup_hot_string(node: &NodeStore, hash: u128) -> Result<Option<Arc<str>>, StorageError> {
    if let Some(hit) = read(&node.strings_cache[hash_shard(hash)].0)?.get(&hash) {
        return Ok(Some(hit));
    }
    if let Some(ref overlay) = node.readonly_wal_strings {
        if let Some(s) = read(overlay)?.get(&hash) {
            return Ok(Some(Arc::clone(s)));
        }
    }
    Ok(None)
}

fn materialize_with_resolved_text(
    node: &NodeStore,
    id: TermId,
    enc: &EncodedTerm,
    expected_hash: u128,
    text: &Arc<str>,
) -> Result<Term, StorageError> {
    let mut storage_err: Option<StorageError> = None;
    let res = enc.try_to_term_for_format(node.inline_scalars, |h| {
        if h == expected_hash {
            return Ok(Some(text.to_string()));
        }
        match node.resolve_string(h) {
            Ok(opt) => Ok(opt.map(|s| s.to_string())),
            Err(e) => {
                storage_err = Some(e);
                Err("storage error")
            }
        }
    });
    if let Some(e) = storage_err {
        return Err(e);
    }
    let term = res.map_err(|e| match e {
        rena_rdf::RdfError::DictMiss(h) => StorageError::DictMiss(format!("hash {h:#x} 无原文")),
        rena_rdf::RdfError::Decode(msg) | rena_rdf::RdfError::Encode(msg) => {
            StorageError::Corruption(msg)
        }
        other => StorageError::Rdf(other),
    })?;
    if node.inline_scalars && enc.tag() == TAG_LITERAL_HASH && is_canonical_inline_scalar(&term) {
        return Err(StorageError::Corruption(
            "v7 词典槽位包含禁止入典的可内联规范标量".into(),
        ));
    }
    node.memoize_id(id, &term);
    Ok(term)
}

impl NodeStore {
    fn read_dirty_slot_only(
        &self,
        ordinal: u32,
    ) -> Result<Option<(TermId, u64, EncodedTerm, u64)>, StorageError> {
        if self.dirty_count.load(Ordering::Acquire) != 0 {
            let dirty = read(&self.dirty_slots[ordinal_shard(ordinal)].0)?;
            if let Some(&(stored_id, flags, ref stored_enc, _seq, _hseq, str_off)) =
                dirty.get(&ordinal)
            {
                return Ok(Some((stored_id, flags, stored_enc.clone(), str_off)));
            }
        }
        if self.dirty_cold_count.load(Ordering::Acquire) != 0 {
            let dirty_epoch0 = self.dirty_cold_epoch.load(Ordering::SeqCst);
            let runs = Arc::clone(&*read(&self.dirty_cold_runs)?);
            for run in runs.iter().rev() {
                if let Some((id, flags, str_off, enc)) = run.lookup(ordinal)? {
                    return Ok(Some((id, flags, enc, str_off)));
                }
            }
            if self.dirty_cold_epoch.load(Ordering::SeqCst) != dirty_epoch0
                && self.dirty_count.load(Ordering::Acquire) != 0
            {
                let dirty = read(&self.dirty_slots[ordinal_shard(ordinal)].0)?;
                if let Some(&(stored_id, flags, ref stored_enc, _seq, _hseq, str_off)) =
                    dirty.get(&ordinal)
                {
                    return Ok(Some((stored_id, flags, stored_enc.clone(), str_off)));
                }
            }
        }
        Ok(None)
    }

    /// 批量延迟解码 `TermId` 切片：支持 `0` / 内联标量 / `decode_memo` / 热脏槽 /
    /// `nodes.dat` 页合并与 `v8` `RST8` 偏移排序窗口合并读盘，并确保输出与 `decode_to_term` 严格等价。
    pub fn decode_term_ids_batch(
        &self,
        ids: &[TermId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        if ids.len() != out.len() {
            return Err(StorageError::Corruption(format!(
                "decode_term_ids_batch 输入输出长度失配：ids={}, out={}",
                ids.len(),
                out.len()
            )));
        }
        if ids.is_empty() {
            out.fill(None);
            return Ok(());
        }
        if ids.len() == 1 {
            out[0] = self.decode_to_term(ids[0])?;
            return Ok(());
        }
        out.fill(None);

        // Step 0: 内联标量、非法/零 ID 与 decode_memo 快速命中；按首次出现顺序收集唯一冷查 ID 与引用次数
        let cap_hint = ids.len().min(64);
        let mut uniq_results: Vec<Option<Term>> = Vec::with_capacity(cap_hint);
        let mut uniq_uses: Vec<u32> = Vec::with_capacity(cap_hint);
        let mut uniq_map: FastU64Map<usize> =
            FastU64Map::with_capacity_and_hasher(cap_hint, Default::default());
        let mut scatter: Vec<Option<usize>> = Vec::with_capacity(ids.len());
        let mut slot_misses: Vec<SlotLookupMiss> = Vec::with_capacity(cap_hint);

        for (out_idx, &id) in ids.iter().enumerate() {
            if is_inline_term_id(id) {
                if self.inline_scalars {
                    let t = decode_inline_term_id(id).map_err(|e| {
                        StorageError::Corruption(format!("非法内联 TermId {id:#018x}：{e}"))
                    })?;
                    out[out_idx] = Some(t);
                }
                scatter.push(None);
                continue;
            }
            let ordinal = term_id_ordinal(id);
            if ordinal == 0 || !is_dict_term_id(id) {
                scatter.push(None);
                continue;
            }
            if let Some(&u_idx) = uniq_map.get(&id) {
                uniq_uses[u_idx] += 1;
                scatter.push(Some(u_idx));
                continue;
            }
            {
                let memo = read(self.decode_memo.shard_for_id(id))?;
                if let Some(hit) = memo.get_id(id) {
                    let u_idx = uniq_results.len();
                    uniq_results.push(Some((**hit).clone()));
                    uniq_uses.push(1);
                    uniq_map.insert(id, u_idx);
                    scatter.push(Some(u_idx));
                    continue;
                }
            }
            let u_idx = uniq_results.len();
            uniq_results.push(None);
            uniq_uses.push(1);
            uniq_map.insert(id, u_idx);
            scatter.push(Some(u_idx));
            slot_misses.push(SlotLookupMiss {
                uniq_idx: u_idx,
                ordinal,
                id,
            });
        }

        if slot_misses.is_empty() && uniq_results.is_empty() {
            return Ok(());
        }

        if !slot_misses.is_empty() {
            // Step 1: 按 ordinal 升序合并同一 nodes.dat 页读盘（同时检查 dirty_slots/dirty_cold_runs）
            slot_misses.sort_unstable_by_key(|m| m.ordinal);
            let has_dirty = self.dirty_count.load(Ordering::Acquire) != 0
                || self.dirty_cold_count.load(Ordering::Acquire) != 0;
            let mut page_count = self.pages.page_count()?;
            let mut cached_page: Option<(u64, Arc<[u8; crate::page::PAGE_SIZE]>)> = None;
            let rsz = self.slot_version.record_size();

            let mut cold_v8_reqs: Vec<ColdV8StrReq> = Vec::with_capacity(slot_misses.len());
            let mut fallback_reqs: Vec<FallbackDecodeReq> = Vec::new();

            for miss in slot_misses {
                let slot_rec = if has_dirty {
                    if let Some(rec) = self.read_dirty_slot_only(miss.ordinal)? {
                        Some(rec)
                    } else {
                        self.read_page_slot_coalesced(
                            miss.ordinal,
                            rsz,
                            &mut page_count,
                            &mut cached_page,
                        )?
                    }
                } else {
                    self.read_page_slot_coalesced(
                        miss.ordinal,
                        rsz,
                        &mut page_count,
                        &mut cached_page,
                    )?
                };
                let Some((stored_id, flags, enc, str_off)) = slot_rec else {
                    continue;
                };
                if stored_id != miss.id || (flags & FLAG_TOMBSTONE) != 0 {
                    continue;
                }
                if enc.tag() == TAG_LITERAL_INLINE
                    || (enc.tag() == TAG_TRIPLE_TERM && !self.legacy_v4)
                {
                    if let Some(t) = self.decode_encoded_with_off(&enc, str_off)? {
                        self.memoize_id(miss.id, &t);
                        uniq_results[miss.uniq_idx] = Some(t);
                    }
                    continue;
                }
                if let Some(hash) = enc.str_key() {
                    if let Some(hot_str) = lookup_hot_string(self, hash)? {
                        let t =
                            materialize_with_resolved_text(self, miss.id, &enc, hash, &hot_str)?;
                        uniq_results[miss.uniq_idx] = Some(t);
                        continue;
                    }
                    if self.is_v8_dict && str_off >= MIN_VALID_STR_OFF_V8 {
                        cold_v8_reqs.push(ColdV8StrReq {
                            uniq_idx: miss.uniq_idx,
                            id: miss.id,
                            enc,
                            hash,
                            str_off,
                        });
                        continue;
                    }
                }
                fallback_reqs.push(FallbackDecodeReq {
                    uniq_idx: miss.uniq_idx,
                    id: miss.id,
                    enc,
                    str_off,
                });
            }

            // Step 2: 按 str_off 升序合并 <= 64 KiB 窗口读 RST8 字符串仓（单条离散走 256B 栈读取）
            self.resolve_v8_cold_string_windows(
                cold_v8_reqs,
                &mut fallback_reqs,
                &mut uniq_results,
            )?;

            // Step 3: v7 / str_off == 0 / TT / 跨窗与超长字符串安全回退解码
            for req in fallback_reqs {
                if let Some(t) = self.decode_encoded_with_off(&req.enc, req.str_off)? {
                    self.memoize_id(req.id, &t);
                    uniq_results[req.uniq_idx] = Some(t);
                }
            }
        }

        // Step 4: 按原始位置散射写回输出切片（末次引用直接移交所有权，消除唯一词项多余 clone）
        for (out_idx, u_opt) in scatter.into_iter().enumerate() {
            if let Some(u_idx) = u_opt {
                uniq_uses[u_idx] -= 1;
                out[out_idx] = if uniq_uses[u_idx] == 0 {
                    uniq_results[u_idx].take()
                } else {
                    uniq_results[u_idx].clone()
                };
            }
        }
        Ok(())
    }

    fn read_page_slot_coalesced(
        &self,
        ordinal: u32,
        rsz: usize,
        page_count: &mut u64,
        cached_page: &mut Option<(u64, Arc<[u8; crate::page::PAGE_SIZE]>)>,
    ) -> Result<Option<(TermId, u64, EncodedTerm, u64)>, StorageError> {
        let (pid, slot) = self.slot_version.slot_location(ordinal)?;
        if pid >= *page_count {
            *page_count = self.pages.page_count()?;
            if pid >= *page_count {
                return Ok(None);
            }
        }
        let page = match cached_page {
            Some((cached_pid, arc)) if *cached_pid == pid => Arc::clone(arc),
            _ => {
                let loaded = self.read_page_cached(pid)?;
                self.slot_version.validate_page_trailer(&loaded[..])?;
                *cached_page = Some((pid, Arc::clone(&loaded)));
                loaded
            }
        };
        let off = PAGE_HEADER_SIZE + slot as usize * rsz;
        Ok(
            slot_codec::decode_slot(self.slot_version, ordinal, &page[off..off + rsz])?
                .map(|dec| (dec.id, dec.flags, dec.enc, dec.str_off)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_window_slice(
        &self,
        req: &ColdV8StrReq,
        slice: &[u8],
        prefixes: &PrefixTable,
        salt: &TenantSalt,
        fallback_reqs: &mut Vec<FallbackDecodeReq>,
        uniq_results: &mut [Option<Term>],
    ) -> Result<Option<Arc<str>>, StorageError> {
        let hdr = parse_v8_frame_header(slice)?;
        let total_len = match &hdr {
            V8HeaderParse::Plain { total_len, .. } | V8HeaderParse::Prefixed { total_len, .. } => {
                *total_len
            }
            V8HeaderParse::Incomplete => {
                fallback_reqs.push(FallbackDecodeReq {
                    uniq_idx: req.uniq_idx,
                    id: req.id,
                    enc: req.enc.clone(),
                    str_off: req.str_off,
                });
                return Ok(None);
            }
            V8HeaderParse::PrefixDef { .. } => {
                return Err(StorageError::Corruption(format!(
                    "RST8 词项偏移 {} 意外指向 PREFIX_DEF 帧",
                    req.str_off
                )));
            }
        };
        if total_len > slice.len() {
            fallback_reqs.push(FallbackDecodeReq {
                uniq_idx: req.uniq_idx,
                id: req.id,
                enc: req.enc.clone(),
                str_off: req.str_off,
            });
            return Ok(None);
        }
        let (text, _) = decode_verified_v8_frame(
            &slice[..total_len],
            hdr,
            prefixes,
            salt,
            Some(req.hash),
            req.str_off,
            "str_store v8 batch",
        )?;
        let arc_s: Arc<str> = Arc::<str>::from(text);
        fill_strings_cache_best_effort(self, req.hash, &arc_s);
        uniq_results[req.uniq_idx] = Some(materialize_with_resolved_text(
            self, req.id, &req.enc, req.hash, &arc_s,
        )?);
        Ok(Some(arc_s))
    }

    fn resolve_v8_cold_string_windows(
        &self,
        mut reqs: Vec<ColdV8StrReq>,
        fallback_reqs: &mut Vec<FallbackDecodeReq>,
        uniq_results: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        if reqs.is_empty() {
            return Ok(());
        }
        reqs.sort_unstable_by_key(|r| (r.str_off, r.uniq_idx));
        let Some(prefixes) = self.str_reader.prefixes() else {
            for r in reqs {
                fallback_reqs.push(FallbackDecodeReq {
                    uniq_idx: r.uniq_idx,
                    id: r.id,
                    enc: r.enc,
                    str_off: r.str_off,
                });
            }
            return Ok(());
        };
        let salt = self.str_reader.salt();
        // 若最高偏移超出当前 readable_len 且非只读，先行 flush BufWriter 一次让整批直接命中 OS 窗口读
        if !self.readonly {
            let readable = self.str_reader.readable_len();
            if reqs.last().is_some_and(|r| r.str_off >= readable) {
                self.flush_str_store_buf()?;
            }
        }

        let mut window_buf = Vec::new();
        let mut stack_buf = [0u8; SINGLETON_READ_CAP];
        let mut i = 0usize;
        while i < reqs.len() {
            let win_start = reqs[i].str_off;
            let mut j = i + 1;
            while j < reqs.len() {
                let prev_off = reqs[j - 1].str_off;
                let next_off = reqs[j].str_off;
                let gap = next_off.saturating_sub(prev_off);
                let span = next_off.saturating_sub(win_start);
                if gap > COALESCE_MAX_GAP
                    || span.saturating_add(COALESCE_TAIL_MARGIN) > COALESCE_WINDOW_MAX as u64
                {
                    break;
                }
                j += 1;
            }

            if j == i + 1 {
                // 单条离散读取：复用 256B 栈窗口（与 V8_READ_STACK_CAP 对齐，免 4 KiB 读放大与堆分配）
                let req = &reqs[i];
                let avail = self
                    .str_reader
                    .read_v8_window(win_start, &mut stack_buf, req.hash)?;
                if avail > 0 {
                    self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
                }
                if avail == 0 {
                    fallback_reqs.push(FallbackDecodeReq {
                        uniq_idx: req.uniq_idx,
                        id: req.id,
                        enc: req.enc.clone(),
                        str_off: req.str_off,
                    });
                } else {
                    let _ = self.decode_window_slice(
                        req,
                        &stack_buf[..avail],
                        prefixes,
                        salt,
                        fallback_reqs,
                        uniq_results,
                    )?;
                }
                i = j;
                continue;
            }

            let last_rel = (reqs[j - 1].str_off - win_start) as usize;
            let target_len = last_rel
                .saturating_add(COALESCE_TAIL_MARGIN as usize)
                .clamp(SINGLETON_READ_CAP, COALESCE_WINDOW_MAX);
            if window_buf.len() < target_len {
                window_buf.resize(target_len, 0u8);
            }
            let avail = self.str_reader.read_v8_window(
                win_start,
                &mut window_buf[..target_len],
                reqs[i].hash,
            )?;
            if avail > 0 {
                self.str_cold_reads.fetch_add(1, Ordering::Relaxed);
            }

            let mut last_resolved: Option<(u64, u128, Arc<str>)> = None;
            for req in &reqs[i..j] {
                if let Some((prev_off, prev_hash, ref prev_arc)) = last_resolved {
                    if prev_off == req.str_off && prev_hash == req.hash {
                        uniq_results[req.uniq_idx] = Some(materialize_with_resolved_text(
                            self, req.id, &req.enc, req.hash, prev_arc,
                        )?);
                        continue;
                    }
                }
                let rel = (req.str_off - win_start) as usize;
                if rel >= avail {
                    fallback_reqs.push(FallbackDecodeReq {
                        uniq_idx: req.uniq_idx,
                        id: req.id,
                        enc: req.enc.clone(),
                        str_off: req.str_off,
                    });
                    continue;
                }
                if let Some(arc_s) = self.decode_window_slice(
                    req,
                    &window_buf[rel..avail],
                    prefixes,
                    salt,
                    fallback_reqs,
                    uniq_results,
                )? {
                    last_resolved = Some((req.str_off, req.hash, arc_s));
                }
            }
            i = j;
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "batch_decode_tests.rs"]
mod tests;
