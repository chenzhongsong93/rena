//! Commit envelope, branch lineage, intent journal, and rebase/revert contracts (`WP-P2-1`).

use crate::error::{SpiError, SpiResult};
use crate::mechanism::{ActionInvocation, MechanismPatch};
use crate::model::{
    BranchId, HeadDigest, IntegrationBudget, StepReceiptMeta, WorldDelta, WorldId,
    MAX_FACT_TERM_DEPTH,
};
use crate::reader::CommittedStateEffects;
use crate::traits::WorldView;
use crate::truth::CognitionAssertion;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// Canonical causal kernel ABI version stamped onto persisted `IntentRecord`s.
pub const KERNEL_VERSION: &str = "rena-world-kernel/2.1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IntentTerm {
    Iri(String),
    Bnode(String),
    Literal {
        lexical: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        datatype: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    Triple(Box<(IntentTerm, String, IntentTerm)>),
}

impl IntentTerm {
    pub fn try_from_term(t: &Term) -> SpiResult<Self> {
        Self::try_from_term_depth(t, 0)
    }

    fn try_from_term_depth(t: &Term, depth: usize) -> SpiResult<Self> {
        if depth > MAX_FACT_TERM_DEPTH {
            return Err(SpiError::ParseError(format!(
                "IntentTerm TripleTerm nesting depth exceeds limit {MAX_FACT_TERM_DEPTH}"
            )));
        }
        match t {
            Term::NamedNode(n) => Ok(Self::Iri(n.0.clone())),
            Term::BlankNode(b) => Ok(Self::Bnode(b.clone())),
            Term::Literal(l) => Ok(Self::Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.as_ref().map(|d| d.0.clone()),
                lang: l.lang.clone(),
                dir: l.dir.map(|d| d.as_str().to_string()),
            }),
            Term::Triple(q) => Ok(Self::Triple(Box::new((
                Self::try_from_term_depth(q.s(), depth + 1)?,
                q.p.0.clone(),
                Self::try_from_term_depth(q.o(), depth + 1)?,
            )))),
        }
    }

    pub fn from_term(t: &Term) -> Self {
        match t {
            Term::NamedNode(n) => Self::Iri(n.0.clone()),
            Term::BlankNode(b) => Self::Bnode(b.clone()),
            Term::Literal(l) => Self::Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.as_ref().map(|d| d.0.clone()),
                lang: l.lang.clone(),
                dir: l.dir.map(|d| d.as_str().to_string()),
            },
            Term::Triple(q) => Self::Triple(Box::new((
                Self::from_term(q.s()),
                q.p.0.clone(),
                Self::from_term(q.o()),
            ))),
        }
    }

    pub fn try_to_term(&self) -> SpiResult<Term> {
        self.try_to_term_depth(0)
    }

    fn try_to_term_depth(&self, depth: usize) -> SpiResult<Term> {
        if depth > MAX_FACT_TERM_DEPTH {
            return Err(SpiError::ParseError(format!(
                "IntentTerm TripleTerm nesting depth exceeds limit {MAX_FACT_TERM_DEPTH}"
            )));
        }
        match self {
            Self::Iri(s) => Ok(Term::NamedNode(NamedNode::new(s))),
            Self::Bnode(b) => Ok(Term::BlankNode(b.clone())),
            Self::Literal {
                lexical,
                datatype,
                lang,
                dir,
            } => {
                let parsed_dir = match dir.as_deref() {
                    None => None,
                    Some("ltr") => Some(BaseDir::Ltr),
                    Some("rtl") => Some(BaseDir::Rtl),
                    Some(other) => {
                        return Err(SpiError::ParseError(format!(
                            "invalid RDF 1.2 literal base direction '{other}'"
                        )));
                    }
                };
                Ok(Term::Literal(Literal {
                    lexical: lexical.clone(),
                    datatype: datatype.as_ref().map(NamedNode::new),
                    lang: lang.clone(),
                    dir: parsed_dir,
                }))
            }
            Self::Triple(inner) => Ok(Term::Triple(Arc::new(TripleTerm::new(
                inner.0.try_to_term_depth(depth + 1)?,
                NamedNode::new(&inner.1),
                inner.2.try_to_term_depth(depth + 1)?,
            )))),
        }
    }

    pub fn to_term(&self) -> Term {
        match self {
            Self::Iri(s) => Term::NamedNode(NamedNode::new(s)),
            Self::Bnode(b) => Term::BlankNode(b.clone()),
            Self::Literal {
                lexical,
                datatype,
                lang,
                dir,
            } => Term::Literal(Literal {
                lexical: lexical.clone(),
                datatype: datatype.as_ref().map(NamedNode::new),
                lang: lang.clone(),
                dir: match dir.as_deref() {
                    Some("ltr") => Some(BaseDir::Ltr),
                    Some("rtl") => Some(BaseDir::Rtl),
                    _ => None,
                },
            }),
            Self::Triple(inner) => Term::Triple(Arc::new(TripleTerm::new(
                inner.0.to_term(),
                NamedNode::new(&inner.1),
                inner.2.to_term(),
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntentQuad {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub g: Option<String>,
    pub s: IntentTerm,
    pub p: String,
    pub o: IntentTerm,
}

impl IntentQuad {
    pub fn from_quad(q: &Quad) -> Self {
        Self {
            g: q.g.as_ref().map(|n| n.0.clone()),
            s: IntentTerm::from_term(&q.s),
            p: q.p.0.clone(),
            o: IntentTerm::from_term(&q.o),
        }
    }

    pub fn to_quad(&self) -> Quad {
        Quad {
            g: self.g.as_ref().map(NamedNode::new),
            s: self.s.to_term(),
            p: NamedNode::new(&self.p),
            o: self.o.to_term(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IntentKind {
    StepAction {
        invocation: ActionInvocation,
    },
    ContinuousAdvance {
        duration: f64,
        budget: IntegrationBudget,
    },
    Mutate {
        deletes: Vec<IntentQuad>,
        inserts: Vec<IntentQuad>,
        cognition_adds: Vec<CognitionAssertion>,
    },
    PatchPromote {
        patch: MechanismPatch,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntentRecord {
    pub seq: u64,
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub cause: String,
    pub kernel_version: String,
    pub kind: IntentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reveal_cursor: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub inherited: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effects: Option<CommittedStateEffects>,
}

impl IntentRecord {
    pub fn new(
        seq: u64,
        operation_id: impl Into<String>,
        actor: Option<String>,
        cause: impl Into<String>,
        kind: IntentKind,
    ) -> Self {
        Self {
            seq,
            operation_id: operation_id.into(),
            actor,
            cause: cause.into(),
            kernel_version: KERNEL_VERSION.to_string(),
            kind,
            reveal_cursor: None,
            inherited: false,
            effects: None,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            IntentKind::StepAction { .. } => "step_action",
            IntentKind::ContinuousAdvance { .. } => "continuous_advance",
            IntentKind::Mutate { .. } => "mutate",
            IntentKind::PatchPromote { .. } => "patch_promote",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorldCommitEnvelope {
    pub delta: WorldDelta,
    pub receipt_meta: StepReceiptMeta,
    pub intent: Option<IntentRecord>,
    pub anchored_at: Option<String>,
    pub trigger_webhooks: bool,
}

impl WorldCommitEnvelope {
    pub fn from_delta(delta: WorldDelta, receipt_meta: StepReceiptMeta) -> Self {
        Self {
            delta,
            receipt_meta,
            intent: None,
            anchored_at: None,
            trigger_webhooks: false,
        }
    }

    pub fn with_intent(mut self, intent: IntentRecord) -> Self {
        self.intent = Some(intent);
        self
    }

    pub fn with_anchored_at(mut self, anchored_at: Option<String>) -> Self {
        self.anchored_at = anchored_at;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanonizeStrategy {
    FastForward,
    CommutativeFastRebase,
    Resimulated,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonizeOptions {
    pub operation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchored_at: Option<String>,
    #[serde(default)]
    pub allow_commutative_fast_rebase: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_integrator: Option<crate::dynamics::IntegratorKind>,
}

impl Default for CanonizeOptions {
    fn default() -> Self {
        Self {
            operation_id: "canonize".to_string(),
            actor: None,
            anchored_at: None,
            allow_commutative_fast_rebase: true,
            target_integrator: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonizeReceipt {
    pub world_id: WorldId,
    pub source_branch: BranchId,
    pub target_branch: BranchId,
    pub source_head: HeadDigest,
    pub target_previous_head: HeadDigest,
    pub new_head: HeadDigest,
    pub strategy: CanonizeStrategy,
    pub replayed_intents: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub integrator_resimulated: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevertReceipt {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    pub reverted_exec_id: String,
    pub revert_exec_id: String,
    pub previous_head: HeadDigest,
    pub restored_head: HeadDigest,
    pub restored_time: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchLineageInfo {
    pub world_id: WorldId,
    pub branch_id: BranchId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_branch: Option<BranchId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_base_head: Option<HeadDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_base_snapshot_iri: Option<String>,
    pub current_head: HeadDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_snapshot_iri: Option<String>,
}

/// Hook evaluated before replaying each `IntentRecord` during `Resimulated` rebase (`P2-2` ready).
pub trait TurnBarrierHook: Send + Sync {
    fn before_replay_intent(
        &self,
        world: &WorldId,
        target_branch: &BranchId,
        intent: &IntentRecord,
        view: &dyn WorldView,
    ) -> SpiResult<()>;
}
