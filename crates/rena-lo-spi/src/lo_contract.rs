use crate::error::LoResult;
use crate::rmeta_vocab::MetaBindings;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Belnap 四值真值枚举（`T / F / U / C`）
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
    /// Belnap 信息序并运算（支持正向/负向同时存在时升格 `Conflict`）
    pub fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, x) | (x, Self::Unknown) => x,
            (Self::True, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Conflict,
        }
    }
}

/// 数据集主权模式（Mode U 上游正典 vs Mode R Rena 托管正典，锁定后不可变）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorityMode {
    Upstream,
    Rena,
}

/// 统一世界线引用（兼容 canonical 多命名图、CoW branch、请求级 overlay）
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LoRef {
    Canonical {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        generations: Option<BTreeMap<String, u64>>,
    },
    Branch {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head: Option<String>,
    },
    Overlay {
        id: String,
    },
}

/// 防 ABA / 防风洞抖动 / 防异章回放串扰只读缓存键
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SnapshotCacheKey {
    pub dataset_incarnation: usize,
    pub state_generation: u64,
    pub schema_epoch: u64,
    pub cursor: u64,
    pub ablation_mask_bits: u16,
    pub delta_digest: Option<[u8; 32]>,
}

/// 在线 JSON 协议的 RDF 1.2 词项表示（零 TriG 解析税，严格统一跨顺位 Wire JSON）
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JsonTerm {
    Iri {
        value: String,
    },
    Bnode {
        id: String,
    },
    Literal {
        lexical: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        datatype: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dir: Option<String>,
    },
    Triple {
        triple_term: Box<JsonTripleTerm>,
    },
}

/// RDF 1.2 嵌套三元组项在线 JSON 拆解结构（支持嵌套与空白节点主语）
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct JsonTripleTerm {
    pub s: JsonTerm,
    pub p: String,
    pub o: JsonTerm,
}

impl JsonTerm {
    pub fn from_rdf_term(term: &Term) -> Self {
        match term {
            Term::NamedNode(n) => Self::Iri { value: n.0.clone() },
            Term::BlankNode(b) => Self::Bnode { id: b.clone() },
            Term::Literal(l) => Self::Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.as_ref().map(|d| d.0.clone()),
                lang: l.lang.clone(),
                dir: l.dir.map(|d| d.as_str().to_string()),
            },
            Term::Triple(tt) => Self::Triple {
                triple_term: Box::new(JsonTripleTerm {
                    s: Self::from_rdf_term(tt.s()),
                    p: tt.p.0.clone(),
                    o: Self::from_rdf_term(tt.o()),
                }),
            },
        }
    }

    pub fn to_rdf_term(&self) -> Result<Term, String> {
        match self {
            Self::Iri { value } => Ok(Term::NamedNode(NamedNode::new(value.clone()))),
            Self::Bnode { id } => Ok(Term::BlankNode(id.clone())),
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
                    Some(other) => return Err(format!("invalid RDF 1.2 base direction: {other}")),
                };
                if parsed_dir.is_some() && lang.is_none() {
                    return Err("RDF 1.2 base direction requires language tag".to_string());
                }
                let mut lit = Literal {
                    lexical: lexical.clone(),
                    datatype: datatype.as_ref().map(|d| NamedNode::new(d.clone())),
                    lang: lang.clone(),
                    dir: parsed_dir,
                };
                lit.canonicalize();
                Ok(Term::Literal(lit))
            }
            Self::Triple { triple_term } => {
                let s = triple_term.s.to_rdf_term()?;
                let p = NamedNode::new(triple_term.p.clone());
                let o = triple_term.o.to_rdf_term()?;
                let tt = TripleTerm::new(s, p, o);
                Ok(Term::Triple(Arc::new(tt)))
            }
        }
    }
}

/// 10 维精细消融控制规格（锁定唯一 bit 0..9 位序，供 `#162` 3 天预验排障且绝不写正典）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AblationSpec {
    /// bit 0（仅限 Omniscient + Admin/Author，否则返 403）
    #[serde(default)]
    pub disable_epistemic_mask: bool,
    /// bit 1
    #[serde(default)]
    pub disable_srl_rules: bool,
    /// bit 2
    #[serde(default)]
    pub disable_shacl_scope_window: bool,
    /// bit 3
    #[serde(default)]
    pub disable_open_collapse: bool,
    /// bit 4
    #[serde(default)]
    pub disable_default_conflict_eliminator: bool,
    /// bit 5
    #[serde(default)]
    pub disable_ppr_awaken: bool,
    /// bit 6
    #[serde(default)]
    pub disable_dual_focus_bridge: bool,
    /// bit 7
    #[serde(default)]
    pub disable_salience_weighting: bool,
    /// bit 8
    #[serde(default)]
    pub disable_open_facts_overlay: bool,
    /// bit 9（非空置位）
    #[serde(default)]
    pub excluded_signal_facets: BTreeSet<String>,
}

impl AblationSpec {
    /// 锁死唯一 10-bit 缓存隔离位掩码
    pub fn ablation_mask_bits(&self) -> u16 {
        let mut bits = 0u16;
        if self.disable_epistemic_mask {
            bits |= 1 << 0;
        }
        if self.disable_srl_rules {
            bits |= 1 << 1;
        }
        if self.disable_shacl_scope_window {
            bits |= 1 << 2;
        }
        if self.disable_open_collapse {
            bits |= 1 << 3;
        }
        if self.disable_default_conflict_eliminator {
            bits |= 1 << 4;
        }
        if self.disable_ppr_awaken {
            bits |= 1 << 5;
        }
        if self.disable_dual_focus_bridge {
            bits |= 1 << 6;
        }
        if self.disable_salience_weighting {
            bits |= 1 << 7;
        }
        if self.disable_open_facts_overlay {
            bits |= 1 << 8;
        }
        if !self.excluded_signal_facets.is_empty() {
            bits |= 1 << 9;
        }
        bits
    }

    pub fn is_any_active(&self) -> bool {
        self.ablation_mask_bits() != 0
    }
}

/// 兼容 `?ablate=true` 与结构化 JSON 消融规格的双态入参
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AblateParam {
    Bool(bool),
    Spec(AblationSpec),
}

/// 不可变已编译 Schema 纪元快照（供跨顺位算子与缓存零二次查表复用）
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaEpochSnapshot {
    pub epoch: u64,
    pub activated_at_state_gen: u64,
    pub schema_digest: String,
    pub bindings: Arc<MetaBindings>,
    pub warnings: Vec<String>,
}

/// 曝光扇出上限命中记录（诚实写入响应 `truncations.exposure_fanout_capped`）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExposureFanoutCapEntry {
    pub hub_iri: String,
    pub property_iri: String,
    pub observed_fanout: usize,
    pub max_fanout: usize,
}

/// `OP1` 蒙眼阶段输出摘要（跨顺位传递给 `OP4` 与响应用）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpistemicStageOutput {
    pub perspective_iri: String,
    pub visible_triple_count: usize,
    pub exposure_fanout_capped: Vec<ExposureFanoutCapEntry>,
}

/// `OP3` 针对 `rmeta:perspectival=true` 冲突产出的纯领域中立重分类提示 DTO
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerspectivalReclassifyHintDto {
    pub shape_or_property_iri: String,
    pub conflicting_old_triple: JsonTripleTerm,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_new_triple: Option<JsonTripleTerm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_asserted_cursor: Option<u64>,
    pub current_cursor: u64,
    pub affected_perspectives: Vec<String>,
    pub remote_belief_holders: Vec<String>,
    pub target_world_truth: Truth4,
    pub target_holder_belief: Truth4,
}

/// `OP4` 在 `/lo/awaken` 阶段产出的纯只读输出（永不自动落盘）
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAwakenOutput {
    pub collapse_menus: Vec<serde_json::Value>,
}

/// `/lo/feed` 共享事件载荷（7 变体领域中立定义）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_kind", rename_all = "snake_case")]
pub enum LoFeedEventPayload {
    CanonicalUpdated {
        touched_graphs: BTreeMap<String, u64>,
    },
    SlotForced {
        slot_iri: String,
        remaining_candidates: Vec<JsonTerm>,
        keep_open: usize,
        exhausted: bool,
    },
    SchemaGrowthCandidate {
        predicate_iri: String,
        observed_count: u64,
    },
    CursorReconciled {
        cursor_watermark: u64,
        truncated_open_slots: u32,
        truncated_open_facts: u32,
        reset_tension_entries: u32,
    },
    EpochSwitched {
        new_epoch: u64,
        previous_epoch: u64,
        activated_at_state_gen: u64,
    },
    AssertionsReclassified {
        reclassify_tx_id: String,
        cursor: u64,
        retracted_count: usize,
        belief_records_added: usize,
    },
    FeedGapCompacted {
        requested_since: u64,
        oldest_retained_generation: u64,
    },
}

/// `canonical:reconcile` 门外计算的原子回滚增量（按图隔离，交由写门单事务提交）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenReconcileDelta {
    pub remove_open_quads: Vec<Quad>,
    pub add_open_quads: Vec<Quad>,
    pub remove_open_fact_quads: Vec<Quad>,
    pub truncated_open_slots: u32,
    pub truncated_open_facts: u32,
    pub reset_tension_entries_count: u32,
    pub post_reconcile_forced_events: Vec<LoFeedEventPayload>,
}

/// 零拷贝 MVCC 逻辑只读快照视图（跨顺位统一读接口）
pub trait LoSnapshotView: Send + Sync {
    fn dataset_name(&self) -> &str;
    fn resolved_ref(&self) -> &LoRef;
    fn dataset_incarnation(&self) -> usize;
    fn dataset_generation(&self) -> u64;
    fn effective_state_generation(&self) -> u64;
    fn graph_generations(&self) -> &BTreeMap<String, u64>;
    fn authority_mode(&self) -> AuthorityMode;
    fn cursor(&self) -> u64;
    fn active_epoch(&self) -> u64;
    fn cache_key(
        &self,
        ablation_mask_bits: u16,
        delta_digest: Option<[u8; 32]>,
    ) -> SnapshotCacheKey {
        SnapshotCacheKey {
            dataset_incarnation: self.dataset_incarnation(),
            state_generation: self.effective_state_generation(),
            schema_epoch: self.active_epoch(),
            cursor: self.cursor(),
            ablation_mask_bits,
            delta_digest,
        }
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        visitor: &mut dyn FnMut(&Quad) -> bool,
    );
    fn merged_quads_borrowed(&self, _include_open_facts: bool) -> Option<&[Quad]> {
        None
    }
    fn visit_open_facts(&self, visitor: &mut dyn FnMut(&Quad) -> bool);
    fn visit_open_slots(&self, visitor: &mut dyn FnMut(&Quad) -> bool);
    /// 当前视图中叠加层 / CoW 分支 / 请求内新增增量（供 `OP3` `validFrom > 0` 增量作用域判定，Carbon A9-1 + B1）
    fn visit_delta_adds(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        let _ = visitor;
    }
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, include_open_facts: bool) -> bool;
}

/// 统一 `Ref` 只读解析端口（落实终审 P2 裁定：统一返回 `LoResult<Arc<dyn LoSnapshotView>>`）
pub trait RefResolverReadPort: Send + Sync {
    fn resolve_read(
        &self,
        dataset: &str,
        target_ref: &LoRef,
        cursor_override: Option<u64>,
        overlay_adds: Option<&[Quad]>,
        overlay_deletes: Option<&[Quad]>,
    ) -> LoResult<Arc<dyn LoSnapshotView>>;
}

/// `OP4` 延迟坍缩只读探测钩子（`awaken` P5 阶段调用，物理只读；默认 `include_open_facts = false` 防野生事实误杀悬念）
pub trait OpenCollapseReadOp: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    fn inspect_on_awaken(
        &self,
        snap: &dyn LoSnapshotView,
        epoch: &SchemaEpochSnapshot,
        epistemic: &EpistemicStageOutput,
        touched: &BTreeSet<String>,
        ablation: &AblationSpec,
        include_open_facts: bool,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<OpenAwakenOutput>;
}

/// Mode U `canonical:reconcile` 门外重算钩子（供 PR-3/PR-4 原子联动）
pub trait OpenLifecycleReconciler: Send + Sync {
    fn prepare_reconcile_delta(
        &self,
        post_rollback_snap: &dyn LoSnapshotView,
        epoch: &SchemaEpochSnapshot,
        cursor_watermark: u64,
        cancel: Option<&AtomicBool>,
    ) -> LoResult<OpenReconcileDelta>;
}
