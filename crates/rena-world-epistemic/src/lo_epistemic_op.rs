//! Living Ontology v2 `OP1 EpistemicOp`：纯 `MetaBindings` 驱动的蒙眼四值认知投影（`T-02, T-08, T-18`）。
//!
//! 架构约束：
//! - 严禁任何本地名字符串嗅探（`belongsTo`/`atLocation`/`Actor` 等）；
//! - 仅识别 `rmeta:Perspective`、`rmeta:exposure` 子属性闭包、`rmeta:maxFanout`
//!   （默认硬顶 `32`、封顶 `256`）与 `rmeta:bridgeable=false`；
//! - 支持 RDF 1.2 `?b a rmeta:Belief ; rdf:reifies <<(s p o)>> ; rmeta:holder ?h ; rmeta:truthValue ?tv`
//!   Belnap 四值聚合，严格保留 `Truth4::False` 误信并计算纯四值代数差 `ΔTruth4`。

use crate::lo_epistemic_batch::LoEpistemicGraphIndex;
use crate::lo_epistemic_policy::VisibilityTier;
use crate::view_helpers::is_world_retracted;
use rena_lo_spi::{
    EpistemicStageOutput, JsonTerm, JsonTripleTerm, LoResult, MetaBindings, Truth4,
    RMETA_BRIDGEABLE, RMETA_CHANNEL, RMETA_CO_PRESENCE, RMETA_EXPOSURE, RMETA_MAX_FANOUT,
    RMETA_MEMBERSHIP, RMETA_PERSPECTIVE,
};
use rena_rdf::term::{Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_world_spi::RDFS_SUBCLASS_OF;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

const RDFS_SUBPROPERTY_OF: &str = "http://www.w3.org/2000/01/rdf-schema#subPropertyOf";

/// 曝光枢纽防扇出爆炸与禁误桥接判定结果（`T-18`）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubGuardDecision {
    Allow,
    BlockedUnbridgeable,
    CappedFanout {
        observed_fanout: usize,
        max_fanout: usize,
    },
}

/// 解析后的 RDF 1.2 Reifier 信念记录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReifiedBeliefRecord {
    pub belief_iri: String,
    pub holder_iri: String,
    pub target_triple: JsonTripleTerm,
    pub truth_value: Truth4,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_iri: Option<String>,
}

/// 认知势差类型（纯四值代数差 `ΔTruth4`）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpistemicGapKind {
    WorldTrueHolderFalse,
    WorldFalseHolderTrue,
    BeliefConflict,
}

/// `worldTruth` 与视角 `Belief` 的四值势差项
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpistemicGapRecord {
    pub kind: EpistemicGapKind,
    pub perspective_iri: String,
    pub triple: JsonTripleTerm,
    pub world_truth: Truth4,
    pub perspective_truth: Truth4,
}

/// `OP1` 蒙眼四值投影完整输出
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoEpistemicProjection {
    pub perspective_iri: String,
    pub exposed_peers: BTreeSet<String>,
    pub visible_triples: Vec<JsonTripleTerm>,
    pub belief_truths: BTreeMap<JsonTripleTerm, Truth4>,
    pub gaps: Vec<EpistemicGapRecord>,
    pub stage_output: EpistemicStageOutput,
}

/// 判定单个枢纽节点是否允许跨主体曝光桥接（`T-18`）
pub fn evaluate_hub_guard(
    bindings: &MetaBindings,
    hub_iri: &str,
    hub_types: &[String],
    observed_fanout: usize,
) -> HubGuardDecision {
    if !bindings.is_bridgeable(hub_iri, hub_types) {
        return HubGuardDecision::BlockedUnbridgeable;
    }
    let max_fanout = bindings.effective_max_fanout(hub_iri, hub_types);
    if observed_fanout > max_fanout {
        return HubGuardDecision::CappedFanout {
            observed_fanout,
            max_fanout,
        };
    }
    HubGuardDecision::Allow
}

/// 从任意状态/模式四元组中按纯 W3C `rdfs:subPropertyOf` / `rdfs:subClassOf` 与 `rmeta:` 元词表动态提取闭包。
pub(crate) fn extract_inline_meta_bindings(
    state_quads: &[Quad],
    schema_quads: &[Quad],
) -> MetaBindings {
    let mut sub_props: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut sub_classes: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut bindings = MetaBindings::default();
    bindings
        .perspective_classes
        .insert(RMETA_PERSPECTIVE.into());
    bindings.copresence_props.insert(RMETA_CO_PRESENCE.into());
    bindings.channel_props.insert(RMETA_CHANNEL.into());
    bindings.membership_props.insert(RMETA_MEMBERSHIP.into());

    for q in schema_quads.iter().chain(state_quads.iter()) {
        let Term::NamedNode(sn) = &q.s else { continue };
        if q.p.0 == RDFS_SUBPROPERTY_OF {
            if let Term::NamedNode(on) = &q.o {
                sub_props
                    .entry(on.0.clone())
                    .or_default()
                    .push(sn.0.clone());
            }
        } else if q.p.0 == RDFS_SUBCLASS_OF {
            if let Term::NamedNode(on) = &q.o {
                sub_classes
                    .entry(on.0.clone())
                    .or_default()
                    .push(sn.0.clone());
            }
        } else if q.p.0 == RMETA_MAX_FANOUT {
            if let Term::Literal(l) = &q.o {
                if let Ok(v) = l.lexical.trim().parse::<usize>() {
                    bindings.explicit_max_fanout.insert(sn.0.clone(), v);
                }
            }
        } else if q.p.0 == RMETA_BRIDGEABLE {
            if let Term::Literal(l) = &q.o {
                let norm = l.lexical.trim().to_ascii_lowercase();
                if matches!(norm.as_str(), "false" | "0") {
                    bindings.unbridgeable_iris.insert(sn.0.clone());
                }
            }
        }
    }

    expand_closure(&sub_classes, &mut bindings.perspective_classes);
    expand_closure(&sub_props, &mut bindings.copresence_props);
    expand_closure(&sub_props, &mut bindings.channel_props);
    expand_closure(&sub_props, &mut bindings.membership_props);

    // 直接挂在 rmeta:exposure 下的自定义子属性归入 copresence 拓扑集合
    let mut direct_exposure = BTreeSet::from([RMETA_EXPOSURE.to_string()]);
    expand_closure(&sub_props, &mut direct_exposure);
    for p in direct_exposure {
        if p != RMETA_EXPOSURE
            && !bindings.channel_props.contains(&p)
            && !bindings.membership_props.contains(&p)
        {
            bindings.copresence_props.insert(p);
        }
    }
    bindings
}

fn expand_closure(children_of: &BTreeMap<String, Vec<String>>, set: &mut BTreeSet<String>) {
    let mut stack: Vec<String> = set.iter().cloned().collect();
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_of.get(&cur) {
            for k in kids {
                if set.insert(k.clone()) {
                    stack.push(k.clone());
                }
            }
        }
    }
}

/// 执行纯元元数据驱动的 `OP1` 蒙眼四值认知投影（无游标版保持向后兼容）。
pub fn project_lo_epistemic_view(
    quads: &[Quad],
    bindings: &MetaBindings,
    perspective_iri: &str,
    include_world_gaps: bool,
    cancel: Option<&AtomicBool>,
) -> LoResult<LoEpistemicProjection> {
    project_lo_epistemic_view_at_cursor(
        quads,
        bindings,
        perspective_iri,
        include_world_gaps,
        None,
        cancel,
    )
}

/// 按游标门控执行双命名空间、Fail-Closed 认知可见性与四值 `OP1` 投影（`BUG-LO-05`）。
pub fn project_lo_epistemic_view_at_cursor(
    quads: &[Quad],
    bindings: &MetaBindings,
    perspective_iri: &str,
    include_world_gaps: bool,
    query_cursor: Option<u64>,
    cancel: Option<&AtomicBool>,
) -> LoResult<LoEpistemicProjection> {
    let index = LoEpistemicGraphIndex::build(quads, bindings, query_cursor, cancel)?;
    index.project_perspective(quads, perspective_iri, include_world_gaps, true, cancel)
}

pub(crate) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

pub(crate) fn quad_to_json(q: &Quad) -> JsonTripleTerm {
    JsonTripleTerm {
        s: JsonTerm::from_rdf_term(&q.s),
        p: q.p.0.clone(),
        o: JsonTerm::from_rdf_term(&q.o),
    }
}

pub(crate) fn triple_term_to_json(tt: &TripleTerm) -> JsonTripleTerm {
    JsonTripleTerm {
        s: JsonTerm::from_rdf_term(tt.s()),
        p: tt.p.0.clone(),
        o: JsonTerm::from_rdf_term(tt.o()),
    }
}

pub(crate) fn term_id_cow(t: &Term) -> Cow<'_, str> {
    match t {
        Term::NamedNode(n) => Cow::Borrowed(&n.0),
        Term::BlankNode(b) => Cow::Owned(format!("_:{b}")),
        Term::Literal(l) => Cow::Borrowed(&l.lexical),
        Term::Triple(tt) => Cow::Owned(format!(
            "<<({} {} {})>>",
            term_id_cow(tt.s()),
            tt.p.0,
            term_id_cow(tt.o())
        )),
    }
}

pub(crate) fn json_term_id(t: &JsonTerm) -> Option<Cow<'_, str>> {
    match t {
        JsonTerm::Iri { value } => Some(Cow::Borrowed(value)),
        JsonTerm::Bnode { id } => Some(Cow::Owned(format!("_:{id}"))),
        _ => None,
    }
}

pub(crate) fn parse_u64_lit(t: &Term) -> Option<u64> {
    if let Term::Literal(l) = t {
        l.lexical.trim().parse::<u64>().ok()
    } else {
        None
    }
}

pub(crate) fn build_epistemic_gaps(
    perspective_iri: &str,
    belief_truths: &BTreeMap<JsonTripleTerm, Truth4>,
    world_truths: &HashMap<JsonTripleTerm, Truth4>,
    canonical_fact_targets: &HashSet<JsonTripleTerm>,
) -> Vec<EpistemicGapRecord> {
    let mut gaps = Vec::new();
    for (triple, &pt) in belief_truths {
        let wt = world_truths.get(triple).copied().unwrap_or_else(|| {
            if canonical_fact_targets.contains(triple) {
                Truth4::True
            } else {
                Truth4::Unknown
            }
        });
        let kind = if pt == Truth4::Conflict {
            Some(EpistemicGapKind::BeliefConflict)
        } else if wt == Truth4::True && pt == Truth4::False {
            Some(EpistemicGapKind::WorldTrueHolderFalse)
        } else if is_world_retracted(Some(&wt)) && pt == Truth4::True {
            Some(EpistemicGapKind::WorldFalseHolderTrue)
        } else {
            None
        };
        if let Some(kind) = kind {
            gaps.push(EpistemicGapRecord {
                kind,
                perspective_iri: perspective_iri.to_string(),
                triple: triple.clone(),
                world_truth: wt,
                perspective_truth: pt,
            });
        }
    }
    gaps
}

pub(crate) fn parse_visibility_tier(t: &Term) -> VisibilityTier {
    let raw = match t {
        Term::Literal(l) => l.lexical.trim(),
        Term::NamedNode(n) => n.0.rsplit(['#', '/']).next().unwrap_or("").trim(),
        _ => "",
    };
    match raw.to_ascii_lowercase().as_str() {
        "public" | "global" | "common" => VisibilityTier::Public,
        "local" | "colocated" | "copresent" | "exposed" | "scene" | "channel" | "faction"
        | "members" => VisibilityTier::Exposed,
        _ => VisibilityTier::Private,
    }
}

pub(crate) fn named_or_blank_id(t: &Term) -> Option<String> {
    match t {
        Term::NamedNode(n) => Some(n.0.clone()),
        Term::BlankNode(b) => Some(format!("_:{b}")),
        _ => None,
    }
}
