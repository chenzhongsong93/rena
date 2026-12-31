use crate::error::{SpiError, SpiResult};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Belnap four-valued truth semantics extracted from `crates/rena-causal-finite/src/truth.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Truth4 {
    #[serde(rename = "T")]
    True,
    #[serde(rename = "F")]
    False,
    #[serde(rename = "U")]
    Unknown,
    #[serde(rename = "C")]
    Conflict,
}

impl Truth4 {
    pub fn supports(positive: bool, negative: bool) -> Self {
        match (positive, negative) {
            (true, false) => Self::True,
            (false, true) => Self::False,
            (false, false) => Self::Unknown,
            (true, true) => Self::Conflict,
        }
    }

    pub fn pair(self) -> (bool, bool) {
        match self {
            Self::True => (true, false),
            Self::False => (false, true),
            Self::Unknown => (false, false),
            Self::Conflict => (true, true),
        }
    }

    pub fn and(self, other: Self) -> Self {
        let (p, n) = self.pair();
        let (q, m) = other.pair();
        Self::supports(p && q, n || m)
    }

    pub fn or(self, other: Self) -> Self {
        let (p, n) = self.pair();
        let (q, m) = other.pair();
        Self::supports(p || q, n && m)
    }

    pub fn negate(self) -> Self {
        let (p, n) = self.pair();
        Self::supports(n, p)
    }

    pub fn from_bool(value: bool) -> Self {
        if value {
            Self::True
        } else {
            Self::False
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::True => "T",
            Self::False => "F",
            Self::Unknown => "U",
            Self::Conflict => "C",
        }
    }

    pub fn from_code(raw: &str) -> SpiResult<Self> {
        match raw.trim() {
            "T" | "True" | "true" => Ok(Self::True),
            "F" | "False" | "false" => Ok(Self::False),
            "U" | "Unknown" | "unknown" => Ok(Self::Unknown),
            "C" | "Conflict" | "conflict" => Ok(Self::Conflict),
            other => Err(SpiError::ParseError(format!(
                "invalid Truth4 code '{other}' (expected T/F/U/C)"
            ))),
        }
    }
}

/// Modality category for an epistemic record stored in an actor's isolated graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum EpistemicKind {
    Observed,
    Belief,
    Knowledge,
    Report,
}

impl EpistemicKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Observed => "Observed",
            Self::Belief => "Belief",
            Self::Knowledge => "Knowledge",
            Self::Report => "Report",
        }
    }

    pub fn parse_kind(raw: &str) -> SpiResult<Self> {
        match raw.trim() {
            "Observed" | "observed" => Ok(Self::Observed),
            "Belief" | "belief" => Ok(Self::Belief),
            "Knowledge" | "knowledge" => Ok(Self::Knowledge),
            "Report" | "report" => Ok(Self::Report),
            other => Err(SpiError::ParseError(format!(
                "invalid EpistemicKind '{other}'"
            ))),
        }
    }
}

impl std::str::FromStr for EpistemicKind {
    type Err = SpiError;

    fn from_str(raw: &str) -> SpiResult<Self> {
        Self::parse_kind(raw)
    }
}

/// Per-actor epistemic support entry persisted inside `cognition:{actor}` named graph.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CognitionAssertion {
    pub id: String,
    pub holder: String,
    pub kind: EpistemicKind,
    pub claim: String,
    pub truth: Truth4,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub timestamp_key: Option<String>,
}

/// Atomic change to an actor's epistemic ledger produced by observation or communication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CognitionDelta {
    pub actor: String,
    pub assertion: CognitionAssertion,
}

/// Explicit event visibility boundary controlling observation propagation (`DEC-008`, `T-02`).
///
/// Deliberately non-`Copy` because `Witnesses` carries a sorted witness `BTreeSet`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventVisibility {
    #[default]
    #[serde(alias = "public_at_location")]
    PublicByExposure,
    Witnesses(BTreeSet<String>),
    Covert,
}

impl EventVisibility {
    pub fn is_public_by_exposure(&self) -> bool {
        matches!(self, Self::PublicByExposure)
    }
}

/// Domain-neutral non-enforcing simulation anchor / latent seed (`DEC-013`, `T-02`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnchorSpec {
    pub id: String,
    /// Domain-neutral anchor role tag (e.g. `"question"`, `"attractor"`, `"dormant_seed"`, or IRI).
    pub kind: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_entities: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_stock: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activation_condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<f64>,
}

impl AnchorSpec {
    pub fn is_dormant_seed(&self) -> bool {
        self.kind.eq_ignore_ascii_case("dormant_seed")
            || self.kind.eq_ignore_ascii_case("DormantSeed")
    }

    pub fn validate(&self) -> SpiResult<()> {
        if self.id.trim().is_empty() {
            return Err(SpiError::ParseError("anchor id must be non-empty".into()));
        }
        if self.kind.trim().is_empty() {
            return Err(SpiError::ParseError("anchor kind must be non-empty".into()));
        }
        if let Some(w) = self.weight {
            if !w.is_finite() || w < 0.0 {
                return Err(SpiError::NonFiniteNumber(format!(
                    "anchor '{}' weight must be finite non-negative, got {w}",
                    self.id
                )));
            }
        }
        Ok(())
    }
}
