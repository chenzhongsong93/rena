//! Pure-graph `world_context` retrieval bridge over `RdfWorldStore` + masked PPR (`DEC-009`..`DEC-011`).

use crate::alias::{
    filter_scoped_aliases, load_alias_index_from_graph, load_scoped_aliases_from_graph,
    EntityAliasIndex,
};
use crate::branch_meta::load_cow_meta;
use crate::codec::term_identity;
pub use crate::context_facts::WorldContextFact;
use crate::context_facts::{
    collect_allowed_from_visible, collect_context_entity_facts, run_ppr, run_visible_ppr,
    ContextFactSource,
};
use crate::store::RdfWorldStore;
use rena_rdf::term::{NamedNode, Term};
use rena_sparql::exec::ppr::PPR_DEFAULT_DAMPING;
use rena_storage::{Dataset, Graph};
use rena_world_spi::{
    cognition_graph_iri, DiagnosticItem, EpistemicEngine, PerspectiveSpec, PrefixMap, SpiError,
    SpiResult, WorldStore, MAX_READER_REVEALED_EVENTS, MAX_WORLD_CONTEXT_NODES, RDF_TYPE,
    REDACTED_MARKER,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashSet};
use std::fmt;
use std::sync::atomic::AtomicBool;

/// Default PageRank damping aligned with `rena_sparql::exec::ppr::PPR_DEFAULT_DAMPING`.
pub const DEFAULT_PPR_DAMPING: f64 = PPR_DEFAULT_DAMPING;

/// Request parameters for pure-graph `world_context` retrieval.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorldContextRequest {
    #[serde(default)]
    pub perspective: PerspectiveSpec,
    #[serde(default)]
    pub seeds: Vec<String>,
    #[serde(default)]
    pub damping: Option<f64>,
    #[serde(default)]
    pub max_nodes: Option<i64>,
    #[serde(default)]
    pub predicates: Option<Vec<String>>,
    #[serde(default)]
    pub include_facts: bool,
}

/// Ranked graph entity returned by `world_context` (literals strictly excluded).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldContextNode {
    pub id: String,
    pub compact_id: String,
    pub score: f64,
    pub node_kind: String,
}

/// Alias normalization record produced during seed resolution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasResolution {
    pub raw: String,
    pub canonical: String,
    pub matched_alias: bool,
}

/// Pure-graph context query response (`<= 200` nodes, non-interfering for restricted perspectives).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorldContextResult {
    pub world_id: String,
    pub branch_id: String,
    pub head: String,
    pub perspective: PerspectiveSpec,
    pub nodes: Vec<WorldContextNode>,
    pub truncated: bool,
    pub total_candidates: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alias_resolutions: Vec<AliasResolution>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entity_facts: Vec<WorldContextFact>,
}

/// Failure wrapper carrying both an `SpiError` and structured `diagnostics[]`.
#[derive(Debug, Clone)]
pub struct WorldDiagError {
    pub status: u16,
    pub error: SpiError,
    pub diagnostics: Vec<DiagnosticItem>,
}

impl WorldDiagError {
    pub fn from_diag(status: u16, error: SpiError, diag: DiagnosticItem) -> Self {
        Self {
            status,
            error,
            diagnostics: vec![diag],
        }
    }

    pub fn from_spi(error: SpiError) -> Self {
        let (status, code, rule) = match &error {
            SpiError::NotFound(_) => (404, "SPI_ERROR", "RENA.SPI_ERROR"),
            SpiError::CasConflict { .. } => (409, "SPI_ERROR", "RENA.SPI_ERROR"),
            SpiError::FocusBudgetExceeded(_) => {
                (422, "FOCUS_BUDGET_EXCEEDED", "RENA.FOCUS_BUDGET_EXCEEDED")
            }
            SpiError::Storage(_) | SpiError::BudgetExhausted(_) => {
                (500, "SPI_ERROR", "RENA.SPI_ERROR")
            }
            _ => (400, "SPI_ERROR", "RENA.SPI_ERROR"),
        };
        let d = DiagnosticItem::new(
            code,
            "",
            rule,
            error.to_string(),
            "请检查请求参数、分支状态与世界配置。",
        );
        Self::from_diag(status, error, d)
    }
}

impl fmt::Display for WorldDiagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl From<SpiError> for WorldDiagError {
    fn from(error: SpiError) -> Self {
        Self::from_spi(error)
    }
}

fn policy_diag(path: &str, rule: &str, msg: impl Into<String>, hint: &str) -> DiagnosticItem {
    DiagnosticItem::new("POLICY_ERROR", path, rule, msg, hint)
}

/// Validates perspective access for online context retrieval (`DEC-009`).
pub fn ensure_online_context_allowed(perspective: &PerspectiveSpec) -> Result<(), DiagnosticItem> {
    match perspective {
        PerspectiveSpec::Actor { actor } if actor.trim().is_empty() => Err(policy_diag(
            "/perspective/actor",
            "DEC-009.INVALID_ACTOR",
            "角色视角缺少有效的 actor 标识。",
            "请在 perspective.actor 中提供非空的角色标识。",
        )),
        PerspectiveSpec::Reader {
            revealed_events, ..
        } if revealed_events.len() > MAX_READER_REVEALED_EVENTS => Err(policy_diag(
            "/perspective/revealed_events",
            "DEC-009.READER_EVENTS_LIMIT_EXCEEDED",
            format!("reader.revealed_events 超出上限 {MAX_READER_REVEALED_EVENTS}。"),
            "请缩减 revealed_events 集合大小至 4096 以内。",
        )),
        _ => Ok(()),
    }
}

/// Fail closed when `Reader` perspective is passed to state-mutating operations (`DEC-009`).
pub fn ensure_online_write_allowed(perspective: &PerspectiveSpec) -> Result<(), DiagnosticItem> {
    if matches!(perspective, PerspectiveSpec::Reader { .. }) {
        return Err(policy_diag(
            "/perspective",
            "DEC-009.READER_WRITE_FORBIDDEN",
            "Reader 只读视角禁止执行 world_stage 或提案写入变更。",
            "请切换为具有写权限的角色（actor）或全知（omniscient）视角后再执行写入。",
        ));
    }
    ensure_online_context_allowed(perspective)
}

fn bad_request_diag(
    code: &str,
    path: &str,
    rule_id: &str,
    human: impl Into<String>,
    hint: &str,
) -> WorldDiagError {
    let d = DiagnosticItem::new(code, path, rule_id, human, hint);
    WorldDiagError::from_diag(400, SpiError::PolicyError(d.human_message.clone()), d)
}

impl<D: Dataset + Send + Sync + 'static> RdfWorldStore<D>
where
    D::G: Send + Sync,
{
    /// Retrieve up to 200 relevant non-literal nodes for a perspective (`DEC-009`..`DEC-011`).
    pub fn world_context(
        &self,
        world: &str,
        branch: &str,
        req: &WorldContextRequest,
        epistemic: Option<&dyn EpistemicEngine>,
        cancel: Option<&AtomicBool>,
    ) -> Result<WorldContextResult, WorldDiagError> {
        ensure_online_context_allowed(&req.perspective).map_err(|d| {
            WorldDiagError::from_diag(400, SpiError::PolicyError(d.human_message.clone()), d)
        })?;
        req.perspective.validate()?;
        let limit = match req.max_nodes {
            Some(n) if n <= 0 => {
                return Err(bad_request_diag(
                    "INVALID_MAX_NODES",
                    "/max_nodes",
                    "DEC-010.INVALID_MAX_NODES",
                    "max_nodes 必须为正整数（1..=200）。",
                    "请传入大于 0 的 max_nodes，或省略该字段以使用默认上限 200。",
                ));
            }
            Some(n) => (n as usize).min(MAX_WORLD_CONTEXT_NODES),
            None => MAX_WORLD_CONTEXT_NODES,
        };
        let damping = req.damping.unwrap_or(DEFAULT_PPR_DAMPING);
        if !damping.is_finite() || !(0.0..=1.0).contains(&damping) {
            let mut err = bad_request_diag(
                "INVALID_DAMPING",
                "/damping",
                "DEC-010.INVALID_DAMPING",
                "damping 参数必须为 [0.0, 1.0] 区间内的有限浮点数。",
                "请将 damping 设为 0.5（默认）或 [0.0, 1.0] 合法值。",
            );
            err.error = SpiError::NonFiniteNumber(err.error.to_string());
            return Err(err);
        }

        let g = self.graph()?;
        let snap = self.load_readonly_context_view_on_graph(&g, world, branch)?;
        let prefixes = snap.prefixes();
        let mut alias_index = load_alias_index_from_graph(&g, world, branch)?;
        let scoped_aliases = load_scoped_aliases_from_graph(&g, world, branch)?;
        drop(g);
        if !matches!(req.perspective, PerspectiveSpec::Reader { .. }) {
            let (scoped_idx, _) =
                filter_scoped_aliases(&scoped_aliases, &req.perspective, None, prefixes);
            for (k, v) in scoped_idx.entries() {
                let _ = alias_index.register(&k, &v);
            }
        }

        let pred_filter: Option<HashSet<NamedNode>> = req.predicates.as_ref().and_then(|list| {
            let mapped: HashSet<NamedNode> = list
                .iter()
                .filter(|p| !p.trim().is_empty())
                .map(|p| NamedNode::new(prefixes.expand(p.trim())))
                .collect();
            (!mapped.is_empty()).then_some(mapped)
        });

        let mut alias_resolutions = Vec::new();
        let mut head_override = None;
        let non_empty_seeds: Vec<&str> = req
            .seeds
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let need_ep = |role: &str| {
            epistemic.ok_or_else(|| {
                SpiError::PolicyError(format!("{role} perspective requires an EpistemicEngine"))
            })
        };
        let pf_ref = pred_filter.as_ref();
        let (ranked, fact_source): (Vec<(Term, f64)>, Option<ContextFactSource>) = match &req
            .perspective
        {
            PerspectiveSpec::Omniscient => {
                let state_quads = snap.state_quads();
                let s = resolve_seed_terms(
                    &non_empty_seeds,
                    &alias_index,
                    None,
                    prefixes,
                    false,
                    &mut alias_resolutions,
                );
                if req.include_facts {
                    let r = run_ppr(
                        state_quads
                            .iter()
                            .filter(|q| {
                                !matches!(q.s, Term::Literal(_)) && !matches!(q.o, Term::Literal(_))
                            })
                            .cloned(),
                        &s,
                        damping,
                        pf_ref,
                        cancel,
                    );
                    (r, Some(ContextFactSource::Quads(state_quads)))
                } else {
                    (run_ppr(state_quads, &s, damping, pf_ref, cancel), None)
                }
            }
            PerspectiveSpec::Actor { actor } => {
                let actor_view =
                    need_ep("actor")?.project_view(snap.as_ref(), &prefixes.expand(actor))?;
                let probe: HashSet<String> = non_empty_seeds
                    .iter()
                    .map(|r| {
                        alias_index
                            .resolve(r, prefixes)
                            .unwrap_or_else(|| prefixes.expand(r))
                    })
                    .collect();
                let allowed = collect_allowed_from_visible(
                    Some(&actor_view.actor),
                    &actor_view.visible_facts,
                    &actor_view.assertions,
                    prefixes,
                    &probe,
                );
                let visible_seeds = resolve_seed_terms(
                    &non_empty_seeds,
                    &alias_index,
                    Some(&allowed),
                    prefixes,
                    true,
                    &mut alias_resolutions,
                );
                run_visible_ppr(
                    actor_view.visible_facts,
                    &visible_seeds,
                    damping,
                    pf_ref,
                    req.include_facts,
                    cancel,
                )
            }
            PerspectiveSpec::Reader {
                reveal_cursor,
                revealed_events,
            } => {
                let log = self.branch_replay_log(&world.to_string(), &branch.to_string())?;
                let rview = need_ep("reader")?.project_reader_view(
                    snap.as_ref(),
                    &log,
                    *reveal_cursor,
                    revealed_events,
                )?;
                head_override = Some(rview.view_digest.clone());
                let vis_evs: BTreeSet<String> = rview
                    .visible_events
                    .iter()
                    .map(|e| e.event_id.clone())
                    .collect();
                let (mut reader_idx, _) = filter_scoped_aliases(
                    &scoped_aliases,
                    &req.perspective,
                    Some(&vis_evs),
                    prefixes,
                );
                let global_entries = alias_index.entries();
                let probe: HashSet<String> = global_entries
                    .iter()
                    .flat_map(|(_, v)| [v.clone(), prefixes.expand(v)])
                    .chain(
                        reader_idx
                            .entries()
                            .into_iter()
                            .map(|(_, v)| prefixes.expand(&v)),
                    )
                    .chain(non_empty_seeds.iter().map(|raw| prefixes.expand(raw)))
                    .collect();
                let allowed = collect_allowed_from_visible(
                    None,
                    &rview.visible_facts,
                    &rview.assertions,
                    prefixes,
                    &probe,
                );
                for (k, v) in global_entries {
                    if allowed.contains(&v) {
                        let _ = reader_idx.register(&k, &v);
                    }
                }
                let visible_seeds = resolve_seed_terms(
                    &non_empty_seeds,
                    &reader_idx,
                    Some(&allowed),
                    prefixes,
                    false,
                    &mut alias_resolutions,
                );
                run_visible_ppr(
                    rview.visible_facts,
                    &visible_seeds,
                    damping,
                    pf_ref,
                    req.include_facts,
                    cancel,
                )
            }
        };

        let total_candidates = ranked.len();
        let truncated = total_candidates > limit;
        let nodes: Vec<WorldContextNode> = ranked
            .into_iter()
            .take(limit)
            .filter_map(|(term, score)| term_to_context_node(&term, score, prefixes))
            .collect();
        let entity_facts = fact_source
            .map(|src| collect_context_entity_facts(src, &nodes, pred_filter.as_ref(), prefixes))
            .unwrap_or_default();

        Ok(WorldContextResult {
            world_id: world.to_string(),
            branch_id: branch.to_string(),
            head: head_override.unwrap_or_else(|| snap.head_digest().clone()),
            perspective: req.perspective.clone(),
            nodes,
            truncated,
            total_candidates,
            alias_resolutions,
            entity_facts,
        })
    }

    /// Collect raw cognition token strings for actors other than `visible_actor` (`DEC-012`).
    pub fn branch_hidden_cognition_tokens(
        &self,
        world: &str,
        branch: &str,
        visible_actor: Option<&str>,
    ) -> SpiResult<BTreeSet<String>> {
        let g = self.graph()?;
        let _ = load_cow_meta(&g, world, branch)?;
        let snap = self.snapshot(&world.to_string(), &branch.to_string())?;
        let prefixes = snap.prefixes();
        let mut vis_actor_graphs = BTreeSet::new();
        if let Some(raw) = visible_actor {
            vis_actor_graphs.insert(cognition_graph_iri(world, branch, raw));
            vis_actor_graphs.insert(cognition_graph_iri(world, branch, &prefixes.expand(raw)));
        }
        let cog_prefix = format!("urn:rena:world:{world}:branch:{branch}:cognition:");
        let mut hidden = BTreeSet::new();
        for ng in g.named_graphs() {
            if !ng.0.starts_with(&cog_prefix) || vis_actor_graphs.contains(&ng.0) {
                continue;
            }
            for q in g
                .quads_in_graph(&ng, None, None, None)
                .filter(|q| q.p.0 != RDF_TYPE)
            {
                let o = match &q.o {
                    Term::Literal(l) => l.lexical.clone(),
                    x => term_identity(x),
                };
                for t in [term_identity(&q.s), o] {
                    if t.chars().count() >= 2 {
                        hidden.insert(t);
                    }
                }
            }
        }
        Ok(hidden)
    }
}

fn resolve_seed_terms(
    raw_seeds: &[&str],
    idx: &EntityAliasIndex,
    allowed: Option<&HashSet<String>>,
    prefixes: &PrefixMap,
    mask_with_redacted: bool,
    out_res: &mut Vec<AliasResolution>,
) -> Vec<Term> {
    let mut seeds = Vec::with_capacity(raw_seeds.len());
    for &raw in raw_seeds {
        let (canon, matched) = match idx.resolve(raw, prefixes) {
            Some(c) => (c, true),
            None => (prefixes.expand(raw), false),
        };
        let visible = allowed.is_none_or(|a| a.contains(&canon));
        let canonical = if visible {
            canon.clone()
        } else if mask_with_redacted {
            REDACTED_MARKER.into()
        } else {
            prefixes.expand(raw)
        };
        out_res.push(AliasResolution {
            raw: raw.to_string(),
            canonical,
            matched_alias: visible && matched,
        });
        if visible {
            seeds.push(string_to_node_term(&canon));
        }
    }
    seeds
}

fn string_to_node_term(raw: &str) -> Term {
    if let Some(bnode) = raw.strip_prefix("_:") {
        Term::BlankNode(bnode.to_string())
    } else {
        Term::NamedNode(NamedNode::new(raw))
    }
}

fn term_to_context_node(term: &Term, score: f64, prefixes: &PrefixMap) -> Option<WorldContextNode> {
    match term {
        Term::NamedNode(n) => Some(WorldContextNode {
            id: n.0.clone(),
            compact_id: prefixes.compact(&n.0),
            score,
            node_kind: "iri".to_string(),
        }),
        Term::BlankNode(b) => {
            let id = format!("_:{b}");
            Some(WorldContextNode {
                id: id.clone(),
                compact_id: id,
                score,
                node_kind: "bnode".to_string(),
            })
        }
        Term::Literal(_) | Term::Triple(_) => None,
    }
}
