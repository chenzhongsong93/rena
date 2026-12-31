//! 批 BV（ADR-BV1~BV6）：备份恢复 PITR——在线快照备份 + 增量段恢复。
//!
//! 备份文件封套（零依赖手滚，与 RFNS 快照帧同风格）：
//! ```text
//! [magic:4 "RNBK"][version:u32=1][flags:u8][max_txid:u64][snap_len:u64]
//! [RFNS 快照字节（pack_snapshot_dir 产物逐字节复用）]
//! [增量段字节][总 crc:u32]   ← 覆盖 magic..增量段尾
//! ```
//! - flags bit0 = 增量段形态：0 = wal.log 单机 / 1 = raft.log 集群；
//!   高位保留位恢复时 fail-closed 拒（不静默忽略未知格式语义）。
//! - 增量段 = 备份时**原样字节拷贝至拷贝时的文件尾**（ADR-BV2：不要求闭合
//!   ——torn 尾由恢复侧既有解析语义容忍；未提交/超备份点事务由 txid 上界过滤）。
//!
//! 恢复产物 = **标准单机 dataset 目录**（12 快照文件 + wal.log）：
//! - 快照体经 `install_snapshot_dir` 影子安装（superblock last_ckpt = 快照代）；
//! - 增量段转写为 wal.log 记录流（单机段 = 解析后按 PITR 上界重编码；
//!   集群段 = raft entry 解码 → DictEntry→批→Commit 每事务重编码，ADR-BV6）
//!   ——`DiskDataset::open` 既有回放直收，向后兼容全部既有工具/后续可再开集群。
//!
//! 本模块只管字节：**max_txid 由调用方传入**（装配层知道精确值——单机 =
//! `DiskDataset::committed_txid`〔持 checkpoint_lock 读〕，集群 = 驱动线程内
//! `GroupShared.last_applied_txid`）。取值次序契约（ADR-BV2 正确性关键）：
//! 调用方**先读 max_txid、后拷贝增量段**——保证 txid ≤ max 的已提交事务
//! 要么在快照代、要么在增量段内（commit 先落 WAL/raft.log 再推进上界）。
//!
//! 本模块依赖协议无关的 `crate::cluster_core::{snapshot, codec, ClusterLogDecoder}`，
//! 单机 `RNBK` v2 备份与 PITR 恢复零 `raft`/`protobuf`/`slog` 依赖即可工作；
//! 启用 `feature = "raft"` 时 `backup_to_file` / `backup_to_file_v2` / `restore_from_file`
//! 自动委托给 `LegacyRaftLogDecoder` 保持 100% 向后兼容；未启用 `raft` 且未传入 decoder 时，
//! 遇到 `cluster_mode=true` 或 `FLAG_CLUSTER_SEGMENT` 返回 `StorageError::Unsupported`。

use crate::cluster_core::codec::{EntryKind, TxnEntryDecoder};
use crate::cluster_core::snapshot::{install_snapshot_dir, pack_snapshot_dir, reset_wal_file};
pub use crate::cluster_core::{ClusterLogDecoder, ClusterLogEntry};
use crate::error::StorageError;
#[cfg(feature = "raft")]
use crate::raft::{RAFT_DIR, RAFT_LOG_FILE, TRUNC_MAGIC, TRUNC_RECORD_SIZE};
use crate::wal::{Wal, WalOp};
use std::io::Write;
use std::path::Path;

/// 封套魔数
const BACKUP_MAGIC: &[u8; 4] = b"RNBK";
/// 封套版本：v1 兼容只读，v2 默认写出 41B 定长头
const BACKUP_VERSION_V1: u32 = 1;
const BACKUP_VERSION: u32 = 2;
/// flags bit0：增量段 = raft.log 集群形态（0 = wal.log 单机）
const FLAG_CLUSTER_SEGMENT: u8 = 1;
/// v1 定长头：magic(4) + version(4) + flags(1) + max_txid(8) + snap_len(8)
const HEADER_SIZE_V1: usize = 25;
/// v2 定长头：v1(25B) + committed_raft_index(8) + source_alloc_floor(8) = 41B
const HEADER_SIZE_V2: usize = 41;
#[cfg(test)]
const HEADER_SIZE: usize = HEADER_SIZE_V2;

/// 备份/恢复结果元数据（备份 = 封套面；恢复 = 实际恢复点，见 restore_from_file）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupInfo {
    /// 备份：封套头备份点；恢复：实际恢复到的逻辑事务上界 T_actual
    pub max_txid: u64,
    /// RFNS 快照体字节数
    pub snap_len: u64,
    /// 增量段字节数
    pub incr_len: u64,
}

/// 既有多节点 `raft 0.7.0` 日志解码器（仅 `feature = "raft"` 下编译）。
#[cfg(feature = "raft")]
#[derive(Debug, Default, Clone, Copy)]
pub struct LegacyRaftLogDecoder;

#[cfg(feature = "raft")]
impl ClusterLogDecoder for LegacyRaftLogDecoder {
    fn read_hard_commit(&self, dir: &Path) -> Result<u64, StorageError> {
        crate::raft::log_store::read_readonly_hard_commit(&dir.join(RAFT_DIR))
    }

    fn read_segment_bytes(&self, dir: &Path) -> Result<Vec<u8>, StorageError> {
        read_or_empty(&dir.join(RAFT_DIR).join(RAFT_LOG_FILE))
    }

    fn decode_entries(&self, segment: &[u8]) -> Result<Vec<ClusterLogEntry>, StorageError> {
        let raw_entries = decode_raft_entries(segment)?;
        let mut out = Vec::with_capacity(raw_entries.len());
        for e in raw_entries {
            if e.get_entry_type() == raft::eraftpb::EntryType::EntryNormal && !e.data.is_empty() {
                out.push(ClusterLogEntry {
                    index: e.index,
                    data: e.data.to_vec(),
                });
            }
        }
        Ok(out)
    }
}

fn default_decoder() -> Option<&'static dyn ClusterLogDecoder> {
    #[cfg(feature = "raft")]
    {
        Some(&LegacyRaftLogDecoder)
    }
    #[cfg(not(feature = "raft"))]
    {
        None
    }
}

/// 在线备份：dataset 目录 → RNBK v2 封套文件（自动提取超块 `alloc_floor` 与硬提交水位）。
pub fn backup_to_file(
    dir: &Path,
    out: &Path,
    cluster_mode: bool,
    max_txid: u64,
) -> Result<BackupInfo, StorageError> {
    backup_to_file_with_decoder(dir, out, cluster_mode, max_txid, default_decoder())
}

/// 在线备份通用入口：协议无关版本，`cluster_mode=false` 时传 `None` 即可。
pub fn backup_to_file_with_decoder(
    dir: &Path,
    out: &Path,
    cluster_mode: bool,
    max_txid: u64,
    decoder: Option<&dyn ClusterLogDecoder>,
) -> Result<BackupInfo, StorageError> {
    let (_sb_fmt, sb_last_ckpt, sb_alloc_floor) = if dir.join("superblock.dat").exists() {
        crate::disk::read_superblock_meta_readonly(dir)?
    } else {
        (7, 0, 0)
    };
    let committed_raft_index = if cluster_mode {
        let dec = decoder.ok_or(StorageError::Unsupported)?;
        dec.read_hard_commit(dir)?
    } else {
        0
    };
    backup_to_file_v2_with_decoder(
        dir,
        out,
        cluster_mode,
        max_txid,
        committed_raft_index,
        sb_alloc_floor.max(sb_last_ckpt).max(max_txid),
        decoder,
    )
}

/// 在线备份显式 v2 入口：允许调用方传入精确 `committed_raft_index` 与 `source_alloc_floor`
pub fn backup_to_file_v2(
    dir: &Path,
    out: &Path,
    cluster_mode: bool,
    max_txid: u64,
    committed_raft_index: u64,
    source_alloc_floor: u64,
) -> Result<BackupInfo, StorageError> {
    backup_to_file_v2_with_decoder(
        dir,
        out,
        cluster_mode,
        max_txid,
        committed_raft_index,
        source_alloc_floor,
        default_decoder(),
    )
}

/// 在线备份显式 v2 通用入口：允许传入协议无关的 `ClusterLogDecoder`（`cluster_mode=false` 时可传 `None`）。
pub fn backup_to_file_v2_with_decoder(
    dir: &Path,
    out: &Path,
    cluster_mode: bool,
    max_txid: u64,
    committed_raft_index: u64,
    source_alloc_floor: u64,
    decoder: Option<&dyn ClusterLogDecoder>,
) -> Result<BackupInfo, StorageError> {
    let dec = if cluster_mode {
        Some(decoder.ok_or(StorageError::Unsupported)?)
    } else {
        None
    };
    let snap = pack_snapshot_dir(dir)?;
    let incr = if let Some(dec) = dec {
        dec.read_segment_bytes(dir)?
    } else {
        read_or_empty(&dir.join("wal.log"))?
    };
    let mut obs_max_txid = 0u64;
    if !incr.is_empty() {
        if let Some(dec) = dec {
            for e in dec.decode_entries(&incr)? {
                if e.data.is_empty() {
                    continue;
                }
                if let Ok((kind, hdr_txid, _)) = TxnEntryDecoder::header(&e.data) {
                    if matches!(kind, EntryKind::TxnBatch | EntryKind::TxnBatchV7) {
                        obs_max_txid = obs_max_txid.max(hdr_txid);
                    }
                }
            }
        } else if let Ok((wal, txs, max_wal)) = Wal::open_readonly(&dir.join("wal.log")) {
            obs_max_txid = obs_max_txid
                .max(max_wal)
                .max(wal.recovered_allocation_floor());
            for (txid, _) in txs {
                obs_max_txid = obs_max_txid.max(txid);
            }
        }
    }
    let effective_floor = source_alloc_floor.max(max_txid).max(obs_max_txid);

    let mut buf = Vec::with_capacity(HEADER_SIZE_V2 + snap.len() + incr.len() + 4);
    buf.extend_from_slice(BACKUP_MAGIC);
    buf.extend_from_slice(&BACKUP_VERSION.to_le_bytes());
    buf.push(if cluster_mode {
        FLAG_CLUSTER_SEGMENT
    } else {
        0
    });
    buf.extend_from_slice(&max_txid.to_le_bytes());
    buf.extend_from_slice(&(snap.len() as u64).to_le_bytes());
    buf.extend_from_slice(&committed_raft_index.to_le_bytes());
    buf.extend_from_slice(&effective_floor.to_le_bytes());
    buf.extend_from_slice(&snap);
    buf.extend_from_slice(&incr);
    let crc = crc32fast::hash(&buf); // 覆盖 magic..增量段尾
    buf.extend_from_slice(&crc.to_le_bytes());
    // 影子协议：tmp 全量 durable 后 rename
    let mut tmp = out.as_os_str().to_os_string();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&buf)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, out)?;
    Ok(BackupInfo {
        max_txid,
        snap_len: snap.len() as u64,
        incr_len: incr.len() as u64,
    })
}

/// 恢复：RNBK v1/v2 封套 → 标准单机 dataset 目录（`DiskDataset::open` 可直开）。
///
/// 强制 `snap_base_txid <= T <= max_txid`，兼容 `EntryKind::TxnBatch | TxnBatchV7`，
/// 并在 `v7`/`v8` 下将 `alloc_floor` 推进至 `max(snap_alloc_floor, actual, T, source_alloc_floor, obs_max)`
/// 以消除 PITR 空洞造成的 txid 号洞复用。返回 `BackupInfo { max_txid: actual_restored_txid, .. }`。
pub fn restore_from_file(
    backup: &Path,
    dir: &Path,
    upto_txid: Option<u64>,
) -> Result<BackupInfo, StorageError> {
    restore_from_file_with_decoder(backup, dir, upto_txid, default_decoder())
}

/// 恢复通用入口：协议无关版本，恢复单机封套时可传 `None`，恢复集群封套时须传入对应 `ClusterLogDecoder`。
pub fn restore_from_file_with_decoder(
    backup: &Path,
    dir: &Path,
    upto_txid: Option<u64>,
    decoder: Option<&dyn ClusterLogDecoder>,
) -> Result<BackupInfo, StorageError> {
    let data = std::fs::read(backup)?;
    if data.len() < HEADER_SIZE_V1 + 4 || &data[..4] != BACKUP_MAGIC {
        return Err(StorageError::Corruption("备份封套 magic 非法/截断".into()));
    }
    let stored_crc = u32::from_le_bytes(data[data.len() - 4..].try_into().unwrap());
    if crc32fast::hash(&data[..data.len() - 4]) != stored_crc {
        return Err(StorageError::Corruption("备份封套总 crc 失配".into()));
    }
    let version = u32::from_le_bytes(data[4..8].try_into().unwrap());
    let (header_len, committed_raft_index, source_alloc_floor) = match version {
        BACKUP_VERSION => {
            if data.len() < HEADER_SIZE_V2 + 4 {
                return Err(StorageError::Corruption("备份封套 v2 头截断".into()));
            }
            let cri = u64::from_le_bytes(data[25..33].try_into().unwrap());
            let saf = u64::from_le_bytes(data[33..41].try_into().unwrap());
            (HEADER_SIZE_V2, cri, saf)
        }
        BACKUP_VERSION_V1 => (
            HEADER_SIZE_V1,
            0,
            u64::from_le_bytes(data[9..17].try_into().unwrap()),
        ),
        other => {
            return Err(StorageError::Corruption(format!(
                "备份封套版本不支持：{other}（本实现支持 v1/v2）"
            )));
        }
    };
    let flags = data[8];
    if flags & !FLAG_CLUSTER_SEGMENT != 0 {
        return Err(StorageError::Corruption(format!(
            "备份封套未知 flags：{flags:#04x}（保留位 fail-closed）"
        )));
    }
    let cluster_segment = flags & FLAG_CLUSTER_SEGMENT != 0;
    let max_txid = u64::from_le_bytes(data[9..17].try_into().unwrap());
    let snap_len = u64::from_le_bytes(data[17..25].try_into().unwrap()) as usize;
    let body_end = data.len() - 4;
    if snap_len > body_end - header_len {
        return Err(StorageError::Corruption("备份封套 snap_len 越界".into()));
    }
    let snap = &data[header_len..header_len + snap_len];
    let incr = &data[header_len + snap_len..body_end];
    let t = upto_txid.unwrap_or(max_txid);
    if t > max_txid {
        return Err(StorageError::Corruption(format!(
            "PITR 恢复点超过备份点：txid {t} > max_txid {max_txid}"
        )));
    }
    let cluster_decoder = if cluster_segment {
        Some(decoder.ok_or(StorageError::Unsupported)?)
    } else {
        None
    };
    // ① 快照安装 + wal 清空
    std::fs::create_dir_all(dir)?;
    install_snapshot_dir(dir, snap)?;
    reset_wal_file(dir)?;
    let (snap_fmt, snap_base_txid, snap_alloc_floor) =
        crate::disk::read_superblock_meta_readonly(dir)?;
    if t < snap_base_txid {
        return Err(StorageError::Corruption(format!(
            "PITR 恢复点早于快照基准：txid {t} < snap_base_txid {snap_base_txid}"
        )));
    }

    // ② 增量段转写
    let wal_path = dir.join("wal.log");
    let (actual_replayed_max, observed_max) = if !incr.is_empty() {
        if let Some(dec) = cluster_decoder {
            rewrite_cluster_segment(
                &wal_path,
                incr,
                t,
                snap_base_txid,
                committed_raft_index,
                dec,
            )?
        } else {
            rewrite_wal_segment(&wal_path, incr, t, snap_base_txid)?
        }
    } else {
        (0, 0)
    };
    let actual_restored_txid = snap_base_txid.max(actual_replayed_max);
    let new_alloc_floor = snap_alloc_floor
        .max(actual_restored_txid)
        .max(t)
        .max(source_alloc_floor)
        .max(observed_max);
    if snap_fmt >= 7 {
        crate::disk::update_v7_superblock_alloc_floor(dir, new_alloc_floor)?;
    }
    Ok(BackupInfo {
        max_txid: actual_restored_txid,
        snap_len: snap_len as u64,
        incr_len: incr.len() as u64,
    })
}

/// 单机增量段（wal.log 记录流）转写，返回 `(actual_replayed_max, observed_max)`
fn rewrite_wal_segment(
    wal_path: &Path,
    segment: &[u8],
    upto: u64,
    snap_base_txid: u64,
) -> Result<(u64, u64), StorageError> {
    std::fs::write(wal_path, segment)?;
    let (wal, txs, wal_max) = Wal::open(wal_path)?;
    let mut observed_max = wal_max.max(wal.recovered_allocation_floor());
    let mut actual_replayed_max = 0u64;
    wal.truncate()?;
    for (txid, ops) in &txs {
        observed_max = observed_max.max(*txid);
        if *txid > upto || *txid <= snap_base_txid {
            continue; // PITR 上界外或快照已有事务丢弃
        }
        for op in ops {
            wal.append(*txid, op)?;
        }
        wal.append(*txid, &WalOp::Commit)?;
        actual_replayed_max = actual_replayed_max.max(*txid);
    }
    wal.sync()?;
    Ok((actual_replayed_max, observed_max))
}

/// 集群增量段转写（支持 TxnBatch & TxnBatchV7；committed_raft_index > 0 限边界）
fn rewrite_cluster_segment(
    wal_path: &Path,
    segment: &[u8],
    upto: u64,
    snap_base_txid: u64,
    committed_raft_index: u64,
    decoder: &dyn ClusterLogDecoder,
) -> Result<(u64, u64), StorageError> {
    let entries = decoder.decode_entries(segment)?;
    let (wal, _txs, _max) = Wal::open(wal_path)?;
    let mut observed_max = 0u64;
    let mut actual_replayed_max = 0u64;
    for e in &entries {
        if e.data.is_empty() {
            continue;
        }
        let (kind, _, _) = TxnEntryDecoder::header(&e.data)
            .map_err(|err| StorageError::Corruption(format!("备份段 entry 头非法：{err}")))?;
        if !matches!(kind, EntryKind::TxnBatch | EntryKind::TxnBatchV7) {
            continue;
        }
        let txn = TxnEntryDecoder::decode_ops(&e.data)
            .map_err(|err| StorageError::Corruption(format!("备份段 entry 解码失败：{err}")))?;
        observed_max = observed_max.max(txn.txid);
        if committed_raft_index > 0 && e.index > committed_raft_index {
            continue;
        }
        if txn.txid > upto || txn.txid <= snap_base_txid {
            continue;
        }
        for op in &txn.ops {
            wal.append(txn.txid, op)?;
        }
        wal.append(txn.txid, &WalOp::Commit)?;
        actual_replayed_max = actual_replayed_max.max(txn.txid);
    }
    wal.sync()?;
    Ok((actual_replayed_max, observed_max))
}

/// raft.log 字节流 → Entry 收集（只读不物理截断——备份段是副本）。
/// RFMT 首记录校验；记录流 torn 尾（短读/crc 失配/解析失败）= 截断点，
/// 与 log_store::read_log_entries 同语义。
#[cfg(feature = "raft")]
fn decode_raft_entries(segment: &[u8]) -> Result<Vec<raft::eraftpb::Entry>, StorageError> {
    use protobuf::Message as _;
    if segment.len() < TRUNC_RECORD_SIZE || &segment[..4] != TRUNC_MAGIC {
        return Err(StorageError::Corruption(
            "raft 增量段缺 RFMT 截断元数据首记录".into(),
        ));
    }
    let crc = u32::from_le_bytes(segment[20..24].try_into().unwrap());
    if crc32fast::hash(&segment[..20]) != crc {
        return Err(StorageError::Corruption(
            "raft 增量段 RFMT 首记录 crc 失配".into(),
        ));
    }
    let mut entries = Vec::new();
    let mut pos = TRUNC_RECORD_SIZE;
    while pos + 8 <= segment.len() {
        let len = u32::from_le_bytes(segment[pos..pos + 4].try_into().unwrap()) as usize;
        let end = pos + 4 + len + 4;
        if end > segment.len() || len == 0 {
            break; // 短读 = torn write 截断点
        }
        let body = &segment[pos + 4..pos + 4 + len];
        let stored = u32::from_le_bytes(segment[pos + 4 + len..pos + 8 + len].try_into().unwrap());
        if crc32fast::hash(&segment[pos..pos + 4 + len]) != stored {
            break; // crc 失配 = 截断点
        }
        match raft::eraftpb::Entry::parse_from_bytes(body) {
            Ok(e) => entries.push(e),
            Err(_) => break,
        }
        pos = end;
    }
    Ok(entries)
}

/// 文件缺席 = 空段（快照体承载全部状态；如集群未开/单机 checkpoint 后 wal 恒空）
fn read_or_empty(path: &Path) -> Result<Vec<u8>, StorageError> {
    match std::fs::read(path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    //! 批 BV 单测（BV-001~007）：封套 roundtrip / crc 毒流 / PITR 中间点 /
    //! raft 段转写对拍（entry 序 → 恢复目录 → open = 逐事务一致）/ 空 wal 段 /
    //! 版本号与保留位拒绝。单机用例无需 raft feature；集群 raft 段用例在
    //! `--features raft` 下运行。

    use super::*;
    #[cfg(feature = "raft")]
    use crate::dataset::{Dataset, WriteTx};
    use crate::disk::DiskDataset;
    #[cfg(feature = "raft")]
    use crate::disk::DiskTx;
    #[cfg(feature = "raft")]
    use crate::raft::codec::{encode_noop_entry, encode_txn_entry};
    #[cfg(feature = "raft")]
    use crate::raft::RaftLogStore;
    #[cfg(feature = "raft")]
    use raft::eraftpb::Entry;
    use rena_rdf::term::{NamedNode, Term};
    use rena_rdf::Quad;

    fn nn(s: &str) -> Term {
        Term::NamedNode(NamedNode::new(s))
    }

    fn quad(s: &str, p: &str, o: &str) -> Quad {
        Quad {
            g: None,
            s: nn(s),
            p: NamedNode::new(p),
            o: nn(o),
        }
    }

    /// 全默认图扫描排序（内容比对稳定形态）
    fn scan_all(ds: &DiskDataset) -> Vec<String> {
        let mut v: Vec<String> = ds
            .debug_scan_default(None, None, None)
            .into_iter()
            .map(|q| format!("{:?} {:?} {:?}", q.s, q.p, q.o))
            .collect();
        v.sort();
        v
    }

    /// 集群态事务构造：真实 DiskTx export（字典/记录编码与生产同源）→ entry
    #[cfg(feature = "raft")]
    fn export_txn_entry(ds: &DiskDataset, quads: &[Quad], term: u64, index: u64) -> Entry {
        let mut tx = ds.begin_write().unwrap();
        for q in quads {
            tx.insert(q).unwrap();
        }
        let txid = ds.alloc_txid();
        let boxed: Box<DiskTx> = tx;
        let (ops, _ids) = boxed.export_txn_ops();
        let data = encode_txn_entry(txid, &ops).expect("encode entry");
        let mut e = Entry::default();
        e.set_term(term);
        e.set_index(index);
        e.set_data(data.into());
        e
    }

    /// 备用封套（改头重封 crc——版本/flags 拒绝测试的定点打击面）
    fn patch_and_reseal(bytes: &mut [u8]) {
        let n = bytes.len();
        let crc = crc32fast::hash(&bytes[..n - 4]).to_le_bytes();
        bytes[n - 4..].copy_from_slice(&crc);
    }

    // BV-001（W2 单机面）：封套 roundtrip——备份 → 恢复 → open 回放 =
    // 快照 + 增量段全部（3 事务）；恢复产物 committed_txid 与备份点一致
    #[test]
    fn bv_001_envelope_roundtrip_single_machine() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap();
        ds.debug_write_committed(&[quad("http://ex/s2", "http://ex/p", "http://ex/o2")])
            .unwrap();
        ds.debug_write_committed(&[quad("http://ex/s3", "http://ex/p", "http://ex/o3")])
            .unwrap();
        let max = ds.committed_txid();
        assert_eq!(max, 3, "txid 时序：A=1（checkpoint）B=2 C=3");

        let out = src.path().join("b.rnbk");
        let info = backup_to_file(src.path(), &out, false, max).unwrap();
        assert_eq!(info.max_txid, 3);
        assert!(info.snap_len > 0);
        assert!(info.incr_len > 0, "checkpoint 后两事务在增量段");

        let dst = tempfile::tempdir().unwrap();
        let rinfo = restore_from_file(&out, dst.path(), None).unwrap();
        assert_eq!(rinfo.max_txid, 3, "缺省恢复点 = 备份点");
        assert_eq!(rinfo.snap_len, info.snap_len);

        let ds2 = DiskDataset::open(dst.path(), 1).unwrap();
        assert_eq!(scan_all(&ds2).len(), 3, "A（快照）+B+C（增量段）");
        assert_eq!(ds2.committed_txid(), 3);
    }

    // BV-002（W3）：PITR——恢复到中间 txid = 恰含 ≤T 事务的时点状态；
    // 越备份点 fail-closed 拒
    #[test]
    fn bv_002_pitr_middle_point_filter() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap();
        ds.debug_write_committed(&[quad("http://ex/s2", "http://ex/p", "http://ex/o2")])
            .unwrap();
        let txid_b = ds.committed_txid();
        ds.debug_write_committed(&[quad("http://ex/s3", "http://ex/p", "http://ex/o3")])
            .unwrap();
        let max = ds.committed_txid();

        let out = src.path().join("b.rnbk");
        backup_to_file(src.path(), &out, false, max).unwrap();

        // 恢复到 B：A（快照）+B（增量段过滤保留），C 丢弃
        let dst = tempfile::tempdir().unwrap();
        let rinfo = restore_from_file(&out, dst.path(), Some(txid_b)).unwrap();
        assert_eq!(rinfo.max_txid, txid_b);
        let ds2 = DiskDataset::open(dst.path(), 1).unwrap();
        let got = scan_all(&ds2);
        assert_eq!(got.len(), 2, "恰含 ≤T 事务");
        assert!(got.iter().all(|s| !s.contains("o3")), "C（>T）被过滤");
        assert_eq!(ds2.committed_txid(), txid_b);

        // T 超备份点：拒绝（不静默收敛到 max）
        let dst2 = tempfile::tempdir().unwrap();
        assert!(restore_from_file(&out, dst2.path(), Some(max + 1)).is_err());
    }

    // BV-003：crc 毒流拒绝——翻字节/截断均拒（备份文件传输损坏防护）
    #[test]
    fn bv_003_corrupt_envelope_rejected() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap();
        ds.debug_write_committed(&[quad("http://ex/s2", "http://ex/p", "http://ex/o2")])
            .unwrap();
        let max = ds.committed_txid();
        let out = src.path().join("b.rnbk");
        backup_to_file(src.path(), &out, false, max).unwrap();
        let good = std::fs::read(&out).unwrap();

        // 翻快照区中段一字节 → 总 crc 失配
        let mut flipped = good.clone();
        flipped[HEADER_SIZE + 40] ^= 0xff;
        let bad1 = src.path().join("bad1.rnbk");
        std::fs::write(&bad1, &flipped).unwrap();
        let dst = tempfile::tempdir().unwrap();
        assert!(restore_from_file(&bad1, dst.path(), None).is_err());

        // 尾部截断 → crc/长度校验拒
        let bad2 = src.path().join("bad2.rnbk");
        std::fs::write(&bad2, &good[..good.len() - 10]).unwrap();
        assert!(restore_from_file(&bad2, dst.path(), None).is_err());

        // 增量段尾翻字节（crc 覆盖面边界验证）
        let mut flipped2 = good.clone();
        let last = flipped2.len() - 5; // 总 crc 前 1 字节 = 增量段尾
        flipped2[last] ^= 0x01;
        let bad3 = src.path().join("bad3.rnbk");
        std::fs::write(&bad3, &flipped2).unwrap();
        assert!(restore_from_file(&bad3, dst.path(), None).is_err());
    }

    // BV-004：版本号/魔数/保留 flags 拒绝（格式演进 fail-closed 不静默误读）
    #[test]
    fn bv_004_version_magic_flags_rejected() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        let max = ds.committed_txid();
        let out = src.path().join("b.rnbk");
        backup_to_file(src.path(), &out, false, max).unwrap();
        let good = std::fs::read(&out).unwrap();
        let dst = tempfile::tempdir().unwrap();

        // 非法版本 3（重封 crc 后定点打击版本检查；v1/v2 均合法）
        let mut v3 = good.clone();
        v3[4..8].copy_from_slice(&3u32.to_le_bytes());
        patch_and_reseal(&mut v3);
        let p = src.path().join("v3.rnbk");
        std::fs::write(&p, &v3).unwrap();
        assert!(restore_from_file(&p, dst.path(), None).is_err());

        // 未知保留 flags
        let mut f2 = good.clone();
        f2[8] = 0x02;
        patch_and_reseal(&mut f2);
        let p = src.path().join("f2.rnbk");
        std::fs::write(&p, &f2).unwrap();
        assert!(restore_from_file(&p, dst.path(), None).is_err());

        // 魔数非法（crc 不重封也该拒——magic 检查先于 crc）
        let mut m = good.clone();
        m[0..4].copy_from_slice(b"XXXX");
        let p = src.path().join("m.rnbk");
        std::fs::write(&p, &m).unwrap();
        assert!(restore_from_file(&p, dst.path(), None).is_err());
    }

    // BV-005（W2 边界）：空增量段——checkpoint 后立即备份（wal 恒空）→
    // 恢复 = 纯快照体，open 直收
    #[test]
    fn bv_005_empty_incremental_segment() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap(); // checkpoint 后 wal 截断 → 增量段空
        let max = ds.committed_txid();
        let out = src.path().join("b.rnbk");
        let info = backup_to_file(src.path(), &out, false, max).unwrap();
        assert_eq!(info.incr_len, 0);

        let dst = tempfile::tempdir().unwrap();
        restore_from_file(&out, dst.path(), None).unwrap();
        let ds2 = DiskDataset::open(dst.path(), 1).unwrap();
        assert_eq!(scan_all(&ds2).len(), 1);
        assert_eq!(ds2.committed_txid(), 1);
    }

    #[test]
    fn bv_000_cluster_without_decoder_returns_unsupported() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        let max = ds.committed_txid();
        let out = src.path().join("unsupported.rnbk");

        assert!(matches!(
            backup_to_file_with_decoder(src.path(), &out, true, max, None),
            Err(StorageError::Unsupported)
        ));
        assert!(matches!(
            backup_to_file_v2_with_decoder(src.path(), &out, true, max, 0, max, None),
            Err(StorageError::Unsupported)
        ));

        // 构造一个合法 CRC 的 FLAG_CLUSTER_SEGMENT 封套：无 decoder 时恢复须返回 Unsupported
        let snap = pack_snapshot_dir(src.path()).unwrap();
        let mut env = Vec::with_capacity(HEADER_SIZE_V2 + snap.len() + 4);
        env.extend_from_slice(BACKUP_MAGIC);
        env.extend_from_slice(&BACKUP_VERSION.to_le_bytes());
        env.push(FLAG_CLUSTER_SEGMENT);
        env.extend_from_slice(&max.to_le_bytes());
        env.extend_from_slice(&(snap.len() as u64).to_le_bytes());
        env.extend_from_slice(&0u64.to_le_bytes());
        env.extend_from_slice(&max.to_le_bytes());
        env.extend_from_slice(&snap);
        let crc = crc32fast::hash(&env);
        env.extend_from_slice(&crc.to_le_bytes());
        std::fs::write(&out, &env).unwrap();

        let dst = tempfile::tempdir().unwrap();
        assert!(matches!(
            restore_from_file_with_decoder(&out, dst.path(), None, None),
            Err(StorageError::Unsupported)
        ));
    }

    // BV-006（W4 缩影 + ADR-BV6 对拍）：集群 raft 段转写——entry 序 →
    // 恢复目录 → open 回放 = 逐事务一致。构造：快照 = A 后 checkpoint；
    // raft.log = NoOp + B + C 两 TxnBatch（**未 apply**——增量段承载快照点
    // 之后已提交事务的真实形态）；PITR T=B 只含 A+B。
    #[cfg(feature = "raft")]
    #[test]
    fn bv_006_raft_segment_rewrite_parity() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap(); // 快照代 = A 后（last_ckpt=1）

        // 集群增量段：RFMT + NoOp(idx1) + B(idx2) + C(idx3)——B/C 的 ops 经
        // 真实 DiskTx export（字典 TermId 与快照字典连续）
        let store = RaftLogStore::open(&src.path().join(RAFT_DIR), &[1, 2, 3]).unwrap();
        let mut e_noop = Entry::default();
        e_noop.set_term(1);
        e_noop.set_index(1);
        e_noop.set_data(encode_noop_entry().into());
        let e_b = export_txn_entry(
            &ds,
            &[quad("http://ex/s2", "http://ex/p", "http://ex/o2")],
            1,
            2,
        );
        let txid_b = TxnEntryDecoder::header(e_b.get_data()).unwrap().1;
        assert_eq!(txid_b, 2, "checkpoint 后 next_txid=2");
        let e_c = export_txn_entry(
            &ds,
            &[quad("http://ex/s3", "http://ex/p", "http://ex/o3")],
            1,
            3,
        );
        let txid_c = TxnEntryDecoder::header(e_c.get_data()).unwrap().1;
        store.append_entries(&[e_noop, e_b, e_c]).unwrap();

        let out = src.path().join("b.rnbk");
        let info = backup_to_file(src.path(), &out, true, txid_c).unwrap();
        assert!(info.incr_len > 0, "raft 段非空（RFMT + 3 entry）");

        // 全量恢复（T = max）：快照 A + 增量段 B/C（NoOp 无事务被跳过）
        let dst = tempfile::tempdir().unwrap();
        restore_from_file(&out, dst.path(), None).unwrap();
        let ds2 = DiskDataset::open(dst.path(), 1).unwrap();
        assert_eq!(scan_all(&ds2).len(), 3, "A + B + C 逐事务一致");
        assert_eq!(ds2.committed_txid(), txid_c);

        // PITR T=B：NoOp/C 过滤，只重写 B——状态 = A + B
        let dst2 = tempfile::tempdir().unwrap();
        restore_from_file(&out, dst2.path(), Some(txid_b)).unwrap();
        let ds3 = DiskDataset::open(dst2.path(), 1).unwrap();
        let got = scan_all(&ds3);
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|s| !s.contains("o3")));
        assert_eq!(ds3.committed_txid(), txid_b);
    }

    // BV-006b：torn 增量段尾容忍——raft 段尾撕裂字节 = 截断点（不 fail）
    #[cfg(feature = "raft")]
    #[test]
    fn bv_006b_raft_segment_torn_tail_tolerated() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap();
        let store = RaftLogStore::open(&src.path().join(RAFT_DIR), &[1]).unwrap();
        let e_b = export_txn_entry(
            &ds,
            &[quad("http://ex/s2", "http://ex/p", "http://ex/o2")],
            1,
            1,
        );
        let txid_b = TxnEntryDecoder::header(e_b.get_data()).unwrap().1;
        store.append_entries(&[e_b]).unwrap();

        // 撕裂 raft.log 尾部 2 字节（在线拷贝窗口的在途 append 缩影）
        let raft_log = src.path().join(RAFT_DIR).join(RAFT_LOG_FILE);
        let mut bytes = std::fs::read(&raft_log).unwrap();
        bytes.truncate(bytes.len() - 2);
        std::fs::write(&raft_log, &bytes).unwrap();

        let out = src.path().join("b.rnbk");
        backup_to_file(src.path(), &out, true, txid_b).unwrap();
        let dst = tempfile::tempdir().unwrap();
        // torn 尾 entry 丢弃（crc/短读截断），快照 + 0 个增量事务
        restore_from_file(&out, dst.path(), None).unwrap();
        let ds2 = DiskDataset::open(dst.path(), 1).unwrap();
        assert_eq!(scan_all(&ds2).len(), 1, "torn 尾 entry 整体丢弃");
    }

    // BV-007（#151）：RNBK v2 41B 头与 PITR 空洞保序（snap=100, committed=102, obs=103, T=101 -> actual=100, alloc_floor=103）与 v1 兼容读
    #[cfg(feature = "raft")]
    #[test]
    fn bv_007_rnbk_v2_pitr_hole_and_alloc_floor() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        ds.debug_write_committed(&[quad("http://ex/s1", "http://ex/p", "http://ex/o1")])
            .unwrap();
        ds.checkpoint().unwrap();
        // 模拟快照基准水位停留在 100
        crate::disk::update_v7_superblock_alloc_floor(src.path(), 100).unwrap();
        drop(ds);
        // 构造 snap_base_txid == 100 源库（用 DiskDataset 重开后再写 txid=102）
        // 直接把 superblock last_ckpt 与 alloc_floor 设为 100 并清 WAL 后重开：
        let src_snap100 = tempfile::tempdir().unwrap();
        {
            let ds0 = DiskDataset::open(src_snap100.path(), 1).unwrap();
            ds0.debug_write_committed(&[quad("http://ex/s100", "http://ex/p", "http://ex/o100")])
                .unwrap();
            ds0.calibrate_cluster_watermark(100);
            let mv = ds0.apply_cluster_txn(100, &[]);
            assert!(mv.is_ok());
            ds0.checkpoint().unwrap();
        }
        // 在 snapshot=100 后写入 Raft entry: idx=1(txid=102 committed), idx=2(txid=103 uncommitted obs)
        let store = RaftLogStore::open(&src_snap100.path().join(RAFT_DIR), &[1]).unwrap();
        let ds_open = DiskDataset::open(src_snap100.path(), 1).unwrap();
        let e102 = export_txn_entry(
            &ds_open,
            &[quad("http://ex/s102", "http://ex/p", "http://ex/o102")],
            1,
            1,
        );
        // export_txn_entry 会取 next_txid = 101，我们手写指定 txid=102 与 103 的 v7 raft entry
        let ops_102 = match TxnEntryDecoder::decode_ops(e102.get_data()) {
            Ok(t) => t.ops,
            Err(e) => panic!("{e}"),
        };
        let mut entry_102 = Entry::default();
        entry_102.set_term(1);
        entry_102.set_index(1);
        entry_102.set_data(
            crate::raft::encode_txn_entry_v7(102, &ops_102)
                .unwrap()
                .into(),
        );

        let e103 = export_txn_entry(
            &ds_open,
            &[quad("http://ex/s103", "http://ex/p", "http://ex/o103")],
            1,
            2,
        );
        let ops_103 = TxnEntryDecoder::decode_ops(e103.get_data()).unwrap().ops;
        let mut entry_103 = Entry::default();
        entry_103.set_term(1);
        entry_103.set_index(2);
        entry_103.set_data(
            crate::raft::encode_txn_entry_v7(103, &ops_103)
                .unwrap()
                .into(),
        );

        store.append_entries(&[entry_102, entry_103]).unwrap();
        let mut hs = raft::eraftpb::HardState::default();
        hs.set_term(1);
        hs.set_vote(1);
        hs.set_commit(1); // index 1 (txid=102) committed, index 2 (txid=103) uncommitted obs
        store.save_hard_state(hs).unwrap();
        drop(ds_open);
        drop(store);

        let out = src_snap100.path().join("v2.rnbk");
        backup_to_file_v2(src_snap100.path(), &out, true, 102, 1, 103).unwrap();
        let raw_rnbk = std::fs::read(&out).unwrap();
        assert_eq!(u32::from_le_bytes(raw_rnbk[4..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(raw_rnbk[25..33].try_into().unwrap()), 1);
        assert_eq!(
            u64::from_le_bytes(raw_rnbk[33..41].try_into().unwrap()),
            103
        );

        // PITR T=101（位于 snap=100 与 102 之间的空洞）：actual 仍为 100，但 alloc_floor=103
        let dst = tempfile::tempdir().unwrap();
        let info = restore_from_file(&out, dst.path(), Some(101)).unwrap();
        assert_eq!(info.max_txid, 100);
        let ds_restored = DiskDataset::open(dst.path(), 1).unwrap();
        assert_eq!(ds_restored.committed_txid(), 100);
        assert_eq!(ds_restored.alloc_floor(), 103);
        let mut tx_next = ds_restored.begin_write().unwrap();
        tx_next
            .insert(&Quad::triple(
                Term::NamedNode(NamedNode::new("http://ex/after")),
                NamedNode::new("http://ex/p"),
                Term::NamedNode(NamedNode::new("http://ex/v")),
            ))
            .unwrap();
        tx_next.commit().unwrap();
        let next_txid = ds_restored.committed_txid();
        assert_eq!(next_txid, 104, "禁止复用 PITR 空洞或未提交 obs 事务号");
        ds_restored.checkpoint().unwrap();

        // RNBK v1 只读兼容验证
        let snap_bytes = pack_snapshot_dir(dst.path()).unwrap();
        let mut v1 = Vec::new();
        v1.extend_from_slice(BACKUP_MAGIC);
        v1.extend_from_slice(&BACKUP_VERSION_V1.to_le_bytes());
        v1.push(0);
        v1.extend_from_slice(&ds_restored.committed_txid().to_le_bytes());
        v1.extend_from_slice(&(snap_bytes.len() as u64).to_le_bytes());
        v1.extend_from_slice(&snap_bytes);
        let crc = crc32fast::hash(&v1);
        v1.extend_from_slice(&crc.to_le_bytes());
        let p_v1 = src_snap100.path().join("legacy_v1.rnbk");
        std::fs::write(&p_v1, &v1).unwrap();
        let dst_v1 = tempfile::tempdir().unwrap();
        let info_v1 = restore_from_file(&p_v1, dst_v1.path(), None).unwrap();
        assert_eq!(info_v1.max_txid, 104);
    }
}
