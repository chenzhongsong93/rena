//! WAL：预写日志（ADR-A2 / 功能详设§3.5.7）
//!
//! 记录格式 `[txid:u64][op:u8][count:u16][payload][crc:u32]`，crc 覆盖 txid..payload 全部字节。
//! 提交流程次序（崩溃窗口防字典缺失）：DictEntry* → InsertBatch/RemoveBatch → Commit，
//! 回放时遇 Commit 才把该事务推入已提交流，无 Commit 的尾部事务整体丢弃。
//! torn write 语义：短读 / crc 不匹配即截断点，open 时物理截断坏尾部，后续写落在截断点之后。

pub mod recovery;

use crate::error::StorageError;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// 锁中毒统一映射（T2 惯例：poison → Corruption 走错误分层，禁止 unwrap 锁）
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

pub const OP_INSERT_BATCH: u8 = 1;
pub const OP_REMOVE_BATCH: u8 = 2;
pub const OP_COMMIT: u8 = 3;
pub const OP_DICT_ENTRY: u8 = 4;
pub const OP_CHECKPOINT: u8 = 5;
pub const OP_GRAPH_STATE: u8 = 6;

/// 一条 quad 的 WAL 载荷：g:u64（默认图 = DEFAULT_GRAPH 哨兵）| s:u64 | p_ord:u32 | o:u64 = 28B
pub const QUAD_PAYLOAD_SIZE: usize = 28;

/// WAL 记录头长：txid(8) + op(1) + count(2)
pub(crate) const RECORD_HEADER_SIZE: usize = 11;

/// 索引 quad 记录：(g, s, p_ord, o)，g = DEFAULT_GRAPH 哨兵表示默认图
pub type QuadRec = (u64, u64, u32, u64);

/// 已提交事务回放流：(txid, 该事务按到达序的 ops)
pub type CommittedTxs = Vec<(u64, Vec<WalOp>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WalOp {
    GraphState {
        graph: u64,
        exists: bool,
    },
    /// (g, s, p_ord, o) 批量插入
    InsertBatch(Vec<QuadRec>),
    RemoveBatch(Vec<QuadRec>),
    Commit,
    /// 字典新登记：TermId + EncodedTerm 40B + hash 变体原文（inline 字面量自带原文 → None）
    DictEntry {
        id: u64,
        encoded: [u8; 40],
        text: Option<String>,
    },
    Checkpoint {
        last_txid: u64,
    },
}

pub struct Wal {
    file: Mutex<Option<File>>,
    recovery_required: std::sync::atomic::AtomicBool,
    recovered_allocation_floor: u64,
    /// `#150` 实际执行的 `sync_data()` 次数（只读观测，验证组提交合批效果）
    sync_count: std::sync::atomic::AtomicU64,
    /// `#192` WAL 当前有效字节近似水位（供字节压力检查点触发）
    approx_bytes: std::sync::atomic::AtomicU64,
    #[cfg(feature = "owned-io-fault-tests")]
    path: std::path::PathBuf,
    #[cfg(feature = "owned-io-fault-tests")]
    io_fault: Mutex<Option<OwnedWalIoFault>>,
    #[cfg(feature = "owned-io-fault-tests")]
    io_observation: Mutex<Option<OwnedWalIoObservation>>,
}

impl Wal {
    pub fn open_readonly(path: &Path) -> Result<(Self, CommittedTxs, u64), StorageError> {
        if !path.exists() {
            return Ok((
                Self {
                    file: Mutex::new(None),
                    recovery_required: std::sync::atomic::AtomicBool::new(false),
                    recovered_allocation_floor: 0,
                    sync_count: std::sync::atomic::AtomicU64::new(0),
                    approx_bytes: std::sync::atomic::AtomicU64::new(0),
                    #[cfg(feature = "owned-io-fault-tests")]
                    path: path.to_path_buf(),
                    #[cfg(feature = "owned-io-fault-tests")]
                    io_fault: Mutex::new(None),
                    #[cfg(feature = "owned-io-fault-tests")]
                    io_observation: Mutex::new(None),
                },
                Vec::new(),
                0,
            ));
        }
        let (file, txs, max_txid, valid_len, max_observed) = recovery::replay_mode(path, true)?;
        Ok((
            Self {
                file: Mutex::new(Some(file)),
                recovery_required: std::sync::atomic::AtomicBool::new(false),
                recovered_allocation_floor: max_observed,
                sync_count: std::sync::atomic::AtomicU64::new(0),
                approx_bytes: std::sync::atomic::AtomicU64::new(valid_len),
                #[cfg(feature = "owned-io-fault-tests")]
                path: path.to_path_buf(),
                #[cfg(feature = "owned-io-fault-tests")]
                io_fault: Mutex::new(None),
                #[cfg(feature = "owned-io-fault-tests")]
                io_observation: Mutex::new(None),
            },
            txs,
            max_txid,
        ))
    }
    /// 打开并回放：返回（Wal, 已提交事务的有序回放流, max_committed_txid）；坏尾部物理截断
    pub fn open(path: &Path) -> Result<(Self, CommittedTxs, u64), StorageError> {
        let (mut file, txs, max_txid, valid_len, max_observed) = recovery::replay(path)?;
        file.set_len(valid_len)?; // torn write 物理截断（与 PageStore/StrStore 同策略）
        file.seek(SeekFrom::End(0))?; // 后续 append 落在截断点之后
        Ok((
            Self {
                file: Mutex::new(Some(file)),
                recovery_required: std::sync::atomic::AtomicBool::new(false),
                recovered_allocation_floor: max_observed,
                sync_count: std::sync::atomic::AtomicU64::new(0),
                approx_bytes: std::sync::atomic::AtomicU64::new(valid_len),
                #[cfg(feature = "owned-io-fault-tests")]
                path: path.to_path_buf(),
                #[cfg(feature = "owned-io-fault-tests")]
                io_fault: Mutex::new(None),
                #[cfg(feature = "owned-io-fault-tests")]
                io_observation: Mutex::new(None),
            },
            txs,
            max_txid,
        ))
    }

    /// 追加一条记录（不同步落盘；调用方在 Commit 后统一 sync）
    pub fn append(&self, txid: u64, op: &WalOp) -> Result<(), StorageError> {
        let mut rec = Vec::with_capacity(64);
        Self::encode_op_into(txid, op, &mut rec)?;
        self.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        if let Some(
            fault @ (OwnedWalIoFault::PartialNextRecord { prefix_bytes }
            | OwnedWalIoFault::PartialCommitRecord { prefix_bytes }),
        ) = self.take_fault(false, matches!(op, WalOp::Commit))?
        {
            return self.partial_write_actual_error(&rec, prefix_bytes, fault);
        }
        self.write_raw_buffer(&rec)
    }

    /// 零分配编码单条 WAL 记录并追加到 `out`（[txid:8][op:1][count:2][payload][crc:4]）
    pub fn encode_op_into(txid: u64, op: &WalOp, out: &mut Vec<u8>) -> Result<(), StorageError> {
        let start = out.len();
        out.extend_from_slice(&txid.to_le_bytes());
        let header_op_pos = out.len();
        out.extend_from_slice(&[0u8; 3]); // code(1) + count(2) 占位
        let (code, count): (u8, u16) = match op {
            WalOp::GraphState { graph, exists } => {
                out.extend_from_slice(&graph.to_le_bytes());
                out.push(u8::from(*exists));
                (OP_GRAPH_STATE, 1)
            }
            WalOp::InsertBatch(qs) => {
                if qs.len() > u16::MAX as usize {
                    return Err(StorageError::Corruption(
                        "单批 WAL 记录超过 u16 上限".into(),
                    ));
                }
                for q in qs {
                    encode_quad(out, q);
                }
                (OP_INSERT_BATCH, qs.len() as u16)
            }
            WalOp::RemoveBatch(qs) => {
                if qs.len() > u16::MAX as usize {
                    return Err(StorageError::Corruption(
                        "单批 WAL 记录超过 u16 上限".into(),
                    ));
                }
                for q in qs {
                    encode_quad(out, q);
                }
                (OP_REMOVE_BATCH, qs.len() as u16)
            }
            WalOp::Commit => (OP_COMMIT, 0),
            WalOp::DictEntry { id, encoded, text } => {
                out.extend_from_slice(&id.to_le_bytes());
                out.extend_from_slice(encoded);
                match text {
                    None => out.extend_from_slice(&u16::MAX.to_le_bytes()),
                    Some(t) => {
                        let tb = t.as_bytes();
                        if tb.len() >= u16::MAX as usize {
                            return Err(StorageError::Corruption(
                                "DictEntry 原文达到 u16::MAX 哨兵上限".into(),
                            ));
                        }
                        out.extend_from_slice(&(tb.len() as u16).to_le_bytes());
                        out.extend_from_slice(tb);
                    }
                }
                (OP_DICT_ENTRY, 1)
            }
            WalOp::Checkpoint { last_txid } => {
                out.extend_from_slice(&last_txid.to_le_bytes());
                (OP_CHECKPOINT, 0)
            }
        };
        out[header_op_pos] = code;
        out[header_op_pos + 1..header_op_pos + 3].copy_from_slice(&count.to_le_bytes());
        let crc = crc32fast::hash(&out[start..]);
        out.extend_from_slice(&crc.to_le_bytes());
        Ok(())
    }

    /// 零克隆编码切片级 InsertBatch/RemoveBatch（自动按 u16::MAX 切分）并追加到 `out`
    pub fn encode_quad_slice_into(txid: u64, is_insert: bool, qs: &[QuadRec], out: &mut Vec<u8>) {
        let code = if is_insert {
            OP_INSERT_BATCH
        } else {
            OP_REMOVE_BATCH
        };
        for chunk in qs.chunks(u16::MAX as usize) {
            let start = out.len();
            out.reserve(RECORD_HEADER_SIZE + chunk.len() * QUAD_PAYLOAD_SIZE + 4);
            out.extend_from_slice(&txid.to_le_bytes());
            out.push(code);
            out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
            for q in chunk {
                encode_quad(out, q);
            }
            let crc = crc32fast::hash(&out[start..]);
            out.extend_from_slice(&crc.to_le_bytes());
        }
    }

    /// 单锁单次系统调用写出已编码 WAL 记录批（仅在无故障注入模式直写整块）
    pub fn write_raw_buffer(&self, buf: &[u8]) -> Result<(), StorageError> {
        self.require_recovered()?;
        let result = lock(&self.file).and_then(|mut file| {
            self.require_recovered()?;
            let result = file
                .as_mut()
                .ok_or(StorageError::Unsupported)?
                .write_all(buf)
                .map_err(StorageError::from);
            if result.is_err() {
                self.mark_recovery_required();
            } else if !buf.is_empty() {
                self.approx_bytes
                    .fetch_add(buf.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            result
        });
        if result.is_err() {
            self.mark_recovery_required();
        }
        result
    }

    /// fsync 落盘
    pub fn sync(&self) -> Result<(), StorageError> {
        self.require_recovered()?;
        #[cfg(feature = "owned-io-fault-tests")]
        if self.take_fault(true, false)? == Some(OwnedWalIoFault::ActualWriteErrorBeforeSync) {
            return self.pre_sync_actual_write_error();
        }
        let result = lock(&self.file).and_then(|file| {
            self.require_recovered()?;
            let result = file
                .as_ref()
                .ok_or(StorageError::Unsupported)?
                .sync_data()
                .map_err(StorageError::from);
            if result.is_err() {
                self.mark_recovery_required();
            }
            result
        });
        if result.is_err() {
            self.mark_recovery_required();
        }
        result?;
        self.sync_count
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }

    /// `#150` 返回累计成功执行的 `Wal::sync()` 次数（只读观测）
    pub fn sync_count(&self) -> u64 {
        self.sync_count.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// `#192` 返回当前 WAL 有效写入近似字节长度（O(1) 无锁）
    pub fn approx_len(&self) -> u64 {
        self.approx_bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// checkpoint 后截断重建（保留文件句柄语义：set_len(0) + seek(0) + sync）
    pub fn truncate(&self) -> Result<(), StorageError> {
        self.require_recovered()?;
        let result = (|| {
            let mut guard = lock(&self.file)?;
            let f = guard.as_mut().ok_or(StorageError::Unsupported)?;
            self.require_recovered()?;
            let result = (|| {
                f.set_len(0)?;
                f.seek(SeekFrom::Start(0))?;
                f.sync_all()?;
                Ok(())
            })();
            if result.is_err() {
                self.mark_recovery_required();
            }
            result
        })();
        if result.is_err() {
            self.mark_recovery_required();
        } else {
            self.approx_bytes
                .store(0, std::sync::atomic::Ordering::Relaxed);
        }
        result
    }
}

/// quad 载荷编码：g:u64 | s:u64 | p_ord:u32 | o:u64 = 28B 小端
fn encode_quad(out: &mut Vec<u8>, (g, s, p, o): &QuadRec) {
    out.extend_from_slice(&g.to_le_bytes());
    out.extend_from_slice(&s.to_le_bytes());
    out.extend_from_slice(&p.to_le_bytes());
    out.extend_from_slice(&o.to_le_bytes());
}

/// Only THIS actual opened WAL has its handle temporarily replaced; the guard
/// always restores the exact original writable handle/cursor. No data is copied.
#[cfg(feature = "owned-io-fault-tests")]
pub(crate) struct OwnedReadOnlyWalGuard<'a> {
    wal: &'a Wal,
    original: Option<File>,
}
#[cfg(feature = "owned-io-fault-tests")]
impl Drop for OwnedReadOnlyWalGuard<'_> {
    fn drop(&mut self) {
        if let Some(original) = self.original.take() {
            match self.wal.file.lock() {
                Ok(mut file) => {
                    *file = Some(original);
                }
                Err(poisoned) => {
                    *poisoned.into_inner() = Some(original);
                }
            }
        }
    }
}
#[cfg(feature = "owned-io-fault-tests")]
impl Wal {
    pub(crate) fn owned_read_only_write_fault(
        &self,
    ) -> Result<OwnedReadOnlyWalGuard<'_>, StorageError> {
        let mut file = lock(&self.file)?;
        let mut readonly = File::open(&self.path)?;
        let cursor = file
            .as_mut()
            .ok_or(StorageError::Unsupported)?
            .stream_position()?;
        readonly.seek(SeekFrom::Start(cursor))?;
        let original = file.replace(readonly).ok_or(StorageError::Unsupported)?;
        Ok(OwnedReadOnlyWalGuard {
            wal: self,
            original: Some(original),
        })
    }
}

impl Wal {
    /// Any failed physical append/sync/truncate has an unknown persistence
    /// result. Only a new physical open and existing replay/torn-tail recovery
    /// may clear this owner state; no live caller can reset it.
    pub(crate) fn recovered_allocation_floor(&self) -> u64 {
        self.recovered_allocation_floor
    }
    pub(crate) fn require_recovered(&self) -> Result<(), StorageError> {
        if self
            .recovery_required
            .load(std::sync::atomic::Ordering::Acquire)
        {
            Err(StorageError::Corruption(
                "WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE".into(),
            ))
        } else {
            Ok(())
        }
    }
    pub(crate) fn mark_recovery_required(&self) {
        self.recovery_required
            .store(true, std::sync::atomic::Ordering::Release);
    }
}
pub(crate) struct WalPublicationGuard<'a> {
    wal: &'a Wal,
    completed: bool,
}
impl<'a> WalPublicationGuard<'a> {
    pub(crate) fn new(wal: &'a Wal) -> Self {
        Self {
            wal,
            completed: false,
        }
    }
    pub(crate) fn complete(&mut self) {
        self.completed = true;
    }
}
impl Drop for WalPublicationGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.wal.mark_recovery_required();
        }
    }
}

#[cfg(feature = "owned-io-fault-tests")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedWalIoFault {
    PartialNextRecord { prefix_bytes: usize },
    PartialCommitRecord { prefix_bytes: usize },
    ActualWriteErrorBeforeSync,
}
#[cfg(feature = "owned-io-fault-tests")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedWalIoObservation {
    pub stage: OwnedWalIoFault,
    pub actual_prefix_bytes: usize,
    pub io_kind: std::io::ErrorKind,
    pub actual_sync_called: bool,
}
#[cfg(feature = "owned-io-fault-tests")]
impl Wal {
    pub(crate) fn arm_io_fault(&self, fault: OwnedWalIoFault) -> Result<(), StorageError> {
        self.require_recovered()?;
        let mut slot = lock(&self.io_fault)?;
        if slot.is_some() {
            return Err(StorageError::WriteConflict);
        }
        *slot = Some(fault);
        Ok(())
    }
    pub(crate) fn io_observation(&self) -> Result<Option<OwnedWalIoObservation>, StorageError> {
        Ok(*lock(&self.io_observation)?)
    }
    /// 是否挂载了逐条记录级故障（`PartialNextRecord` / `PartialCommitRecord`）
    pub(crate) fn has_record_io_fault(&self) -> bool {
        self.io_fault.lock().ok().is_some_and(|slot| {
            matches!(
                *slot,
                Some(
                    OwnedWalIoFault::PartialNextRecord { .. }
                        | OwnedWalIoFault::PartialCommitRecord { .. }
                )
            )
        })
    }
    fn take_fault(
        &self,
        sync: bool,
        commit: bool,
    ) -> Result<Option<OwnedWalIoFault>, StorageError> {
        let mut slot = lock(&self.io_fault)?;
        let matches = matches!(
            (*slot, sync, commit),
            (Some(OwnedWalIoFault::ActualWriteErrorBeforeSync), true, _)
                | (Some(OwnedWalIoFault::PartialNextRecord { .. }), false, _)
                | (
                    Some(OwnedWalIoFault::PartialCommitRecord { .. }),
                    false,
                    true
                )
        );
        Ok(if matches { slot.take() } else { None })
    }
    fn actual_readonly_write_error(
        &self,
        offset: u64,
        bytes: &[u8],
    ) -> Result<std::io::Error, StorageError> {
        let mut readonly = File::open(&self.path)?;
        readonly.seek(SeekFrom::Start(offset))?;
        match readonly.write_all(bytes) {
            Err(error) => Ok(error),
            Ok(()) => Err(StorageError::Corruption(
                "DIAGNOSTIC_READONLY_WRITE_UNEXPECTED_SUCCESS".into(),
            )),
        }
    }
    fn partial_write_actual_error(
        &self,
        record: &[u8],
        requested: usize,
        stage: OwnedWalIoFault,
    ) -> Result<(), StorageError> {
        let mut guard = lock(&self.file)?;
        let file = guard.as_mut().ok_or(StorageError::Unsupported)?;
        self.require_recovered()?;
        let prefix = requested.max(1).min(record.len().saturating_sub(1));
        if let Err(error) = file
            .write_all(&record[..prefix])
            .and_then(|_| file.sync_all())
        {
            self.mark_recovery_required();
            return Err(StorageError::Io(error));
        }
        self.mark_recovery_required();
        let error = self.actual_readonly_write_error(file.stream_position()?, &record[prefix..])?;
        if let Ok(mut observed) = self.io_observation.lock() {
            *observed = Some(OwnedWalIoObservation {
                stage,
                actual_prefix_bytes: prefix,
                io_kind: error.kind(),
                actual_sync_called: true,
            });
        }
        Err(StorageError::Io(error))
    }
    fn pre_sync_actual_write_error(&self) -> Result<(), StorageError> {
        // Commit record is actually written. A real read-only write fails at
        // the pre-fsync boundary. This is NOT an fsync/hardware failure claim.
        let mut guard = lock(&self.file)?;
        let file = guard.as_mut().ok_or(StorageError::Unsupported)?;
        self.require_recovered()?;
        self.mark_recovery_required();
        let error = self.actual_readonly_write_error(file.stream_position()?, b"!")?;
        if let Ok(mut observed) = self.io_observation.lock() {
            *observed = Some(OwnedWalIoObservation {
                stage: OwnedWalIoFault::ActualWriteErrorBeforeSync,
                actual_prefix_bytes: 0,
                io_kind: error.kind(),
                actual_sync_called: false,
            });
        }
        Err(StorageError::Io(error))
    }
}

#[cfg(test)]
mod production_uncertainty_tests {
    use super::*;
    // Compiles without owned-io-fault-tests: exercise the ordinary production
    // append branch on a real read-only File. No simulated Io/error value.
    #[test]
    fn ordinary_actual_file_write_failure_requires_physical_reopen_without_diagnostic_feature() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal.log");
        let (wal, _, _) = Wal::open(&path).unwrap();
        *wal.file.lock().unwrap() = Some(File::open(&path).unwrap());
        assert!(matches!(
            wal.append(1, &WalOp::Commit),
            Err(StorageError::Io(_))
        ));
        for result in [wal.append(2, &WalOp::Commit), wal.sync(), wal.truncate()] {
            assert!(
                matches!(result,Err(StorageError::Corruption(ref code)) if code=="WAL_REOPEN_REQUIRED_AFTER_UNCERTAIN_WRITE")
            );
        }
        assert!(std::fs::read(&path).unwrap().is_empty());
        drop(wal);
        let (new, txs, max) = Wal::open(&path).unwrap();
        assert!(txs.is_empty() && max == 0);
        new.append(1, &WalOp::Commit).unwrap();
        new.sync().unwrap();
        drop(new);
        let (_, _, max) = Wal::open(&path).unwrap();
        assert_eq!(max, 1);
    }
}
