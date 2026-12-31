//! `#155` 防移动 ABA `Rec24`/`Rec32` 分型冷块缓存与原生批量探针 `DiskReadHandle`

use crate::cold::morsel_split::{
    open_default_morsel_cursor, open_named_morsel_cursor, split_default_morsels,
    split_named_morsels,
};
use crate::cold::region::ColdSegmentHandle;
use crate::cold::view::{ColdRecordKey, ColdSection};
use crate::dataset::{IdScanMorsel, MorselCursor, NativeReadHandle, NodeId, MORSEL_BATCH_CAP};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, RecSet, DEFAULT_GRAPH};
use crate::node::NodeStore;
use crate::tx::mvcc::Snapshot;
use rena_rdf::dict::term_id_type;
use rena_rdf::encoded::TAG_NAMED_NODE;
use rena_rdf::term::Term;
use std::sync::Arc;

const CACHE_SLOTS: usize = 16;
const SORT_KEYS_THRESHOLD: usize = 64;

struct CacheSlot<K: ColdRecordKey> {
    handle_ptr: usize,
    kind: u8,
    blk_idx: u64,
    valid: bool,
    _pin: Option<Arc<ColdSegmentHandle>>,
    data: Option<Arc<[K]>>,
}

impl<K: ColdRecordKey> CacheSlot<K> {
    fn empty() -> Self {
        Self {
            handle_ptr: 0,
            kind: 0,
            blk_idx: 0,
            valid: false,
            _pin: None,
            data: None,
        }
    }
}

/// 分型直接映射 L1 冷块缓存：
/// - 缓存键为 `(Arc::as_ptr(&section.handle) as usize, section.desc.kind as u8, blk_idx)`；
/// - 未命中时持有 `_pin: Some(Arc::clone(&section.handle))` 防止旧句柄内存地址被分配器复用产生 ABA；
/// - 不依赖栈/堆移动结构体 `&ColdSection` 地址。
pub struct ColdProbeCache<K: ColdRecordKey> {
    slots: Box<[CacheSlot<K>; CACHE_SLOTS]>,
    scratch: Vec<u8>,
}

pub type ColdProbeCache24 = ColdProbeCache<Rec24>;
pub type ColdProbeCache32 = ColdProbeCache<Rec32>;

impl<K: ColdRecordKey> Default for ColdProbeCache<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K: ColdRecordKey> ColdProbeCache<K> {
    pub fn new() -> Self {
        let vec: Vec<CacheSlot<K>> = (0..CACHE_SLOTS).map(|_| CacheSlot::empty()).collect();
        let boxed_slice = vec.into_boxed_slice();
        // SAFETY: vec length is strictly CACHE_SLOTS == 16.
        let slots: Box<[CacheSlot<K>; CACHE_SLOTS]> = boxed_slice
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact slot count"));
        Self {
            slots,
            scratch: Vec::new(),
        }
    }

    fn get_or_decode(&mut self, sec: &ColdSection<K>, blk_idx: u64) -> Result<&[K], StorageError> {
        let handle_ptr = Arc::as_ptr(&sec.handle) as usize;
        let kind = sec.desc.kind as u8;
        let slot_idx =
            ((blk_idx as usize).wrapping_mul(0x9e37_79b9) ^ (handle_ptr >> 6)) & (CACHE_SLOTS - 1);
        let hit = {
            let slot = &self.slots[slot_idx];
            slot.valid
                && slot.handle_ptr == handle_ptr
                && slot.kind == kind
                && slot.blk_idx == blk_idx
                && slot.data.is_some()
        };
        if !hit {
            let slot = &mut self.slots[slot_idx];
            slot.valid = false;
            slot.data = None;
            let arc = sec.load_block(blk_idx, &mut self.scratch)?;
            slot.handle_ptr = handle_ptr;
            slot.kind = kind;
            slot.blk_idx = blk_idx;
            slot.data = Some(arc);
            slot.valid = true;
            slot._pin = Some(Arc::clone(&sec.handle));
        }
        let slot = &self.slots[slot_idx];
        Ok(slot.data.as_deref().unwrap_or(&[]))
    }
}

trait BlockLookup<K: ColdRecordKey> {
    fn get_or_decode(&mut self, sec: &ColdSection<K>, blk_idx: u64) -> Result<&[K], StorageError>;
}

impl<K: ColdRecordKey> BlockLookup<K> for ColdProbeCache<K> {
    #[inline]
    fn get_or_decode(&mut self, sec: &ColdSection<K>, blk_idx: u64) -> Result<&[K], StorageError> {
        ColdProbeCache::get_or_decode(self, sec, blk_idx)
    }
}

type L0Slot<K> = Option<(u64, u8, u64, Arc<[K]>)>;

/// 批量探查栈上 4 槽 L0 缓存（零堆分配，按单调 `segment_uid` 防 ABA，未命中回查共享 `ColdBlockCache`）。
struct SmallBlockL0<K: ColdRecordKey> {
    slots: [L0Slot<K>; 4],
    scratch: Vec<u8>,
}

impl<K: ColdRecordKey> SmallBlockL0<K> {
    fn new() -> Self {
        Self {
            slots: [None, None, None, None],
            scratch: Vec::new(),
        }
    }
}

impl<K: ColdRecordKey> BlockLookup<K> for SmallBlockL0<K> {
    #[inline]
    fn get_or_decode(&mut self, sec: &ColdSection<K>, blk_idx: u64) -> Result<&[K], StorageError> {
        let uid = sec.handle.segment_uid;
        let kind = sec.desc.kind as u8;
        let idx = ((blk_idx as usize).wrapping_mul(0x9e37_79b9) ^ (uid as usize)) & 3;
        let hit = matches!(&self.slots[idx], Some((u, k, b, _)) if *u == uid && *k == kind && *b == blk_idx);
        if !hit {
            self.slots[idx] = None;
            let arc = sec.load_block(blk_idx, &mut self.scratch)?;
            self.slots[idx] = Some((uid, kind, blk_idx, arc));
        }
        Ok(match &self.slots[idx] {
            Some((_, _, _, a)) => a.as_ref(),
            None => &[],
        })
    }
}

fn scan_section_range<K: ColdRecordKey>(
    cache: &mut impl BlockLookup<K>,
    sec: &ColdSection<K>,
    hot_del: &RecSet<K>,
    lo: K,
    hi: K,
    cands: &mut Vec<u64>,
) -> Result<(), StorageError> {
    if sec.desc.record_count == 0 || lo > hi {
        return Ok(());
    }
    let lo_k = lo.to_k4();
    let hi_k = hi.to_k4();
    if hi_k < sec.desc.min_key || lo_k > sec.desc.max_key {
        return Ok(());
    }
    let (b_start, b_end) = sec.find_block_span(lo_k, hi_k)?;
    for blk in b_start..=b_end {
        let recs = cache.get_or_decode(sec, blk)?;
        let pos = if blk == b_start {
            recs.partition_point(|&r| r < lo)
        } else {
            0
        };
        for &rec in &recs[pos..] {
            if rec > hi {
                return Ok(());
            }
            if !hot_del.contains(&rec) {
                cands.push(rec.to_k4()[3]);
            }
        }
    }
    Ok(())
}

fn contains_in_section<K: ColdRecordKey>(
    cache: &mut impl BlockLookup<K>,
    sec: &ColdSection<K>,
    key: &K,
) -> Result<bool, StorageError> {
    if sec.desc.record_count == 0 {
        return Ok(false);
    }
    let k4 = key.to_k4();
    if k4 < sec.desc.min_key || k4 > sec.desc.max_key {
        return Ok(false);
    }
    let blk = sec.find_block_le(k4)?;
    let recs = cache.get_or_decode(sec, blk)?;
    Ok(recs.binary_search(key).is_ok())
}

fn probe_batch_generic<K: ColdRecordKey>(
    secs: &[&ColdSection<K>],
    hot_ins: &RecSet<K>,
    hot_del: &RecSet<K>,
    keys: &[u64],
    make_bounds: impl Fn(u64) -> (K, K),
    out: &mut Vec<(u16, u64)>,
) -> Result<(), StorageError> {
    out.clear();
    if keys.is_empty() {
        return Ok(());
    }
    if keys.len() > MORSEL_BATCH_CAP {
        return Err(StorageError::Corruption(format!(
            "batch probe length {} exceeds MORSEL_BATCH_CAP",
            keys.len()
        )));
    }
    let mut cache = (!secs.is_empty()).then(SmallBlockL0::<K>::new);
    let mut indexed: Vec<(u64, u16)> = keys
        .iter()
        .enumerate()
        .map(|(i, &k)| (k, i as u16))
        .collect();
    if indexed.len() >= SORT_KEYS_THRESHOLD || indexed.len() > 1 {
        indexed.sort_unstable();
    }
    let mut cands = Vec::<u64>::with_capacity(16);
    let mut i = 0usize;
    while i < indexed.len() {
        let key = indexed[i].0;
        let mut j = i + 1;
        while j < indexed.len() && indexed[j].0 == key {
            j += 1;
        }
        cands.clear();
        let (lo, hi) = make_bounds(key);
        if let Some(ref mut c) = cache {
            for sec in secs {
                scan_section_range(c, sec, hot_del, lo, hi, &mut cands)?;
            }
        }
        for &r in hot_ins.range(lo..=hi) {
            cands.push(r.to_k4()[3]);
        }
        if !cands.is_empty() {
            if cands.len() > 1 && secs.len() + usize::from(!hot_ins.is_empty()) > 1 {
                cands.sort_unstable();
                cands.dedup();
            }
            for &(_, local_idx) in &indexed[i..j] {
                for &v in &cands {
                    out.push((local_idx, v));
                }
            }
        }
        i = j;
    }
    // 使用 Rust 稳定排序按 `local_idx` 还原原行序，天然保留同键升序而无需冗余 `storage_seq` 字段。
    out.sort_by_key(|&(local_idx, _)| local_idx);
    Ok(())
}

fn contains_key_tiered<K: ColdRecordKey>(
    cache: &mut Option<SmallBlockL0<K>>,
    secs: &[&ColdSection<K>],
    hot_ins: &RecSet<K>,
    hot_del: &RecSet<K>,
    key: &K,
) -> Result<bool, StorageError> {
    if hot_ins.contains(key) {
        return Ok(true);
    }
    if hot_del.contains(key) {
        return Ok(false);
    }
    if let Some(ref mut c) = cache {
        for sec in secs {
            if contains_in_section(c, sec, key)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn contains_batch_generic<K: ColdRecordKey>(
    secs: &[&ColdSection<K>],
    hot_ins: &RecSet<K>,
    hot_del: &RecSet<K>,
    pairs: &[(u64, u64)],
    make_key: impl Fn(u64, u64) -> K,
    out_hits: &mut Vec<u16>,
) -> Result<(), StorageError> {
    out_hits.clear();
    if pairs.is_empty() {
        return Ok(());
    }
    if pairs.len() > MORSEL_BATCH_CAP {
        return Err(StorageError::Corruption(
            "contains_batch length exceeds MORSEL_BATCH_CAP".into(),
        ));
    }
    let mut cache = (!secs.is_empty()).then(SmallBlockL0::<K>::new);
    if pairs.len() == 1 {
        let key = make_key(pairs[0].0, pairs[0].1);
        if contains_key_tiered(&mut cache, secs, hot_ins, hot_del, &key)? {
            out_hits.push(0);
        }
        return Ok(());
    }
    let mut indexed: Vec<(K, u16)> = pairs
        .iter()
        .enumerate()
        .map(|(i, &(a, b))| (make_key(a, b), i as u16))
        .collect();
    indexed.sort_unstable_by_key(|&(k, _)| k);
    let mut i = 0usize;
    while i < indexed.len() {
        let key = indexed[i].0;
        let mut j = i + 1;
        while j < indexed.len() && indexed[j].0 == key {
            j += 1;
        }
        if contains_key_tiered(&mut cache, secs, hot_ins, hot_del, &key)? {
            out_hits.extend(indexed[i..j].iter().map(|&(_, idx)| idx));
        }
        i = j;
    }
    out_hits.sort_unstable();
    Ok(())
}

/// 测试辅助：使用外部 `ColdProbeCache24` 对单冷段执行 `(p_ord, s_key)` 探查。
pub fn probe_spo_section_with_cache(
    cache: &mut ColdProbeCache24,
    sec: &ColdSection<Rec24>,
    p_ord: u32,
    s_key: u64,
    out: &mut Vec<u64>,
) -> Result<(), StorageError> {
    out.clear();
    let empty_del = RecSet::new();
    scan_section_range(
        cache,
        sec,
        &empty_del,
        Rec24::new(s_key, p_ord as u64, 0),
        Rec24::new(s_key, p_ord as u64, u64::MAX),
        out,
    )
}

/// Issue `#155`: 基于不可变 `Arc<Snapshot>` 与线程安全 `Arc<NodeStore>` 的原生只读并行句柄（不持有 `SnapshotRootLease`）。
pub struct DiskReadHandle {
    snap: Arc<Snapshot>,
    nodes: Arc<NodeStore>,
}

impl DiskReadHandle {
    pub(crate) fn new(snap: Arc<Snapshot>, nodes: Arc<NodeStore>) -> Self {
        Self { snap, nodes }
    }
}

impl NativeReadHandle for DiskReadHandle {
    fn estimate_id_scan_count(
        &self,
        g_id: u64,
        s: Option<u64>,
        p_ord: Option<u32>,
        o: Option<u64>,
    ) -> Result<usize, StorageError> {
        if g_id == DEFAULT_GRAPH {
            self.snap.default_ix.core.try_count(s, p_ord, o)
        } else {
            self.snap.named_ix.core.try_count_graph(g_id, s, p_ord, o)
        }
    }

    fn split_id_scan_morsels(
        &self,
        g_id: u64,
        s: Option<u64>,
        p_ord: Option<u32>,
        o: Option<u64>,
        target_morsels: usize,
    ) -> Result<Vec<IdScanMorsel>, StorageError> {
        if g_id == DEFAULT_GRAPH {
            split_default_morsels(&self.snap.default_ix.core, s, p_ord, o, target_morsels)
        } else {
            split_named_morsels(&self.snap.named_ix.core, g_id, s, p_ord, o, target_morsels)
        }
    }

    fn open_morsel_cursor(&self, morsel: &IdScanMorsel) -> Box<dyn MorselCursor> {
        if morsel.g_id == DEFAULT_GRAPH {
            Box::new(open_default_morsel_cursor(
                &self.snap.default_ix.core,
                morsel,
            ))
        } else {
            Box::new(open_named_morsel_cursor(&self.snap.named_ix.core, morsel))
        }
    }

    fn probe_spo_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        s_keys: &[u64],
        out: &mut Vec<(u16, u64)>,
    ) -> Result<(), StorageError> {
        if g_id == DEFAULT_GRAPH {
            let core = &self.snap.default_ix.core;
            let secs: Vec<&ColdSection<Rec24>> =
                core.cold_runs_slice().iter().map(|r| &r.spo).collect();
            probe_batch_generic(
                &secs,
                &core.spo,
                &core.hot_del_spo,
                s_keys,
                |s| {
                    (
                        Rec24::new(s, p_ord as u64, 0),
                        Rec24::new(s, p_ord as u64, u64::MAX),
                    )
                },
                out,
            )
        } else {
            let core = &self.snap.named_ix.core;
            let secs: Vec<&ColdSection<Rec32>> =
                core.cold_runs_slice().iter().map(|r| &r.gspo).collect();
            probe_batch_generic(
                &secs,
                &core.gspo,
                &core.hot_del_gspo,
                s_keys,
                |s| {
                    (
                        Rec32::new(g_id, s, p_ord as u64, 0),
                        Rec32::new(g_id, s, p_ord as u64, u64::MAX),
                    )
                },
                out,
            )
        }
    }

    fn probe_ops_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        o_keys: &[u64],
        out: &mut Vec<(u16, u64)>,
    ) -> Result<(), StorageError> {
        if g_id == DEFAULT_GRAPH {
            let core = &self.snap.default_ix.core;
            let secs: Vec<&ColdSection<Rec24>> =
                core.cold_runs_slice().iter().map(|r| &r.pos).collect();
            probe_batch_generic(
                &secs,
                &core.pos,
                &core.hot_del_pos,
                o_keys,
                |o| {
                    (
                        Rec24::new(p_ord as u64, o, 0),
                        Rec24::new(p_ord as u64, o, u64::MAX),
                    )
                },
                out,
            )
        } else {
            let core = &self.snap.named_ix.core;
            let secs: Vec<&ColdSection<Rec32>> =
                core.cold_runs_slice().iter().map(|r| &r.gpos).collect();
            probe_batch_generic(
                &secs,
                &core.gpos,
                &core.hot_del_gpos,
                o_keys,
                |o| {
                    (
                        Rec32::new(g_id, p_ord as u64, o, 0),
                        Rec32::new(g_id, p_ord as u64, o, u64::MAX),
                    )
                },
                out,
            )
        }
    }

    fn contains_batch(
        &self,
        g_id: u64,
        p_ord: u32,
        pairs: &[(u64, u64)],
        out_hits: &mut Vec<u16>,
    ) -> Result<(), StorageError> {
        let same_o = pairs.len() > 1 && pairs.iter().all(|&(_, o)| o == pairs[0].1);
        if g_id == DEFAULT_GRAPH {
            let core = &self.snap.default_ix.core;
            if same_o {
                let secs: Vec<&ColdSection<Rec24>> =
                    core.cold_runs_slice().iter().map(|r| &r.pos).collect();
                contains_batch_generic(
                    &secs,
                    &core.pos,
                    &core.hot_del_pos,
                    pairs,
                    |s, o| Rec24::new(p_ord as u64, o, s),
                    out_hits,
                )
            } else {
                let secs: Vec<&ColdSection<Rec24>> =
                    core.cold_runs_slice().iter().map(|r| &r.spo).collect();
                contains_batch_generic(
                    &secs,
                    &core.spo,
                    &core.hot_del_spo,
                    pairs,
                    |s, o| Rec24::new(s, p_ord as u64, o),
                    out_hits,
                )
            }
        } else {
            let core = &self.snap.named_ix.core;
            if same_o {
                let secs: Vec<&ColdSection<Rec32>> =
                    core.cold_runs_slice().iter().map(|r| &r.gpos).collect();
                contains_batch_generic(
                    &secs,
                    &core.gpos,
                    &core.hot_del_gpos,
                    pairs,
                    |s, o| Rec32::new(g_id, p_ord as u64, o, s),
                    out_hits,
                )
            } else {
                let secs: Vec<&ColdSection<Rec32>> =
                    core.cold_runs_slice().iter().map(|r| &r.gspo).collect();
                contains_batch_generic(
                    &secs,
                    &core.gspo,
                    &core.hot_del_gspo,
                    pairs,
                    |s, o| Rec32::new(g_id, s, p_ord as u64, o),
                    out_hits,
                )
            }
        }
    }

    fn decode_term_id(&self, id: NodeId) -> Result<Option<Term>, StorageError> {
        self.nodes.decode_to_term(id)
    }

    fn decode_term_ids_batch(
        &self,
        ids: &[NodeId],
        out: &mut [Option<Term>],
    ) -> Result<(), StorageError> {
        self.nodes.decode_term_ids_batch(ids, out)
    }

    fn resolve_term_id(&self, term: &Term) -> Result<Option<NodeId>, StorageError> {
        self.nodes.try_lookup(term)
    }

    fn pred_ord_to_term_id(&self, p_ord: u32) -> Result<Option<NodeId>, StorageError> {
        let Some(id) = self.nodes.live_id_by_ordinal(p_ord)? else {
            return Ok(None);
        };
        if term_id_type(id) == TAG_NAMED_NODE {
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    fn open_seek_wcoj_cursor(
        &self,
        g_id: u64,
        kind: crate::cold::seek::SeekIndexKind,
        lo: [u64; 3],
        hi: [u64; 3],
    ) -> Option<Box<dyn crate::cold::seek::SeekableKeyCursor>> {
        Some(crate::cold::seek::open_snapshot_seek_cursor(
            &self.snap, g_id, kind, lo, hi,
        ))
    }
}
