//! `#194` `v8` 全量完整性巡检（`VerifyOnOpenMode::Full` 与 `DiskDataset::verify_integrity()`）

use crate::cold::format::{read_and_validate_rcic_meta, SectionKind};
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::view::{ColdSection24, ColdSection32};
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::ifa::dense_cold::ColdDenseSubjects;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::{Rec24, Rec32, DEFAULT_GRAPH};
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::node::rdf12_cold::reader::{FrozenRixRun, FrozenTtRun};
use crate::node::rdf12_cold::TieredReifierIndex;
use crate::node::slot_codec::{decode_slot, NodeSlotVersion, NODE_MAGIC, SLOTS_PER_PAGE_V2};
use crate::node::str_verify::verify_v8_str_store_streaming;
use crate::node::{NodeStore, FLAG_TOMBSTONE};
use crate::page::{PageStore, PAGE_HEADER_SIZE};
use crate::v8::cold_del::verify_cold_del_file_full;
use crate::v8::manifest::{
    read_and_verify_graphs_cow, read_and_verify_manifest, SegmentKind, V8Manifest,
};
use crate::v8::{SuperblockV8, SUPER_FMT_VERSION_V8};
use rena_rdf::dict::{
    is_dict_term_id, is_inline_term_id, make_dict_term_id, term_id_generation, term_id_ordinal,
    term_id_type, TermId,
};
use rena_rdf::encoded::{tenant_salt, TenantSalt};
use rena_rdf::inline_term::decode_inline_term_id;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

const MAX_COMPACT_ORDINALS: usize = 256_000_000;
const CHUNK_GEN_EMPTY: u32 = u32::MAX;
const MAX_LIVE_EXCEPTIONS: usize = 500_000;
const NIBBLE_FALLBACK: u8 = 0xE;
const NIBBLE_EXCEPTION: u8 = 0xF;

/// `#194` `verify_integrity` / `Full` 重开期间的紧凑内存活跃槽位索引（每 ordinal 4 bits，`~22.5 MiB` @ 45M 词条）
pub(crate) struct LiveNodeIndex {
    tags: Vec<u8>,
    chunk_gen: Vec<u32>,
    exceptions: HashMap<u32, TermId>,
}

impl LiveNodeIndex {
    fn with_hint(max_ord_hint: usize) -> Self {
        let cap = max_ord_hint.saturating_add(1).min(MAX_COMPACT_ORDINALS);
        Self {
            tags: vec![0u8; cap.div_ceil(2)],
            chunk_gen: vec![CHUNK_GEN_EMPTY; cap.div_ceil(4096)],
            exceptions: HashMap::new(),
        }
    }

    #[inline]
    fn get_nibble(&self, idx: usize) -> u8 {
        let byte = self.tags[idx >> 1];
        if (idx & 1) == 0 {
            byte & 0x0F
        } else {
            byte >> 4
        }
    }

    #[inline]
    fn write_nibble(&mut self, idx: usize, val: u8) {
        let b = &mut self.tags[idx >> 1];
        if (idx & 1) == 0 {
            *b = (*b & 0xF0) | (val & 0x0F);
        } else {
            *b = (*b & 0x0F) | ((val & 0x0F) << 4);
        }
    }

    fn ensure_cap(&mut self, idx: usize) {
        let need_bytes = (idx + 1).div_ceil(2);
        if need_bytes > self.tags.len() {
            self.tags.resize(need_bytes, 0);
        }
        let need_chunks = (idx >> 12) + 1;
        if need_chunks > self.chunk_gen.len() {
            self.chunk_gen.resize(need_chunks, CHUNK_GEN_EMPTY);
        }
    }

    fn set(&mut self, ordinal: u32, live_id: Option<TermId>) {
        let idx = ordinal as usize;
        if idx == 0 || idx >= MAX_COMPACT_ORDINALS {
            return;
        }
        self.ensure_cap(idx);
        if self.get_nibble(idx) == NIBBLE_EXCEPTION {
            self.exceptions.remove(&ordinal);
        }
        let Some(id) = live_id else {
            self.write_nibble(idx, 0);
            return;
        };
        if id == 0 || !is_dict_term_id(id) || term_id_ordinal(id) != ordinal {
            self.write_nibble(idx, 0);
            return;
        }
        let tag = term_id_type(id);
        let gen = term_id_generation(id);
        let c = idx >> 12;
        if self.chunk_gen[c] == CHUNK_GEN_EMPTY {
            self.chunk_gen[c] = gen;
        }
        if self.chunk_gen[c] == gen && tag <= 4 {
            self.write_nibble(idx, tag + 1);
        } else if self.exceptions.len() < MAX_LIVE_EXCEPTIONS {
            self.exceptions.insert(ordinal, id);
            self.write_nibble(idx, NIBBLE_EXCEPTION);
        } else {
            self.write_nibble(idx, NIBBLE_FALLBACK);
        }
    }

    #[inline]
    fn is_live_dict_id(&self, id: TermId, nodes: &NodeStore) -> Result<bool, StorageError> {
        if !is_dict_term_id(id) {
            return Ok(false);
        }
        let ord = term_id_ordinal(id);
        let idx = ord as usize;
        if idx >= self.tags.len() * 2 {
            return if idx < MAX_COMPACT_ORDINALS {
                Ok(false)
            } else {
                nodes.is_live_dict_id(id)
            };
        }
        match self.get_nibble(idx) {
            0 => Ok(false),
            n @ 1..=5 => {
                let gen = self.chunk_gen[idx >> 12];
                Ok(gen != CHUNK_GEN_EMPTY && make_dict_term_id(n - 1, gen, ord).ok() == Some(id))
            }
            NIBBLE_EXCEPTION => Ok(self.exceptions.get(&ord).copied() == Some(id)),
            NIBBLE_FALLBACK => nodes.is_live_dict_id(id),
            _ => Ok(false),
        }
    }

    #[inline]
    fn is_live_dict_ordinal(&self, ord: u32, nodes: &NodeStore) -> Result<bool, StorageError> {
        let idx = ord as usize;
        if idx == 0 {
            return Ok(false);
        }
        if idx >= self.tags.len() * 2 {
            return if idx < MAX_COMPACT_ORDINALS {
                Ok(false)
            } else {
                nodes.is_live_dict_ordinal(ord)
            };
        }
        match self.get_nibble(idx) {
            0 => Ok(false),
            1..=5 | NIBBLE_EXCEPTION => Ok(true),
            NIBBLE_FALLBACK => nodes.is_live_dict_ordinal(ord),
            _ => Ok(false),
        }
    }
}

fn validate_term_ref_fast(
    live: &LiveNodeIndex,
    nodes: &NodeStore,
    id: u64,
    role: &str,
) -> Result<(), StorageError> {
    if is_inline_term_id(id) {
        if !nodes.inline_scalars() {
            return Err(StorageError::Corruption(format!(
                "Stage C/E {role} 在 !inline_scalars 下引用内联 TermId {id:#x}"
            )));
        }
        return decode_inline_term_id(id).map(|_| ()).map_err(|_| {
            StorageError::Corruption(format!("Stage C/E {role} 引用无效内联标量 TermId {id:#x}"))
        });
    }
    if live.is_live_dict_id(id, nodes)? {
        return Ok(());
    }
    Err(StorageError::Corruption(format!(
        "Stage C/E {role} 引用无效或已墓碑化字典 TermId {id:#x}"
    )))
}

fn validate_snapshot_references_fast(
    live: &LiveNodeIndex,
    nodes: &NodeStore,
    default_ix: &TripleIndex,
    named_ix: &GraphIndexes,
    named_registry: &im::OrdSet<u64>,
    reifier_ix: &TieredReifierIndex,
) -> Result<(), StorageError> {
    for r_res in default_ix.try_iter_spo() {
        let r = r_res?;
        let p_ord = u32::try_from(r.b).map_err(|_| {
            StorageError::Corruption(format!(
                "Stage C default_ix predicate ordinal {} overflow",
                r.b
            ))
        })?;
        validate_term_ref_fast(live, nodes, r.a, "default_ix.s")?;
        if !live.is_live_dict_ordinal(p_ord, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C default_ix.p ordinal {p_ord} 无效或已墓碑化"
            )));
        }
        validate_term_ref_fast(live, nodes, r.c, "default_ix.o")?;
    }
    for r_res in named_ix.try_iter_gspo() {
        let r = r_res?;
        let p_ord = u32::try_from(r.b).map_err(|_| {
            StorageError::Corruption(format!(
                "Stage C named_ix predicate ordinal {} overflow",
                r.b
            ))
        })?;
        if !live.is_live_dict_id(r.g, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_ix.g {:#x} 无效或已墓碑化",
                r.g
            )));
        }
        validate_term_ref_fast(live, nodes, r.a, "named_ix.s")?;
        if !live.is_live_dict_ordinal(p_ord, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_ix.p ordinal {p_ord} 无效或已墓碑化"
            )));
        }
        validate_term_ref_fast(live, nodes, r.c, "named_ix.o")?;
    }
    for &g in named_registry.iter() {
        if !live.is_live_dict_id(g, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C named_registry graph {g:#x} 无效或已墓碑化"
            )));
        }
    }
    for r_res in reifier_ix.try_iter_all()? {
        let (tt_hash, reifier_id, graph_id) = r_res?;
        if !live.is_live_dict_id(reifier_id, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C reifier_ix({tt_hash:#x}) reifier {reifier_id:#x} 无效或已墓碑化"
            )));
        }
        if graph_id != DEFAULT_GRAPH && !live.is_live_dict_id(graph_id, nodes)? {
            return Err(StorageError::Corruption(format!(
                "Stage C reifier_ix({tt_hash:#x}) graph {graph_id:#x} 无效或已墓碑化"
            )));
        }
    }
    Ok(())
}

/// 逐块校验单个 `.rci` 的 6 个分区数据块 CRC32 与升序合法性（零 `Vec` 累积）
pub(crate) fn verify_rci_all_blocks(
    path: &Path,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
) -> Result<(), StorageError> {
    let region = ColdRegion::open(path, read_mode, cache_max_bytes)?;
    let meta = read_and_validate_rcic_meta(&region)?;
    let len = region.len();
    let handle = Arc::new(ColdSegmentHandle::new(
        path.to_path_buf(),
        region,
        len,
        true,
        meta.super_gen,
        0,
        false,
    ));
    let ctr = Arc::new(AtomicU64::new(0));
    let (lo24, hi24) = (
        Rec24::new(0, 0, 0),
        Rec24::new(u64::MAX, u64::MAX, u64::MAX),
    );
    for kind in [SectionKind::Spo, SectionKind::Pos, SectionKind::Osp] {
        let sec = ColdSection24::new(
            Arc::clone(&handle),
            meta.sections[kind as usize],
            Arc::clone(&ctr),
        );
        for item in sec.iter_range(lo24, hi24, false) {
            item?;
        }
    }
    let (lo32, hi32) = (
        Rec32::new(0, 0, 0, 0),
        Rec32::new(u64::MAX, u64::MAX, u64::MAX, u64::MAX),
    );
    for kind in [SectionKind::Gspo, SectionKind::Gosp, SectionKind::Gpos] {
        let sec = ColdSection32::new(
            Arc::clone(&handle),
            meta.sections[kind as usize],
            Arc::clone(&ctr),
        );
        for item in sec.iter_range(lo32, hi32, false) {
            item?;
        }
    }
    Ok(())
}

/// 逐块校验单个 `.rdi` 的 `FWD_DATA` 与 `STR_DATA` 全部块 CRC32 与键序
pub(crate) fn verify_rdi_all_blocks(
    path: &Path,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
) -> Result<(), StorageError> {
    let run = FrozenDictRun::open_file(
        path,
        read_mode,
        cache_max_bytes,
        true,
        0,
        0,
        false,
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
    )?;
    let mut fc = run.fwd_cursor()?;
    while fc.next_entry()?.is_some() {}
    let mut sc = run.str_cursor()?;
    while sc.next_entry()?.is_some() {}
    Ok(())
}

/// 逐页校验 `nodes.dat` (`NODE v2`) 全部页 CRC、3B 页尾零填充与活跃槽载荷，并构建紧凑 `LiveNodeIndex`
pub(crate) fn verify_nodes_dat_full(
    dir: &Path,
    nodes: &NodeStore,
    expected_nodes_pages: u32,
    expected_next_ordinal: u32,
    expected_generation: u32,
) -> Result<LiveNodeIndex, StorageError> {
    let nodes_path = dir.join("nodes.dat");
    let next_ord = nodes.current_next_ordinal()? as usize;
    let dict_guard = nodes.lock_dict_freeze()?;
    let pages = PageStore::open_readonly_optional(&nodes_path, 0)?;
    let cnt = pages.page_count()?;
    if cnt < u64::from(expected_nodes_pages) {
        return Err(StorageError::Corruption(format!(
            "v8 nodes.dat 页数不足：{cnt} < {expected_nodes_pages}"
        )));
    }
    let page_ords = (cnt.saturating_sub(1) * SLOTS_PER_PAGE_V2) as usize;
    let mut live = LiveNodeIndex::with_hint(next_ord.max(page_ords));
    if cnt > 0 {
        let p0 = pages.read_page(0)?;
        if &p0[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + 4] != NODE_MAGIC {
            return Err(StorageError::Corruption(
                "v8 nodes.dat 页 0 魔数错误".into(),
            ));
        }
        let ver = u16::from_le_bytes(
            p0[PAGE_HEADER_SIZE + 4..PAGE_HEADER_SIZE + 6]
                .try_into()
                .unwrap(),
        );
        if ver != NodeSlotVersion::V2 as u16 {
            return Err(StorageError::Corruption(format!(
                "v8 nodes.dat 版本预期 2，实得 {ver}"
            )));
        }
        let hdr_next_ord = u32::from_le_bytes(
            p0[PAGE_HEADER_SIZE + 8..PAGE_HEADER_SIZE + 12]
                .try_into()
                .unwrap(),
        );
        let hdr_gen = u32::from_le_bytes(
            p0[PAGE_HEADER_SIZE + 12..PAGE_HEADER_SIZE + 16]
                .try_into()
                .unwrap(),
        );
        if hdr_next_ord < expected_next_ordinal || hdr_gen < expected_generation {
            return Err(StorageError::Corruption(format!(
                "v8 nodes.dat 页 0 ({hdr_next_ord}/{hdr_gen}) 小于 MANIFEST ({expected_next_ordinal}/{expected_generation})"
            )));
        }
        let rsz = NodeSlotVersion::V2.record_size();
        let data_end = PAGE_HEADER_SIZE + (SLOTS_PER_PAGE_V2 as usize) * rsz;
        for pid in 1..cnt {
            let page = pages.read_page(pid)?;
            NodeSlotVersion::V2.validate_page_trailer(&page[..])?;
            for (slot_idx, chunk) in page[PAGE_HEADER_SIZE..data_end]
                .chunks_exact(rsz)
                .enumerate()
            {
                let ord_u64 = (pid - 1) * SLOTS_PER_PAGE_V2 + (slot_idx as u64) + 1;
                let ordinal = u32::try_from(ord_u64).map_err(|_| {
                    StorageError::Corruption("v8 nodes.dat ordinal overflow".into())
                })?;
                if let Some(dec) = decode_slot(NodeSlotVersion::V2, ordinal, chunk)? {
                    if dec.flags & FLAG_TOMBSTONE == 0 {
                        NodeStore::validate_dict_entry_with_flags(
                            dec.id,
                            &dec.enc,
                            None,
                            nodes.inline_scalars(),
                            None,
                        )?;
                        live.set(ordinal, Some(dec.id));
                    } else {
                        live.set(ordinal, None);
                    }
                }
            }
        }
    }
    nodes.overlay_dirty_live_ordinals_locked(&dict_guard, &mut |ord, opt_id| {
        live.set(ord, opt_id);
    })?;
    Ok(live)
}

/// $O(1)$ 堆内存流式校验 `str_store.dat` (`RST8`) 全部帧 CRC32、UTF-8、前缀表与 SipHash 碰撞检查
pub(crate) fn verify_str_store_full(
    dir: &Path,
    salt: &TenantSalt,
    covered_str_len: u64,
) -> Result<(), StorageError> {
    verify_v8_str_store_streaming(&dir.join("str_store.dat"), salt, covered_str_len)
}

pub(crate) fn verify_manifest_segments_full(
    dir: &Path,
    manifest: &V8Manifest,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
) -> Result<(), StorageError> {
    for entry in &manifest.entries {
        let path = dir.join(&entry.file_name);
        match entry.kind {
            SegmentKind::ColdIx => verify_rci_all_blocks(&path, read_mode, cache_max_bytes)?,
            SegmentKind::ColdDel => {
                verify_cold_del_file_full(&path)?;
            }
            SegmentKind::ColdDict => verify_rdi_all_blocks(&path, read_mode, cache_max_bytes)?,
            SegmentKind::ColdTt => {
                let run = Arc::new(FrozenTtRun::open_file(
                    &path,
                    read_mode,
                    cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(AtomicU64::new(0)),
                )?);
                let mut c = run.cursor();
                while c.next_entry()?.is_some() {}
            }
            SegmentKind::ColdRix => {
                let run = Arc::new(FrozenRixRun::open_file(
                    &path,
                    read_mode,
                    cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                    Arc::new(AtomicU64::new(0)),
                    Arc::new(AtomicU64::new(0)),
                )?);
                let mut c = run.cursor();
                while c.next_entry()?.is_some() {}
            }
            SegmentKind::ColdDense => {
                let rds = Arc::new(ColdDenseSubjects::open_file(
                    &path,
                    read_mode,
                    cache_max_bytes,
                    true,
                    manifest.manifest_gen,
                    entry.seq,
                    false,
                )?);
                let mut c = rds.try_iter();
                while c.next_subject()?.is_some() {}
            }
        }
    }
    Ok(())
}

/// 校验打开中的 `v8` 组件全盘全块完整性与全快照引用闭合性
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_v8_opened_full(
    dir: &Path,
    salt: &TenantSalt,
    manifest: &V8Manifest,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    nodes: &NodeStore,
    default_ix: &TripleIndex,
    named_ix: &GraphIndexes,
    named_registry: &im::OrdSet<u64>,
    reifier_ix: &TieredReifierIndex,
) -> Result<(), StorageError> {
    read_and_verify_graphs_cow(
        dir,
        manifest.manifest_gen,
        manifest.graphs_page_count,
        manifest.graphs_crc32,
    )?;
    verify_manifest_segments_full(dir, manifest, read_mode, cache_max_bytes)?;
    verify_str_store_full(dir, salt, manifest.covered_str_len)?;
    let live = verify_nodes_dat_full(
        dir,
        nodes,
        manifest.nodes_pages,
        manifest.nodes_next_ordinal,
        manifest.nodes_generation,
    )?;
    validate_snapshot_references_fast(
        &live,
        nodes,
        default_ix,
        named_ix,
        named_registry,
        reifier_ix,
    )?;
    Ok(())
}

/// 读取当前 `superblock.dat` 最优 `v8` 槽位
pub(crate) fn read_active_superblock_v8(
    dir: &Path,
    tenant: u32,
) -> Result<SuperblockV8, StorageError> {
    let ps = PageStore::open_readonly(&dir.join("superblock.dat"))?;
    let mut best: Option<SuperblockV8> = None;
    for pid in 0..ps.page_count()?.min(2) {
        let Ok(page) = ps.read_page(pid) else {
            continue;
        };
        let body = &page[PAGE_HEADER_SIZE..];
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        if fmt != SUPER_FMT_VERSION_V8 {
            return Err(StorageError::Unsupported);
        }
        let sb = SuperblockV8::decode(body)?;
        if sb.tenant != tenant {
            return Err(StorageError::Corruption(format!(
                "v8 superblock tenant 不匹配：{} != {tenant}",
                sb.tenant
            )));
        }
        if best.is_none_or(|b| sb.generation > b.generation) {
            best = Some(sb);
        }
    }
    best.ok_or_else(|| StorageError::Corruption("no valid v8 superblock slot".into()))
}

/// `DiskDataset::verify_integrity()` 实现：全盘重读 Manifest、CoW 图目录、全部 SST 块 CRC、`nodes.dat`、`RST8` 与活跃快照引用
pub(crate) fn verify_v8_integrity(
    dir: &Path,
    tenant: u32,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    nodes: &NodeStore,
    snap: &crate::tx::mvcc::Snapshot,
) -> Result<(), StorageError> {
    let salt = tenant_salt(tenant);
    let salt_fp_bytes = crate::node::dict_cold::format::compute_salt_fingerprint(&salt);
    let salt_fp_lo = u64::from_le_bytes(salt_fp_bytes[0..8].try_into().unwrap());
    let sb = read_active_superblock_v8(dir, tenant)?;
    let manifest = read_and_verify_manifest(dir, &sb, salt_fp_lo)?;
    crate::v8::open::verify_v8_head_tail_prechecks(dir, &manifest)?;
    verify_v8_opened_full(
        dir,
        &salt,
        &manifest,
        read_mode,
        cache_max_bytes,
        nodes,
        &snap.default_ix,
        &snap.named_ix,
        &snap.named_registry,
        &snap.reifier_ix,
    )
}
