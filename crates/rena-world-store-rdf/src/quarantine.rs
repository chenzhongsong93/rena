//! Partial Admit & RDF 1.1 `:quarantine` graph isolation (`DEC-012`).
//!
//! Strictly avoids `Term::Triple` in all named graphs so W3C `PhysicalV1` export never regresses.

use crate::alias::normalize_parsed_world_with_aliases;
use crate::branch_meta::load_cow_meta;
use crate::codec::{parse_turtle_world, plain_literal, term_identity};
use crate::quarantine_codec::{
    clear_quarantine_entry_in_tx, literal_lexical, partition_shacl_candidates,
    precheck_candidate_quad, quarantine_entry_iri, safe_rdf11_term, sanitize_single_reason,
    QuarantineBuilder, RejectedCandidate,
};
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use rena_world_spi::{
    format_cas_conflict, sanitize_diagnostics_for_perspective, CognitionAssertion, DiagnosticItem,
    PerspectiveSpec, SpiError, SpiResult, StepReceiptMeta, WorldDelta, WorldStore, RDF_TYPE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const RDF_STATEMENT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#Statement";
const RDF_SUBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject";
const RDF_PREDICATE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate";
const RDF_OBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#object";
const WORLD_QUARANTINE_RULE: &str = "urn:rena:world-vocab:quarantineRuleId";
const WORLD_QUARANTINE_REASON: &str = "urn:rena:world-vocab:quarantineReason";
const WORLD_QUARANTINE_POINTER: &str = "urn:rena:world-vocab:quarantinePointer";

/// Named graph IRI storing quarantined triples for `(world, branch)`.
pub fn branch_quarantine_graph_iri(world: &str, branch: &str) -> String {
    format!("urn:rena:world:{world}:branch:{branch}:quarantine")
}

/// Deterministic record read back from `urn:rena:world:{w}:branch:{b}:quarantine`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct QuarantineRecord {
    pub entry_iri: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub rule_id: String,
    pub reason: String,
    pub json_pointer: String,
}

/// Outcome of Partial Admit splitting compliant trunk (`:state`) and isolated edge triples (`:quarantine`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialAdmitResult {
    pub world_id: String,
    pub branch_id: String,
    pub head: String,
    pub committed_count: usize,
    pub quarantined_count: usize,
    pub quarantined: Vec<QuarantineRecord>,
    pub diagnostics: Vec<DiagnosticItem>,
}

impl<D: Dataset + Send + Sync + 'static> RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    /// Admit compliant triples to `:state` and isolate failing edge triples into RDF 1.1 `:quarantine`.
    #[allow(clippy::too_many_arguments)]
    pub fn partial_admit_turtle(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        turtle: &str,
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult> {
        let mut parsed = match parse_turtle_world(turtle.as_bytes()) {
            Ok(p) => p,
            Err(err) => {
                let diag = DiagnosticItem::new(
                    "TURTLE_PARSE_ERROR",
                    "/turtle",
                    "DEC-012.TURTLE_PARSE_ERROR",
                    format!("拟提交 Turtle 语法解析失败：{err}"),
                    "请检查主谓宾三元组标点、前缀声明与字面量格式后重试。",
                );
                let msg =
                    sanitize_diagnostics_for_perspective(perspective, &[diag], hidden_secrets)
                        .into_iter()
                        .next()
                        .map(|d| d.human_message)
                        .unwrap_or_else(|| "拟提交 Turtle 语法解析失败。".to_string());
                return Err(SpiError::ParseError(msg));
            }
        };
        let snap = self.snapshot(&world.to_string(), &branch.to_string())?;
        let alias_idx = self.load_alias_index(world, branch)?;
        if !alias_idx.is_empty() {
            let mut effective_prefixes = snap.prefixes().clone();
            for (k, v) in &parsed.prefixes.prefixes {
                effective_prefixes.insert(k, v);
            }
            normalize_parsed_world_with_aliases(&mut parsed, &alias_idx, &effective_prefixes);
        }
        let candidate_quads: Vec<Quad> = parsed
            .state_triples
            .into_iter()
            .map(|(s, p, o)| Quad::triple(s, p, o))
            .collect();
        let cognition_adds: Vec<CognitionAssertion> =
            parsed.assertions_by_actor.into_values().flatten().collect();
        self.partial_admit_quads_with_cognition(
            world,
            branch,
            expected_head,
            &candidate_quads,
            &cognition_adds,
            operation_id,
            perspective,
            hidden_secrets,
        )
    }

    /// Admit compliant `Quad`s to `:state` and isolate SHACL/RDF-star/non-finite triples into `:quarantine`.
    #[allow(clippy::too_many_arguments)]
    pub fn partial_admit_quads(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        candidates: &[Quad],
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult> {
        self.partial_admit_quads_with_cognition(
            world,
            branch,
            expected_head,
            candidates,
            &[],
            operation_id,
            perspective,
            hidden_secrets,
        )
    }

    /// Admit compliant `Quad`s plus epistemic `cognition_adds` while isolating failing edge triples into `:quarantine`.
    #[allow(clippy::too_many_arguments)]
    pub fn partial_admit_quads_with_cognition(
        &self,
        world: &str,
        branch: &str,
        expected_head: Option<&str>,
        candidates: &[Quad],
        cognition_adds: &[CognitionAssertion],
        operation_id: &str,
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<PartialAdmitResult> {
        let snap = self.snapshot(&world.to_string(), &branch.to_string())?;
        let current_head = snap.head_digest().clone();
        if let Some(exp) = expected_head {
            if exp != current_head {
                return Err(SpiError::CasConflict {
                    expected: exp.to_string(),
                    actual: format_cas_conflict(exp, &current_head),
                });
            }
        }

        let existing_triples: BTreeSet<(Term, NamedNode, Term)> = snap
            .state_quads()
            .into_iter()
            .map(|q| (q.s, q.p, q.o))
            .collect();
        let mut pool: Vec<(usize, Quad)> = Vec::new();
        let mut rejected: Vec<RejectedCandidate> = Vec::new();
        let mut raw_diags: Vec<DiagnosticItem> = Vec::new();

        for (idx, q) in candidates.iter().enumerate() {
            if let Some((rule_id, code, reason)) = precheck_candidate_quad(q) {
                let ptr = format!("/triples/{idx}");
                raw_diags.push(DiagnosticItem::new(
                    code,
                    ptr.clone(),
                    rule_id.clone(),
                    reason.clone(),
                    "该边缘三元组已自动隔离至 :quarantine，未污染分支主干状态。",
                ));
                rejected.push(RejectedCandidate {
                    quad: q.clone(),
                    rule_id,
                    reason,
                    json_pointer: ptr,
                });
            } else {
                pool.push((idx, q.clone()));
            }
        }

        // Partition SHACL violations iteratively so valid trunk commits cleanly.
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        partition_shacl_candidates(
            &g,
            world,
            &existing_triples,
            &mut pool,
            &mut raw_diags,
            &mut rejected,
        )?;
        drop(g);

        let admitted: Vec<Quad> = pool.into_iter().map(|(_, q)| q).collect();
        let committed_count = admitted.len() + cognition_adds.len();
        let new_head = if committed_count == 0 {
            current_head
        } else {
            let delta = WorldDelta {
                world_id: world.to_string(),
                branch_id: branch.to_string(),
                quad_inserts: admitted,
                cognition_adds: cognition_adds.to_vec(),
                ..Default::default()
            };
            let meta = StepReceiptMeta {
                operation_id: operation_id.to_string(),
                actor: match perspective {
                    PerspectiveSpec::Actor { actor } => Some(actor.clone()),
                    _ => None,
                },
                cause: "partial_admit".to_string(),
            };
            let receipt = self.commit_cas(
                &expected_head
                    .map(str::to_string)
                    .unwrap_or_else(|| snap.head_digest().clone()),
                &delta,
                &meta,
            )?;
            receipt.new_head
        };

        let quarantined = if rejected.is_empty() {
            Vec::new()
        } else {
            self.write_quarantine_entries(world, branch, &rejected, perspective, hidden_secrets)?
        };
        let diagnostics =
            sanitize_diagnostics_for_perspective(perspective, &raw_diags, hidden_secrets);

        Ok(PartialAdmitResult {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            head: new_head,
            committed_count,
            quarantined_count: quarantined.len(),
            quarantined,
            diagnostics,
        })
    }

    fn write_quarantine_entries(
        &self,
        world: &str,
        branch: &str,
        rejected: &[RejectedCandidate],
        perspective: &PerspectiveSpec,
        hidden_secrets: &BTreeSet<String>,
    ) -> SpiResult<Vec<QuarantineRecord>> {
        let _cas = self
            .cas_lock
            .lock()
            .map_err(|_| SpiError::Storage("cas lock poisoned".into()))?;
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = load_cow_meta(&g, world, branch)?;
        let q_gn = NamedNode::new(branch_quarantine_graph_iri(world, branch));
        let mut tx = self
            .dataset
            .begin_write()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = tx.create_graph(&q_gn);

        let mut seen_entries = BTreeSet::new();
        let mut records = Vec::with_capacity(rejected.len());
        for item in rejected {
            let stmt_iri = quarantine_entry_iri(world, branch, &item.quad, &item.rule_id);
            if !seen_entries.insert(stmt_iri.clone()) {
                continue;
            }
            let stmt = Term::NamedNode(NamedNode::new(&stmt_iri));
            clear_quarantine_entry_in_tx(&g, tx.as_mut(), &q_gn, &stmt)?;
            let s_term = safe_rdf11_term(&item.quad.s);
            let o_term = safe_rdf11_term(&item.quad.o);
            let safe_reason = sanitize_single_reason(perspective, &item.reason, hidden_secrets);
            let q_graph = Some(q_gn.clone());
            let attrs = [
                (RDF_TYPE, Term::NamedNode(NamedNode::new(RDF_STATEMENT))),
                (RDF_SUBJECT, s_term.clone()),
                (RDF_PREDICATE, Term::NamedNode(item.quad.p.clone())),
                (RDF_OBJECT, o_term.clone()),
                (
                    WORLD_QUARANTINE_RULE,
                    Term::Literal(plain_literal(&item.rule_id)),
                ),
                (
                    WORLD_QUARANTINE_REASON,
                    Term::Literal(plain_literal(&safe_reason)),
                ),
                (
                    WORLD_QUARANTINE_POINTER,
                    Term::Literal(plain_literal(&item.json_pointer)),
                ),
            ];
            for (pred_iri, obj) in attrs {
                let q = Quad {
                    s: stmt.clone(),
                    p: NamedNode::new(pred_iri),
                    o: obj,
                    g: q_graph.clone(),
                };
                tx.insert(&q)
                    .map_err(|e| SpiError::Storage(e.to_string()))?;
            }
            records.push(QuarantineRecord {
                entry_iri: stmt_iri,
                subject: term_identity(&s_term),
                predicate: item.quad.p.0.clone(),
                object: term_identity(&o_term),
                rule_id: item.rule_id.clone(),
                reason: safe_reason,
                json_pointer: item.json_pointer.clone(),
            });
        }
        drop(g);
        tx.commit().map_err(|e| SpiError::Storage(e.to_string()))?;
        Ok(records)
    }

    /// Read all quarantined RDF 1.1 statements from `urn:rena:world:{w}:branch:{b}:quarantine`.
    pub fn read_quarantine(&self, world: &str, branch: &str) -> SpiResult<Vec<QuarantineRecord>> {
        let g = self
            .dataset
            .default_graph()
            .map_err(|e| SpiError::Storage(e.to_string()))?;
        let _ = load_cow_meta(&g, world, branch)?;
        let q_gn = NamedNode::new(branch_quarantine_graph_iri(world, branch));
        let mut by_entry: BTreeMap<String, QuarantineBuilder> = BTreeMap::new();
        for q in g.quads_in_graph(&q_gn, None, None, None) {
            let key = term_identity(&q.s);
            let b = by_entry.entry(key).or_default();
            let o_val = term_identity(&q.o);
            match q.p.0.as_str() {
                RDF_SUBJECT => b.subject = Some(o_val),
                RDF_PREDICATE => b.predicate = Some(o_val),
                RDF_OBJECT => b.object = Some(o_val),
                WORLD_QUARANTINE_RULE => b.rule_id = Some(literal_lexical(&q.o)),
                WORLD_QUARANTINE_REASON => b.reason = Some(literal_lexical(&q.o)),
                WORLD_QUARANTINE_POINTER => b.json_pointer = Some(literal_lexical(&q.o)),
                _ => {}
            }
        }
        Ok(by_entry
            .into_iter()
            .map(|(entry_iri, b)| QuarantineRecord {
                entry_iri,
                subject: b.subject.unwrap_or_default(),
                predicate: b.predicate.unwrap_or_default(),
                object: b.object.unwrap_or_default(),
                rule_id: b.rule_id.unwrap_or_default(),
                reason: b.reason.unwrap_or_default(),
                json_pointer: b.json_pointer.unwrap_or_default(),
            })
            .collect())
    }
}
