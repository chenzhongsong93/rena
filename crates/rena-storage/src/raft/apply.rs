//! 批 BU（ADR-BU2）：集群态 entry apply——WAL 回放路径公开单源。
//!
//! 单机 open 回放（disk.rs ② WAL 回放段）与本模块同一套 apply_insert/
//! apply_remove/replay_dict_entry——「双红利」之一：raft apply 函数 = WAL 回放器，
//! 在线 apply 与崩溃恢复共享幂等语义（同 enc 同 id → Ok，重复回放安全）。

use crate::error::StorageError;
use crate::index::DEFAULT_GRAPH;
use crate::node::RixOpV7;
use crate::tx::mvcc::Snapshot;
use crate::wal::WalOp;
use rena_rdf::dict::{is_dict_term_id, term_id_ordinal, term_id_type};
use rena_rdf::encoded::{EncodedTerm, TAG_TRIPLE_TERM};
use rena_rdf::Term;

const RDFS_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

/// 将一个事务的 WalOp 序列应用到内存快照（向后兼容旧签名，不指定 `txid`）。
pub fn apply_txn_ops(
    snap: &mut Snapshot,
    nodes: &crate::node::NodeStore,
    ops: &[WalOp],
) -> Result<(), StorageError> {
    let _ = apply_txn_ops_with_rix_and_txid(snap, nodes, ops, 0)?;
    Ok(())
}

/// 将一个事务的 WalOp 序列应用到内存快照并同步更新按图单调 `graph_generations`（当 `txid > 0`）。
pub fn apply_txn_ops_with_txid(
    snap: &mut Snapshot,
    nodes: &crate::node::NodeStore,
    ops: &[WalOp],
    txid: u64,
) -> Result<(), StorageError> {
    let _ = apply_txn_ops_with_rix_and_txid(snap, nodes, ops, txid)?;
    Ok(())
}

/// 同 [`apply_txn_ops`]，额外返回本事务产生的 `v7` 37B 跨图 `reifier_ix` 增量操作。
pub fn apply_txn_ops_with_rix(
    snap: &mut Snapshot,
    nodes: &crate::node::NodeStore,
    ops: &[WalOp],
) -> Result<Vec<RixOpV7>, StorageError> {
    apply_txn_ops_with_rix_and_txid(snap, nodes, ops, 0)
}

/// 将一个事务的 WalOp 序列应用到内存快照，同步更新按图单调 `graph_generations`（当 `txid > 0`），
/// 并返回本事务产生的 `v7` 37B 跨图 `reifier_ix` 增量操作。
pub fn apply_txn_ops_with_rix_and_txid(
    snap: &mut Snapshot,
    nodes: &crate::node::NodeStore,
    ops: &[WalOp],
    txid: u64,
) -> Result<Vec<RixOpV7>, StorageError> {
    let mut rix_ops = Vec::new();
    let mut reifies_ord = nodes
        .try_lookup_named_node(RDFS_REIFIES)?
        .map(term_id_ordinal);
    let salt = nodes.salt_copy();
    let inline_scalars = nodes.inline_scalars();
    for op in ops {
        match op {
            WalOp::GraphState { graph, exists } => {
                let changed = if *exists {
                    snap.named_registry.insert(*graph).is_none()
                } else {
                    snap.named_registry.remove(graph).is_some()
                };
                if txid > 0 && changed {
                    snap.graph_generations.insert(*graph, txid);
                }
            }
            WalOp::DictEntry { id, encoded, text } => {
                nodes.replay_dict_entry(*id, encoded, text.as_deref())?;
                if reifies_ord.is_none() && text.as_deref() == Some(RDFS_REIFIES) {
                    reifies_ord = Some(term_id_ordinal(*id));
                }
            }
            WalOp::InsertBatch(qs) => {
                apply_quads(
                    snap,
                    nodes,
                    &salt,
                    inline_scalars,
                    reifies_ord,
                    qs,
                    true,
                    txid,
                    &mut rix_ops,
                )?;
            }
            WalOp::RemoveBatch(qs) => {
                apply_quads(
                    snap,
                    nodes,
                    &salt,
                    inline_scalars,
                    reifies_ord,
                    qs,
                    false,
                    txid,
                    &mut rix_ops,
                )?;
            }
            // Commit 隐式于 entry 边界；Checkpoint 集群态由 checkpoint 联动截断承载
            WalOp::Commit | WalOp::Checkpoint { .. } => {}
        }
    }
    Ok(rix_ops)
}

/// quad 批应用（与 disk.rs apply_insert/apply_remove 同语义；默认图按 `snap.enable_ifa` 门控 IFA）
#[allow(clippy::too_many_arguments)]
fn apply_quads(
    snap: &mut Snapshot,
    nodes: &crate::node::NodeStore,
    salt: &rena_rdf::encoded::TenantSalt,
    inline_scalars: bool,
    reifies_ord: Option<u32>,
    qs: &[(u64, u64, u32, u64)],
    insert: bool,
    txid: u64,
    rix_ops: &mut Vec<RixOpV7>,
) -> Result<(), StorageError> {
    let mut def_ops = Vec::new();
    for &(g, s, p, o) in qs {
        if g == DEFAULT_GRAPH {
            def_ops.push((insert, s, p, o));
        } else if insert {
            snap.named_registry.insert(g);
            snap.named_ix.try_insert(g, s, p, o)?;
        } else {
            snap.named_ix.try_remove(g, s, p, o)?;
        }
        if txid > 0 {
            snap.graph_generations.insert(g, txid);
        }
        if reifies_ord == Some(p) && is_dict_term_id(o) && term_id_type(o) == TAG_TRIPLE_TERM {
            if let Some(Term::Triple(tt)) = nodes.decode_to_term(o)? {
                let tt_hash =
                    EncodedTerm::encode_for_format(&Term::Triple(tt), salt, inline_scalars)?
                        .payload_hash();
                if insert {
                    snap.reifier_ix.try_insert(tt_hash, s, g)?;
                    rix_ops.push(RixOpV7 {
                        attach: true,
                        tt_hash,
                        reifier_id: s,
                        graph_id: g,
                    });
                } else if snap.reifier_ix.try_remove(tt_hash, s, g)? {
                    rix_ops.push(RixOpV7 {
                        attach: false,
                        tt_hash,
                        reifier_id: s,
                        graph_id: g,
                    });
                }
            }
        }
    }
    crate::ifa::apply_default_ix_ops_with_ifa(
        &mut snap.default_ix,
        &mut snap.ifa,
        snap.enable_ifa,
        &def_ops,
        false,
    )?;
    Ok(())
}
