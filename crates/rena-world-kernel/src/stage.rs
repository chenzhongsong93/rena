//! Proposal stage guardrails: `Unfounded Reveal` interception & oracle-free diagnostics (`DEC-012`).

use rena_rdf::term::Term;
use rena_world_spi::{
    sanitize_diagnostics_for_perspective, ActorView, DiagnosticItem, EpistemicEngine,
    PerspectiveSpec, PrefixMap, ScopedAliasEntry, SpiError, SpiResult, Truth4, WorldView, COG_NS,
    PROV_NS, RDF_TYPE,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Input payload for proposal validation via `world_stage` (`POST /branches/{branch}/stage`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldStageRequest {
    #[serde(default)]
    pub perspective: PerspectiveSpec,
    #[serde(default)]
    pub revealed_claims: Vec<String>,
    #[serde(default)]
    pub turtle: Option<String>,
    #[serde(default)]
    pub aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub scoped_aliases: Vec<ScopedAliasEntry>,
    #[serde(default)]
    pub expected_head: Option<String>,
    #[serde(default)]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub partial_admit: bool,
    #[serde(default)]
    pub extra_roots: Vec<String>,
}

/// Structured output returned by `world_stage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldStageOutcome {
    pub admitted: bool,
    pub head: String,
    #[serde(default)]
    pub committed_count: usize,
    #[serde(default)]
    pub quarantined_count: usize,
    #[serde(default)]
    pub diagnostics: Vec<DiagnosticItem>,
}

/// Validate `Actor` reveal claims strictly against `actor_view.claim_truths` (`DEC-012`).
///
/// Any claim whose epistemic verdict for `actor` is `Truth4::Unknown` (either explicitly
/// or absent from assertions) is blocked with `UNFOUNDED_REVEAL` (`DEC-012.UNFOUNDED_REVEAL`).
/// Emits perspective-invariant diagnostics that never reveal whether the claim exists in hidden truth.
pub fn validate_stage_reveals(
    view: &dyn WorldView,
    epistemic: &dyn EpistemicEngine,
    perspective: &PerspectiveSpec,
    revealed_claims: &[String],
    extra_hidden_tokens: &BTreeSet<String>,
    extra_diagnostics: &[DiagnosticItem],
) -> SpiResult<(Vec<DiagnosticItem>, BTreeSet<String>)> {
    perspective.validate()?;
    let prefixes = view.prefixes();
    match perspective {
        PerspectiveSpec::Omniscient => Ok((extra_diagnostics.to_vec(), BTreeSet::new())),
        PerspectiveSpec::Reader { .. } => {
            let mut raw = vec![DiagnosticItem::new(
                "POLICY_ERROR",
                "/perspective",
                "DEC-009.READER_WRITE_FORBIDDEN",
                "Reader 只读视角禁止执行写入暂存操作。",
                "请切换为具有写权限的角色（actor）或全知（omniscient）视角后再执行写入。",
            )];
            raw.extend(extra_diagnostics.iter().cloned());
            Ok((
                sanitize_diagnostics_for_perspective(perspective, &raw, extra_hidden_tokens),
                extra_hidden_tokens.clone(),
            ))
        }
        PerspectiveSpec::Actor { actor } => {
            let actor_iri = prefixes.expand(actor);
            let actor_view = epistemic.project_view(view, &actor_iri)?;
            let mut hidden = collect_hidden_tokens_from_view(view, &actor_view, prefixes);
            hidden.extend(extra_hidden_tokens.iter().cloned());
            for vis in collect_visible_tokens_from_actor(&actor_view, prefixes, actor) {
                hidden.remove(&vis);
            }
            let mut raw = check_claim_verdicts(&actor_view, prefixes, revealed_claims);
            raw.extend(extra_diagnostics.iter().cloned());
            let sanitized = sanitize_diagnostics_for_perspective(perspective, &raw, &hidden);
            Ok((sanitized, hidden))
        }
    }
}

fn check_claim_verdicts(
    actor_view: &ActorView,
    prefixes: &PrefixMap,
    revealed_claims: &[String],
) -> Vec<DiagnosticItem> {
    let mut out = Vec::new();
    for (idx, raw) in revealed_claims.iter().enumerate() {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            out.push(DiagnosticItem::new(
                "UNFOUNDED_REVEAL",
                format!("/revealed_claims/{idx}"),
                "DEC-012.UNFOUNDED_REVEAL",
                "角色当前视角对该揭示主张缺少可证实依据（Truth4 == Unknown），禁止无据揭示隐藏事实。",
                "请提供非空主张标识，并先通过可观察事件建立该主张的证据链。",
            ));
            continue;
        }
        let expanded = prefixes.expand(trimmed);
        let compacted = prefixes.compact(&expanded);
        let verdict = actor_view
            .claim_truths
            .get(trimmed)
            .or_else(|| actor_view.claim_truths.get(&expanded))
            .or_else(|| actor_view.claim_truths.get(&compacted))
            .copied()
            .unwrap_or(Truth4::Unknown);
        if verdict == Truth4::Unknown {
            out.push(DiagnosticItem::new(
                "UNFOUNDED_REVEAL",
                format!("/revealed_claims/{idx}"),
                "DEC-012.UNFOUNDED_REVEAL",
                "角色当前视角对该揭示主张缺少可证实依据（Truth4 == Unknown），禁止无据揭示隐藏事实。",
                "请先通过可观察交互、公开事件或线索获取将认知推进至 True/False/Both 后再提交揭示。",
            ));
        }
    }
    if out.is_empty() && revealed_claims.iter().any(|c| c.trim().is_empty()) {
        return vec![DiagnosticItem::new(
            "UNFOUNDED_REVEAL",
            "/revealed_claims",
            "DEC-012.UNFOUNDED_REVEAL",
            "存在无有效主张依据的揭示请求（Truth4 == Unknown）。",
            "请移除无效揭示主张。",
        )];
    }
    let _ = SpiError::PolicyError;
    out
}

fn collect_visible_tokens_from_actor(
    actor_view: &ActorView,
    prefixes: &PrefixMap,
    raw_actor: &str,
) -> BTreeSet<String> {
    let mut vis = BTreeSet::new();
    insert_token_variants(&mut vis, prefixes, raw_actor);
    insert_token_variants(&mut vis, prefixes, &actor_view.actor);
    for (s, p, val) in &actor_view.visible_facts {
        insert_token_variants(&mut vis, prefixes, s);
        insert_token_variants(&mut vis, prefixes, p);
        insert_token_variants(&mut vis, prefixes, val.as_str());
    }
    for a in &actor_view.assertions {
        insert_token_variants(&mut vis, prefixes, &a.id);
        insert_token_variants(&mut vis, prefixes, &a.claim);
        insert_token_variants(&mut vis, prefixes, &a.holder);
        if let Some(src) = &a.source {
            insert_token_variants(&mut vis, prefixes, src);
        }
    }
    for (claim, t4) in &actor_view.claim_truths {
        if *t4 != Truth4::Unknown {
            insert_token_variants(&mut vis, prefixes, claim);
        }
    }
    vis
}

fn collect_hidden_tokens_from_view(
    view: &dyn WorldView,
    actor_view: &ActorView,
    prefixes: &PrefixMap,
) -> BTreeSet<String> {
    let mut hidden = BTreeSet::new();
    for q in view.state_quads() {
        record_term(&mut hidden, prefixes, &q.s);
        if q.p.0 != RDF_TYPE {
            record_term(&mut hidden, prefixes, &q.o);
        }
    }
    for v in collect_visible_tokens_from_actor(actor_view, prefixes, &actor_view.actor) {
        hidden.remove(&v);
    }
    hidden
}

fn record_term(out: &mut BTreeSet<String>, prefixes: &PrefixMap, t: &Term) {
    let raw = match t {
        Term::NamedNode(n) => &n.0,
        Term::BlankNode(b) => {
            out.insert(format!("_:{b}"));
            return;
        }
        Term::Literal(l) => {
            if l.lexical.chars().count() >= 2 && !is_vocab_or_generic(&l.lexical) {
                out.insert(l.lexical.clone());
            }
            return;
        }
        Term::Triple(_) => return,
    };
    if !is_vocab_or_generic(raw) {
        insert_token_variants(out, prefixes, raw);
    }
}

fn insert_token_variants(out: &mut BTreeSet<String>, prefixes: &PrefixMap, raw: &str) {
    if raw.is_empty() || is_vocab_or_generic(raw) {
        return;
    }
    let exp = prefixes.expand(raw);
    if is_vocab_or_generic(&exp) {
        return;
    }
    out.insert(raw.to_string());
    out.insert(exp.clone());
    let cmp = prefixes.compact(&exp);
    if !cmp.is_empty() && !is_vocab_or_generic(&cmp) {
        out.insert(cmp);
    }
    if let Some(local) = exp
        .rsplit_once('#')
        .or_else(|| exp.rsplit_once('/'))
        .or_else(|| exp.rsplit_once(':'))
        .map(|(_, l)| l)
    {
        if local.chars().count() >= 3 && !is_vocab_or_generic(local) {
            out.insert(local.to_string());
        }
    }
}

fn is_vocab_or_generic(s: &str) -> bool {
    s.starts_with("http://www.w3.org/1999/02/22-rdf-syntax-ns#")
        || s.starts_with("http://www.w3.org/2000/01/rdf-schema#")
        || s.starts_with("http://www.w3.org/2001/XMLSchema#")
        || s.starts_with(COG_NS)
        || s.starts_with(PROV_NS)
        || matches!(
            s.to_ascii_lowercase().as_str(),
            "rdf"
                | "rdfs"
                | "xsd"
                | "cog"
                | "world"
                | "prov"
                | "type"
                | "main"
                | "state"
                | "true"
                | "false"
                | "unknown"
                | "both"
                | "claim"
                | "actor"
                | "event"
        )
}
