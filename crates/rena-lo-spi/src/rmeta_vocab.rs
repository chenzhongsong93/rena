use std::collections::{BTreeMap, BTreeSet};

/// Rena Living Ontology v2 公共元元数据本体 IRI 与命名空间
pub const RMETA_ONTOLOGY_IRI: &str = "https://rena.xingdongweitu.com/meta";
pub const RMETA_NS: &str = "https://rena.xingdongweitu.com/meta#";

/// 内部系统控制图私有命名空间（严格隔离于公共 W3C rmeta: 词表之外，防污染 boot_self_check 闭合集）
pub const LO_SYS_NS: &str = "urn:rena:lo:sys#";

/// 受管系统命名图 IRI 常量（跨顺位单源真相）
pub const LO_CONTROL_GRAPH: &str = "urn:rena:lo:control";
pub const LO_SCHEMA_EPOCH_GRAPH_PREFIX: &str = "urn:rena:lo:schema:epoch:";
pub const LO_OPEN_FACTS_GRAPH: &str = "urn:rena:lo:open_facts";
pub const LO_OPEN_SLOTS_GRAPH: &str = "urn:rena:lo:open_slots";
pub const LO_FEED_GRAPH: &str = "urn:rena:lo:feed";
pub const LO_BRANCHES_GRAPH: &str = "urn:rena:lo:branches";
pub const LO_MARKINGS_GRAPH: &str = "urn:rena:lo:markings";
pub const LO_LEDGER_GRAPH: &str = "urn:rena:lo:ledger";
pub const LO_PROPOSALS_GRAPH: &str = "urn:rena:lo:proposals";

/// Mandatory Marking / RLS 系统谓词（位于 `urn:rena:lo:sys#`，零污染 `rmeta:`）
pub const LO_SYS_MARKING_POLICY_ENABLED: &str = "urn:rena:lo:sys#markingPolicyEnabled";
pub const LO_SYS_DEFAULT_REQUIRED_MARKING: &str = "urn:rena:lo:sys#defaultRequiredMarking";
pub const LO_SYS_REQUIRED_MARKING: &str = "urn:rena:lo:sys#requiredMarking";
pub const LO_SYS_DENIED_MARKING: &str = "urn:rena:lo:sys#deniedMarking";
pub const LO_SYS_MARKINGS_GENERATION: &str = "urn:rena:lo:sys#markingsGeneration";
pub const LO_SYS_EXPOSURE_PROPAGATION_ENABLED: &str = "urn:rena:lo:sys#exposurePropagationEnabled";
pub const LO_SYS_MARKING_RULE: &str = "urn:rena:lo:sys#MarkingRule";
pub const LO_SYS_MARKING_TARGET_KIND: &str = "urn:rena:lo:sys#markingTargetKind";
pub const LO_SYS_MARKING_TARGET_IRI: &str = "urn:rena:lo:sys#markingTargetIri";
pub const LO_SYS_MARKING_REIFIER_IRI: &str = "urn:rena:lo:sys#markingReifierIri";
pub const LO_SYS_MARKING_TRIPLE_TERM: &str = "urn:rena:lo:sys#markingTripleTerm";

/// 内部控制图系统谓词（均位于 `urn:rena:lo:sys#`，绝不注入 `rmeta:`）
pub const LO_SYS_ACTIVE_EPOCH: &str = "urn:rena:lo:sys#activeEpoch";
pub const LO_SYS_EPOCH_ACTIVATED_AT_STATE_GEN: &str = "urn:rena:lo:sys#epochActivatedAtStateGen";
pub const LO_SYS_AUTHORITY_MODE: &str = "urn:rena:lo:sys#authorityMode";
pub const LO_SYS_CANONICAL_GRAPH: &str = "urn:rena:lo:sys#canonicalGraph";
pub const LO_DEFAULT_GRAPH_SENTINEL: &str = "urn:rena:lo:default";
pub const LO_BRANCH_GRAPH_PREFIX: &str = "urn:rena:lo:branch:";
pub const LO_SYS_CURSOR_WATERMARK: &str = "urn:rena:lo:sys#cursorWatermark";
pub const LO_SYS_UPSTREAM_REV: &str = "urn:rena:lo:sys#upstreamRev";
pub const LO_SYS_MIN_RETAINED_FEED_GEN: &str = "urn:rena:lo:sys#minRetainedFeedGen";
pub const LO_SYS_LAST_PERSISTED_FEED_GEN: &str = "urn:rena:lo:sys#lastPersistedFeedGen";
pub const LO_SYS_LAST_PERSISTED_TXID: &str = "urn:rena:lo:sys#lastPersistedTxid";
pub const LO_SYS_LAST_RECONCILE_KEY: &str = "urn:rena:lo:sys#lastReconcileKey";
pub const LO_SYS_LAST_RECONCILE_RESULT: &str = "urn:rena:lo:sys#lastReconcileResult";

/// `/lo/feed` 事件四元组谓词（位于 `urn:rena:lo:sys#`）
pub const LO_SYS_FEED_GENERATION: &str = "urn:rena:lo:sys#feedGeneration";
pub const LO_SYS_FEED_EVENT_KIND: &str = "urn:rena:lo:sys#feedEventKind";
pub const LO_SYS_FEED_CURSOR: &str = "urn:rena:lo:sys#feedCursor";
pub const LO_SYS_FEED_TS_MS: &str = "urn:rena:lo:sys#feedTsMs";
pub const LO_SYS_FEED_PAYLOAD_JSON: &str = "urn:rena:lo:sys#feedPayloadJson";

/// 分支控制元数据谓词（位于 `urn:rena:lo:sys#`）
pub const LO_SYS_BRANCH_CREATED_AT_MS: &str = "urn:rena:lo:sys#branchCreatedAtMs";
pub const LO_SYS_BRANCH_TTL_MS: &str = "urn:rena:lo:sys#branchTtlMs";
pub const LO_SYS_BRANCH_EXPIRES_AT_MS: &str = "urn:rena:lo:sys#branchExpiresAtMs";
pub const LO_SYS_BRANCH_BASE_STATE_GEN: &str = "urn:rena:lo:sys#branchBaseStateGen";
pub const LO_SYS_BRANCH_PERSISTENT: &str = "urn:rena:lo:sys#branchPersistent";

/// 开放生命周期游标与张力日志谓词（位于 `urn:rena:lo:sys#`）
pub const LO_SYS_FACT_CURSOR: &str = "urn:rena:lo:sys#factCursor";
pub const LO_SYS_SLOT_CURSOR: &str = "urn:rena:lo:sys#slotCursor";
pub const LO_SYS_SLOT_STATUS: &str = "urn:rena:lo:sys#slotStatus";
pub const LO_SYS_SLOT_COLLAPSED_VALUE: &str = "urn:rena:lo:sys#collapsedValue";
pub const LO_SYS_SLOT_COLLAPSED_AT: &str = "urn:rena:lo:sys#collapsedAt";
pub const LO_SYS_SLOT_ARCHIVED_AT: &str = "urn:rena:lo:sys#archivedAt";
pub const LO_SYS_ARCHIVED_SLOT_FLOOR: &str = "urn:rena:lo:sys#archivedSlotFloor";
pub const LO_SYS_FACT_PREDICATE: &str = "urn:rena:lo:sys#factPredicate";
pub const LO_SYS_FACT_OBSERVED_COUNT: &str = "urn:rena:lo:sys#factObservedCount";
pub const LO_SYS_FACT_PROMOTED_EPOCH: &str = "urn:rena:lo:sys#factPromotedEpoch";
pub const LO_SYS_RECLASSIFY_TX_ID: &str = "urn:rena:lo:sys#reclassifyTxId";
pub const LO_SYS_TOMBSTONE: &str = "urn:rena:lo:sys#tombstone";

/// 统一混合时钟、槽位遮蔽、隔离分支与定时事件系统谓词（WP-2 `#217`）
pub const LO_VIRTUAL_CLOCK_IRI: &str = "urn:rena:lo:clock";
pub const LO_CLOCK_SUBJECT: &str = "urn:rena:lo:clock";
pub const LO_SYS_TICK: &str = "urn:rena:lo:sys#tick";
pub const LO_SYS_SIM_TIME: &str = "urn:rena:lo:sys#simTime";
pub const LO_SYS_TIME_UNIT: &str = "urn:rena:lo:sys#timeUnit";
pub const LO_SYS_REPLACES_PREDICATE_SLOT: &str = "urn:rena:lo:sys#replacesPredicateSlot";
pub const LO_SYS_ANY_OBJECT: &str = "urn:rena:lo:sys#anyObject";
pub const LO_SYS_BRANCH_ISOLATE_BASE: &str = "urn:rena:lo:sys#branchIsolateBase";
pub const LO_SYS_BRANCH_BASE_REF: &str = "urn:rena:lo:sys#branchBaseRef";
pub const LO_SYS_BRANCH_PARENT: &str = "urn:rena:lo:sys#branchParent";
pub const LO_SYS_SCHEDULED_EVENT: &str = "urn:rena:lo:sys#ScheduledEvent";
pub const LO_SYS_EVENT_ID: &str = "urn:rena:lo:sys#eventId";
pub const LO_SYS_DUE_SIM_TIME: &str = "urn:rena:lo:sys#dueSimTime";
pub const LO_SYS_DUE_TICK: &str = "urn:rena:lo:sys#dueTick";
pub const LO_SYS_PRIORITY: &str = "urn:rena:lo:sys#priority";
pub const LO_SYS_CANCELLED: &str = "urn:rena:lo:sys#cancelled";
pub const LO_SYS_EVENT_PAYLOAD_JSON: &str = "urn:rena:lo:sys#eventPayloadJson";
pub const LO_SYS_IDEMPOTENCY_KEY: &str = "urn:rena:lo:sys#idempotencyKey";
pub const LO_SYS_IDEMPOTENCY_DIGEST: &str = "urn:rena:lo:sys#idempotencyDigest";
pub const LO_SYS_IDEMPOTENCY_RESULT_JSON: &str = "urn:rena:lo:sys#idempotencyResultJson";
pub const LO_SYS_MECHANISMS_JSON: &str = "urn:rena:lo:sys#mechanismsJson";

/// 生成受管 CoW 分支图 IRI：`urn:rena:lo:branch:{name}`
pub fn lo_branch_graph_iri(branch_name: &str) -> String {
    format!("{LO_BRANCH_GRAPH_PREFIX}{branch_name}")
}

/// 只读内置 W3C 1.2 元词表与元形状原始文本
pub const RMETA_TTL_RAW: &str = include_str!("assets/rmeta.ttl");
pub const RMETA_SHAPES_TTL_RAW: &str = include_str!("assets/rmeta-shapes.ttl");

/// 内核曝光扇出默认安全硬顶与配置上限（T-18）
pub const DEFAULT_EXPOSURE_MAX_FANOUT: usize = 32;
pub const HARD_CEILING_EXPOSURE_MAX_FANOUT: usize = 256;

// M1 认知主体与 Belnap 四值信念
pub const RMETA_PERSPECTIVE: &str = "https://rena.xingdongweitu.com/meta#Perspective";
pub const RMETA_BELIEF: &str = "https://rena.xingdongweitu.com/meta#Belief";
pub const RMETA_HOLDER: &str = "https://rena.xingdongweitu.com/meta#holder";
pub const RMETA_TRUTH_VALUE: &str = "https://rena.xingdongweitu.com/meta#truthValue";
pub const RMETA_SOURCE: &str = "https://rena.xingdongweitu.com/meta#source";
pub const RMETA_TRUTH4: &str = "https://rena.xingdongweitu.com/meta#Truth4";
pub const RMETA_TRUE: &str = "https://rena.xingdongweitu.com/meta#True";
pub const RMETA_FALSE: &str = "https://rena.xingdongweitu.com/meta#False";
pub const RMETA_UNKNOWN: &str = "https://rena.xingdongweitu.com/meta#Unknown";
pub const RMETA_CONFLICT: &str = "https://rena.xingdongweitu.com/meta#Conflict";
pub const RMETA_WORLD_TRUTH: &str = "https://rena.xingdongweitu.com/meta#worldTruth";

// M2 曝光拓扑与防扇出/防误桥接护栏
pub const RMETA_EXPOSURE: &str = "https://rena.xingdongweitu.com/meta#exposure";
pub const RMETA_CO_PRESENCE: &str = "https://rena.xingdongweitu.com/meta#coPresence";
pub const RMETA_CHANNEL: &str = "https://rena.xingdongweitu.com/meta#channel";
pub const RMETA_MEMBERSHIP: &str = "https://rena.xingdongweitu.com/meta#membership";
pub const RMETA_MAX_FANOUT: &str = "https://rena.xingdongweitu.com/meta#maxFanout";
pub const RMETA_BRIDGEABLE: &str = "https://rena.xingdongweitu.com/meta#bridgeable";

// M3 未定之事 / 镜头外延迟坍缩
pub const RMETA_OPEN: &str = "https://rena.xingdongweitu.com/meta#Open";
pub const RMETA_ABOUT: &str = "https://rena.xingdongweitu.com/meta#about";
pub const RMETA_ON_PROPERTY: &str = "https://rena.xingdongweitu.com/meta#onProperty";
pub const RMETA_CANDIDATE: &str = "https://rena.xingdongweitu.com/meta#candidate";
pub const RMETA_COLLAPSE_GUARD: &str = "https://rena.xingdongweitu.com/meta#collapseGuard";
pub const RMETA_KEEP_OPEN: &str = "https://rena.xingdongweitu.com/meta#keepOpen";
pub const RMETA_ENTANGLED_WITH: &str = "https://rena.xingdongweitu.com/meta#entangledWith";

// M4 显著度、游标陈旧度窗口与通用信号维度顶层
pub const RMETA_SALIENCE: &str = "https://rena.xingdongweitu.com/meta#salience";
pub const RMETA_STALENESS_WINDOW: &str = "https://rena.xingdongweitu.com/meta#stalenessWindow";
pub const RMETA_SIGNAL: &str = "https://rena.xingdongweitu.com/meta#signal";

// M5 视角降级反转许可
pub const RMETA_PERSPECTIVAL: &str = "https://rena.xingdongweitu.com/meta#perspectival";

// M6 演进游标与 Schema 纪元双轴
pub const RMETA_CURSOR: &str = "https://rena.xingdongweitu.com/meta#cursor";
pub const RMETA_EPOCH: &str = "https://rena.xingdongweitu.com/meta#Epoch";
pub const RMETA_IN_EPOCH: &str = "https://rena.xingdongweitu.com/meta#inEpoch";
pub const RMETA_VALID_FROM: &str = "https://rena.xingdongweitu.com/meta#validFrom";
pub const RMETA_VALID_UNTIL: &str = "https://rena.xingdongweitu.com/meta#validUntil";
pub const RMETA_SUPERSEDES: &str = "https://rena.xingdongweitu.com/meta#supersedes";

// SPARQL 1.2 RL 规则节点载体
pub const RMETA_RULE_SET: &str = "https://rena.xingdongweitu.com/meta#RuleSet";
pub const RMETA_PROLOGUE: &str = "https://rena.xingdongweitu.com/meta#prologue";
pub const RMETA_RULE: &str = "https://rena.xingdongweitu.com/meta#Rule";
pub const RMETA_IN_RULE_SET: &str = "https://rena.xingdongweitu.com/meta#inRuleSet";
pub const RMETA_SRL: &str = "https://rena.xingdongweitu.com/meta#srl";
pub const RMETA_SRL_TEXT: &str = "https://rena.xingdongweitu.com/meta#SRLText";

/// `rmeta:Truth4` 的 4 个规范个体 IRI（在 `rmeta.ttl` 中通过 `owl:oneOf` 声明）
pub const RMETA_TRUTH4_INDIVIDUALS: &[&str] =
    &[RMETA_TRUE, RMETA_FALSE, RMETA_UNKNOWN, RMETA_CONFLICT];

/// 检测 IRI 是否属于 `0.12.0` (`D2-B`) 已移除/重命名的 8 个旧 `rmeta:*` 词项，返回其局部名。
pub fn removed_rmeta_primitive_local(iri: &str) -> Option<&'static str> {
    let local = iri.strip_prefix(RMETA_NS)?;
    match local {
        "Audience" => Some("Audience"),
        "Commitment" => Some("Commitment"),
        "setup" => Some("setup"),
        "payoff" => Some("payoff"),
        "dueBy" => Some("dueBy"),
        "dormancyWindow" => Some("dormancyWindow"),
        "tensionCharge" => Some("tensionCharge"),
        "drift" => Some("drift"),
        _ => None,
    }
}

/// 针对已移除/重命名的 `rmeta:*` 词项返回领域中立替代迁移指引。
pub fn removed_rmeta_replacement_hint(local: &str) -> &'static str {
    match local {
        "Audience" => "use rmeta:Perspective and WP-1 Mandatory Marking RLS",
        "dormancyWindow" => "use rmeta:stalenessWindow (and optional /lo/awaken staleness_weight)",
        "Commitment" | "setup" | "payoff" | "dueBy" => {
            "use Build-With pack roblig:* (tests/fixtures/build-with-packs/obligation-sla.ttl) or ScheduledEvent"
        }
        "tensionCharge" | "drift" => {
            "use CollapseMenuDto.elimination_ratio_bp or domain subproperties of rmeta:signal with rmeta:salience"
        }
        _ => "use rmeta.ttl v2 core terms",
    }
}

/// `rmeta.ttl` v2 中全部 36 个已声明 `rmeta:` 主语词项（用于启动期双向闭合校验 $S_{\text{ttl}} \triangle S_{\text{rust}} = \emptyset$）
pub const ALL_RMETA_VOCAB_IRIS: &[&str] = &[
    // M1 (7 subjects)
    RMETA_PERSPECTIVE,
    RMETA_BELIEF,
    RMETA_HOLDER,
    RMETA_TRUTH_VALUE,
    RMETA_SOURCE,
    RMETA_TRUTH4,
    RMETA_WORLD_TRUTH,
    // M2 (6 subjects)
    RMETA_EXPOSURE,
    RMETA_CO_PRESENCE,
    RMETA_CHANNEL,
    RMETA_MEMBERSHIP,
    RMETA_MAX_FANOUT,
    RMETA_BRIDGEABLE,
    // M3 (7 subjects)
    RMETA_OPEN,
    RMETA_ABOUT,
    RMETA_ON_PROPERTY,
    RMETA_CANDIDATE,
    RMETA_COLLAPSE_GUARD,
    RMETA_KEEP_OPEN,
    RMETA_ENTANGLED_WITH,
    // M4 (3 subjects)
    RMETA_SALIENCE,
    RMETA_STALENESS_WINDOW,
    RMETA_SIGNAL,
    // M5 (1 subject)
    RMETA_PERSPECTIVAL,
    // M6 (6 subjects)
    RMETA_CURSOR,
    RMETA_EPOCH,
    RMETA_IN_EPOCH,
    RMETA_VALID_FROM,
    RMETA_VALID_UNTIL,
    RMETA_SUPERSEDES,
    // SRL carrier (6 subjects)
    RMETA_RULE_SET,
    RMETA_PROLOGUE,
    RMETA_RULE,
    RMETA_IN_RULE_SET,
    RMETA_SRL,
    RMETA_SRL_TEXT,
];

/// 判断 IRI 是否落入只读公共元词表命名空间（含本体 IRI 本身）
pub fn is_rmeta_iri(iri: &str) -> bool {
    iri == RMETA_ONTOLOGY_IRI || iri.starts_with(RMETA_NS)
}

/// 生成不可变 Schema 纪元图 IRI：`urn:rena:lo:schema:epoch:{epoch}`
pub fn schema_epoch_graph_iri(epoch: u64) -> String {
    format!("{LO_SCHEMA_EPOCH_GRAPH_PREFIX}{epoch}")
}

/// 纯元元数据编译闭包（100% 领域无关，由 `SchemaEpochService` 从 `rmeta.ttl ∪ :schema:epoch:{n}` 派生）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MetaBindings {
    /// `rdfs:subClassOf* rmeta:Perspective`
    pub perspective_classes: BTreeSet<String>,
    /// 曝光三元角色属性闭包（均满足 `rdfs:subPropertyOf* rmeta:exposure`）
    pub copresence_props: BTreeSet<String>,
    pub channel_props: BTreeSet<String>,
    pub membership_props: BTreeSet<String>,
    /// 类级或实例级 `rmeta:maxFanout` 标注（IRI -> fanout 上限，封顶 `HARD_CEILING_EXPOSURE_MAX_FANOUT`）
    pub explicit_max_fanout: BTreeMap<String, usize>,
    /// 类级或实例级显式声明 `rmeta:bridgeable false` 的 IRI 集合（默认不在集中即 `true`）
    pub unbridgeable_iris: BTreeSet<String>,
    /// `rdfs:subPropertyOf+ rmeta:signal` 的业务信号树：`signal_prop ->` 祖先链（由近及远至顶层信号维度）
    pub signal_dimensions: BTreeMap<String, Vec<String>>,
    /// 属性/类/规则上的 `rmeta:salience` 权重表（精确解析自 `xsd:decimal`，`0.0` 表示自动静默）
    pub salience_map: BTreeMap<String, f64>,
    /// 属性/类上的 `rmeta:stalenessWindow`（游标跨度）
    pub staleness_windows: BTreeMap<String, u64>,
    /// 标注 `rmeta:perspectival true` 的属性或 `sh:NodeShape` IRI 集合
    pub perspectival_targets: BTreeSet<String>,
    /// 已装载的 `owl:FunctionalProperty` 集合（供 OP1 真值推断与 OP4 默认冲突淘汰直接复用）
    pub functional_properties: BTreeSet<String>,
    /// 已装载的 `owl:propertyChainAxiom`：`(target_prop, [p1, p2, ...])`
    pub property_chains: Vec<(String, Vec<String>)>,
    /// 游标有效窗口索引：`rule_or_shape_iri -> (valid_from, valid_until_opt)`
    pub validity_windows: BTreeMap<String, (u64, Option<u64>)>,
}

impl MetaBindings {
    /// 解析指定节点或类列表的有效曝光扇出上限（封顶 `HARD_CEILING_EXPOSURE_MAX_FANOUT`，默认 `DEFAULT_EXPOSURE_MAX_FANOUT`）
    pub fn effective_max_fanout(&self, hub_iri: &str, hub_types: &[String]) -> usize {
        let mut limit = self.explicit_max_fanout.get(hub_iri).copied();
        for ty in hub_types {
            if let Some(&ty_limit) = self.explicit_max_fanout.get(ty) {
                limit = Some(limit.map_or(ty_limit, |cur| cur.min(ty_limit)));
            }
        }
        limit
            .unwrap_or(DEFAULT_EXPOSURE_MAX_FANOUT)
            .clamp(1, HARD_CEILING_EXPOSURE_MAX_FANOUT)
    }

    /// 判定节点或其任一类型是否被显式标注 `rmeta:bridgeable false`
    pub fn is_bridgeable(&self, hub_iri: &str, hub_types: &[String]) -> bool {
        if self.unbridgeable_iris.contains(hub_iri) {
            return false;
        }
        !hub_types
            .iter()
            .any(|ty| self.unbridgeable_iris.contains(ty))
    }

    /// 判定给定属性是否属于任意曝光三元角色之一
    pub fn is_exposure_prop(&self, prop_iri: &str) -> bool {
        self.copresence_props.contains(prop_iri)
            || self.channel_props.contains(prop_iri)
            || self.membership_props.contains(prop_iri)
    }
}
