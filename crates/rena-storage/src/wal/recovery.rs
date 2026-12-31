//! WAL 顺序解析与已提交流归组（崩溃恢复，ADR-A2）
//!
//! 解析规则：短读 / 未知 op / crc 不匹配 / UTF-8 损坏 → 立即停止并报告 valid_len
//! （该点即 torn write 截断点，由 Wal::open 物理截断）。
//! 归组规则：按到达顺序累积各 txid 的 ops 到待定区，遇 Commit 才把该 txid 的 ops
//! 推入已提交流（**未提交尾部事务整体丢弃**）；Checkpoint 记录出现时其 ≤ last_txid
//! 的待定/已提交事务状态已随索引页+superblock durable（checkpoint 先 sync 页再写
//! Checkpoint 记录），直接从回放流丢弃，避免无效重放。

use super::{
    CommittedTxs, QuadRec, WalOp, OP_CHECKPOINT, OP_COMMIT, OP_DICT_ENTRY, OP_INSERT_BATCH,
    OP_REMOVE_BATCH, QUAD_PAYLOAD_SIZE, RECORD_HEADER_SIZE,
};
use crate::error::StorageError;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::Path;

/// 打开并顺序解析 wal.log。
/// 返回 (File, 已提交流(按 Commit 到达序), max_committed_txid, valid_len, max_observed_txid)
pub(super) type ReplayResult = (File, CommittedTxs, u64, u64, u64);
pub(super) fn replay(path: &Path) -> Result<ReplayResult, StorageError> {
    replay_mode(path, false)
}

pub(super) fn replay_mode(path: &Path, readonly: bool) -> Result<ReplayResult, StorageError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(!readonly)
        .create(!readonly)
        .truncate(false) // 打开已存在 WAL 必须保留内容（重开恢复）
        .open(path)?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;

    let mut committed: CommittedTxs = Vec::new();
    let mut pending: CommittedTxs = Vec::new(); // 待定区，按到达序
    let mut max_committed = 0u64;
    let mut max_observed = 0u64;
    let mut off = 0usize;

    while let Some((txid, op, rec_len)) = parse_record(&buf[off..]) {
        // A complete non-Commit frame retains a persistent transaction identity.
        // Reusing it would let a later Commit publish its old orphan operations.
        // This is only the allocation floor, never a committed version/receipt.
        max_observed = max_observed.max(txid);
        match op {
            WalOp::Commit => {
                if let Some(pos) = pending.iter().position(|(t, _)| *t == txid) {
                    let (t, ops) = pending.remove(pos);
                    committed.push((t, ops));
                } else {
                    // 空写集 Commit 帧亦保留于 committed 流（PITR / 状态回放不遗漏空提交版本）
                    committed.push((txid, Vec::new()));
                }
                // 批 CA（ADR-CA2）：孤儿 Commit 也推进 max_committed——空写集
                // commit（幂等 re-insert 不产生 op）只写 Commit 记录，若忽略则
                // 重启后 max_committed 回退 → next_txid 复用已用 txid（持久
                // 坐标碰撞破口，钉扎/会话坐标跨进程同一性的前提）。推进只产生
                // gap 绝不 reuse = 安全方向；孤儿形态本即幂等无副作用（重复
                // 回放/截断窗口遗留），上界推进不改变任何数据回放语义。
                max_committed = max_committed.max(txid);
            }
            WalOp::Checkpoint { last_txid } => {
                // 页状态已 durable，≤ last_txid 的事务无需重放（重放也幂等，此处省功）
                pending.retain(|(t, _)| *t > last_txid);
                committed.retain(|(t, _)| *t > last_txid);
            }
            op => {
                // 同一 txid 的 ops 归并到同一待定条目（DictEntry* → InsertBatch 的到达序保持）
                if let Some((_, ops)) = pending.iter_mut().find(|(t, _)| *t == txid) {
                    ops.push(op);
                } else {
                    pending.push((txid, vec![op]));
                }
            }
        }
        off += rec_len;
    }

    Ok((file, committed, max_committed, off as u64, max_observed))
}

/// 解析单条记录；任何不完整/校验失败 → None（调用方视为截断点）
fn parse_record(buf: &[u8]) -> Option<(u64, WalOp, usize)> {
    if buf.len() < RECORD_HEADER_SIZE {
        return None; // 短读：头都不完整
    }
    let txid = u64::from_le_bytes(buf[..8].try_into().ok()?);
    let code = buf[8];
    let count = u16::from_le_bytes(buf[9..11].try_into().ok()?) as usize;

    // 先按 op 类型确定 payload 长度（DictEntry 变长，需先读内嵌 text_len）
    let payload_len = match code {
        OP_INSERT_BATCH | OP_REMOVE_BATCH => count.checked_mul(QUAD_PAYLOAD_SIZE)?,
        OP_COMMIT => 0,
        OP_CHECKPOINT => 8,
        super::OP_GRAPH_STATE => 9,
        OP_DICT_ENTRY => {
            const FIXED: usize = 8 + 40 + 2; // id + encoded + text_len
            if buf.len() < RECORD_HEADER_SIZE + FIXED {
                return None; // 短读：定长部分不完整
            }
            let text_len = u16::from_le_bytes(
                buf[RECORD_HEADER_SIZE + 48..RECORD_HEADER_SIZE + 50]
                    .try_into()
                    .ok()?,
            ) as usize;
            // I3：u16::MAX 为 None 哨兵（无原文字节），其余为实际原文长度
            if text_len == u16::MAX as usize {
                FIXED
            } else {
                FIXED + text_len
            }
        }
        _ => return None, // 未知 op：视为坏尾部起点（格式演进时不静默误读）
    };

    let total = RECORD_HEADER_SIZE + payload_len + 4;
    if buf.len() < total {
        return None; // 短读：payload 或 crc 不完整（torn write）
    }
    let body = &buf[..RECORD_HEADER_SIZE + payload_len];
    let stored_crc = u32::from_le_bytes(
        buf[RECORD_HEADER_SIZE + payload_len..total]
            .try_into()
            .ok()?,
    );
    if crc32fast::hash(body) != stored_crc {
        return None; // crc 不匹配：截断点
    }

    let payload = &buf[RECORD_HEADER_SIZE..RECORD_HEADER_SIZE + payload_len];
    let op = match code {
        super::OP_GRAPH_STATE => WalOp::GraphState {
            graph: u64::from_le_bytes(payload[..8].try_into().ok()?),
            exists: match payload[8] {
                0 => false,
                1 => true,
                _ => return None,
            },
        },
        OP_INSERT_BATCH => WalOp::InsertBatch(decode_quads(payload)),
        OP_REMOVE_BATCH => WalOp::RemoveBatch(decode_quads(payload)),
        OP_COMMIT => WalOp::Commit,
        OP_CHECKPOINT => WalOp::Checkpoint {
            last_txid: u64::from_le_bytes(payload[..8].try_into().ok()?),
        },
        OP_DICT_ENTRY => {
            let id = u64::from_le_bytes(payload[..8].try_into().ok()?);
            let encoded: [u8; 40] = payload[8..48].try_into().ok()?;
            let text_len = u16::from_le_bytes(payload[48..50].try_into().ok()?);
            // I3 哨兵对称解码：u16::MAX → None（inline 字面量自带原文）；
            // 其余为实际长度（含 0 = 空原文 Some("")，与 None 消歧）；UTF-8 损坏 → 截断点
            let text = if text_len == u16::MAX {
                None
            } else {
                Some(String::from_utf8(payload[50..].to_vec()).ok()?)
            };
            WalOp::DictEntry { id, encoded, text }
        }
        _ => unreachable!("未知 op 已在 payload_len 分支拦截"),
    };
    Some((txid, op, total))
}

/// 解码 count 条 28B quad 载荷（payload_len 已按 count×28 校验，chunks_exact 保证不越界）
fn decode_quads(payload: &[u8]) -> Vec<QuadRec> {
    payload
        .chunks_exact(QUAD_PAYLOAD_SIZE)
        .map(|c| {
            (
                u64::from_le_bytes(c[..8].try_into().unwrap()),
                u64::from_le_bytes(c[8..16].try_into().unwrap()),
                u32::from_le_bytes(c[16..20].try_into().unwrap()),
                u64::from_le_bytes(c[20..28].try_into().unwrap()),
            )
        })
        .collect()
}
