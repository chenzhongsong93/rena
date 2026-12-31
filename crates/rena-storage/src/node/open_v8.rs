//! `#194` `v8` 词典打开入口：`NODE v2` + `RST8` + 多段 `RDIC v2` 挂载与零扫重建

#[cfg(not(target_arch = "wasm32"))]
use super::dict_cold::lifecycle::max_dict_cold_seq_in_dir;
#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
fn max_dict_cold_seq_in_dir(_dir: &std::path::Path) -> u64 {
    0
}
use super::dict_cold::reader::FrozenDictRun;
use super::dict_cold::{
    DictColdOptions, DictColdRuntimeCounters, DictColdState, DICT_TOMBSTONE_SENTINEL,
};
use super::rdf12_cold;
#[cfg(not(target_arch = "wasm32"))]
use super::rdf12_cold::lifecycle::max_rdf12_seq_in_dir;
use super::rdf12_cold::reader::{FrozenRixRun, FrozenTtRun};
#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
fn max_rdf12_seq_in_dir(_dir: &std::path::Path) -> u64 {
    0
}
use super::slot_codec::{
    decode_slot, NodeSlotVersion, MIN_VALID_STR_OFF_V8, NODE_MAGIC, NODE_VERSION_V2,
    SLOTS_PER_PAGE_V2,
};
use super::str_store::{StrLoc, StrStore};
use super::{
    enc_shard, hash_shard, new_sharded_forward_cache, new_sharded_forward_hot, new_sharded_maps,
    new_sharded_page_cache, new_sharded_str_hot, new_sharded_str_index_cache,
    new_sharded_string_cache, NodeCacheOptions, NodeStore, ShardedDecodeMemo, FLAG_TOMBSTONE,
};
use crate::error::StorageError;
use crate::page::{PageStore, PAGE_HEADER_SIZE};
use rena_rdf::dict::{term_id_generation, term_id_ordinal};
use rena_rdf::encoded::{
    EncodedTerm, TenantSalt, TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_NAMED_NODE,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, RwLock};

/// Stage 2 `v8/open.rs` 校验 Manifest 后显式注入 `NodeStore::open_v8_with_cold_dict` 的只读冷基线包
pub(crate) struct V8NodeOpenSpec {
    pub(crate) covered_str_len: u64,
    pub(crate) manifest_prefixes: Vec<String>,
    pub(crate) ckpt_rdis: Vec<Arc<FrozenDictRun>>,
    pub(crate) premounted_rtt: Option<Arc<FrozenTtRun>>,
    pub(crate) premounted_rrx: Option<Arc<FrozenRixRun>>,
    /// Manifest 所记检查点覆盖期 `next_ordinal` / `generation`（全对核验后跳过 `nodes.dat[1..]` 全扫）
    pub(crate) expected_ckpt_nodes_pages: Option<u32>,
    /// `#194` Manifest 覆盖之 `rix.dat` 持久化长度（仅用于 `v8` 无 `.rrx` 时的起始偏置）
    pub(crate) covered_rix_len: u64,
    /// `cold_tier_enabled == false` 时将传入 `ckpt_rdis` 流式解包入热表后释放全部 `ColdRegion` 句柄
    pub(crate) unpack_rdis_to_hot: bool,
    /// Issue `#195`: 对齐 `V8Manifest.inline_scalars()` 开关（缺省 `true`）
    pub(crate) inline_scalars: bool,
}

impl Default for V8NodeOpenSpec {
    fn default() -> Self {
        Self {
            covered_str_len: 0,
            manifest_prefixes: Vec::new(),
            ckpt_rdis: Vec::new(),
            premounted_rtt: None,
            premounted_rrx: None,
            expected_ckpt_nodes_pages: None,
            covered_rix_len: 0,
            unpack_rdis_to_hot: false,
            inline_scalars: true,
        }
    }
}

type ForwardShards = Box<[std::sync::RwLock<super::ForwardHotShard>; 64]>;

type StrHotShards = Box<[std::sync::RwLock<super::StrHotShard>; 64]>;

fn lookup_ckpt_str_with_omitted_fallback(
    ckpt_lookup: &DictColdState,
    pages: &PageStore,
    nodes_page_count: u64,
    hash: u128,
) -> Result<Option<StrLoc>, StorageError> {
    if let Some(loc) = ckpt_lookup.lookup_str_index(hash)? {
        return Ok(Some(loc));
    }
    if !ckpt_lookup.has_omitted_str_index_runs() {
        return Ok(None);
    }
    let mut enc_bytes = [0u8; 40];
    enc_bytes[8..24].copy_from_slice(&hash.to_le_bytes());
    let rsz = NodeSlotVersion::V2.record_size();
    for tag in [TAG_NAMED_NODE, TAG_BLANK_NODE, TAG_LITERAL_HASH] {
        enc_bytes[0] = tag;
        if let Some(Some(id)) = ckpt_lookup.lookup_forward(&enc_bytes)? {
            let ordinal = term_id_ordinal(id);
            let (pid, slot) = NodeSlotVersion::V2.slot_location(ordinal)?;
            if pid >= nodes_page_count {
                return Err(StorageError::Corruption(format!(
                    "v8 cold dict ordinal {ordinal} exceeds nodes.dat pages {nodes_page_count}"
                )));
            }
            let page = pages.read_page(pid)?;
            NodeSlotVersion::V2.validate_page_trailer(&page[..])?;
            let off = PAGE_HEADER_SIZE + slot as usize * rsz;
            if let Some(dec) = decode_slot(NodeSlotVersion::V2, ordinal, &page[off..off + rsz])? {
                if dec.id == id
                    && (dec.flags & FLAG_TOMBSTONE) == 0
                    && dec.str_off >= MIN_VALID_STR_OFF_V8
                {
                    return Ok(Some(StrLoc {
                        offset: dec.str_off,
                        len: 0,
                    }));
                }
            }
        }
    }
    Ok(None)
}

fn populate_v8_str_hot_from_nodes(
    pages: &PageStore,
    nodes_page_count: u64,
    str_hot: &mut StrHotShards,
    str_hot_cnt: &mut usize,
) -> Result<(), StorageError> {
    let rsz = NodeSlotVersion::V2.record_size();
    let data_end = PAGE_HEADER_SIZE + (SLOTS_PER_PAGE_V2 as usize) * rsz;
    for pid in 1..nodes_page_count {
        let page = pages.read_page(pid)?;
        NodeSlotVersion::V2.validate_page_trailer(&page[..])?;
        for (slot_idx, chunk) in page[PAGE_HEADER_SIZE..data_end]
            .chunks_exact(rsz)
            .enumerate()
        {
            let ord_u64 = (pid - 1) * SLOTS_PER_PAGE_V2 + (slot_idx as u64) + 1;
            let ordinal = u32::try_from(ord_u64)
                .map_err(|_| StorageError::Corruption("v8 nodes.dat ordinal 溢出 u32".into()))?;
            let Some(dec) = decode_slot(NodeSlotVersion::V2, ordinal, chunk)? else {
                continue;
            };
            if (dec.flags & FLAG_TOMBSTONE) == 0 && dec.str_off >= MIN_VALID_STR_OFF_V8 {
                if let Some(h) = dec.enc.str_key() {
                    let s = str_hot[hash_shard(h)].get_mut().unwrap();
                    if let std::collections::hash_map::Entry::Vacant(v) = s.map.entry(h) {
                        v.insert((
                            StrLoc {
                                offset: dec.str_off,
                                len: 0,
                            },
                            0,
                            false,
                        ));
                        *str_hot_cnt += 1;
                    }
                }
            }
        }
    }
    Ok(())
}

fn scan_v8_slot_maxima(
    pages: &PageStore,
    nodes_page_count: u64,
    inline_scalars: bool,
    collect_hot: Option<&mut (&mut ForwardShards, &mut usize)>,
    collect_str: Option<&mut (&mut StrHotShards, &mut usize)>,
) -> Result<(u32, u32), StorageError> {
    let mut max_ordinal = 0u32;
    let mut max_gen = 0u32;
    let rsz = NodeSlotVersion::V2.record_size();
    let data_end = PAGE_HEADER_SIZE + (SLOTS_PER_PAGE_V2 as usize) * rsz;
    for pid in 1..nodes_page_count {
        let page = pages.read_page(pid)?;
        NodeSlotVersion::V2.validate_page_trailer(&page[..])?;
        for (slot_idx, chunk) in page[PAGE_HEADER_SIZE..data_end]
            .chunks_exact(rsz)
            .enumerate()
        {
            let ord_u64 = (pid - 1) * SLOTS_PER_PAGE_V2 + (slot_idx as u64) + 1;
            let ordinal = u32::try_from(ord_u64)
                .map_err(|_| StorageError::Corruption("v8 nodes.dat ordinal 溢出 u32".into()))?;
            let Some(dec) = decode_slot(NodeSlotVersion::V2, ordinal, chunk)? else {
                continue;
            };
            if dec.flags & FLAG_TOMBSTONE != 0 {
                continue;
            }
            NodeStore::validate_dict_entry_with_flags(
                dec.id,
                &dec.enc,
                None,
                inline_scalars,
                None,
            )?;
            max_ordinal = max_ordinal.max(term_id_ordinal(dec.id));
            max_gen = max_gen.max(term_id_generation(dec.id));
            if dec.str_off >= MIN_VALID_STR_OFF_V8 {
                if let Some((ref mut str_hot, ref mut str_cnt)) = collect_str {
                    if let Some(h) = dec.enc.str_key() {
                        let s = str_hot[hash_shard(h)].get_mut().unwrap();
                        if let std::collections::hash_map::Entry::Vacant(v) = s.map.entry(h) {
                            v.insert((
                                StrLoc {
                                    offset: dec.str_off,
                                    len: 0,
                                },
                                0,
                                false,
                            ));
                            **str_cnt += 1;
                        }
                    }
                }
            }
            if let Some((ref mut forward_hot, ref mut fwd_hot_cnt)) = collect_hot {
                if forward_hot[enc_shard(&dec.enc)]
                    .get_mut()
                    .unwrap()
                    .map
                    .insert(dec.enc, (Some(dec.id), 0))
                    .is_none()
                {
                    **fwd_hot_cnt += 1;
                }
            }
        }
    }
    Ok((max_ordinal, max_gen))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn open_v8_with_cold_dict_impl(
    dir: &Path,
    salt: TenantSalt,
    readonly: bool,
    require_nodes_file: bool,
    cache_opts: NodeCacheOptions,
    cold_opts: DictColdOptions,
    spec: V8NodeOpenSpec,
) -> Result<NodeStore, StorageError> {
    let pages = if readonly {
        PageStore::open_readonly_optional(&dir.join("nodes.dat"), u32::from(require_nodes_file))?
    } else {
        PageStore::create_or_open(&dir.join("nodes.dat"))?
    };
    let rdf12_counters = Arc::new(rdf12_cold::Rdf12ColdCounters::default());
    let (tt, mut tt_hot, mut mounted_base_rtt) = NodeStore::open_tt_with_cold(
        dir,
        &salt,
        readonly,
        true,
        false,
        &cold_opts,
        None,
        spec.premounted_rtt.clone(),
        true,
        &rdf12_counters,
    )?;
    let mounted_base_rtt = if spec.unpack_rdis_to_hot {
        if let Some(rtt) = mounted_base_rtt.take() {
            let mut cursor = rtt.cursor();
            while let Some((h, rec)) = cursor.next_entry()? {
                let idx = rdf12_cold::tt_shard_idx(h);
                let shard = tt_hot.shards[idx].get_mut().unwrap();
                if shard.map.insert(h, (rec, 0, u64::MAX)).is_none() {
                    tt_hot
                        .count
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        None
    } else {
        mounted_base_rtt
    };

    let (rix, rix_opened, mounted_base_rrx) = NodeStore::open_rix_with_cold(
        dir,
        &salt,
        readonly,
        true,
        false,
        &cold_opts,
        None,
        spec.premounted_rrx.clone(),
        Some(spec.covered_rix_len),
        true,
        &rdf12_counters,
    )?;
    let initial_rix_v7 = match rix_opened {
        super::tt_store::RixOpenRecords::V7(ops) => ops,
        super::tt_store::RixOpenRecords::Legacy36(_) => {
            return Err(StorageError::Corruption(
                "v8 rix.dat 出现非法 legacy36 记录格式".into(),
            ));
        }
    };

    let dict_cold_counters = Arc::new(DictColdRuntimeCounters::default());
    let nodes_page_count = pages.page_count()?;
    if let Some(exp_pages) = spec.expected_ckpt_nodes_pages {
        if nodes_page_count < u64::from(exp_pages) {
            return Err(StorageError::Corruption(format!(
                "v8 nodes.dat 页数不足：{nodes_page_count} < {exp_pages}"
            )));
        }
    }
    let header: Option<(u32, u32)> = if nodes_page_count > 0 {
        match pages.read_page(0) {
            Ok(head) => {
                let body = &head[PAGE_HEADER_SIZE..];
                if &body[..4] != NODE_MAGIC {
                    return Err(StorageError::Corruption(
                        "nodes.dat 头页 magic 不匹配".into(),
                    ));
                }
                let version = u16::from_le_bytes(body[4..6].try_into().unwrap());
                if version != NODE_VERSION_V2 {
                    return Err(StorageError::Corruption(format!(
                        "nodes.dat 格式版本非 v8(2)：{version}"
                    )));
                }
                Some((
                    u32::from_le_bytes(body[8..12].try_into().unwrap()),
                    u32::from_le_bytes(body[12..16].try_into().unwrap()),
                ))
            }
            Err(orig_err) => {
                if readonly || nodes_page_count < 2 {
                    return Err(orig_err);
                }
                let (mut max_ord, mut max_gen) =
                    scan_v8_slot_maxima(&pages, nodes_page_count, spec.inline_scalars, None, None)?;
                if let Some(last_rdi) = spec.ckpt_rdis.last() {
                    max_ord = max_ord.max(last_rdi.header.covered_next_ordinal.saturating_sub(1));
                    max_gen = max_gen.max(last_rdi.header.covered_generation);
                }
                let rebuilt_no = max_ord.saturating_add(1).max(1);
                NodeStore::write_header_versioned(&pages, NODE_VERSION_V2, rebuilt_no, max_gen)?;
                pages.sync()?;
                Some((rebuilt_no, max_gen))
            }
        }
    } else {
        None
    };

    let mut ckpt_rdis = spec.ckpt_rdis;
    let ckpt_base = ckpt_rdis.first().cloned();
    let ckpt_extra = if ckpt_rdis.len() > 1 {
        ckpt_rdis.split_off(1)
    } else {
        Vec::new()
    };
    let ckpt_lookup = DictColdState {
        base_run: ckpt_base,
        ckpt_extra_runs: ckpt_extra,
        runtime_runs: Vec::new(),
    };

    let str_path = dir.join("str_store.dat");
    let (strs, str_reader, records) = if spec.covered_str_len > 0 {
        StrStore::open_mode_v8_from_offset_checked(
            &str_path,
            spec.covered_str_len,
            spec.manifest_prefixes,
            salt,
            readonly,
            |h| lookup_ckpt_str_with_omitted_fallback(&ckpt_lookup, &pages, nodes_page_count, h),
        )?
    } else {
        StrStore::open_mode_v8_checked(&str_path, salt, readonly)?
    };

    let mut tt_member_hashes = HashSet::new();
    for s in tt_hot.shards.iter() {
        let guard = s
            .read()
            .map_err(|_| StorageError::Corruption("tt_hot poisoned".into()))?;
        for rec in guard.map.values().map(|v| v.0) {
            tt_member_hashes.insert(rec.p_hash);
            if rec.s_kind() != super::tt_store::TT_MEMBER_TRIPLE {
                tt_member_hashes.insert(rec.s_hash);
            }
            if rec.o_kind() != super::tt_store::TT_MEMBER_TRIPLE {
                tt_member_hashes.insert(rec.o_hash);
            }
        }
    }

    let mut str_index_hot = new_sharded_str_hot();
    let mut str_hot_cnt = 0usize;
    for (hash, loc) in records {
        let pin = tt_member_hashes.contains(&hash);
        let shard = str_index_hot[hash_shard(hash)].get_mut().unwrap();
        if let Some(existing) = shard.map.get_mut(&hash) {
            let existing_text = str_reader.read_at_v8(existing.0.offset, hash)?;
            let new_text = str_reader.read_at_v8(loc.offset, hash)?;
            if existing_text != new_text {
                return Err(StorageError::Corruption(format!(
                    "字符串仓撞库：hash {hash:#x} 对应两份不同原文"
                )));
            }
            if pin {
                existing.2 = true;
            }
        } else {
            shard.map.insert(hash, (loc, 0, pin));
            str_hot_cnt += 1;
        }
    }

    let mut next_ordinal = 1u32;
    let mut generation = 0u32;
    let mut forward_hot = new_sharded_forward_hot();
    let mut fwd_hot_cnt = 0usize;

    let ckpt_all = ckpt_lookup.ckpt_runs_vec();
    if nodes_page_count == 0 {
        if !ckpt_all.is_empty() {
            return Err(StorageError::Corruption(
                "v8 nodes.dat 为空但存在 checkpoint .rdi".into(),
            ));
        }
        if !readonly {
            NodeStore::write_header_versioned(&pages, NODE_VERSION_V2, next_ordinal, generation)?;
            pages.sync()?;
        }
    } else if let Some(newest_rdi) = ckpt_all.last() {
        let (hdr_no, hdr_gen) = header.ok_or_else(|| {
            StorageError::Corruption("v8 nodes.dat 缺页 0 头但存在 checkpoint .rdi".into())
        })?;
        if hdr_no < newest_rdi.header.covered_next_ordinal
            || hdr_gen < newest_rdi.header.covered_generation
        {
            return Err(StorageError::Corruption(format!(
                "v8 nodes.dat 页 0 ({hdr_no}/{hdr_gen}) 小于最新 .rdi ({}/{})",
                newest_rdi.header.covered_next_ordinal, newest_rdi.header.covered_generation
            )));
        }
        next_ordinal = hdr_no.max(1);
        generation = hdr_gen;
        if spec.unpack_rdis_to_hot {
            for rdi in &ckpt_all {
                let mut fc = rdi.fwd_cursor()?;
                while let Some((enc_bytes, id)) = fc.next_entry()? {
                    let enc = EncodedTerm::from_bytes(&enc_bytes);
                    let s = forward_hot[enc_shard(&enc)].get_mut().unwrap();
                    if id == DICT_TOMBSTONE_SENTINEL {
                        if s.map.remove(&enc).is_some() {
                            fwd_hot_cnt -= 1;
                        }
                    } else if s.map.insert(enc, (Some(id), 0)).is_none() {
                        fwd_hot_cnt += 1;
                    }
                }
                let mut sc = rdi.str_cursor()?;
                while let Some((h, loc)) = sc.next_entry()? {
                    let s = str_index_hot[hash_shard(h)].get_mut().unwrap();
                    if s.map.insert(h, (loc, 0, true)).is_none() {
                        str_hot_cnt += 1;
                    }
                }
            }
            if ckpt_all.iter().any(|r| r.omits_str_index()) {
                populate_v8_str_hot_from_nodes(
                    &pages,
                    nodes_page_count,
                    &mut str_index_hot,
                    &mut str_hot_cnt,
                )?;
            }
        }
    } else {
        let (max_ordinal, max_gen) = scan_v8_slot_maxima(
            &pages,
            nodes_page_count,
            spec.inline_scalars,
            Some(&mut (&mut forward_hot, &mut fwd_hot_cnt)),
            Some(&mut (&mut str_index_hot, &mut str_hot_cnt)),
        )?;
        let (no, gen) = header.unwrap_or((1, max_gen));
        next_ordinal = no.max(max_ordinal.saturating_add(1)).max(1);
        generation = gen;
    }

    let mounted_dict = if spec.unpack_rdis_to_hot {
        DictColdState::default()
    } else {
        ckpt_lookup
    };

    #[cfg(not(target_arch = "wasm32"))]
    let init_dict_seq = max_dict_cold_seq_in_dir(dir);
    #[cfg(target_arch = "wasm32")]
    let init_dict_seq = 0u64;
    #[cfg(not(target_arch = "wasm32"))]
    let init_rdf12_seq = max_rdf12_seq_in_dir(dir);
    #[cfg(target_arch = "wasm32")]
    let init_rdf12_seq = 0u64;

    Ok(NodeStore {
        pages,
        strs: Mutex::new(strs),
        str_reader,
        salt,
        forward_hot,
        str_index_hot,
        forward_hot_count: AtomicUsize::new(fwd_hot_cnt),
        str_index_hot_count: AtomicUsize::new(str_hot_cnt),
        forward_cache: new_sharded_forward_cache(cold_opts.forward_cache_max_bytes),
        str_index_cache: new_sharded_str_index_cache(cold_opts.str_index_cache_max_bytes),
        forward_cache_epoch: AtomicU64::new(0),
        str_index_cache_epoch: AtomicU64::new(0),
        cold_dict: RwLock::new(Arc::new(mounted_dict)),
        cold_dict_epoch: AtomicU64::new(0),
        dict_freeze_lock: Mutex::new(()),
        pending_ckpt_fwd_delta: Mutex::new(HashMap::new()),
        dict_cold_opts: cold_opts,
        dict_dir: dir.to_path_buf(),
        dict_cold_seq: AtomicU64::new(init_dict_seq),
        dict_cold_counters,
        strings_cache: new_sharded_string_cache(cache_opts.dict_cache_max_bytes),
        readonly_wal_strings: readonly.then(|| RwLock::new(HashMap::new())),
        next_ordinal: Mutex::new(next_ordinal),
        generation: Mutex::new(generation),
        dirty_slots: new_sharded_maps(),
        dirty_seq: AtomicU64::new(1),
        dirty_count: AtomicUsize::new(0),
        dirty_cold_runs: RwLock::new(Arc::from([])),
        dirty_cold_count: AtomicUsize::new(0),
        dirty_cold_bytes: AtomicU64::new(0),
        dirty_cold_epoch: AtomicU64::new(0),
        page_cache: new_sharded_page_cache(cache_opts.page_cache_max_bytes),
        page_epoch: AtomicU64::new(0),
        decode_memo: ShardedDecodeMemo::default(),
        tt: Mutex::new(tt),
        tt_hot,
        tt_cache: rdf12_cold::new_sharded_tt_cache(cold_opts.rdf12_cache_max_bytes),
        tt_cold: RwLock::new(Arc::new(rdf12_cold::TtColdState {
            base_run: mounted_base_rtt,
            runtime_runs: Vec::new(),
        })),
        tt_cold_epoch: AtomicU64::new(0),
        tt_freeze_lock: Mutex::new(()),
        rdf12_cold_seq: AtomicU64::new(init_rdf12_seq),
        rdf12_counters,
        rix: Mutex::new(rix),
        reifier_ix: RwLock::new(HashMap::new()),
        mounted_base_rrx: Mutex::new(mounted_base_rrx),
        initial_rix_v7: Mutex::new(initial_rix_v7),
        inline_scalars: spec.inline_scalars,
        legacy_v4: false,
        readonly,
        slot_version: NodeSlotVersion::V2,
        is_v8_dict: true,
        page_cache_misses: AtomicU64::new(0),
        str_cold_reads: AtomicU64::new(0),
        fail_next_page_write: AtomicBool::new(false),
        page_read_hook: RwLock::new(None),
    })
}
