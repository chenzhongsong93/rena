//! 批 BU（ADR-BU3）：快照 = 目录自包含（S1 兑现）。
//!
//! 打包单位 = checkpoint 产物（九索引 + nodes/str_store + superblock = 目录的
//! 全部持久文件，排除 wal.log/raft/ 子目录/rena-dataset.json/*.tmp——集群态
//! wal.log 恒空，raft 子目录随快照重置，均不属于状态机状态）。
//!
//! 帧格式（零依赖手滚——文件清单 + 逐文件长度前缀流）：
//! ```text
//! [magic:4 "RFNS"][file_count:u32]
//! file_count × [name_len:u16][name][file_len:u64][bytes][crc:u32]
//! [总 crc:u32]   ← 覆盖 magic..最后文件体
//! ```
//!
//! 安装路径（follower 收 InstallSnapshot）：逐文件 tmp durable → rename
//! （影子协议——半安装态 tmp 残留无害，重传整快照收敛；W1-W5 同构论证）。

use crate::error::StorageError;
use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE};
use rena_rdf::dict::term_id_type;
use rena_rdf::encoded::TAG_TRIPLE_TERM;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
#[cfg(feature = "raft")]
use std::path::PathBuf;

#[path = "snapshot_v8.rs"]
mod snapshot_v8;

const SNAPSHOT_MAGIC: &[u8; 4] = b"RFNS";
#[cfg(feature = "raft")]
const SNAP_MANIFEST_MAGIC: &[u8; 4] = b"RSNI";
#[cfg(feature = "raft")]
const SNAP_MANIFEST_VERSION: u32 = 1;

pub const SNAP_STAGE_DIR: &str = ".snap-install.stage";
pub const SNAP_MANIFEST_FILE: &str = ".snap-install.manifest";
pub const SNAP_MANIFEST_TMP_FILE: &str = ".snap-install.manifest.tmp";
#[cfg(feature = "raft")]
const RAFT_LOG_SNAP_TMP: &str = "raft.log.snap.tmp";
const WAL_SNAP_TMP: &str = "wal.log.snap.tmp";
const NODE_RECORD_SIZE: usize = 56;
const NODE_SLOTS_PER_PAGE: usize = (PAGE_SIZE - PAGE_HEADER_SIZE) / NODE_RECORD_SIZE;
const NODE_FLAG_TOMBSTONE: u64 = 1;

/// 目录元数据持久化（Unix `fsync(dir)`，Windows 依赖原子重命名不持目录锁）
pub fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// 状态机持久文件清单（checkpoint 产物全集；顺序 = 安装次序：
/// 索引与字典先行，superblock 最后——代际指针最后落位与 checkpoint 同纪律）
pub const SNAPSHOT_FILES: [&str; 15] = [
    "spo.dat",
    "pos.dat",
    "osp.dat",
    "gspo.dat",
    "gosp.dat",
    "ifa_out.dat",
    "ifa_in.dat",
    "edge_page.dat",
    "vertex_offset.dat",
    "nodes.dat",
    "str_store.dat",
    "graphs.dat",
    "tt.dat",
    "rix.dat",
    "superblock.dat",
];

/// 打包 dataset 目录 → 快照字节流（v8 动态打成 RFN8，v4..=v7 保持 RFNS）
pub fn pack_snapshot_dir(dir: &Path) -> Result<Vec<u8>, StorageError> {
    if let Some(sb) = snapshot_v8::detect_v8_superblock_in_dir(dir)? {
        return snapshot_v8::pack_v8_snapshot_dir(dir, &sb);
    }
    let mut buf = Vec::new();
    buf.extend_from_slice(SNAPSHOT_MAGIC);
    buf.extend_from_slice(&(SNAPSHOT_FILES.len() as u32).to_le_bytes());
    for name in SNAPSHOT_FILES {
        let path = dir.join(name);
        let bytes = std::fs::read(&path)
            .map_err(|e| StorageError::Corruption(format!("快照打包缺文件 {name}: {e}")))?;
        let nb = name.as_bytes();
        if nb.len() > u16::MAX as usize {
            return Err(StorageError::Corruption("快照文件名超长".into()));
        }
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(&bytes);
        let crc = crc32fast::hash(&bytes);
        buf.extend_from_slice(&crc.to_le_bytes());
    }
    let total = crc32fast::hash(&buf);
    buf.extend_from_slice(&total.to_le_bytes());
    Ok(buf)
}

type SnapshotStreamFiles<'a> = (usize, Vec<(&'static str, &'a [u8])>);

enum ParsedSnapStream<'a> {
    V1(SnapshotStreamFiles<'a>),
    V2(Vec<(String, &'a [u8])>),
}

#[cfg(feature = "raft")]
enum InstallManifestFiles {
    V1Fixed(usize),
    V2Dynamic(Vec<String>),
}

fn parse_any_snapshot_stream<'a>(data: &'a [u8]) -> Result<ParsedSnapStream<'a>, StorageError> {
    if data.len() >= 4 && &data[..4] == snapshot_v8::SNAPSHOT_V8_MAGIC {
        Ok(ParsedSnapStream::V2(snapshot_v8::parse_v8_snapshot_stream(
            data,
        )?))
    } else {
        Ok(ParsedSnapStream::V1(parse_and_validate_snapshot_stream(
            data,
        )?))
    }
}

fn parse_and_validate_snapshot_stream<'a>(
    data: &'a [u8],
) -> Result<SnapshotStreamFiles<'a>, StorageError> {
    if data.len() < 12 || &data[..4] != SNAPSHOT_MAGIC {
        return Err(StorageError::Corruption("快照流 magic 或长度非法".into()));
    }
    let body_end = data.len() - 4;
    let total = u32::from_le_bytes(data[body_end..].try_into().unwrap());
    if crc32fast::hash(&data[..body_end]) != total {
        return Err(StorageError::Corruption("快照流总 crc 失配".into()));
    }
    let file_count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if file_count != SNAPSHOT_FILES.len() && file_count != 13 && file_count != 12 {
        return Err(StorageError::Corruption(format!(
            "快照文件数不符：期望 {}/13/12 实得 {file_count}",
            SNAPSHOT_FILES.len()
        )));
    }
    let mut pos = 8usize;
    let mut parsed = Vec::with_capacity(file_count);
    let mut superblock_body: Option<&'a [u8]> = None;
    let mut nodes_body: Option<&'a [u8]> = None;
    for expect_name in SNAPSHOT_FILES.into_iter().filter(|name| match file_count {
        12 => *name != "graphs.dat" && *name != "tt.dat" && *name != "rix.dat",
        13 => *name != "tt.dat" && *name != "rix.dat",
        _ => true,
    }) {
        let len_end = pos
            .checked_add(2)
            .ok_or_else(|| StorageError::Corruption("快照流偏移溢出".into()))?;
        if len_end > body_end {
            return Err(StorageError::Corruption("快照流截断（文件名长）".into()));
        }
        let name_len = u16::from_le_bytes(data[pos..len_end].try_into().unwrap()) as usize;
        pos = len_end;
        let hdr_end = pos
            .checked_add(name_len)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| StorageError::Corruption("快照流文件名偏移溢出".into()))?;
        if hdr_end > body_end {
            return Err(StorageError::Corruption("快照流截断（文件头）".into()));
        }
        let name = std::str::from_utf8(&data[pos..pos + name_len])
            .map_err(|_| StorageError::Corruption("快照文件名非法 UTF-8".into()))?;
        pos += name_len;
        if name != expect_name {
            return Err(StorageError::Corruption(format!(
                "快照文件序不符：期望 {expect_name} 实得 {name}"
            )));
        }
        let file_len_u64 = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        let file_len = usize::try_from(file_len_u64)
            .map_err(|_| StorageError::Corruption("快照文件长度超平台上限".into()))?;
        pos += 8;
        let file_end = pos
            .checked_add(file_len)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| StorageError::Corruption("快照文件体偏移溢出".into()))?;
        if file_end > body_end {
            return Err(StorageError::Corruption("快照流截断（文件体）".into()));
        }
        let body = &data[pos..pos + file_len];
        pos += file_len;
        let crc = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if crc32fast::hash(body) != crc {
            return Err(StorageError::Corruption(format!(
                "快照文件 {expect_name} crc 失配"
            )));
        }
        if expect_name == "superblock.dat" {
            superblock_body = Some(body);
        } else if expect_name == "nodes.dat" {
            nodes_body = Some(body);
        }
        parsed.push((expect_name, body));
    }
    if pos != body_end || parsed.len() != file_count {
        return Err(StorageError::Corruption(
            "快照流包含未消费尾字节或文件数失配".into(),
        ));
    }
    if file_count < SNAPSHOT_FILES.len() {
        let sb = superblock_body
            .ok_or_else(|| StorageError::Corruption("旧版快照缺少 superblock.dat".into()))?;
        let fmt = inspect_superblock_format_slice(sb)?;
        if fmt >= 7 {
            return Err(StorageError::Corruption(
                "v7 快照缺少 tt.dat / rix.dat".into(),
            ));
        }
        let nodes =
            nodes_body.ok_or_else(|| StorageError::Corruption("旧版快照缺少 nodes.dat".into()))?;
        if nodes_slice_has_live_triple_term(nodes)? {
            return Err(StorageError::Corruption(
                "缺少 tt.dat 的快照包含活跃 TAG_TRIPLE_TERM 词典槽位".into(),
            ));
        }
    }
    Ok((file_count, parsed))
}

fn read_verified_page_slice<'a>(
    bytes: &'a [u8],
    pid: u64,
    name: &str,
) -> Result<&'a [u8], StorageError> {
    if !bytes.len().is_multiple_of(PAGE_SIZE) {
        return Err(StorageError::Corruption(format!(
            "快照 {name} 长度 {} 非整页",
            bytes.len()
        )));
    }
    let off = usize::try_from(pid)
        .ok()
        .and_then(|p| p.checked_mul(PAGE_SIZE))
        .ok_or_else(|| StorageError::Corruption("页号溢出".into()))?;
    let end = off
        .checked_add(PAGE_SIZE)
        .ok_or_else(|| StorageError::Corruption("页结束溢出".into()))?;
    if end > bytes.len() {
        return Err(StorageError::Corruption(format!(
            "快照 {name} 页 {pid} 越界"
        )));
    }
    let page = &bytes[off..end];
    let stored_id = u64::from_le_bytes(page[..8].try_into().unwrap());
    let stored_crc = u32::from_le_bytes(page[8..12].try_into().unwrap());
    if stored_id != pid {
        return Err(StorageError::Corruption(format!(
            "快照 {name} 页号错位 {stored_id} != {pid}"
        )));
    }
    if crc32fast::hash(&page[PAGE_HEADER_SIZE..]) != stored_crc {
        return Err(StorageError::Corruption(format!(
            "快照 {name} 页 {pid} checksum 不匹配"
        )));
    }
    Ok(&page[PAGE_HEADER_SIZE..])
}

fn inspect_superblock_format_slice(bytes: &[u8]) -> Result<u32, StorageError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(PAGE_SIZE) {
        return Err(StorageError::Corruption(
            "快照 superblock.dat 页长非法".into(),
        ));
    }
    let pc = (bytes.len() / PAGE_SIZE).min(2) as u64;
    let mut best: Option<(u64, u32)> = None;
    for pid in 0..pc {
        let Ok(body) = read_verified_page_slice(bytes, pid, "superblock.dat") else {
            continue;
        };
        if &body[..4] != b"RENA" {
            return Err(StorageError::Corruption(
                "快照 superblock magic 非法".into(),
            ));
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        let generation = u64::from_le_bytes(body[8..16].try_into().unwrap());
        if best.is_none_or(|(old, _)| generation > old) {
            best = Some((generation, fmt));
        }
    }
    best.map(|(_, fmt)| fmt)
        .ok_or_else(|| StorageError::Corruption("快照 superblock 无有效槽位".into()))
}

fn nodes_slice_has_live_triple_term(bytes: &[u8]) -> Result<bool, StorageError> {
    if !bytes.len().is_multiple_of(PAGE_SIZE) {
        return Err(StorageError::Corruption("快照 nodes.dat 页长非法".into()));
    }
    let pc = (bytes.len() / PAGE_SIZE) as u64;
    if pc >= 1 {
        let _ = read_verified_page_slice(bytes, 0, "nodes.dat")?;
    }
    for pid in 1..pc {
        let body = read_verified_page_slice(bytes, pid, "nodes.dat")?;
        for slot in body[..NODE_SLOTS_PER_PAGE * NODE_RECORD_SIZE].chunks_exact(NODE_RECORD_SIZE) {
            let id = u64::from_le_bytes(slot[0..8].try_into().unwrap());
            if id == 0 {
                continue;
            }
            let flags = u64::from_le_bytes(slot[8..16].try_into().unwrap());
            if flags & NODE_FLAG_TOMBSTONE != 0 {
                continue;
            }
            let enc_tag = slot[16];
            if enc_tag == TAG_TRIPLE_TERM || term_id_type(id) == TAG_TRIPLE_TERM {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn write_synced_file(path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
    let mut f = File::create(path)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    Ok(())
}

#[cfg(feature = "raft")]
fn encode_manifest(
    tenant: u32,
    snap_index: u64,
    snap_term: u64,
    hs: &raft::prelude::HardState,
    file_count: u32,
    raft_dir: &Path,
) -> Result<Vec<u8>, StorageError> {
    let raft_str = raft_dir
        .to_str()
        .ok_or_else(|| StorageError::Corruption("raft_dir 非合法 UTF-8 路径".into()))?;
    let rb = raft_str.as_bytes();
    let rb_len = u32::try_from(rb.len())
        .map_err(|_| StorageError::Corruption("raft_dir 路径过长".into()))?;
    let mut buf = Vec::with_capacity(60 + rb.len() + 4);
    buf.extend_from_slice(SNAP_MANIFEST_MAGIC);
    buf.extend_from_slice(&SNAP_MANIFEST_VERSION.to_le_bytes());
    buf.extend_from_slice(&tenant.to_le_bytes());
    buf.extend_from_slice(&snap_index.to_le_bytes());
    buf.extend_from_slice(&snap_term.to_le_bytes());
    buf.extend_from_slice(&hs.term.to_le_bytes());
    buf.extend_from_slice(&hs.vote.to_le_bytes());
    buf.extend_from_slice(&hs.commit.to_le_bytes());
    buf.extend_from_slice(&file_count.to_le_bytes());
    buf.extend_from_slice(&rb_len.to_le_bytes());
    buf.extend_from_slice(rb);
    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    Ok(buf)
}

#[cfg(feature = "raft")]
fn decode_manifest(
    bytes: &[u8],
) -> Result<
    (
        u32,
        u64,
        u64,
        raft::prelude::HardState,
        InstallManifestFiles,
        PathBuf,
    ),
    StorageError,
> {
    if bytes.len() < 64 || &bytes[..4] != SNAP_MANIFEST_MAGIC {
        return Err(StorageError::Corruption(
            "快照安装 manifest magic 或长度非法".into(),
        ));
    }
    let crc_off = bytes.len() - 4;
    let stored_crc = u32::from_le_bytes(bytes[crc_off..].try_into().unwrap());
    if crc32fast::hash(&bytes[..crc_off]) != stored_crc {
        return Err(StorageError::Corruption(
            "快照安装 manifest crc 失配".into(),
        ));
    }
    let ver = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
    let tenant = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let snap_index = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
    let snap_term = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
    let mut hs = raft::prelude::HardState::default();
    hs.set_term(u64::from_le_bytes(bytes[28..36].try_into().unwrap()));
    hs.set_vote(u64::from_le_bytes(bytes[36..44].try_into().unwrap()));
    hs.set_commit(u64::from_le_bytes(bytes[44..52].try_into().unwrap()));
    let file_count = u32::from_le_bytes(bytes[52..56].try_into().unwrap()) as usize;
    if ver == snapshot_v8::SNAP_MANIFEST_VERSION_V2 {
        let (raft_dir, names) =
            snapshot_v8::decode_manifest_v2_tail(bytes, 0, crc_off, file_count)?;
        return Ok((
            tenant,
            snap_index,
            snap_term,
            hs,
            InstallManifestFiles::V2Dynamic(names),
            raft_dir,
        ));
    }
    if ver != SNAP_MANIFEST_VERSION {
        return Err(StorageError::Corruption(format!(
            "不支持的 manifest 版本 {ver}"
        )));
    }
    if file_count != SNAPSHOT_FILES.len() && file_count != 13 && file_count != 12 {
        return Err(StorageError::Corruption(format!(
            "manifest 非法文件数 {file_count}"
        )));
    }
    let rb_len = u32::from_le_bytes(bytes[56..60].try_into().unwrap()) as usize;
    let rb_end = 60usize
        .checked_add(rb_len)
        .ok_or_else(|| StorageError::Corruption("manifest 路径长度溢出".into()))?;
    if rb_end != crc_off {
        return Err(StorageError::Corruption("manifest 长度失配".into()));
    }
    let raft_str = std::str::from_utf8(&bytes[60..rb_end])
        .map_err(|_| StorageError::Corruption("manifest raft_dir 非法 UTF-8".into()))?;
    Ok((
        tenant,
        snap_index,
        snap_term,
        hs,
        InstallManifestFiles::V1Fixed(file_count),
        PathBuf::from(raft_str),
    ))
}

#[cfg(feature = "raft")]
fn finish_stage4_dataset_and_wal_moves(
    dataset_dir: &Path,
    stage_dir: &Path,
    files: &InstallManifestFiles,
) -> Result<(), StorageError> {
    let wal_tmp = dataset_dir.join(WAL_SNAP_TMP);
    match files {
        InstallManifestFiles::V1Fixed(file_count) => {
            for name in SNAPSHOT_FILES.into_iter().filter(|name| match *file_count {
                12 => *name != "graphs.dat" && *name != "tt.dat" && *name != "rix.dat",
                13 => *name != "tt.dat" && *name != "rix.dat",
                _ => true,
            }) {
                let src = stage_dir.join(name);
                if src.exists() {
                    std::fs::rename(&src, dataset_dir.join(name))?;
                }
            }
            if *file_count < SNAPSHOT_FILES.len() {
                let _ = std::fs::remove_file(dataset_dir.join("tt.dat"));
                let _ = std::fs::remove_file(dataset_dir.join("rix.dat"));
            }
            if *file_count == 12 {
                let _ = std::fs::remove_file(dataset_dir.join("graphs.dat"));
            }
            if wal_tmp.exists() {
                std::fs::rename(&wal_tmp, dataset_dir.join("wal.log"))?;
            }
            let _ = std::fs::remove_file(dataset_dir.join("ckpt.intent"));
            let _ = std::fs::remove_file(dataset_dir.join("ckpt.intent.tmp"));
        }
        InstallManifestFiles::V2Dynamic(names) => {
            for name in names {
                let src = stage_dir.join(name);
                if src.exists() {
                    std::fs::rename(&src, dataset_dir.join(name))?;
                }
            }
            if wal_tmp.exists() {
                std::fs::rename(&wal_tmp, dataset_dir.join("wal.log"))?;
            }
            snapshot_v8::cleanup_post_install_v8(dataset_dir, names);
        }
    }
    Ok(())
}

/// Path A 启动前收敛未完成的 `.snap-install.manifest`（若在 Stage 4 中途崩溃）
#[cfg(feature = "raft")]
pub fn recover_pending_snapshot_install(dataset_dir: &Path) -> Result<bool, StorageError> {
    let manifest_path = dataset_dir.join(SNAP_MANIFEST_FILE);
    if !manifest_path.exists() {
        return Ok(false);
    }
    let bytes = std::fs::read(&manifest_path)?;
    let (_tenant, snap_index, snap_term, mut eff_hs, files, raft_dir) = decode_manifest(&bytes)?;
    eff_hs.set_commit(eff_hs.commit.max(snap_index));
    eff_hs.set_term(eff_hs.term.max(snap_term));
    let stage_dir = dataset_dir.join(SNAP_STAGE_DIR);
    finish_stage4_dataset_and_wal_moves(dataset_dir, &stage_dir, &files)?;
    crate::raft::log_store::write_hard_state_for_recovery(&raft_dir, &eff_hs)?;
    let raft_tmp = raft_dir.join(RAFT_LOG_SNAP_TMP);
    if raft_tmp.exists() {
        std::fs::rename(
            &raft_tmp,
            raft_dir.join(crate::raft::log_store::RAFT_LOG_FILE),
        )?;
    }
    sync_dir(dataset_dir)?;
    sync_dir(&raft_dir)?;
    let _ = std::fs::remove_file(&manifest_path);
    let _ = std::fs::remove_file(dataset_dir.join(SNAP_MANIFEST_TMP_FILE));
    let _ = std::fs::remove_dir_all(&stage_dir);
    sync_dir(dataset_dir)?;
    Ok(true)
}

/// 安装快照字节流 → dataset 目录（影子协议逐文件替换 + 尾同步，自动兼容 RFN8 / RFNS）
pub fn install_snapshot_dir(dir: &Path, data: &[u8]) -> Result<(), StorageError> {
    match parse_any_snapshot_stream(data)? {
        ParsedSnapStream::V1((_file_count, parsed)) => {
            for (name, body) in parsed {
                // 影子协议：tmp durable → rename（半安装残留 .tmp 无害——open 清理）
                let tmp = dir.join(format!("{name}.tmp"));
                write_synced_file(&tmp, body)?;
                std::fs::rename(&tmp, dir.join(name))?;
            }
            sync_dir(dir)?;
            Ok(())
        }
        ParsedSnapStream::V2(parsed) => snapshot_v8::install_v8_snapshot_dir(dir, &parsed),
    }
}

/// Path A Stage 1–5 原子安装快照并独占消费 snapshot 后缀 `raft.log`（含 `24B RFMT`）
///
/// - Stage 1：校验快照流，落入 `.snap-install.stage` 并写零字节 `wal.log`；
/// - Stage D：以只读 `DiskDataset::open_readonly` 校验证据一致后移入 `wal.log.snap.tmp` 与带 `24B RFMT` 的 `raft.log.snap.tmp`；
/// - Stage 3：`.snap-install.manifest.tmp -> sync -> rename(.snap-install.manifest)` 提交屏障；
/// - Stage 4：持 `RaftLogStore` 锁（若提供）重命名覆盖 dataset / WAL / `raft.log` 并对 `dataset_dir` 与 `raft_dir` 双目录 `fsync`；
/// - Stage 5：清理 `.snap-install.manifest` 与 `.snap-install.stage`。
#[cfg(feature = "raft")]
#[allow(clippy::too_many_arguments)]
pub fn install_snapshot_atomic_with_raft_log(
    dataset_dir: &Path,
    raft_dir: &Path,
    tenant: u32,
    data: &[u8],
    snap_index: u64,
    snap_term: u64,
    suffix_entries: &[raft::prelude::Entry],
    new_hs: Option<&raft::prelude::HardState>,
    store: Option<&crate::raft::log_store::RaftLogStore>,
) -> Result<(), StorageError> {
    if snap_index == 0 {
        return Err(StorageError::Corruption(
            "原子快照安装 snap_index 不得为 0".into(),
        ));
    }
    std::fs::create_dir_all(dataset_dir)?;
    std::fs::create_dir_all(raft_dir)?;
    let stream = parse_any_snapshot_stream(data)?;
    let files_manifest = match &stream {
        ParsedSnapStream::V1((fc, _)) => InstallManifestFiles::V1Fixed(*fc),
        ParsedSnapStream::V2(parsed) => {
            InstallManifestFiles::V2Dynamic(parsed.iter().map(|(n, _)| n.clone()).collect())
        }
    };

    let mut effective_hs = new_hs
        .cloned()
        .or_else(|| store.map(|s| s.hard_state()))
        .unwrap_or_default();
    effective_hs.set_commit(effective_hs.commit.max(snap_index));
    effective_hs.set_term(effective_hs.term.max(snap_term));

    // 校验后缀连续性（独占消费 snap_index 之后的 uncommitted 后缀，禁止后续重复 append_entries）
    let mut after: Vec<raft::prelude::Entry> = Vec::new();
    let mut expect_idx = snap_index
        .checked_add(1)
        .ok_or_else(|| StorageError::Corruption("snap_index 溢出".into()))?;
    for e in suffix_entries {
        if e.index <= snap_index {
            continue;
        }
        if e.index != expect_idx {
            return Err(StorageError::Corruption(format!(
                "Path A 快照后缀 index 不连续：期望 {expect_idx} 实得 {}",
                e.index
            )));
        }
        after.push(e.clone());
        expect_idx = expect_idx
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("后缀 index 溢出".into()))?;
    }

    let stage_dir = dataset_dir.join(SNAP_STAGE_DIR);
    if stage_dir.exists() {
        std::fs::remove_dir_all(&stage_dir)?;
    }
    std::fs::create_dir_all(&stage_dir)?;

    // Stage 1: 将快照文件与空 wal.log 写入 stage 目录
    match &stream {
        ParsedSnapStream::V1((_, parsed)) => {
            for (name, body) in parsed {
                write_synced_file(&stage_dir.join(name), body)?;
            }
        }
        ParsedSnapStream::V2(parsed) => {
            for (name, body) in parsed {
                write_synced_file(&stage_dir.join(name), body)?;
            }
        }
    }
    write_synced_file(&stage_dir.join("wal.log"), &[])?;
    sync_dir(&stage_dir)?;

    // Stage 2 / Stage D: 只读校验 staged snapshot 目录完整性后再移除临时 stage WAL
    {
        let _verified = crate::disk::DiskDataset::open_readonly(&stage_dir, tenant)?;
    }
    let _ = std::fs::remove_file(stage_dir.join("wal.log"));
    sync_dir(&stage_dir)?;

    // 准备 wal.log.snap.tmp 与带 24B RFMT 首记录 + 后缀的 raft.log.snap.tmp
    let wal_tmp = dataset_dir.join(WAL_SNAP_TMP);
    write_synced_file(&wal_tmp, &[])?;
    let raft_tmp = raft_dir.join(RAFT_LOG_SNAP_TMP);
    {
        let mut buf = crate::raft::log_store::encode_trunc_record((snap_term, snap_index));
        for e in &after {
            crate::raft::log_store::encode_log_record(&mut buf, e)?;
        }
        write_synced_file(&raft_tmp, &buf)?;
    }
    sync_dir(dataset_dir)?;
    sync_dir(raft_dir)?;

    // Stage 3: 写 .snap-install.manifest 提交屏障（含推进后的 HardState，确保恢复时 durable_trunc <= durable_commit）
    let manifest_bytes = match &files_manifest {
        InstallManifestFiles::V1Fixed(fc) => encode_manifest(
            tenant,
            snap_index,
            snap_term,
            &effective_hs,
            *fc as u32,
            raft_dir,
        )?,
        InstallManifestFiles::V2Dynamic(names) => snapshot_v8::encode_manifest_v2(
            tenant,
            snap_index,
            snap_term,
            &effective_hs,
            raft_dir,
            names,
        )?,
    };
    let manifest_tmp = dataset_dir.join(SNAP_MANIFEST_TMP_FILE);
    let manifest_path = dataset_dir.join(SNAP_MANIFEST_FILE);
    write_synced_file(&manifest_tmp, &manifest_bytes)?;
    std::fs::rename(&manifest_tmp, &manifest_path)?;
    sync_dir(dataset_dir)?;

    // Stage 4: 先推进 hard.dat 保证 durable_trunc <= durable_commit，再原子替换目标目录与 raft.log + 双目录 fsync
    if let Some(log_store) = store {
        log_store.install_staged_snapshot_log(
            snap_index,
            snap_term,
            &after,
            &raft_tmp,
            &effective_hs,
            || finish_stage4_dataset_and_wal_moves(dataset_dir, &stage_dir, &files_manifest),
        )?;
    } else {
        finish_stage4_dataset_and_wal_moves(dataset_dir, &stage_dir, &files_manifest)?;
        crate::raft::log_store::write_hard_state_for_recovery(raft_dir, &effective_hs)?;
        std::fs::rename(
            &raft_tmp,
            raft_dir.join(crate::raft::log_store::RAFT_LOG_FILE),
        )?;
    }
    sync_dir(dataset_dir)?;
    sync_dir(raft_dir)?;

    // Stage 5: 卸载 manifest 与 stage 目录
    let _ = std::fs::remove_file(&manifest_path);
    let _ = std::fs::remove_dir_all(&stage_dir);
    sync_dir(dataset_dir)?;
    Ok(())
}

/// 快照安装后重开 NodeStore 前的 wal.log 重置（集群态 wal 恒空——
/// 安装快照后旧 wal 若有残留会与新 checkpoint 代错位，截断保险）
pub fn reset_wal_file(dir: &Path) -> Result<(), StorageError> {
    let f = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(dir.join("wal.log"))?;
    f.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_install_roundtrip_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        // 造 12 个文件
        for (i, name) in SNAPSHOT_FILES.iter().enumerate() {
            std::fs::write(dir.path().join(name), format!("content-{i}").as_bytes()).unwrap();
        }
        std::fs::write(dir.path().join("wal.log"), b"stale").unwrap();
        let snap = pack_snapshot_dir(dir.path()).unwrap();
        // 安装到新目录
        let dir2 = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir2.path()).unwrap();
        install_snapshot_dir(dir2.path(), &snap).unwrap();
        for (i, name) in SNAPSHOT_FILES.iter().enumerate() {
            assert_eq!(
                std::fs::read(dir2.path().join(name)).unwrap(),
                format!("content-{i}").as_bytes()
            );
        }
        // 毒流拒绝：截断 / 翻字节
        assert!(install_snapshot_dir(dir2.path(), &snap[..snap.len() - 5]).is_err());
        let mut bad = snap.clone();
        bad[30] ^= 0xff;
        assert!(install_snapshot_dir(dir2.path(), &bad).is_err());
        // 缺文件打包拒绝
        std::fs::remove_file(dir.path().join("spo.dat")).unwrap();
        assert!(pack_snapshot_dir(dir.path()).is_err());
    }

    fn make_test_page(pid: u64, body_prefix: &[u8]) -> Vec<u8> {
        let mut page = vec![0u8; PAGE_SIZE];
        page[..8].copy_from_slice(&pid.to_le_bytes());
        let copy_len = body_prefix.len().min(PAGE_SIZE - PAGE_HEADER_SIZE);
        page[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + copy_len]
            .copy_from_slice(&body_prefix[..copy_len]);
        let crc = crc32fast::hash(&page[PAGE_HEADER_SIZE..]);
        page[8..12].copy_from_slice(&crc.to_le_bytes());
        page
    }

    fn pack_custom_entries_with_magic(magic: &[u8; 4], entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(magic);
        buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for (name, bytes) in entries {
            let nb = name.as_bytes();
            buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
            buf.extend_from_slice(nb);
            buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            buf.extend_from_slice(bytes);
            buf.extend_from_slice(&crc32fast::hash(bytes).to_le_bytes());
        }
        let total = crc32fast::hash(&buf);
        buf.extend_from_slice(&total.to_le_bytes());
        buf
    }

    fn pack_custom_entries(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        pack_custom_entries_with_magic(SNAPSHOT_MAGIC, entries)
    }

    #[test]
    fn install_snapshot_dir_rejects_v7_superblock_or_live_tt_slot_when_13_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut sb7 = vec![0u8; 64];
        sb7[..4].copy_from_slice(b"RENA");
        sb7[4..8].copy_from_slice(&7u32.to_le_bytes());
        sb7[8..16].copy_from_slice(&1u64.to_le_bytes());
        let sb7_page = make_test_page(0, &sb7);

        let entries13_v7: Vec<(&str, Vec<u8>)> = SNAPSHOT_FILES
            .into_iter()
            .filter(|n| *n != "tt.dat" && *n != "rix.dat")
            .map(|n| {
                let bytes = if n == "superblock.dat" {
                    sb7_page.clone()
                } else {
                    vec![0u8; PAGE_SIZE]
                };
                (n, bytes)
            })
            .collect();
        let stream_v7_13 = pack_custom_entries(&entries13_v7);
        assert!(install_snapshot_dir(dir.path(), &stream_v7_13).is_err());

        // v6 superblock but nodes.dat has a live TAG_TRIPLE_TERM slot without tt.dat -> rejected.
        let mut sb6 = vec![0u8; 64];
        sb6[..4].copy_from_slice(b"RENA");
        sb6[4..8].copy_from_slice(&6u32.to_le_bytes());
        sb6[8..16].copy_from_slice(&1u64.to_le_bytes());
        let sb6_page = make_test_page(0, &sb6);
        let nodes_hdr = make_test_page(0, b"RNOD");
        let mut slot_body = vec![0u8; NODE_RECORD_SIZE];
        let tt_id = rena_rdf::dict::make_dict_term_id(TAG_TRIPLE_TERM, 0, 1).unwrap();
        slot_body[0..8].copy_from_slice(&tt_id.to_le_bytes());
        slot_body[16] = TAG_TRIPLE_TERM;
        let mut nodes_p1 = make_test_page(1, &slot_body);
        nodes_p1.splice(0..0, nodes_hdr);
        let entries13_tt: Vec<(&str, Vec<u8>)> = SNAPSHOT_FILES
            .into_iter()
            .filter(|n| *n != "tt.dat" && *n != "rix.dat")
            .map(|n| {
                let bytes = match n {
                    "superblock.dat" => sb6_page.clone(),
                    "nodes.dat" => nodes_p1.clone(),
                    _ => vec![0u8; PAGE_SIZE],
                };
                (n, bytes)
            })
            .collect();
        let stream_tt_13 = pack_custom_entries(&entries13_tt);
        assert!(install_snapshot_dir(dir.path(), &stream_tt_13).is_err());
    }

    #[cfg(feature = "raft")]
    #[test]
    fn install_snapshot_atomic_stage_d_and_path_a_roundtrip() {
        let src = tempfile::tempdir().unwrap();
        let ds = crate::disk::DiskDataset::open(src.path(), 0).unwrap();
        {
            use crate::dataset::{Dataset, WriteTx};
            let mut tx = ds.begin_write().unwrap();
            let s = rena_rdf::Term::NamedNode(rena_rdf::NamedNode::new("urn:snap:s"));
            let p = rena_rdf::NamedNode::new("urn:snap:p");
            let o = rena_rdf::Term::Literal(rena_rdf::Literal {
                lexical: "42".into(),
                datatype: Some(rena_rdf::NamedNode::new(
                    "http://www.w3.org/2001/XMLSchema#integer",
                )),
                lang: None,
                dir: None,
            });
            tx.insert(&rena_rdf::Quad::triple(s, p, o)).unwrap();
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap();
        drop(ds);
        let snap = pack_snapshot_dir(src.path()).unwrap();

        // Corrupt a byte inside nodes.dat while recalculating CRCs so Stage D DiskDataset::open_readonly rejects it
        let dst = tempfile::tempdir().unwrap();
        let mut parsed_vec: Vec<(String, Vec<u8>)> = match parse_any_snapshot_stream(&snap).unwrap()
        {
            ParsedSnapStream::V1((_, v)) => v
                .into_iter()
                .map(|(n, b)| (n.to_string(), b.to_vec()))
                .collect(),
            ParsedSnapStream::V2(v) => v.into_iter().map(|(n, b)| (n, b.to_vec())).collect(),
        };
        parsed_vec[0].1[10] ^= 0xff;
        let bad_entries: Vec<(&str, Vec<u8>)> = parsed_vec
            .iter()
            .map(|(n, b)| (n.as_str(), b.clone()))
            .collect();
        let magic = if &snap[..4] == snapshot_v8::SNAPSHOT_V8_MAGIC {
            snapshot_v8::SNAPSHOT_V8_MAGIC
        } else {
            SNAPSHOT_MAGIC
        };
        let bad_snap = pack_custom_entries_with_magic(magic, &bad_entries);
        let raft_dir = dst.path().join("raft");
        assert!(install_snapshot_atomic_with_raft_log(
            dst.path(),
            &raft_dir,
            0,
            &bad_snap,
            100,
            5,
            &[],
            None,
            None,
        )
        .is_err());
        assert!(!dst.path().join("superblock.dat").exists());
        assert!(!dst.path().join(SNAP_MANIFEST_FILE).exists());

        // Valid Path A install with suffix entries [101, 102]
        let store = crate::raft::log_store::RaftLogStore::open(&raft_dir, &[1]).unwrap();
        let mut e101 = raft::prelude::Entry::default();
        e101.set_term(5);
        e101.set_index(101);
        e101.set_data(crate::raft::codec::encode_noop_entry().into());
        let mut e102 = raft::prelude::Entry::default();
        e102.set_term(5);
        e102.set_index(102);
        e102.set_data(crate::raft::codec::encode_noop_entry().into());

        // Non-contiguous suffix [102] for snap_index=100 must be rejected before Stage 3
        assert!(install_snapshot_atomic_with_raft_log(
            dst.path(),
            &raft_dir,
            0,
            &snap,
            100,
            5,
            &[e102.clone()],
            None,
            Some(&store),
        )
        .is_err());

        install_snapshot_atomic_with_raft_log(
            dst.path(),
            &raft_dir,
            0,
            &snap,
            100,
            5,
            &[e101.clone(), e102.clone()],
            None,
            Some(&store),
        )
        .unwrap();
        assert!(!dst.path().join(SNAP_MANIFEST_FILE).exists());
        assert!(!dst.path().join(SNAP_STAGE_DIR).exists());
        assert_eq!(store.first_index(), 101);
        assert_eq!(store.last_index(), 102);
        assert_eq!(raft::Storage::term(&store, 100).unwrap(), 5);
        assert!(store.hard_state().commit >= 100);
        assert!(store.hard_state().term >= 5);
        drop(store);

        // Cold reopen RaftLogStore verifies durable_trunc <= durable_commit and suffix [101, 102] survive
        let cold_store = crate::raft::log_store::RaftLogStore::open(&raft_dir, &[1]).unwrap();
        assert_eq!(cold_store.first_index(), 101);
        assert_eq!(cold_store.last_index(), 102);
        assert_eq!(raft::Storage::term(&cold_store, 100).unwrap(), 5);
        assert!(cold_store.hard_state().commit >= 100);
        assert!(cold_store.hard_state().term >= 5);
        drop(cold_store);

        let reopened_ds = crate::disk::DiskDataset::open_readonly(dst.path(), 0).unwrap();
        assert_eq!(reopened_ds.committed_txid(), 1);
        let log_raw = std::fs::read(raft_dir.join(crate::raft::log_store::RAFT_LOG_FILE)).unwrap();
        assert_eq!(&log_raw[..4], crate::raft::log_store::TRUNC_MAGIC);
    }
}
