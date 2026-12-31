//! 通用复制存储原语（零 `raft` / `protobuf` / `slog` 依赖，供可插拔共识层 SPI 复用）。
//!
//! 本模块从既有 `rena_storage::raft` 中抽离出与特定共识库无关的纯存储复制能力：
//! - `apply`：WAL-op 批幂等状态机回放；
//! - `codec`：事务级 WAL-op 批二进制编解码；
//! - `snapshot`：`RFN8` / `RFNS` 物理目录快照打包、校验与安装（`install_snapshot_dir` / `pack_snapshot_dir`）。
//!
//! 既有 `#[cfg(feature = "raft")]` 下的 `rena_storage::raft::{apply, codec, snapshot}` 直接重导出本模块，
//! 保持单一规范类型且 100% 向后兼容。

#[path = "raft/apply.rs"]
pub mod apply;
#[path = "raft/codec.rs"]
pub mod codec;
#[path = "raft/snapshot.rs"]
pub mod snapshot;

pub use apply::{
    apply_txn_ops, apply_txn_ops_with_rix, apply_txn_ops_with_rix_and_txid, apply_txn_ops_with_txid,
};
pub use codec::{
    encode_noop_entry, encode_txn_entry, encode_txn_entry_v7, EntryKind, TxnEntryDecoder, TxnOps,
    KIND_CONF_CHANGE, KIND_NOOP, KIND_TXN_BATCH, KIND_TXN_BATCH_V7,
};
pub use snapshot::{
    install_snapshot_dir, pack_snapshot_dir, reset_wal_file, sync_dir, SNAPSHOT_FILES,
    SNAP_MANIFEST_FILE, SNAP_MANIFEST_TMP_FILE, SNAP_STAGE_DIR,
};

use std::path::Path;

use crate::error::StorageError;

/// 协议无关的集群复制日志条目（供 `backup` / 恢复管线与各共识引擎适配层解耦）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClusterLogEntry {
    pub index: u64,
    pub data: Vec<u8>,
}

/// 协议无关的集群复制日志读取与解码 SPI（零 `raft` / `protobuf` / `slog` 依赖）。
pub trait ClusterLogDecoder {
    /// 只读读取 `dir`（dataset 根目录）下持久化的硬提交日志索引（无日志或未提交返回 `0`）。
    fn read_hard_commit(&self, dir: &Path) -> Result<u64, StorageError>;
    /// 读取 `dir`（dataset 根目录）下集群增量段原始字节（文件缺席返回空 `Vec`）。
    fn read_segment_bytes(&self, dir: &Path) -> Result<Vec<u8>, StorageError>;
    /// 将原始增量段字节解码为按日志顺序排列的普通数据条目（遇 torn 尾截断，跳过非普通/空条目）。
    fn decode_entries(&self, segment: &[u8]) -> Result<Vec<ClusterLogEntry>, StorageError>;
}
