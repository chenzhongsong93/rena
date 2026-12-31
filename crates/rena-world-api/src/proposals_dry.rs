//! Dry-run verification, ScratchWorld rehearsal, and Tier-1 StageTurtle preparation helpers for `proposals`.

use crate::facade::WorldEngine;
use crate::p1_context::is_alias_pair_hidden;
use rena_rdf::term::Quad;
use rena_world_kernel::{validate_stage_reveals, PatchProbeConfig};
use rena_world_spi::{
    sanitize_diagnostics_for_perspective, CognitionAssertion, DiagnosticItem, PerspectiveSpec,
    PrefixMap, ProposalPayload, ProposalWorkAction, ProposalWorkRequest, SpiError, SpiResult,
    WorldDelta, WorldView,
};
use rena_world_store_rdf::{
    ensure_online_write_allowed, normalize_iri_with_aliases, normalize_parsed_world_with_aliases,
    parse_turtle_world, ProposalWorkUpdate,
};
use serde_json::json;
use std::collections::BTreeMap;

pub(crate) enum StageDryOutcome {
    Ready {
        delta: Box<WorldDelta>,
        alias_pairs: Vec<(String, String)>,
        diagnostics: Vec<DiagnosticItem>,
    },
    Rejected {
        diagnostics: Vec<DiagnosticItem>,
    },
}

impl WorldEngine {
    pub(crate) fn build_verify_update(
        &self,
        world: &str,
        branch: &str,
        view: &dyn WorldView,
        payload: &ProposalPayload,
        req: &ProposalWorkRequest,
        anchored_at: &str,
    ) -> SpiResult<ProposalWorkUpdate> {
        let rdf = self.rdf_backend()?;
        let observed_base_head = view.head_digest().clone();
        match payload {
            ProposalPayload::StageTurtle {
                perspective,
                turtle,
                revealed_claims,
                aliases,
                partial_admit,
                extra_roots,
            } => {
                match self.prepare_stage_turtle_dry(
                    world,
                    branch,
                    view,
                    perspective,
                    turtle.as_deref(),
                    revealed_claims,
                    aliases,
                    *partial_admit,
                    extra_roots,
                )? {
                    StageDryOutcome::Ready {
                        delta, diagnostics, ..
                    } => {
                        if !partial_admit {
                            if let Err(err) = rdf.dry_check_delta_shacl(world, branch, &delta) {
                                let hidden = self.collect_hidden_tokens_for_perspective(
                                    world,
                                    branch,
                                    view,
                                    perspective,
                                )?;
                                let raw = DiagnosticItem::new(
                                    "ADMISSION_DENIED",
                                    "/payload/turtle",
                                    "DEC-012.STRICT_ADMISSION_FAILED",
                                    format!("提案未通过准入校验：{err}"),
                                    "请修正三元组或 SHACL/observability 约束后重试。",
                                );
                                let diags = sanitize_diagnostics_for_perspective(
                                    perspective,
                                    &[raw],
                                    &hidden,
                                );
                                return Ok(ProposalWorkUpdate {
                                    action: req.action,
                                    anchored_at: anchored_at.to_string(),
                                    actor: req.actor.clone(),
                                    observed_base_head,
                                    verified_ok: false,
                                    diagnostics: diags,
                                    rehearsal_summary: None,
                                });
                            }
                        }
                        Ok(ProposalWorkUpdate {
                            action: req.action,
                            anchored_at: anchored_at.to_string(),
                            actor: req.actor.clone(),
                            observed_base_head,
                            verified_ok: true,
                            diagnostics,
                            rehearsal_summary: None,
                        })
                    }
                    StageDryOutcome::Rejected { diagnostics } => Ok(ProposalWorkUpdate {
                        action: req.action,
                        anchored_at: anchored_at.to_string(),
                        actor: req.actor.clone(),
                        observed_base_head,
                        verified_ok: false,
                        diagnostics,
                        rehearsal_summary: None,
                    }),
                }
            }
            ProposalPayload::MechanismPatch {
                patch,
                probe_horizon,
            } => {
                let mut cfg = PatchProbeConfig::default();
                if let Some(h) = probe_horizon {
                    cfg.probe_horizon = *h;
                }
                let report =
                    self.validate_patch(&world.to_string(), &branch.to_string(), patch, &cfg)?;
                let diagnostics = report
                    .diagnostics
                    .into_iter()
                    .map(|msg| {
                        DiagnosticItem::new(
                            "PATCH_VALIDATION_FAILED",
                            "/payload/patch",
                            "DEC-017.PATCH_VALIDATION_FAILED",
                            msg,
                            "请检查新增 Flow/Threshold/Action 或量纲封闭性后重试。",
                        )
                    })
                    .collect();
                Ok(ProposalWorkUpdate {
                    action: req.action,
                    anchored_at: anchored_at.to_string(),
                    actor: req.actor.clone(),
                    observed_base_head,
                    verified_ok: report.accepted,
                    diagnostics,
                    rehearsal_summary: None,
                })
            }
        }
    }

    pub(crate) fn build_rehearse_update(
        &self,
        world: &str,
        branch: &str,
        view: &dyn WorldView,
        payload: &ProposalPayload,
        req: &ProposalWorkRequest,
        anchored_at: &str,
    ) -> SpiResult<ProposalWorkUpdate> {
        let rdf = self.rdf_backend()?;
        let observed_base_head = view.head_digest().clone();
        match payload {
            ProposalPayload::StageTurtle {
                perspective,
                turtle,
                revealed_claims,
                aliases,
                partial_admit,
                extra_roots,
            } => {
                match self.prepare_stage_turtle_dry(
                    world,
                    branch,
                    view,
                    perspective,
                    turtle.as_deref(),
                    revealed_claims,
                    aliases,
                    *partial_admit,
                    extra_roots,
                )? {
                    StageDryOutcome::Ready { delta, .. } => {
                        let mut scratch = rdf.fork_scratch(view)?;
                        scratch.apply_delta(&delta)?;
                        let summary = json!({
                            "kind": "stage_turtle",
                            "quads_inserted": delta.quad_inserts.len(),
                            "cognition_added": delta.cognition_adds.len(),
                            "scratch_head": scratch.view().head_digest(),
                            "webhooks_emitted": 0,
                        });
                        Ok(ProposalWorkUpdate {
                            action: ProposalWorkAction::Rehearse,
                            anchored_at: anchored_at.to_string(),
                            actor: req.actor.clone(),
                            observed_base_head,
                            verified_ok: true,
                            diagnostics: Vec::new(),
                            rehearsal_summary: Some(summary),
                        })
                    }
                    StageDryOutcome::Rejected { diagnostics } => Err(SpiError::AdmissionDenied(
                        diagnostics
                            .first()
                            .map(|d| d.human_message.clone())
                            .unwrap_or_else(|| "rehearsal rejected".into()),
                    )),
                }
            }
            ProposalPayload::MechanismPatch {
                patch,
                probe_horizon,
            } => {
                let mut cfg = PatchProbeConfig::default();
                if let Some(h) = probe_horizon {
                    cfg.probe_horizon = *h;
                }
                let report =
                    self.validate_patch(&world.to_string(), &branch.to_string(), patch, &cfg)?;
                if !report.accepted {
                    return Err(SpiError::AdmissionDenied(format!(
                        "mechanism patch rehearsal failed: {}",
                        report.diagnostics.join("; ")
                    )));
                }
                let summary = json!({
                    "kind": "mechanism_patch",
                    "patch_id": report.patch_id,
                    "accepted": report.accepted,
                    "probe_horizon": cfg.probe_horizon,
                    "trajectory_diff": report.trajectory_diff,
                    "webhooks_emitted": 0,
                });
                Ok(ProposalWorkUpdate {
                    action: ProposalWorkAction::Rehearse,
                    anchored_at: anchored_at.to_string(),
                    actor: req.actor.clone(),
                    observed_base_head,
                    verified_ok: true,
                    diagnostics: Vec::new(),
                    rehearsal_summary: Some(summary),
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare_stage_turtle_dry(
        &self,
        world: &str,
        branch: &str,
        view: &dyn WorldView,
        perspective: &PerspectiveSpec,
        turtle: Option<&str>,
        revealed_claims: &[String],
        aliases: &BTreeMap<String, String>,
        partial_admit: bool,
        _extra_roots: &[String],
    ) -> SpiResult<StageDryOutcome> {
        let rdf = self.rdf_backend()?;
        let hidden_tokens =
            self.collect_hidden_tokens_for_perspective(world, branch, view, perspective)?;
        if let Err(diag) = ensure_online_write_allowed(perspective) {
            return Ok(StageDryOutcome::Rejected {
                diagnostics: sanitize_diagnostics_for_perspective(
                    perspective,
                    &[diag],
                    &hidden_tokens,
                ),
            });
        }
        let mut alias_idx = rdf.load_alias_index(world, branch)?;
        let normalized_reveals: Vec<String> = if alias_idx.is_empty() {
            revealed_claims.to_vec()
        } else {
            revealed_claims
                .iter()
                .map(|c| {
                    normalize_iri_with_aliases(c, &alias_idx, view.prefixes())
                        .unwrap_or_else(|| c.clone())
                })
                .collect()
        };
        let (reveal_diags, full_hidden) = validate_stage_reveals(
            view,
            self.epistemic.as_ref(),
            perspective,
            &normalized_reveals,
            &hidden_tokens,
            &[],
        )?;
        if !reveal_diags.is_empty() {
            return Ok(StageDryOutcome::Rejected {
                diagnostics: reveal_diags,
            });
        }

        let ttl_opt = turtle.filter(|t| !t.trim().is_empty());
        let mut parsed = match ttl_opt {
            Some(ttl) => match parse_turtle_world(ttl.as_bytes()) {
                Ok(p) => p,
                Err(err) => {
                    let raw = DiagnosticItem::new(
                        "TURTLE_PARSE_ERROR",
                        "/payload/turtle",
                        "DEC-012.TURTLE_PARSE_ERROR",
                        format!("拟提交 Turtle 解析失败：{err}"),
                        "请检查 Turtle 语法或前缀声明后重试。",
                    );
                    return Ok(StageDryOutcome::Rejected {
                        diagnostics: sanitize_diagnostics_for_perspective(
                            perspective,
                            &[raw],
                            &full_hidden,
                        ),
                    });
                }
            },
            None => {
                return Ok(StageDryOutcome::Ready {
                    delta: Box::new(WorldDelta {
                        world_id: world.to_string(),
                        branch_id: branch.to_string(),
                        ..Default::default()
                    }),
                    alias_pairs: Vec::new(),
                    diagnostics: Vec::new(),
                });
            }
        };

        let mut effective_prefixes: PrefixMap = view.prefixes().clone();
        for (k, v) in &parsed.prefixes.prefixes {
            effective_prefixes.insert(k, v);
        }

        let mut alias_pairs = Vec::with_capacity(aliases.len());
        let check_actor = matches!(perspective, PerspectiveSpec::Actor { .. });
        for (raw_alias, raw_canon) in aliases {
            let alias = raw_alias.trim();
            let canon = raw_canon.trim();
            if alias.is_empty() || canon.is_empty() {
                let raw = DiagnosticItem::new(
                    "INVALID_ALIAS",
                    "/payload/aliases",
                    "DEC-012.INVALID_ALIAS",
                    "实体别名与规范 IRI 均不得为空。",
                    "请为 aliases 映射提供非空的别名与目标 IRI。",
                );
                return Ok(StageDryOutcome::Rejected {
                    diagnostics: sanitize_diagnostics_for_perspective(
                        perspective,
                        &[raw],
                        &full_hidden,
                    ),
                });
            }
            let canon_exp = effective_prefixes.expand(canon);
            if check_actor
                && is_alias_pair_hidden(alias, &canon_exp, &effective_prefixes, &full_hidden)
            {
                let raw = DiagnosticItem::new(
                    "POLICY_ERROR",
                    "/payload/aliases",
                    "DEC-012.ALIAS_ACCESS_DENIED",
                    "当前角色视角无权注册或绑定受限实体别名。",
                    "请仅注册当前视角可见实体的别名。",
                );
                return Ok(StageDryOutcome::Rejected {
                    diagnostics: sanitize_diagnostics_for_perspective(
                        perspective,
                        &[raw],
                        &full_hidden,
                    ),
                });
            }
            alias_idx.register(alias, &canon_exp)?;
            alias_pairs.push((alias.to_string(), canon_exp));
        }

        normalize_parsed_world_with_aliases(&mut parsed, &alias_idx, &effective_prefixes);
        let quads: Vec<Quad> = parsed
            .state_triples
            .into_iter()
            .map(|(s, p, o)| Quad::triple(s, p, o))
            .collect();
        let cognition_adds: Vec<CognitionAssertion> =
            parsed.assertions_by_actor.into_values().flatten().collect();
        let _ = partial_admit;
        let delta = WorldDelta {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            quad_inserts: quads,
            cognition_adds,
            ..Default::default()
        };
        Ok(StageDryOutcome::Ready {
            delta: Box::new(delta),
            alias_pairs,
            diagnostics: Vec::new(),
        })
    }
}
