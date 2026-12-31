//! P1 `world_context`, `world_stage`, `:quarantine`, `EntityAliasIndex` & `FocusPolicy` Shadow APIs.

use crate::facade::{StoreBackend, WorldEngine};
use crate::shadow_focus::FocusPolicyCounter;
use rena_world_epistemic::{extract_epistemic_surface, extract_reader_epistemic_surface};
use rena_world_kernel::{validate_stage_reveals, WorldStageOutcome, WorldStageRequest};
use rena_world_spi::{
    format_cas_conflict, sanitize_diagnostics_for_perspective, DiagnosticItem, PerspectiveSpec,
    PrefixMap, ScopedAliasEntry, SpiError, SpiResult, StepReceiptMeta, WorldDelta, REDACTED_MARKER,
};
use rena_world_store_rdf::{
    ensure_online_write_allowed, filter_scoped_aliases, normalize_iri_with_aliases,
    normalize_parsed_world_with_aliases, parse_turtle_world, DynRdfWorldStore, EntityAliasIndex,
    QuarantineRecord, WorldContextRequest, WorldContextResult, WorldDiagError,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

impl WorldEngine {
    pub(crate) fn rdf_backend(&self) -> SpiResult<&Arc<dyn DynRdfWorldStore>> {
        match &self.backend {
            StoreBackend::Rdf(rdf) => Ok(rdf),
            StoreBackend::Mem(_) => Err(SpiError::PolicyError(
                "operation requires an RDF dataset-backed WorldEngine".into(),
            )),
        }
    }

    /// Run `FocusPolicy` Shadow orphan-stock audit without hard blocking in P1 (`DEC-013`).
    pub fn probe_focus_shadow(
        &self,
        world: &str,
        branch: &str,
        caller_key: &str,
        extra_roots: &[String],
    ) -> FocusPolicyCounter {
        let mut merged_roots = extra_roots.to_vec();
        merged_roots.extend(self.spotlight_leases().active_leased_stocks(branch));
        let orphan_stocks = match self.analyze_backward_slice(world, branch, &merged_roots) {
            Ok(report) => report
                .orphan_stocks
                .into_iter()
                .map(|item| format!("{}:{:?}", item.stock_key, item.kind))
                .collect::<Vec<String>>(),
            Err(_) => Vec::new(),
        };
        self.focus_shadow.record(caller_key, &orphan_stocks)
    }

    /// Read accumulated `FocusPolicy` Shadow probe metrics for one `tenant:user` caller.
    pub fn focus_shadow_metrics(&self, caller_key: &str) -> FocusPolicyCounter {
        self.focus_shadow.get(caller_key)
    }

    /// Read all accumulated `FocusPolicy` Shadow metrics keyed deterministically by caller.
    pub fn all_focus_shadow_metrics(&self) -> BTreeMap<String, FocusPolicyCounter> {
        self.focus_shadow.all()
    }

    /// Query pure-graph `world_context` (`<= 200` nodes, online `Reader` fail-closed, `DEC-009`..`DEC-011`).
    pub fn world_context(
        &self,
        world: &str,
        branch: &str,
        req: &WorldContextRequest,
        caller_key: Option<&str>,
        extra_roots: &[String],
        cancel: Option<&AtomicBool>,
    ) -> Result<(WorldContextResult, FocusPolicyCounter), WorldDiagError> {
        let key = caller_key.unwrap_or("default:anonymous");
        let rdf = self.rdf_backend()?;
        let result =
            rdf.world_context(world, branch, req, Some(self.epistemic.as_ref()), cancel)?;
        let shadow = self.probe_focus_shadow(world, branch, key, extra_roots);
        Ok((result, shadow))
    }

    /// Stage proposal validation: `UNFOUNDED_REVEAL`, oracle-free diagnostics, and optional `:quarantine` (`DEC-012`).
    pub fn world_stage(
        &self,
        world: &str,
        branch: &str,
        req: &WorldStageRequest,
        caller_key: Option<&str>,
    ) -> Result<(WorldStageOutcome, FocusPolicyCounter), WorldDiagError> {
        let key = caller_key.unwrap_or("default:anonymous");
        let store = self.backend.as_world_store();
        let snap = store.snapshot(&world.to_string(), &branch.to_string())?;
        let head = snap.head_digest().clone();
        let shadow = self.probe_focus_shadow(world, branch, key, &req.extra_roots);

        if let Err(diag) = ensure_online_write_allowed(&req.perspective) {
            let hidden = self.collect_hidden_tokens_for_perspective(
                world,
                branch,
                snap.as_ref(),
                &req.perspective,
            )?;
            let safe_head = self
                .project_view_for_perspective(
                    world,
                    branch,
                    &crate::reader_view::WorldViewRequest {
                        perspective: req.perspective.clone(),
                        include_quarantine: false,
                    },
                )
                .map(|v| v.view_digest)
                .unwrap_or_else(|_| REDACTED_MARKER.to_string());
            return Ok((
                WorldStageOutcome {
                    admitted: false,
                    head: safe_head,
                    committed_count: 0,
                    quarantined_count: 0,
                    diagnostics: sanitize_diagnostics_for_perspective(
                        &req.perspective,
                        &[diag],
                        &hidden,
                    ),
                },
                shadow,
            ));
        }

        let mut hidden_tokens = self.collect_hidden_tokens_for_perspective(
            world,
            branch,
            snap.as_ref(),
            &req.perspective,
        )?;
        let _ = &mut hidden_tokens;

        let mut alias_idx = match &self.backend {
            StoreBackend::Rdf(rdf) => rdf.load_alias_index(world, branch)?,
            StoreBackend::Mem(_) => EntityAliasIndex::new(),
        };
        let normalized_reveals: Vec<String> = if alias_idx.is_empty() {
            req.revealed_claims.clone()
        } else {
            req.revealed_claims
                .iter()
                .map(|c| {
                    normalize_iri_with_aliases(c, &alias_idx, snap.prefixes())
                        .unwrap_or_else(|| c.clone())
                })
                .collect()
        };

        let (reveal_diags, full_hidden) = validate_stage_reveals(
            snap.as_ref(),
            self.epistemic.as_ref(),
            &req.perspective,
            &normalized_reveals,
            &hidden_tokens,
            &[],
        )?;
        if !reveal_diags.is_empty() {
            return Ok((
                WorldStageOutcome {
                    admitted: false,
                    head,
                    committed_count: 0,
                    quarantined_count: 0,
                    diagnostics: reveal_diags,
                },
                shadow,
            ));
        }

        let exp = req.expected_head.as_deref().unwrap_or(head.as_str());
        if exp != head {
            return Err(WorldDiagError::from_spi(SpiError::CasConflict {
                expected: exp.to_string(),
                actual: format_cas_conflict(exp, &head),
            }));
        }

        let ttl_opt = req.turtle.as_deref().filter(|t| !t.trim().is_empty());
        let parsed_opt = match ttl_opt {
            Some(ttl) => match parse_turtle_world(ttl.as_bytes()) {
                Ok(p) => Some(p),
                Err(err) => {
                    let raw = DiagnosticItem::new(
                        "TURTLE_PARSE_ERROR",
                        "/turtle",
                        "DEC-012.TURTLE_PARSE_ERROR",
                        format!("拟提交 Turtle 解析失败：{err}"),
                        "请检查 Turtle 语法或开启 partial_admit=true 隔离边缘三元组。",
                    );
                    let diagnostics = sanitize_diagnostics_for_perspective(
                        &req.perspective,
                        &[raw],
                        &full_hidden,
                    );
                    return Ok((
                        WorldStageOutcome {
                            admitted: false,
                            head,
                            committed_count: 0,
                            quarantined_count: 0,
                            diagnostics,
                        },
                        shadow,
                    ));
                }
            },
            None => None,
        };

        let mut effective_prefixes = snap.prefixes().clone();
        if let Some(ref parsed) = parsed_opt {
            for (k, v) in &parsed.prefixes.prefixes {
                effective_prefixes.insert(k, v);
            }
        }
        if !req.aliases.is_empty() {
            match self.stage_register_aliases(
                world,
                branch,
                &req.perspective,
                &req.aliases,
                &effective_prefixes,
                &full_hidden,
            )? {
                AliasStageOutcome::Registered(updated) => alias_idx = updated,
                AliasStageOutcome::Rejected(diagnostics) => {
                    return Ok((
                        WorldStageOutcome {
                            admitted: false,
                            head,
                            committed_count: 0,
                            quarantined_count: 0,
                            diagnostics,
                        },
                        shadow,
                    ));
                }
            }
        }

        if !req.scoped_aliases.is_empty() {
            if let Some(diags) = self.stage_register_scoped_aliases(
                world,
                branch,
                &req.perspective,
                &req.scoped_aliases,
                &effective_prefixes,
                &full_hidden,
            )? {
                return Ok((
                    WorldStageOutcome {
                        admitted: false,
                        head,
                        committed_count: 0,
                        quarantined_count: 0,
                        diagnostics: diags,
                    },
                    shadow,
                ));
            }
        }

        let Some(mut parsed) = parsed_opt else {
            return Ok((
                WorldStageOutcome {
                    admitted: true,
                    head,
                    committed_count: 0,
                    quarantined_count: 0,
                    diagnostics: Vec::new(),
                },
                shadow,
            ));
        };

        normalize_parsed_world_with_aliases(&mut parsed, &alias_idx, &effective_prefixes);
        let quads: Vec<rena_rdf::term::Quad> = parsed
            .state_triples
            .into_iter()
            .map(|(s, p, o)| rena_rdf::term::Quad::triple(s, p, o))
            .collect();
        let cognition_adds: Vec<rena_world_spi::CognitionAssertion> =
            parsed.assertions_by_actor.into_values().flatten().collect();
        let op_id = req.operation_id.as_deref().unwrap_or("stage-op");

        if req.partial_admit {
            self.run_partial_stage_hooks(world, branch, exp, op_id, &quads, &cognition_adds)
                .map_err(WorldDiagError::from_spi)?;
            let rdf = self.rdf_backend()?;
            let pa = rdf.partial_admit_quads_with_cognition(
                world,
                branch,
                req.expected_head.as_deref(),
                &quads,
                &cognition_adds,
                op_id,
                &req.perspective,
                &full_hidden,
            )?;
            return Ok((
                WorldStageOutcome {
                    admitted: true,
                    head: pa.head,
                    committed_count: pa.committed_count,
                    quarantined_count: pa.quarantined_count,
                    diagnostics: pa.diagnostics,
                },
                shadow,
            ));
        }

        let committed_count = quads.len() + cognition_adds.len();
        let delta = WorldDelta {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            quad_inserts: quads,
            cognition_adds,
            ..Default::default()
        };
        let meta = StepReceiptMeta {
            operation_id: op_id.to_string(),
            actor: match &req.perspective {
                PerspectiveSpec::Actor { actor } => Some(actor.clone()),
                _ => None,
            },
            cause: "world_stage".to_string(),
        };
        match self
            .run_stage_admission_hooks(world, branch, exp, op_id, meta.actor.as_deref(), &delta)
            .and_then(|()| store.commit_cas(&exp.to_string(), &delta, &meta))
        {
            Ok(receipt) => Ok((
                WorldStageOutcome {
                    admitted: true,
                    head: receipt.new_head,
                    committed_count,
                    quarantined_count: 0,
                    diagnostics: Vec::new(),
                },
                shadow,
            )),
            Err(err @ (SpiError::CasConflict { .. } | SpiError::FocusBudgetExceeded(_))) => {
                Err(WorldDiagError::from_spi(err))
            }
            Err(err) => {
                let raw = DiagnosticItem::new(
                    "ADMISSION_DENIED",
                    "/turtle",
                    "DEC-012.STRICT_ADMISSION_FAILED",
                    format!("提交未通过准入校验：{err}"),
                    "请修正三元组约束，或传入 partial_admit=true 仅隔离异常三元组至 :quarantine。",
                );
                let diagnostics =
                    sanitize_diagnostics_for_perspective(&req.perspective, &[raw], &full_hidden);
                Ok((
                    WorldStageOutcome {
                        admitted: false,
                        head,
                        committed_count: 0,
                        quarantined_count: 0,
                        diagnostics,
                    },
                    shadow,
                ))
            }
        }
    }

    fn stage_register_aliases(
        &self,
        world: &str,
        branch: &str,
        perspective: &PerspectiveSpec,
        aliases: &BTreeMap<String, String>,
        prefixes: &PrefixMap,
        hidden_tokens: &BTreeSet<String>,
    ) -> Result<AliasStageOutcome, WorldDiagError> {
        let rdf = self.rdf_backend()?;
        let mut pairs = Vec::with_capacity(aliases.len());
        let check_actor = matches!(perspective, PerspectiveSpec::Actor { .. });
        for (raw_alias, raw_canon) in aliases {
            let alias = raw_alias.trim();
            let canon = raw_canon.trim();
            if alias.is_empty() || canon.is_empty() {
                let raw = DiagnosticItem::new(
                    "INVALID_ALIAS",
                    "/aliases",
                    "DEC-012.INVALID_ALIAS",
                    "实体别名与规范 IRI 均不得为空。",
                    "请为 aliases 映射提供非空的别名与目标 IRI。",
                );
                return Ok(AliasStageOutcome::Rejected(
                    sanitize_diagnostics_for_perspective(perspective, &[raw], hidden_tokens),
                ));
            }
            let canon_exp = prefixes.expand(canon);
            if check_actor && is_alias_pair_hidden(alias, &canon_exp, prefixes, hidden_tokens) {
                let raw = DiagnosticItem::new(
                    "POLICY_ERROR",
                    "/aliases",
                    "DEC-012.ALIAS_ACCESS_DENIED",
                    "当前角色视角无权注册或绑定受限实体别名。",
                    "请仅注册当前视角可见实体的别名。",
                );
                return Ok(AliasStageOutcome::Rejected(
                    sanitize_diagnostics_for_perspective(perspective, &[raw], hidden_tokens),
                ));
            }
            pairs.push((alias.to_string(), canon_exp));
        }
        let updated = rdf.register_entity_aliases(world, branch, &pairs)?;
        Ok(AliasStageOutcome::Registered(updated))
    }

    fn stage_register_scoped_aliases(
        &self,
        world: &str,
        branch: &str,
        perspective: &PerspectiveSpec,
        entries: &[ScopedAliasEntry],
        prefixes: &PrefixMap,
        hidden_tokens: &BTreeSet<String>,
    ) -> Result<Option<Vec<DiagnosticItem>>, WorldDiagError> {
        let rdf = self.rdf_backend()?;
        let check_actor = matches!(perspective, PerspectiveSpec::Actor { .. });
        let mut normalized = Vec::with_capacity(entries.len());
        for raw_entry in entries {
            let alias = raw_entry.alias_text.trim();
            let canon = raw_entry.canonical_iri.trim();
            if alias.is_empty() || canon.is_empty() {
                let raw = DiagnosticItem::new(
                    "INVALID_ALIAS",
                    "/scoped_aliases",
                    "DEC-012.INVALID_ALIAS",
                    "作用域别名与规范 IRI 均不得为空。",
                    "请为 scoped_aliases 提供非空 alias_text 与 canonical_iri。",
                );
                return Ok(Some(sanitize_diagnostics_for_perspective(
                    perspective,
                    &[raw],
                    hidden_tokens,
                )));
            }
            let canon_exp = prefixes.expand(canon);
            if check_actor && is_alias_pair_hidden(alias, &canon_exp, prefixes, hidden_tokens) {
                let raw = DiagnosticItem::new(
                    "POLICY_ERROR",
                    "/scoped_aliases",
                    "DEC-012.ALIAS_ACCESS_DENIED",
                    "当前角色视角无权注册或绑定受限实体作用域别名。",
                    "请仅注册当前视角可见实体的作用域别名。",
                );
                return Ok(Some(sanitize_diagnostics_for_perspective(
                    perspective,
                    &[raw],
                    hidden_tokens,
                )));
            }
            let mut copy = raw_entry.clone();
            copy.alias_text = alias.to_string();
            copy.canonical_iri = canon_exp;
            normalized.push(copy);
        }
        rdf.register_scoped_entity_aliases(world, branch, &normalized)?;
        Ok(None)
    }

    pub(crate) fn collect_hidden_tokens_for_perspective(
        &self,
        world: &str,
        branch: &str,
        snap: &dyn rena_world_spi::WorldView,
        perspective: &PerspectiveSpec,
    ) -> SpiResult<BTreeSet<String>> {
        let mut hidden_tokens = match &self.backend {
            StoreBackend::Rdf(rdf) => {
                let actor_opt = match perspective {
                    PerspectiveSpec::Actor { actor } => Some(actor.as_str()),
                    _ => None,
                };
                rdf.branch_hidden_cognition_tokens(world, branch, actor_opt)?
            }
            StoreBackend::Mem(_) => BTreeSet::new(),
        };
        match perspective {
            PerspectiveSpec::Actor { actor } => {
                let surface = extract_epistemic_surface(self.epistemic.as_ref(), snap, actor, &[])?;
                hidden_tokens.extend(surface.hidden_secrets);
                if let StoreBackend::Rdf(rdf) = &self.backend {
                    let entries = rdf.read_scoped_aliases(world, branch)?;
                    let (_, out_toks) =
                        filter_scoped_aliases(&entries, perspective, None, snap.prefixes());
                    hidden_tokens.extend(out_toks);
                }
                for vis in &surface.visible_identifiers {
                    hidden_tokens.remove(vis);
                }
            }
            PerspectiveSpec::Reader {
                reveal_cursor,
                revealed_events,
            } => {
                let log = self
                    .backend
                    .as_world_store()
                    .branch_replay_log(&world.to_string(), &branch.to_string())?;
                let surf = extract_reader_epistemic_surface(
                    self.epistemic.as_ref(),
                    snap,
                    &log,
                    *reveal_cursor,
                    revealed_events,
                    &[],
                )?;
                hidden_tokens.extend(surf.hidden_secrets);
                if let StoreBackend::Rdf(rdf) = &self.backend {
                    let vis_evs: BTreeSet<String> = surf
                        .reader_view
                        .visible_events
                        .iter()
                        .map(|e| e.event_id.clone())
                        .collect();
                    let entries = rdf.read_scoped_aliases(world, branch)?;
                    let (_, out_toks) = filter_scoped_aliases(
                        &entries,
                        perspective,
                        Some(&vis_evs),
                        snap.prefixes(),
                    );
                    hidden_tokens.extend(out_toks);
                }
                for vis in &surf.visible_identifiers {
                    hidden_tokens.remove(vis);
                }
            }
            PerspectiveSpec::Omniscient => {}
        }
        Ok(hidden_tokens)
    }

    /// Read quarantined triples stored in `:quarantine` for `(world, branch)`.
    pub fn read_quarantine(&self, world: &str, branch: &str) -> SpiResult<Vec<QuarantineRecord>> {
        self.rdf_backend()?.read_quarantine(world, branch)
    }

    /// Load the deterministic `EntityAliasIndex` for `(world, branch)`.
    pub fn load_alias_index(&self, world: &str, branch: &str) -> SpiResult<EntityAliasIndex> {
        self.rdf_backend()?.load_alias_index(world, branch)
    }

    /// Register `(alias, canonical_iri)` entries inside `:aliases` for `(world, branch)`.
    pub fn register_entity_aliases(
        &self,
        world: &str,
        branch: &str,
        pairs: &[(String, String)],
    ) -> SpiResult<EntityAliasIndex> {
        self.rdf_backend()?
            .register_entity_aliases(world, branch, pairs)
    }

    /// Resolve a surface entity reference via `:aliases` and `PrefixMap`.
    pub fn resolve_entity_alias(
        &self,
        world: &str,
        branch: &str,
        query: &str,
    ) -> SpiResult<(Option<String>, Vec<String>)> {
        self.rdf_backend()?
            .resolve_entity_alias(world, branch, query)
    }
}

enum AliasStageOutcome {
    Registered(EntityAliasIndex),
    Rejected(Vec<DiagnosticItem>),
}

pub(crate) fn is_alias_pair_hidden(
    alias: &str,
    canon_exp: &str,
    prefixes: &PrefixMap,
    hidden_tokens: &BTreeSet<String>,
) -> bool {
    if hidden_tokens.contains(alias) || hidden_tokens.contains(canon_exp) {
        return true;
    }
    let canon_cmp = prefixes.compact(canon_exp);
    if hidden_tokens.contains(&canon_cmp) {
        return true;
    }
    canon_exp
        .rsplit_once('#')
        .or_else(|| canon_exp.rsplit_once('/'))
        .or_else(|| canon_exp.rsplit_once(':'))
        .map(|(_, local)| local)
        .is_some_and(|local| hidden_tokens.contains(local))
}
