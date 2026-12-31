//! 批 BU（ADR-BU2）：raft entry ↔ 事务 WalOp 批编解码（方案 A' 事务级打包）。
//!
//! entry data 布局（深查 11 §四.2/§4.6 字节级定版）：
//! ```text
//! [kind:u8][txid:u64][op_count:u16][pad:5B]        ← RaftEntryHeader 16B
//! op_count × 帧：
//!   [op:u8][count:u16][payload_len:u32][payload]    ← 每帧 7B 头（entry 级承担 txid/crc）
//! ```
//! - kind = TxnBatch：帧 op ∈ {DictEntry, InsertBatch, RemoveBatch}；
//!   **Commit 隐式于 entry 边界**（entry 落 log 即整事务可见，apply 全有或全无
//!   ——单机 WAL「无 Commit 尾部事务整体丢弃」语义由 raft entry 边界免费提供）。
//! - kind = NoOp：任期首条空 entry（Figure 8 前任期提交确认）；payload 空。
//! - ConfChangeV2 的编码归 raft-rs 自身的 Entry 机制（context 字段），不经本 codec。
//!
//! DictEntry 帧 payload = `id:u64 + EncodedTerm 40B + text_len:u16 + text`（u16::MAX
//! 哨兵 = None，与单机 WAL 的 I3 消歧同语义）；Insert/Remove 帧 payload =
//! count × 28B QuadRec——载荷编码与单机 WAL 逐字节同源（仅去 txid/crc）。

use crate::wal::{
    QuadRec, WalOp, OP_DICT_ENTRY, OP_INSERT_BATCH, OP_REMOVE_BATCH, QUAD_PAYLOAD_SIZE,
};

/// entry 分类（RaftEntryHeader.kind）
pub const KIND_TXN_BATCH: u8 = 0;
pub const KIND_CONF_CHANGE: u8 = 1;
pub const KIND_NOOP: u8 = 2;
pub const KIND_TXN_BATCH_V7: u8 = 3;

/// RaftEntryHeader 固定长：kind(1) + txid(8) + op_count(2) + pad(5)
pub const ENTRY_HEADER_SIZE: usize = 16;

/// 单帧头长：op(1) + count(2) + payload_len(4)
const FRAME_HEADER_SIZE: usize = 7;

/// entry 分类（公开枚举形态）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    TxnBatch,
    ConfChange,
    NoOp,
    TxnBatchV7,
}

/// 解码产物：TxnBatch 的 (txid, ops)——ops 顺序 = 编码序（回放保序语义）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxnOps {
    pub txid: u64,
    pub ops: Vec<WalOp>,
}

/// 编码一个事务 entry（TxnBatch）。ops 须为「字典先行 + 保序拆批」形态
/// （与 DiskTx::commit 的 WAL 写序一致）；Commit/Checkpoint 不入帧
/// （隐式于 entry 边界 / checkpoint 联动截断承载）——混入即 Corruption 拒。
pub fn encode_txn_entry(txid: u64, ops: &[WalOp]) -> Result<Vec<u8>, &'static str> {
    encode_txn_entry_with_kind(KIND_TXN_BATCH, txid, ops)
}

/// 编码 `v7` 格式集群事务 entry（`KIND_TXN_BATCH_V7 = 3`）。
pub fn encode_txn_entry_v7(txid: u64, ops: &[WalOp]) -> Result<Vec<u8>, &'static str> {
    encode_txn_entry_with_kind(KIND_TXN_BATCH_V7, txid, ops)
}

fn encode_txn_entry_with_kind(kind: u8, txid: u64, ops: &[WalOp]) -> Result<Vec<u8>, &'static str> {
    for op in ops {
        if matches!(op, WalOp::Commit | WalOp::Checkpoint { .. }) {
            return Err("Commit/Checkpoint 不入 TxnBatch 帧（隐式于 entry 边界）");
        }
    }
    if ops.len() > u16::MAX as usize {
        return Err("事务 op 数超 u16 头上限");
    }
    let mut body = Vec::with_capacity(ENTRY_HEADER_SIZE + ops.len() * 48);
    body.push(kind);
    body.extend_from_slice(&txid.to_le_bytes());
    body.extend_from_slice(&(ops.len() as u16).to_le_bytes());
    body.extend_from_slice(&[0u8; 5]); // pad（前向兼容保留位）
    for op in ops {
        encode_frame(&mut body, op)?;
    }
    Ok(body)
}

/// 编码 NoOp entry（任期首条——前任期 entry 的间接提交确认，Raft §5.4.2）
pub fn encode_noop_entry() -> Vec<u8> {
    let mut body = Vec::with_capacity(ENTRY_HEADER_SIZE);
    body.push(KIND_NOOP);
    body.extend_from_slice(&0u64.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&[0u8; 5]);
    body
}

/// 单帧编码（与单机 Wal::append 载荷同源，去 txid/crc）
fn encode_frame(out: &mut Vec<u8>, op: &WalOp) -> Result<(), &'static str> {
    let mut payload = Vec::new();
    let code = match op {
        WalOp::GraphState { graph, exists } => {
            payload.extend_from_slice(&graph.to_le_bytes());
            payload.push(u8::from(*exists));
            crate::wal::OP_GRAPH_STATE
        }
        WalOp::InsertBatch(qs) => {
            encode_quads(&mut payload, qs);
            OP_INSERT_BATCH
        }
        WalOp::RemoveBatch(qs) => {
            encode_quads(&mut payload, qs);
            OP_REMOVE_BATCH
        }
        WalOp::DictEntry { id, encoded, text } => {
            payload.extend_from_slice(&id.to_le_bytes());
            payload.extend_from_slice(encoded);
            match text {
                None => payload.extend_from_slice(&u16::MAX.to_le_bytes()),
                Some(t) => {
                    let tb = t.as_bytes();
                    // 与单机 WAL 同约束：原文 ≥ u16::MAX 哨兵不可编码（IRI/字面量
                    // 实际不会达到）；编码侧硬报错，解码侧哨兵即 None
                    if tb.len() >= u16::MAX as usize {
                        return Err("DictEntry 原文超 u16 上限");
                    }
                    payload.extend_from_slice(&(tb.len() as u16).to_le_bytes());
                    payload.extend_from_slice(tb);
                }
            }
            OP_DICT_ENTRY
        }
        // Commit 隐式于 entry 边界；Checkpoint 在集群态由 checkpoint 联动截断承载
        //（raft.log 物理截断即单机 Checkpoint 记录的等价物）——两者已在
        // encode_txn_entry 入口拒收，此分支不可达
        WalOp::Commit | WalOp::Checkpoint { .. } => unreachable!("入口已拒"),
    };
    let count = match op {
        WalOp::InsertBatch(qs) | WalOp::RemoveBatch(qs) => {
            u16::try_from(qs.len()).map_err(|_| "quad 批数量超 u16 上限")?
        }
        _ => 1,
    };
    let plen = u32::try_from(payload.len()).map_err(|_| "帧载荷超 u32 上限")?;
    out.push(code);
    // count 沿用单机语义：批内 quad 计数（DictEntry 恒 1）
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&plen.to_le_bytes());
    out.extend_from_slice(&payload);
    Ok(())
}

fn encode_quads(out: &mut Vec<u8>, qs: &[QuadRec]) {
    for q in qs {
        let (g, s, p, o) = q;
        out.extend_from_slice(&g.to_le_bytes());
        out.extend_from_slice(&s.to_le_bytes());
        out.extend_from_slice(&p.to_le_bytes());
        out.extend_from_slice(&o.to_le_bytes());
    }
}

/// entry data 解码器（header 校验 + TxnBatch 帧解码，供 apply 路径）
pub struct TxnEntryDecoder;

impl TxnEntryDecoder {
    /// 入口：校验 header 并返回 (kind, txid, op_count)
    pub fn header(data: &[u8]) -> Result<(EntryKind, u64, usize), &'static str> {
        if data.len() < ENTRY_HEADER_SIZE {
            return Err("entry 短于 RaftEntryHeader");
        }
        if data[11..16] != [0u8; 5] {
            return Err("entry header 保留字节非零");
        }
        let kind = match data[0] {
            KIND_TXN_BATCH => EntryKind::TxnBatch,
            KIND_CONF_CHANGE => EntryKind::ConfChange,
            KIND_NOOP => EntryKind::NoOp,
            KIND_TXN_BATCH_V7 => EntryKind::TxnBatchV7,
            _ => return Err("未知 entry kind"),
        };
        let txid = u64::from_le_bytes(data[1..9].try_into().unwrap());
        let op_count = u16::from_le_bytes(data[9..11].try_into().unwrap()) as usize;
        Ok((kind, txid, op_count))
    }

    /// 逐帧迭代 TxnBatch / TxnBatchV7 ops；ConfChange/NoOp 禁带帧或多余尾字节
    pub fn decode_ops(data: &[u8]) -> Result<TxnOps, &'static str> {
        let (kind, txid, op_count) = Self::header(data)?;
        if matches!(kind, EntryKind::NoOp | EntryKind::ConfChange) {
            if op_count != 0 || data.len() != ENTRY_HEADER_SIZE {
                return Err("NoOp/ConfChange entry 不得携带帧或尾字节");
            }
            return Ok(TxnOps {
                txid,
                ops: Vec::new(),
            });
        }
        let mut ops = Vec::with_capacity(op_count.min(1024));
        let mut pos = ENTRY_HEADER_SIZE;
        for _ in 0..op_count {
            let hdr_end = pos
                .checked_add(FRAME_HEADER_SIZE)
                .ok_or("entry 帧头偏移溢出")?;
            if data.len() < hdr_end {
                return Err("entry 帧头截断");
            }
            let code = data[pos];
            let count = u16::from_le_bytes(data[pos + 1..pos + 3].try_into().unwrap()) as usize;
            let plen = u32::from_le_bytes(data[pos + 3..pos + 7].try_into().unwrap()) as usize;
            pos = hdr_end;
            let frame_end = pos.checked_add(plen).ok_or("entry 帧载荷长度溢出")?;
            if data.len() < frame_end {
                return Err("entry 帧载荷截断");
            }
            let payload = &data[pos..frame_end];
            pos = frame_end;
            let op = decode_frame(code, count, payload)?;
            ops.push(op);
        }
        if pos != data.len() {
            return Err("entry 存在未消费尾字节");
        }
        Ok(TxnOps { txid, ops })
    }
}

fn decode_frame(code: u8, count: usize, payload: &[u8]) -> Result<WalOp, &'static str> {
    match code {
        crate::wal::OP_GRAPH_STATE => {
            if count != 1 || payload.len() != 9 || payload[8] > 1 {
                return Err("invalid GraphState frame");
            }
            Ok(WalOp::GraphState {
                graph: u64::from_le_bytes(payload[..8].try_into().unwrap()),
                exists: payload[8] == 1,
            })
        }
        OP_INSERT_BATCH => Ok(WalOp::InsertBatch(decode_quads(payload, count)?)),
        OP_REMOVE_BATCH => Ok(WalOp::RemoveBatch(decode_quads(payload, count)?)),
        OP_DICT_ENTRY => {
            // id(8) + EncodedTerm(40) + text_len(2) + text
            if count != 1 {
                return Err("DictEntry 帧 count 必须为 1");
            }
            if payload.len() < 50 {
                return Err("DictEntry 帧载荷短于最小长");
            }
            let id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
            let mut encoded = [0u8; 40];
            encoded.copy_from_slice(&payload[8..48]);
            let text_len = u16::from_le_bytes(payload[48..50].try_into().unwrap()) as usize;
            let text = if text_len == u16::MAX as usize {
                if payload.len() != 50 {
                    return Err("DictEntry None 原文帧存在多余字节");
                }
                None
            } else {
                let expected = 50usize
                    .checked_add(text_len)
                    .ok_or("DictEntry 载荷长度溢出")?;
                if payload.len() != expected {
                    return Err("DictEntry 载荷长度与原文长度不符");
                }
                let s = std::str::from_utf8(&payload[50..expected])
                    .map_err(|_| "DictEntry 原文包含非法 UTF-8")?;
                Some(s.to_owned())
            };
            Ok(WalOp::DictEntry { id, encoded, text })
        }
        _ => Err("TxnBatch 帧出现非法 op 码（Commit/Checkpoint 须隐式）"),
    }
}

fn decode_quads(payload: &[u8], count: usize) -> Result<Vec<QuadRec>, &'static str> {
    let expected = count
        .checked_mul(QUAD_PAYLOAD_SIZE)
        .ok_or("quad 批载荷长度溢出")?;
    if payload.len() != expected {
        return Err("quad 批载荷长度与 count 不符");
    }
    let mut qs = Vec::with_capacity(count);
    for i in 0..count {
        let base = i * QUAD_PAYLOAD_SIZE;
        let g = u64::from_le_bytes(payload[base..base + 8].try_into().unwrap());
        let s = u64::from_le_bytes(payload[base + 8..base + 16].try_into().unwrap());
        let p = u32::from_le_bytes(payload[base + 16..base + 20].try_into().unwrap());
        let o = u64::from_le_bytes(payload[base + 20..base + 28].try_into().unwrap());
        qs.push((g, s, p, o));
    }
    Ok(qs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dict_op(id: u64, text: Option<&str>) -> WalOp {
        WalOp::DictEntry {
            id,
            encoded: [id as u8; 40],
            text: text.map(|s| s.to_string()),
        }
    }

    #[test]
    fn roundtrip_txn_entry() {
        let ops = vec![
            dict_op(7, Some("http://ex.example/a")),
            dict_op(8, None),
            WalOp::InsertBatch(vec![(0, 1, 2, 3), (0, 4, 5, 6)]),
            WalOp::RemoveBatch(vec![(9, 8, 7, 6)]),
        ];
        let entry = encode_txn_entry(42, &ops).expect("encode");
        let decoded = TxnEntryDecoder::decode_ops(&entry).expect("decode");
        assert_eq!(decoded.txid, 42);
        assert_eq!(decoded.ops, ops);
        // 头部形态：kind + txid + op_count；构造侧不变量 = 再编码全等
        //（手算字节长易错——text 长度等由全等断言覆盖）
        assert_eq!(entry[0], KIND_TXN_BATCH);
        assert_eq!(u16::from_le_bytes(entry[9..11].try_into().unwrap()), 4);
        assert_eq!(encode_txn_entry(42, &ops).unwrap(), entry);
    }

    #[test]
    fn roundtrip_noop() {
        let entry = encode_noop_entry();
        let (kind, txid, n) = TxnEntryDecoder::header(&entry).expect("header");
        assert!(matches!(kind, EntryKind::NoOp));
        assert_eq!((txid, n), (0, 0));
        let decoded = TxnEntryDecoder::decode_ops(&entry).expect("decode");
        assert!(decoded.ops.is_empty());
    }

    #[test]
    fn empty_text_dict_disambiguation() {
        // I3 消歧：Some("") 与 None 必须可区分（u16::MAX 哨兵）
        for (text, expect_none) in [(Some(""), false), (None, true)] {
            let ops = vec![WalOp::DictEntry {
                id: 1,
                encoded: [0; 40],
                text: text.map(|s| s.to_string()),
            }];
            let entry = encode_txn_entry(1, &ops).expect("encode");
            let decoded = TxnEntryDecoder::decode_ops(&entry).expect("decode");
            match &decoded.ops[0] {
                WalOp::DictEntry { text, .. } => {
                    assert_eq!(text.is_none(), expect_none);
                }
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn truncated_entry_rejected() {
        let ops = vec![WalOp::InsertBatch(vec![(0, 1, 2, 3)])];
        let entry = encode_txn_entry(5, &ops).expect("encode");
        for cut in [1usize, ENTRY_HEADER_SIZE, entry.len() - 1] {
            let r = TxnEntryDecoder::decode_ops(&entry[..cut]);
            assert!(r.is_err(), "cut={cut} 应被拒");
        }
    }

    #[test]
    fn commit_frame_rejected_on_encode() {
        // Commit/Checkpoint 混入 ops → 入口 Corruption 拒（隐式于 entry 边界）
        assert!(encode_txn_entry(1, &[WalOp::Commit]).is_err());
        assert!(encode_txn_entry(1, &[WalOp::Checkpoint { last_txid: 1 }]).is_err());
        // 解码侧：手造含 Commit 码的帧同样拒（防毒 entry）
        let mut entry = encode_txn_entry(1, &[]).expect("encode");
        entry.push(crate::wal::OP_COMMIT);
        entry.extend_from_slice(&0u16.to_le_bytes());
        entry.extend_from_slice(&0u32.to_le_bytes());
        entry[9..11].copy_from_slice(&1u16.to_le_bytes());
        assert!(TxnEntryDecoder::decode_ops(&entry).is_err());
    }

    #[test]
    fn roundtrip_txn_entry_v7_and_header_pad_checks() {
        let ops = vec![
            dict_op(7, Some("http://ex.example/v7")),
            WalOp::InsertBatch(vec![(0, 1, 2, 3)]),
        ];
        let mut entry = encode_txn_entry_v7(88, &ops).expect("encode v7");
        assert_eq!(entry[0], KIND_TXN_BATCH_V7);
        let (kind, txid, n) = TxnEntryDecoder::header(&entry).expect("header v7");
        assert_eq!(kind, EntryKind::TxnBatchV7);
        assert_eq!((txid, n), (88, 2));
        let decoded = TxnEntryDecoder::decode_ops(&entry).expect("decode v7");
        assert_eq!(decoded.txid, 88);
        assert_eq!(decoded.ops, ops);

        // Reserved pad byte != 0 must fail.
        entry[13] = 1;
        assert!(TxnEntryDecoder::header(&entry).is_err());
        entry[13] = 0;

        // Trailing bytes beyond op_count frames must fail.
        entry.push(0);
        assert!(TxnEntryDecoder::decode_ops(&entry).is_err());
    }

    #[test]
    fn dict_entry_exact_inner_frame_len_and_utf8_enforced() {
        // Construct DictEntry with text_len=0 but plen=51 (1 byte trailing inside frame).
        let mut bad = encode_txn_entry_v7(9, &[]).unwrap();
        bad[9..11].copy_from_slice(&1u16.to_le_bytes());
        bad.push(OP_DICT_ENTRY);
        bad.extend_from_slice(&1u16.to_le_bytes()); // count=1
        bad.extend_from_slice(&51u32.to_le_bytes()); // plen=51 != 50+0
        bad.extend_from_slice(&7u64.to_le_bytes());
        bad.extend_from_slice(&[0u8; 40]);
        bad.extend_from_slice(&0u16.to_le_bytes()); // text_len=0
        bad.push(b'x'); // trailing extra byte inside frame
        assert!(TxnEntryDecoder::decode_ops(&bad).is_err());

        // text_len=u16::MAX (None) with plen=51 must also fail.
        let mut bad_none = encode_txn_entry_v7(10, &[]).unwrap();
        bad_none[9..11].copy_from_slice(&1u16.to_le_bytes());
        bad_none.push(OP_DICT_ENTRY);
        bad_none.extend_from_slice(&1u16.to_le_bytes());
        bad_none.extend_from_slice(&51u32.to_le_bytes());
        bad_none.extend_from_slice(&7u64.to_le_bytes());
        bad_none.extend_from_slice(&[0u8; 40]);
        bad_none.extend_from_slice(&u16::MAX.to_le_bytes());
        bad_none.push(0);
        assert!(TxnEntryDecoder::decode_ops(&bad_none).is_err());

        // Invalid UTF-8 in DictEntry must fail instead of lossy replacement.
        let mut bad_utf8 = encode_txn_entry_v7(11, &[]).unwrap();
        bad_utf8[9..11].copy_from_slice(&1u16.to_le_bytes());
        bad_utf8.push(OP_DICT_ENTRY);
        bad_utf8.extend_from_slice(&1u16.to_le_bytes());
        bad_utf8.extend_from_slice(&51u32.to_le_bytes());
        bad_utf8.extend_from_slice(&7u64.to_le_bytes());
        bad_utf8.extend_from_slice(&[0u8; 40]);
        bad_utf8.extend_from_slice(&1u16.to_le_bytes());
        bad_utf8.push(0xFF);
        assert!(TxnEntryDecoder::decode_ops(&bad_utf8).is_err());

        // DictEntry with count != 1 must fail.
        let mut bad_count = encode_txn_entry_v7(12, &[]).unwrap();
        bad_count[9..11].copy_from_slice(&1u16.to_le_bytes());
        bad_count.push(OP_DICT_ENTRY);
        bad_count.extend_from_slice(&2u16.to_le_bytes());
        bad_count.extend_from_slice(&50u32.to_le_bytes());
        bad_count.extend_from_slice(&7u64.to_le_bytes());
        bad_count.extend_from_slice(&[0u8; 40]);
        bad_count.extend_from_slice(&u16::MAX.to_le_bytes());
        assert!(TxnEntryDecoder::decode_ops(&bad_count).is_err());
    }

    #[test]
    fn noop_with_payload_or_nonzero_op_count_rejected() {
        let mut n1 = encode_noop_entry();
        n1.push(0);
        assert!(TxnEntryDecoder::decode_ops(&n1).is_err());
        let mut n2 = encode_noop_entry();
        n2[9..11].copy_from_slice(&1u16.to_le_bytes());
        assert!(TxnEntryDecoder::decode_ops(&n2).is_err());
    }
}
