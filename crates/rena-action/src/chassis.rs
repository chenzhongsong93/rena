//! CommitChassis —— 无 Webhook、支持外部定锚时间戳与多命名图净差分回滚的原子提交底盘（`WP-P2-1` / `DEC-014`）。

use crate::audit::{audit_quads_at, fresh_exec_id};
use crate::edit::{EditProvenance, EditSet, EditSource, QuadEdit};
use crate::error::ActionError;
use crate::executor::{ActionContext, ActionReceipt, ExecStatus};
use crate::revert::{
    build_inverse_editset, check_chain_consistency, read_audit, revert_audit_quads_at, AuditEntry,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::{BTreeMap, BTreeSet};
use std::thread;
use std::time::Duration;

pub type QuadKey = (Option<NamedNode>, Term, NamedNode, Term);

/// 无 Webhook、支持严格净差分计算与多命名图原子提交/回滚的提交底盘。
#[derive(Debug, Default, Clone, Copy)]
pub struct CommitChassis;

impl CommitChassis {
    pub fn quad_key(q: &Quad) -> QuadKey {
        (q.g.clone(), q.s.clone(), q.p.clone(), q.o.clone())
    }

    pub fn key_to_quad((g, s, p, o): QuadKey) -> Quad {
        Quad { g, s, p, o }
    }

    fn present_in_graph<G: Graph>(graph: &G, k: &QuadKey) -> bool {
        match &k.0 {
            Some(gn) => graph
                .quads_in_graph(gn, Some(&k.1), Some(&k.2), Some(&k.3))
                .next()
                .is_some(),
            None => graph
                .quads(Some(&k.1), Some(&k.2), Some(&k.3))
                .next()
                .is_some(),
        }
    }

    /// 按“先删后插”原始变更及提交前快照 `graph` 计算严格净差分（保证 `net_before ∩ net_after == ∅`）。
    pub fn compute_net_editset<G: Graph>(
        graph: &G,
        raw_deletes: &[Quad],
        raw_inserts: &[Quad],
        source: EditSource,
    ) -> EditSet {
        let mut ops: Vec<(bool, Quad)> = Vec::with_capacity(raw_deletes.len() + raw_inserts.len());
        for q in raw_deletes {
            ops.push((false, q.clone()));
        }
        for q in raw_inserts {
            ops.push((true, q.clone()));
        }
        Self::compute_net_editset_from_ops(graph, &ops, source)
    }

    /// 按事务内按序 `(is_insert, Quad)` 操作流及提交前快照 `graph` 计算严格净差分。
    /// 对任一受触及 quad key：
    /// - 提交前存在 & 最终不存在 -> `QuadEdit::Delete`（仅入 `before`）
    /// - 提交前不存在 & 最终存在 -> `QuadEdit::Insert`（仅入 `after`）
    /// - 净状态未变 -> 消除（不产生自冲突假 `409 RevertConflict`）
    pub fn compute_net_editset_from_ops<G: Graph>(
        graph: &G,
        ops: &[(bool, Quad)],
        source: EditSource,
    ) -> EditSet {
        let mut touched: BTreeMap<QuadKey, (bool, bool)> = BTreeMap::new();
        for (is_insert, q) in ops {
            let key = Self::quad_key(q);
            let entry = touched.entry(key).or_insert_with_key(|k| {
                let existed = Self::present_in_graph(graph, k);
                (existed, existed)
            });
            entry.1 = *is_insert;
        }

        let prov = EditProvenance {
            source,
            params: Vec::new(),
        };
        let mut deletes: Vec<Quad> = Vec::new();
        let mut inserts: Vec<Quad> = Vec::new();
        for (key, (existed_before, exists_after)) in touched {
            if existed_before && !exists_after {
                deletes.push(Self::key_to_quad(key));
            } else if !existed_before && exists_after {
                inserts.push(Self::key_to_quad(key));
            }
        }
        let mut out = EditSet::new();
        for q in deletes {
            out.push(QuadEdit::Delete(q), prov.clone());
        }
        for q in inserts {
            out.push(QuadEdit::Insert(q), prov.clone());
        }
        out
    }

    /// 在调用方已持有的写事务中基于净差分写入 `urn:rena:sys:audit`（零 Webhook 副作用）。
    #[allow(clippy::too_many_arguments)]
    pub fn record_net_audit_in_tx(
        tx: &mut dyn WriteTx,
        action_iri: &NamedNode,
        version: u64,
        cx: &ActionContext,
        net_edits: &EditSet,
        submitted_at: Option<&str>,
    ) -> Result<ActionReceipt, ActionError> {
        net_edits.validate()?;
        let status = if net_edits.is_empty() {
            ExecStatus::NoOp
        } else {
            ExecStatus::Committed
        };
        let exec_id = fresh_exec_id();
        for q in audit_quads_at(
            &exec_id,
            action_iri,
            version,
            cx,
            &[],
            net_edits,
            &status,
            None,
            submitted_at,
        ) {
            tx.insert(&q)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        Ok(ActionReceipt {
            exec_id,
            status,
            edits_applied: net_edits.len(),
            error: None,
            function_version: None,
        })
    }

    /// 独立打开单事务执行“严格净差分 + 先删后插多命名图 + 同事务审计”并返回回执（零 Webhook）。
    #[allow(clippy::too_many_arguments)]
    pub fn commit_edits<D: Dataset>(
        ds: &D,
        action_iri: &NamedNode,
        version: u64,
        cx: &ActionContext,
        raw_deletes: &[Quad],
        raw_inserts: &[Quad],
        source: EditSource,
        submitted_at: Option<&str>,
    ) -> Result<ActionReceipt, ActionError> {
        let mut remaining_retries = 64u32;
        loop {
            let graph = ds
                .default_graph()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            let v0 = ds.committed_version();
            let net_edits =
                Self::compute_net_editset(&graph, raw_deletes, raw_inserts, source.clone());
            net_edits.validate()?;
            drop(graph);

            let mut tx = begin_write_backoff(ds)?;
            if v0.is_some_and(|v| ds.committed_version() != Some(v)) {
                drop(tx);
                remaining_retries -= 1;
                if remaining_retries == 0 {
                    return Err(ActionError::Storage(
                        "CommitChassis write retry budget exhausted".into(),
                    ));
                }
                continue;
            }
            for e in &net_edits.edits {
                if let QuadEdit::Delete(q) = e {
                    tx.remove(q)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                }
            }
            for e in &net_edits.edits {
                if let QuadEdit::Insert(q) = e {
                    if let Some(gn) = &q.g {
                        let _ = tx.create_graph(gn);
                    }
                    tx.insert(q)
                        .map_err(|e| ActionError::Storage(e.to_string()))?;
                }
            }
            let receipt = Self::record_net_audit_in_tx(
                tx.as_mut(),
                action_iri,
                version,
                cx,
                &net_edits,
                submitted_at,
            )?;
            tx.commit()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            return Ok(receipt);
        }
    }

    /// 在调用方已持有的快照 + 写事务中执行多命名图链一致性检验与原子回滚。
    pub fn revert_in_tx<G: Graph>(
        graph: &G,
        tx: &mut dyn WriteTx,
        exec_id: &NamedNode,
        cx: &ActionContext,
        submitted_at: Option<&str>,
    ) -> Result<(AuditEntry, ActionReceipt), ActionError> {
        let entry = read_audit(graph, exec_id)?;
        let inverse = build_inverse_editset(&entry);
        inverse.validate()?;
        check_chain_consistency(graph, &entry)?;

        for e in &inverse.edits {
            if let QuadEdit::Delete(q) = e {
                tx.remove(q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
        }
        let mut created: BTreeSet<NamedNode> = BTreeSet::new();
        for e in &inverse.edits {
            if let QuadEdit::Insert(q) = e {
                if let Some(gn) = &q.g {
                    if created.insert(gn.clone()) {
                        let _ = tx.create_graph(gn);
                    }
                }
                tx.insert(q)
                    .map_err(|e| ActionError::Storage(e.to_string()))?;
            }
        }
        let status = if inverse.is_empty() {
            ExecStatus::NoOp
        } else {
            ExecStatus::Committed
        };
        let new_exec_id = fresh_exec_id();
        for q in revert_audit_quads_at(&new_exec_id, &entry, cx, &inverse, &status, submitted_at) {
            tx.insert(&q)
                .map_err(|e| ActionError::Storage(e.to_string()))?;
        }
        Ok((
            entry,
            ActionReceipt {
                exec_id: new_exec_id,
                status,
                edits_applied: inverse.len(),
                error: None,
                function_version: None,
            },
        ))
    }

    /// 独立对 Dataset 执行多命名图原子回滚（乐观版本验证 + 冲突直接 409）。
    pub fn revert<D: Dataset>(
        ds: &D,
        exec_id: &NamedNode,
        cx: &ActionContext,
        submitted_at: Option<&str>,
    ) -> Result<ActionReceipt, ActionError> {
        let mut remaining_retries = 64u32;
        loop {
            let graph = ds
                .default_graph()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            let v0 = ds.committed_version();
            let entry = read_audit(&graph, exec_id)?;
            let inverse = build_inverse_editset(&entry);
            inverse.validate()?;
            check_chain_consistency(&graph, &entry)?;

            let mut tx = begin_write_backoff(ds)?;
            if v0.is_some_and(|v| ds.committed_version() != Some(v)) {
                drop(tx);
                remaining_retries -= 1;
                if remaining_retries == 0 {
                    return Err(ActionError::Storage(
                        "CommitChassis revert retry budget exhausted".into(),
                    ));
                }
                continue;
            }
            let (_entry, receipt) =
                Self::revert_in_tx(&graph, tx.as_mut(), exec_id, cx, submitted_at)?;
            drop(graph);
            tx.commit()
                .map_err(|e| ActionError::Storage(e.to_string()))?;
            return Ok(receipt);
        }
    }
}

fn begin_write_backoff<D: Dataset>(ds: &D) -> Result<Box<D::Tx>, ActionError> {
    let mut backoff = Duration::from_micros(50);
    for attempt in 0..32u32 {
        match ds.begin_write() {
            Ok(tx) => return Ok(tx),
            Err(e) if attempt < 31 && e.to_string().contains("conflict") => {
                thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(5));
            }
            Err(e) => return Err(ActionError::Storage(e.to_string())),
        }
    }
    unreachable!("loop returns at attempt == 31")
}
