//! 稀疏因式持久账本 `SparseEnsembleLedger`（`T-FINAL-07`：写事务仅存线性因式结构，零指数环境展开）。

use crate::verdict::VerifyError;
use rena_lo_spi::AuthorityMode;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 持久账本绑定的版本与快照引用
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerSnapshotRef {
    pub ref_id: String,
    pub graph_generations: BTreeMap<String, u64>,
    pub schema_epoch: u64,
    pub cursor: u64,
    pub authority_mode: AuthorityMode,
}

/// 机制版本记录（允许竞争机制在账本内共存）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MechanismRecord {
    pub mechanism_id: String,
    pub version: String,
    pub valid_from_cursor: u64,
    pub description: String,
    pub active: bool,
}

/// 显式假设原子
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssumptionAtom {
    pub id: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism_id: Option<String>,
    pub created_at_cursor: u64,
}

/// 因式化 AND-OR 推导依赖边（单边线性存储，不展开环境乘积）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AndOrDerivationEdge {
    pub edge_id: String,
    pub target_prop: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism_id: Option<String>,
    #[serde(default)]
    pub required_props: Vec<String>,
    #[serde(default)]
    pub required_assumptions: BTreeSet<String>,
    #[serde(default)]
    pub negated_props: Vec<String>,
    #[serde(default)]
    pub negation_closed: bool,
}

/// 互斥冲突集（Nogood）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NogoodSet {
    pub id: String,
    pub assumptions: BTreeSet<String>,
    pub reason: String,
}

/// 预测回执状态
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ReceiptStatus {
    Pending,
    Matched,
    Deviated {
        observed: BTreeMap<String, serde_json::Value>,
    },
    Invalidated {
        reason: String,
    },
}

/// 带前提依赖的预期观测回执
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PredictionReceipt {
    pub receipt_id: String,
    pub target_prop: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mechanism_id: Option<String>,
    pub expected_observation: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub dependent_assumptions: BTreeSet<String>,
    pub recorded_at_cursor: u64,
    pub status: ReceiptStatus,
}

/// 观测偏离预期时登记的竞争机制残差记录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompetingResidualNote {
    pub receipt_id: String,
    pub recorded_at_cursor: u64,
    pub candidate_mechanism_ids: Vec<String>,
    pub note: String,
}

/// 回执对账结果（严格承诺永不静默篡改既有已核实事实）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileOutcome {
    pub receipt_id: String,
    pub status: ReceiptStatus,
    pub verified_facts_mutated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub residual_recorded: Option<CompetingResidualNote>,
}

/// `SparseEnsembleLedger`：写事务保持 $O(E)$ 线性空间的稀疏因式版本账本
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SparseEnsembleLedger {
    snapshot_ref: LedgerSnapshotRef,
    verified_facts: BTreeSet<String>,
    mechanisms: BTreeMap<String, MechanismRecord>,
    assumptions: BTreeMap<String, AssumptionAtom>,
    edges_by_target: BTreeMap<String, Vec<AndOrDerivationEdge>>,
    seen_edge_ids: BTreeSet<String>,
    nogoods: BTreeMap<String, NogoodSet>,
    prediction_receipts: BTreeMap<String, PredictionReceipt>,
    competing_residuals: Vec<CompetingResidualNote>,
}

impl SparseEnsembleLedger {
    pub fn new(snapshot_ref: LedgerSnapshotRef) -> Self {
        Self {
            snapshot_ref,
            verified_facts: BTreeSet::new(),
            mechanisms: BTreeMap::new(),
            assumptions: BTreeMap::new(),
            edges_by_target: BTreeMap::new(),
            seen_edge_ids: BTreeSet::new(),
            nogoods: BTreeMap::new(),
            prediction_receipts: BTreeMap::new(),
            competing_residuals: Vec::new(),
        }
    }

    pub fn snapshot_ref(&self) -> &LedgerSnapshotRef {
        &self.snapshot_ref
    }

    pub fn verified_facts(&self) -> &BTreeSet<String> {
        &self.verified_facts
    }

    pub fn mechanisms(&self) -> &BTreeMap<String, MechanismRecord> {
        &self.mechanisms
    }

    pub fn assumptions(&self) -> &BTreeMap<String, AssumptionAtom> {
        &self.assumptions
    }

    pub fn edges_for(&self, target_prop: &str) -> &[AndOrDerivationEdge] {
        self.edges_by_target
            .get(target_prop)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn nogoods(&self) -> &BTreeMap<String, NogoodSet> {
        &self.nogoods
    }

    pub fn prediction_receipts(&self) -> &BTreeMap<String, PredictionReceipt> {
        &self.prediction_receipts
    }

    pub fn competing_residuals(&self) -> &[CompetingResidualNote] {
        &self.competing_residuals
    }

    pub fn edges_by_target(&self) -> &BTreeMap<String, Vec<AndOrDerivationEdge>> {
        &self.edges_by_target
    }

    pub fn all_edges(&self) -> Vec<&AndOrDerivationEdge> {
        self.edges_by_target
            .values()
            .flat_map(|v| v.iter())
            .collect()
    }

    pub fn set_snapshot_ref(&mut self, snapshot_ref: LedgerSnapshotRef) {
        self.snapshot_ref = snapshot_ref;
    }

    pub fn restore_prediction_receipt(&mut self, receipt: PredictionReceipt) {
        self.prediction_receipts
            .insert(receipt.receipt_id.clone(), receipt);
    }

    pub fn restore_competing_residual(&mut self, note: CompetingResidualNote) {
        self.competing_residuals.push(note);
    }

    /// 登记一条已核实事实
    pub fn add_verified_fact(&mut self, fact: impl Into<String>) {
        let f = fact.into();
        let trimmed = f.trim();
        if !trimmed.is_empty() {
            self.verified_facts.insert(trimmed.to_string());
        }
    }

    /// 登记机制版本（允许多个竞争机制并存）
    pub fn register_mechanism(&mut self, rec: MechanismRecord) -> Result<(), VerifyError> {
        let id = rec.mechanism_id.trim();
        if id.is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "/mechanism/mechanism_id".into(),
                message: "mechanism_id must be non-empty".into(),
            });
        }
        if self.mechanisms.contains_key(id) {
            return Err(VerifyError::DuplicateId {
                kind: "mechanism",
                id: id.to_string(),
            });
        }
        self.mechanisms.insert(id.to_string(), rec);
        Ok(())
    }

    /// 登记显式假设原子
    pub fn register_assumption(&mut self, atom: AssumptionAtom) -> Result<(), VerifyError> {
        let id = atom.id.trim();
        if id.is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "/assumption/id".into(),
                message: "assumption id must be non-empty".into(),
            });
        }
        if self.assumptions.contains_key(id) {
            return Err(VerifyError::DuplicateId {
                kind: "assumption",
                id: id.to_string(),
            });
        }
        if let Some(ref mid) = atom.mechanism_id {
            if !self.mechanisms.contains_key(mid.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "mechanism",
                    id: mid.clone(),
                });
            }
        }
        self.assumptions.insert(id.to_string(), atom);
        Ok(())
    }

    /// 追加一条因式化 AND-OR 推导依赖边（严格 $O(1)$ 线性追加，零环境乘积展开）
    pub fn add_support_edge(&mut self, edge: AndOrDerivationEdge) -> Result<(), VerifyError> {
        if edge.edge_id.trim().is_empty() || edge.target_prop.trim().is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "/edge".into(),
                message: "edge_id and target_prop must be non-empty".into(),
            });
        }
        if self.seen_edge_ids.contains(&edge.edge_id) {
            return Err(VerifyError::DuplicateId {
                kind: "edge",
                id: edge.edge_id.clone(),
            });
        }
        if let Some(ref mid) = edge.mechanism_id {
            if !self.mechanisms.contains_key(mid.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "mechanism",
                    id: mid.clone(),
                });
            }
        }
        for req_a in &edge.required_assumptions {
            if !self.assumptions.contains_key(req_a.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "assumption",
                    id: req_a.clone(),
                });
            }
        }
        self.seen_edge_ids.insert(edge.edge_id.clone());
        self.edges_by_target
            .entry(edge.target_prop.clone())
            .or_default()
            .push(edge);
        Ok(())
    }

    /// 登记冲突假设组合（Nogood）
    pub fn add_nogood(&mut self, nogood: NogoodSet) -> Result<(), VerifyError> {
        if nogood.id.trim().is_empty() || nogood.assumptions.is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "/nogood".into(),
                message: "nogood id and assumptions must be non-empty".into(),
            });
        }
        if self.nogoods.contains_key(&nogood.id) {
            return Err(VerifyError::DuplicateId {
                kind: "nogood",
                id: nogood.id.clone(),
            });
        }
        for a in &nogood.assumptions {
            if !self.assumptions.contains_key(a.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "assumption",
                    id: a.clone(),
                });
            }
        }
        self.nogoods.insert(nogood.id.clone(), nogood);
        Ok(())
    }

    /// 登记预测观测回执
    pub fn record_prediction_receipt(
        &mut self,
        receipt: PredictionReceipt,
    ) -> Result<(), VerifyError> {
        if receipt.receipt_id.trim().is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: "/receipt/receipt_id".into(),
                message: "receipt_id must be non-empty".into(),
            });
        }
        if self.prediction_receipts.contains_key(&receipt.receipt_id) {
            return Err(VerifyError::DuplicateId {
                kind: "prediction_receipt",
                id: receipt.receipt_id.clone(),
            });
        }
        if let Some(ref mid) = receipt.mechanism_id {
            if !self.mechanisms.contains_key(mid.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "mechanism",
                    id: mid.clone(),
                });
            }
        }
        for a in &receipt.dependent_assumptions {
            if !self.assumptions.contains_key(a.as_str()) {
                return Err(VerifyError::UnknownReference {
                    kind: "assumption",
                    id: a.clone(),
                });
            }
        }
        self.prediction_receipts
            .insert(receipt.receipt_id.clone(), receipt);
        Ok(())
    }

    /// 对账真实观测与预测回执：发现偏差时仅登记竞争机制残差，绝不自动改写已核实事实或 Schema
    pub fn reconcile_observation(
        &mut self,
        receipt_id: &str,
        observed: BTreeMap<String, serde_json::Value>,
        competing_mechanisms: Vec<String>,
        note: impl Into<String>,
    ) -> Result<ReconcileOutcome, VerifyError> {
        let rcpt = self
            .prediction_receipts
            .get_mut(receipt_id)
            .ok_or_else(|| VerifyError::UnknownReference {
                kind: "prediction_receipt",
                id: receipt_id.to_string(),
            })?;

        let matched = rcpt.expected_observation == observed;
        let new_status = if matched {
            ReceiptStatus::Matched
        } else {
            ReceiptStatus::Deviated { observed }
        };
        rcpt.status = new_status.clone();

        let residual_recorded = if matched {
            None
        } else {
            let entry = CompetingResidualNote {
                receipt_id: receipt_id.to_string(),
                recorded_at_cursor: self.snapshot_ref.cursor,
                candidate_mechanism_ids: competing_mechanisms,
                note: note.into(),
            };
            self.competing_residuals.push(entry.clone());
            Some(entry)
        };

        Ok(ReconcileOutcome {
            receipt_id: receipt_id.to_string(),
            status: new_status,
            verified_facts_mutated: false,
            residual_recorded,
        })
    }

    pub fn edge_count(&self) -> usize {
        self.edges_by_target.values().map(Vec::len).sum()
    }

    pub fn assumption_count(&self) -> usize {
        self.assumptions.len()
    }

    pub fn mechanism_count(&self) -> usize {
        self.mechanisms.len()
    }

    /// 估算持久化序列化字节规模，验证 $O(E)$ 线性空间不变量
    pub fn estimate_persisted_bytes(&self) -> usize {
        serde_json::to_vec(self).map_or(0, |buf| buf.len())
    }
}
