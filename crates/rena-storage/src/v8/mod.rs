//! `#194` `v8` 统一压缩权威 LSM 引擎与 `MANIFEST` 块级校验子系统

pub mod cold_del;
pub mod manifest;

#[cfg(not(target_arch = "wasm32"))]
pub mod checkpoint;
#[cfg(not(target_arch = "wasm32"))]
pub mod checkpoint_dict;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod checkpoint_ix;
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub mod legacy_fixture;
#[cfg(not(target_arch = "wasm32"))]
pub mod open;
#[cfg(not(target_arch = "wasm32"))]
pub mod verify;

use crate::error::StorageError;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::File;
#[cfg(not(target_arch = "wasm32"))]
use std::io::{Read, Seek, SeekFrom};
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;

pub const SUPER_FMT_VERSION_V7: u32 = 7;
pub const SUPER_FMT_VERSION_V8: u32 = 8;
pub const SUPERBLOCK_BODY_V8_LEN: usize = 96;
pub const MAX_V8_RUNS: usize = 4;
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) const DIGEST_WINDOW_BYTES: usize = 64 * 1024;

const SUPER_MAGIC: &[u8; 4] = b"RENA";

/// `#194` 打开时的存储校验强度模式（CLI `--storage-verify-on-open` / `RENA_STORAGE_VERIFY_ON_OPEN`）
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum VerifyOnOpenMode {
    /// 默认快速打开：校验 96B 超块、RMNF v1 整文件 CRC、CoW graphs_c、关键头尾 64 KiB 摘要与增量 WAL Delta，100M 目标 `<= 2.0s`
    #[default]
    Fast,
    /// 全量巡检：除 `Fast` 外逐块校验全部 `.rci/.rdi/.rtt/.rrx/.rds/.rcd` 数据块 CRC32、全页 `nodes.dat`、`RST8` 与全量 `Stage C`
    Full,
}

impl VerifyOnOpenMode {
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Self::Fast),
            "full" => Some(Self::Full),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fast => "fast",
            Self::Full => "full",
        }
    }
}

/// `#194` `v8` checkpoint 工作模式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) enum CheckpointMode {
    /// 增量检查点：保留受控前端基线段 (`0..=4`)，仅写出本轮新增/合并尾部并独立落盘 `cold_del`
    Incremental,
    /// 全量压缩：强制将全部 SST 归并收敛为每类至多 `1` 个无墓碑干净段
    FullCompact,
}

/// `#194` `v8` 诚实磁盘与冷层观测统计（`DiskDataset::v8_storage_stats()`）
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct V8StorageStats {
    pub storage_format: u32,
    pub nodes_version: u16,
    pub nodes_record_bytes: usize,
    pub manifest_gen: u64,
    pub manifest_seq: u64,
    pub last_ckpt_txid: u64,
    pub covered_str_len: u64,
    pub prefix_count: usize,
    pub manifest_verify_ms: u64,
    pub cold_ix_default_runs: usize,
    pub cold_ix_named_runs: usize,
    pub cold_dict_runs: usize,
    pub cold_del_count: usize,
    pub cold_dense_count: usize,
    pub total_disk_bytes: u64,
}

/// `v8` 96 字节超块槽位负载（兼容前 `72 B`：`magic..alloc_floor`）
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SuperblockV8 {
    pub fmt: u32,
    pub generation: u64,
    pub tenant: u32,
    pub last_ckpt: u64,
    pub alloc_floor: u64,
    pub manifest_gen: u64,
    pub manifest_seq: u64,
    pub manifest_crc32: u32,
    pub sb_flags: u32,
}

impl SuperblockV8 {
    pub fn encode(&self) -> [u8; SUPERBLOCK_BODY_V8_LEN] {
        let mut b = [0u8; SUPERBLOCK_BODY_V8_LEN];
        b[0..4].copy_from_slice(SUPER_MAGIC);
        b[4..8].copy_from_slice(&self.fmt.to_le_bytes());
        b[8..16].copy_from_slice(&self.generation.to_le_bytes());
        b[16..20].copy_from_slice(&self.tenant.to_le_bytes());
        b[20..28].copy_from_slice(&self.last_ckpt.to_le_bytes());
        // [28..64] 9 个 legacy 页计数字段在 v8 中恒填 0
        b[64..72].copy_from_slice(&self.alloc_floor.to_le_bytes());
        b[72..80].copy_from_slice(&self.manifest_gen.to_le_bytes());
        b[80..88].copy_from_slice(&self.manifest_seq.to_le_bytes());
        b[88..92].copy_from_slice(&self.manifest_crc32.to_le_bytes());
        b[92..96].copy_from_slice(&self.sb_flags.to_le_bytes());
        b
    }

    pub fn decode(body: &[u8]) -> Result<Self, StorageError> {
        if body.len() < SUPERBLOCK_BODY_V8_LEN {
            return Err(StorageError::Corruption(
                "v8 superblock 槽位长度不足 96B".into(),
            ));
        }
        if &body[0..4] != SUPER_MAGIC {
            return Err(StorageError::Corruption("superblock magic 不匹配".into()));
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        if fmt != SUPER_FMT_VERSION_V8 {
            return Err(StorageError::Corruption(format!(
                "v8 superblock fmt 预期 8，实得 {fmt}"
            )));
        }
        for i in 0..9 {
            let off = 28 + i * 4;
            let cnt = u32::from_le_bytes(body[off..off + 4].try_into().unwrap());
            if cnt != 0 {
                return Err(StorageError::Corruption(format!(
                    "v8 superblock legacy count[{i}] 必须为 0，实得 {cnt}"
                )));
            }
        }
        let sb_flags = u32::from_le_bytes(body[92..96].try_into().unwrap());
        if sb_flags != 0 {
            return Err(StorageError::Corruption(format!(
                "v8 superblock 非零保留标志 sb_flags={sb_flags:#x}"
            )));
        }
        Ok(Self {
            fmt,
            generation: u64::from_le_bytes(body[8..16].try_into().unwrap()),
            tenant: u32::from_le_bytes(body[16..20].try_into().unwrap()),
            last_ckpt: u64::from_le_bytes(body[20..28].try_into().unwrap()),
            alloc_floor: u64::from_le_bytes(body[64..72].try_into().unwrap()),
            manifest_gen: u64::from_le_bytes(body[72..80].try_into().unwrap()),
            manifest_seq: u64::from_le_bytes(body[80..88].try_into().unwrap()),
            manifest_crc32: u32::from_le_bytes(body[88..92].try_into().unwrap()),
            sb_flags,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn sync_dir(dir: &Path) -> Result<(), StorageError> {
    #[cfg(unix)]
    {
        File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// 用单份 64 KiB 堆缓冲 `O(1)` 计算 `path[0..covered_len]` 的 `(head_crc32, tail_crc32)`。
/// `covered_len == 0` 约定返回 `(0, 0)`；文件实际长度 `< covered_len` 立即报 `Corruption`。
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn compute_head_tail_64k_crc32(
    path: &Path,
    covered_len: u64,
) -> Result<(u32, u32), StorageError> {
    if covered_len == 0 {
        return Ok((0, 0));
    }
    let mut f = File::open(path)?;
    let actual_len = f.metadata()?.len();
    if actual_len < covered_len {
        return Err(StorageError::Corruption(format!(
            "文件 {} 实际长度 ({actual_len}) 小于 covered_len ({covered_len})",
            path.display()
        )));
    }
    let head_len = (covered_len as usize).min(DIGEST_WINDOW_BYTES);
    let mut buf = vec![0u8; head_len];
    f.seek(SeekFrom::Start(0))?;
    f.read_exact(&mut buf)?;
    let head_crc = crc32fast::hash(&buf);

    let tail_off = covered_len.saturating_sub(DIGEST_WINDOW_BYTES as u64);
    let tail_len = (covered_len - tail_off) as usize;
    buf.resize(tail_len, 0);
    f.seek(SeekFrom::Start(tail_off))?;
    f.read_exact(&mut buf)?;
    let tail_crc = crc32fast::hash(&buf);
    Ok((head_crc, tail_crc))
}

/// 读取 SST 段固定头切片 `[0..hdr_len]` 与末尾 `24B` Footer `[len-24..len]` 的 CRC32 双摘要
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn compute_segment_hdr_ftr_crc32(
    path: &Path,
    hdr_len: usize,
) -> Result<(u64, u32, u32), StorageError> {
    let mut f = File::open(path)?;
    let file_bytes = f.metadata()?.len();
    if file_bytes < (hdr_len + 24) as u64 {
        return Err(StorageError::Corruption(format!(
            "SST 段 {} 过短 ({file_bytes} B < {})",
            path.display(),
            hdr_len + 24
        )));
    }
    let mut hdr = vec![0u8; hdr_len];
    f.read_exact(&mut hdr)?;
    let hdr_crc = crc32fast::hash(&hdr);

    let mut ftr = [0u8; 24];
    f.seek(SeekFrom::Start(file_bytes - 24))?;
    f.read_exact(&mut ftr)?;
    let ftr_crc = crc32fast::hash(&ftr);
    Ok((file_bytes, hdr_crc, ftr_crc))
}
