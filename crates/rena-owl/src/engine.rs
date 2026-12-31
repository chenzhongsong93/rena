//! 统一 Datalog 求值器（详设 §3.4.6 半朴素四步落地；ADR-G4/G8）。
//!
//! 内存 FactStore 为去重真源（偏离深查 07 §10.3 决策①的有意登记：WriteTx 无读方法
//! （红线 4），hook 内点查只能打提交态、看不到本 tx 已插入派生，语义反而错；
//! 内存上界由 MaterializeLimits.max_derived_triples 硬封顶）。
//! 派生 quad 图归属 = 规则体第一个正原子匹配 quad 的 g（ADR-G2）；空体规则 → 默认图。
//! 字面量主语派生按广义 RDF 保留（规范 dt-eq/eq-ref 逐字；存储侧 disk.rs L919-934
//! 对主语无类型约束，物理可编码）。
//!
//! 批 S2 T6（ADR-S2-1/2/5）：`RulesetSpec::SrlText` 全链接通——注册期 解析 →
//! IMPORTS 合并（`SrlImportResolver` 沙箱，缺省默认拒绝）→ 良构 → 分层 → `SrlCompiled`
//! 存储；物化期走 srl/eval.rs 规范逐字解释器（**不降 Datalog**——表达式/SET/双图/
//! bnode 产头语义缺口，ADR-S2-1），表达式函数经 `SrlFnEvaluator` 注入桥求值
//! （缺省 fail-closed Unsupported）。SRL 规范为图单数语义：物化基 = 默认图投影，
//! 派生 quad 恒 g=None。

use crate::error::ReasonerError;
use crate::id_engine::{compute_deletion_incremental_from_ids, run_ids, run_incremental_ids};
use crate::id_fact_store::{HotIdFacts, IdFactStore, IdQuad, LayeredIdFactStore, OwlTermInterner};
use crate::rule::{RlConfig, Rule};
use crate::srl::{SrlFnEvaluator, SrlImportResolver};
use crate::stratify::{compile, CompiledRules, DepGraph};
use rena_rdf::term::{NamedNode, Quad};
use rena_storage::{Graph, ReadOnlySnapshot};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

static OWL_RL_DEFAULT_COMPILED: OnceLock<Arc<CompiledRules>> = OnceLock::new();
static RDFS_COMPILED: OnceLock<Arc<CompiledRules>> = OnceLock::new();
static OWL_EL_COMPILED: OnceLock<Arc<CompiledRules>> = OnceLock::new();

/// 规则集标识（注册产出，详设 §3.4.5）
pub type RulesetId = u64;

/// 物化熔断配额（深查 07 §10.1 逐字语义；每轮 checked，超限 QuotaExceeded 带计数详情）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeLimits {
    /// 累计派生三元组上界（含冲突派生）
    pub max_derived_triples: u64,
    /// 迭代轮数上界（程序 bug 保险，非语义依赖——ADR-G4 终止性论证）
    pub max_rounds: u32,
    /// 批 AS ADR-AS4：derivation 记录条数上界（0 = 关闭记录；超限停记不停推——
    /// derivation 是辅助观测面非语义依赖，派生集正确性不变，stats 诚实标记截断）
    pub max_derivation_records: u64,
}

impl Default for MaterializeLimits {
    fn default() -> Self {
        Self {
            max_derived_triples: 1_000_000,
            max_rounds: 10_000,
            max_derivation_records: 1_000_000,
        }
    }
}

/// 物化统计（观测面；conflicts = T(·, type, owl:Nothing) 冲突派生计数，ADR-G1）
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaterializeStats {
    pub derived_new: u64,
    pub rounds: u32,
    pub conflicts: u64,
    /// 批 W ADR-W2：本轮级联回收的旧派生计数（重算+差分路径；纯插入增量路径恒 0）
    pub retracted: u64,
    /// 批 AS ADR-AS4：derivation 记录达护栏停记（推理继续/派生集不受影响——诚实
    /// 观测标记；该状态下 explain 对未记录派生报 NotDerived）
    pub derivation_records_truncated: bool,
    /// 批 CE（P2 #9）：true = 本物化走查询重写模式（OWL QL 规则集）——QL 语义
    /// = 不物化（OBDA 本质），materialize/compute 恒返回空派生；查询期重写
    /// 入口 = `crate::ql_rewrite::rewrite_ql` + `RuleSet::ql_tbox`。
    /// 诚实语义：绝不拿前向物化冒充 QL（批 CE §0 表 P2 #9 质疑裁决）。
    pub query_rewriting: bool,
}

/// 闭包结果（ADR-G8：替代详设 InferenceGraphHandle——同图闭包后无独立推理图）
#[derive(Debug, Clone, PartialEq)]
pub struct ClosureResult {
    pub derived: Vec<Quad>,
    pub stats: MaterializeStats,
    /// 批 AS ADR-AS1：本次物化的 derivation 记录（Datalog 路径；SRL 路径恒空——
    /// ADR-AS5 解释器独立数据结构体系，explain 对 SRL 规则集 fail-closed）
    pub derivations: HashMap<Quad, crate::provenance::Derivation>,
}

/// 规则集注册输入（ADR-G8：SRL 文本 v1 裁剪，SrlText 注册期 Unsupported 不静默；
/// 批 S2 T6 翻转——SrlText 全链接通，见 SrlCompiled；
/// 批 CE（P2 #9）：BuiltinOwlEl/BuiltinOwlQl 两臂——三 profile trait 并存互不妨碍）
pub enum RulesetSpec {
    BuiltinOwlRl(RlConfig),
    BuiltinRdfs,
    Custom {
        name: String,
        rules: Vec<Rule>,
    },
    SrlText(String),
    /// 批 CE（P2 #9，ADR-CE1）：OWL EL profile——EL 补全规则表（class 层闭包 +
    /// 具身 RHS 存在量词 Skolem 哨兵个体 chase，profiles::owl_el_rules）。
    /// 走 Datalog 物化面（与 RL 同引擎并存，规则表互不串味）。
    BuiltinOwlEl,
    /// 批 CE（P2 #9，ADR-CE1）：OWL QL profile = **查询重写**（PerfectRef BGP 重写，
    /// ql_rewrite.rs）——QL 不物化。注册期存 TBox；materialize/compute 恒返回空
    /// 派生 + stats.query_rewriting=true（诚实语义，绝不以前向物化冒充）。
    BuiltinOwlQl {
        /// TBox 公理（注册期快照；重写期经 RuleSet::ql_tbox 取回）
        tbox: Vec<Quad>,
    },
}

/// SRL 编译产物（批 S2 T6，ADR-S2-1/5）：IMPORTS 合并后规则集 + 分层序列
/// （物化期 srl::eval_ruleset_full 直接消费）
pub struct SrlCompiled {
    pub ruleset: crate::srl::SrlRuleSet,
    pub strata: Vec<crate::srl::Stratum>,
}

/// 注册产物（rules + dep_graph + stratum 表，详设 §3.4.9 RuleSet 行）
pub struct RuleSet {
    pub id: RulesetId,
    pub name: String,
    pub compiled: Arc<CompiledRules>,
    pub fail_on_conflict: bool,
    /// SRL 承载臂（批 S2 T6）：Some = SRL 规则集——求值走 srl/eval.rs 规范逐字
    /// 解释器，`compiled` 为空壳（访问面 rules()/dep_graph()/strata() 返回空——
    /// ADR-S2-1 不降 Datalog；compose 对 SRL 规则集 fail-closed）
    pub srl: Option<SrlCompiled>,
    /// 批 CE（P2 #9）：OWL QL 承载臂——Some(tbox) = 查询重写规则集（QL 不物化；
    /// compiled 为空壳，materialize/compute 恒空派生 + query_rewriting 标记；
    /// compose 对 QL 规则集 fail-closed）
    pub ql_tbox: Option<Vec<Quad>>,
}

impl RuleSet {
    pub fn rules(&self) -> &[Rule] {
        &self.compiled.rules
    }
    pub fn dep_graph(&self) -> &DepGraph {
        &self.compiled.dep_graph
    }
    pub fn strata(&self) -> &[u32] {
        &self.compiled.strata
    }
    /// 批 CE：QL 规则集的 TBox（Some ⇔ 本规则集为查询重写模式）
    pub fn ql_tbox(&self) -> Option<&[Quad]> {
        self.ql_tbox.as_deref()
    }
}

/// 统一规则引擎接口（详设 §3.4.8 适配签名，ADR-G8 五点差异登记）
pub trait RuleEngine: Send + Sync {
    fn register_ruleset(&mut self, spec: RulesetSpec) -> Result<RulesetId, ReasonerError>;
    fn compose(&mut self, libraries: &[RulesetId]) -> Result<RulesetId, ReasonerError>;
    fn materialize(
        &mut self,
        base: &dyn ReadOnlySnapshot,
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<ClosureResult, ReasonerError>;
    /// v1 = 全量重算（ADR-G2 偏差②/ADR-G8⑤）；delta 参数为 v2 增量落地留位
    fn rematerialize_delta(
        &mut self,
        base: &dyn ReadOnlySnapshot,
        id: RulesetId,
        delta: &[Quad],
        limits: &MaterializeLimits,
    ) -> Result<ClosureResult, ReasonerError>;
}

/// Datalog 引擎（规则集缓存，详设 §3.4.9「内存缓存，注册产出，常驻」）
#[derive(Default)]
pub struct DatalogEngine {
    rulesets: HashMap<RulesetId, RuleSet>,
    next_id: RulesetId,
    /// SRL 表达式函数求值器注入点（批 S2 T6，ADR-S2-2；缺省 = SRL 规则集物化
    /// fail-closed Unsupported——批 N SparqlEvaluator 先例同构）
    srl_fn_eval: Option<Arc<dyn SrlFnEvaluator>>,
    /// SRL IMPORTS 解析器注入点（ADR-S2-5 沙箱；缺省 = 含 IMPORTS 的 SRL 规则集
    /// 注册期默认拒绝——引擎永不触网/触盘，抓取面调用方自持）
    srl_import_resolver: Option<Arc<dyn SrlImportResolver>>,
}

impl DatalogEngine {
    pub fn get_ruleset(&self, id: RulesetId) -> Option<&RuleSet> {
        self.rulesets.get(&id)
    }

    /// 注入 SRL 表达式函数求值器（批 S2 T6；生产桥 = rena-fuseki FusekiSrlBridge）
    pub fn set_srl_fn_evaluator(&mut self, fne: Arc<dyn SrlFnEvaluator>) {
        self.srl_fn_eval = Some(fne);
    }

    /// 注入 SRL IMPORTS 解析器（批 S2 T6；白名单/网络/文件策略由调用方实现自持）
    pub fn set_srl_import_resolver(&mut self, resolver: Arc<dyn SrlImportResolver>) {
        self.srl_import_resolver = Some(resolver);
    }

    /// 以 quad 集合为事实基的物化（hook 内「提交态 + overlay」场景，T5 materialization 消费）
    pub fn compute(
        &self,
        base: &[Quad],
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<ClosureResult, ReasonerError> {
        let rs = self
            .rulesets
            .get(&id)
            .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
        if let Some(srl) = &rs.srl {
            let fne = self.srl_fn_eval()?;
            return eval_srl_closure(srl, base.iter().cloned(), fne, limits);
        }
        if rs.ql_tbox.is_some() {
            return Ok(ql_identity_closure());
        }
        run(base, &rs.compiled, rs.fail_on_conflict, limits, true)
    }

    pub(crate) fn compute_with_hot(
        &self,
        base: &[Quad],
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<(ClosureResult, LayeredIdFactStore, OwlTermInterner), ReasonerError> {
        let rs = self
            .rulesets
            .get(&id)
            .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
        if let Some(srl) = &rs.srl {
            let fne = self.srl_fn_eval()?;
            let res = eval_srl_closure(srl, base.iter().cloned(), fne, limits)?;
            let mut interner = OwlTermInterner::new();
            let mut store = IdFactStore::default();
            for q in base.iter().chain(res.derived.iter()) {
                let iq = interner.intern_quad(q);
                store.insert_with_lit(iq, interner.is_literal(iq.o));
            }
            return Ok((res, LayeredIdFactStore::from_base(store), interner));
        }
        if rs.ql_tbox.is_some() {
            let res = ql_identity_closure();
            let mut interner = OwlTermInterner::new();
            let mut store = IdFactStore::default();
            for q in base {
                let iq = interner.intern_quad(q);
                store.insert_with_lit(iq, interner.is_literal(iq.o));
            }
            return Ok((res, LayeredIdFactStore::from_base(store), interner));
        }
        run_ids(base, &rs.compiled, rs.fail_on_conflict, limits, true)
    }

    /// 取已注入 SRL 求值器；未注入 → Unsupported（fail-closed，ADR-S2-2 契约）
    fn srl_fn_eval(&self) -> Result<&dyn SrlFnEvaluator, ReasonerError> {
        self.srl_fn_eval.as_deref().ok_or_else(|| {
            ReasonerError::Unsupported(
                "SRL 规则集物化须注入 SrlFnEvaluator（DatalogEngine::set_srl_fn_evaluator，\
                 ADR-S2-2 桥装配点）——缺省 fail-closed 不静默"
                    .into(),
            )
        })
    }

    /// 批 W ADR-W3：纯插入增量物化入口（会话侧表路径——materialization.rs 消费）。
    #[allow(dead_code)]
    pub(crate) fn compute_incremental(
        &self,
        base_quads: &[Quad],
        ins: &[Quad],
        derived_existing: usize,
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<IncrementalOutcome, ReasonerError> {
        let (outcome, _, _) =
            self.compute_incremental_hot(None, base_quads, ins, derived_existing, id, limits)?;
        Ok(outcome)
    }

    pub(crate) fn compute_incremental_hot(
        &self,
        hot: Option<&HotIdFacts>,
        base_quads: &[Quad],
        ins: &[Quad],
        derived_existing: usize,
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<(IncrementalOutcome, LayeredIdFactStore, OwlTermInterner), ReasonerError> {
        let rs = self
            .rulesets
            .get(&id)
            .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
        if rs.srl.is_some() {
            return Err(ReasonerError::Unsupported(
                "SRL 规则集无增量物化面（批 W ADR-W3 门条件）".into(),
            ));
        }
        if rs.ql_tbox.is_some() {
            return Err(ReasonerError::Unsupported(
                "OWL QL 规则集为查询重写模式，无增量物化面（批 CE，P2 #9）".into(),
            ));
        }
        let (mut total, mut interner) = match hot {
            Some(hf) => (hf.store.clone(), hf.interner.clone()),
            None => {
                let mut interner = OwlTermInterner::new();
                let mut base_store = IdFactStore::default();
                for q in base_quads {
                    let iq = interner.intern_quad(q);
                    base_store.insert_with_lit(iq, interner.is_literal(iq.o));
                }
                (LayeredIdFactStore::from_base(base_store), interner)
            }
        };
        let outcome = run_incremental_ids(
            &mut total,
            &mut interner,
            ins,
            derived_existing,
            &rs.compiled,
            rs.fail_on_conflict,
            limits,
        )?;
        Ok((outcome, total, interner))
    }

    /// 批 X ADR-X2（Debt #73）：纯删除增量物化入口
    #[allow(dead_code)]
    pub(crate) fn compute_deletion_incremental(
        &self,
        committed: &[Quad],
        asserted_prime: &[Quad],
        del: &[Quad],
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<DeletionOutcome, ReasonerError> {
        let (outcome, _, _, _) = self.compute_deletion_incremental_hot(
            None,
            committed,
            asserted_prime,
            del,
            id,
            limits,
            true,
        )?;
        Ok(outcome)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn compute_deletion_incremental_hot(
        &self,
        hot: Option<&HotIdFacts>,
        committed: &[Quad],
        asserted_prime: &[Quad],
        del: &[Quad],
        id: RulesetId,
        limits: &MaterializeLimits,
        materialize_total_prime: bool,
    ) -> Result<
        (
            DeletionOutcome,
            LayeredIdFactStore,
            OwlTermInterner,
            HashSet<IdQuad>,
        ),
        ReasonerError,
    > {
        let rs = self
            .rulesets
            .get(&id)
            .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
        if rs.srl.is_some() {
            return Err(ReasonerError::Unsupported(
                "SRL 规则集无增量删除面（批 X ADR-X2 门条件）".into(),
            ));
        }
        if rs.ql_tbox.is_some() {
            return Err(ReasonerError::Unsupported(
                "OWL QL 规则集为查询重写模式，无增量删除面（批 CE，P2 #9）".into(),
            ));
        }
        let (total, mut interner) = match hot {
            Some(hf) => (hf.store.clone(), hf.interner.clone()),
            None => {
                let mut interner = OwlTermInterner::new();
                let mut base_store = IdFactStore::default();
                for q in committed {
                    let iq = interner.intern_quad(q);
                    base_store.insert_with_lit(iq, interner.is_literal(iq.o));
                }
                (LayeredIdFactStore::from_base(base_store), interner)
            }
        };
        let (outcome, dpp, asserted_ids) = compute_deletion_incremental_from_ids(
            &total,
            &mut interner,
            asserted_prime,
            del,
            &rs.compiled,
            rs.fail_on_conflict,
            limits,
            materialize_total_prime,
        )?;
        Ok((outcome, dpp, interner, asserted_ids))
    }
}

enum BuiltinCompileKind {
    OwlRlDefault,
    Rdfs,
    OwlEl,
    Dynamic(Vec<Rule>),
}

impl RuleEngine for DatalogEngine {
    fn register_ruleset(&mut self, spec: RulesetSpec) -> Result<RulesetId, ReasonerError> {
        let (name, kind, fail_on_conflict) = match spec {
            RulesetSpec::BuiltinOwlRl(cfg) => {
                let fail_on_conflict = cfg.fail_on_conflict;
                let kind = if cfg == RlConfig::default() {
                    BuiltinCompileKind::OwlRlDefault
                } else {
                    BuiltinCompileKind::Dynamic(crate::owl_rl::owl_rl_rules(&cfg))
                };
                ("owl-rl".to_string(), kind, fail_on_conflict)
            }
            RulesetSpec::BuiltinRdfs => ("rdfs".to_string(), BuiltinCompileKind::Rdfs, false),
            RulesetSpec::Custom { name, rules } => {
                (name, BuiltinCompileKind::Dynamic(rules), false)
            }
            RulesetSpec::BuiltinOwlEl => ("owl-el".to_string(), BuiltinCompileKind::OwlEl, false),
            RulesetSpec::BuiltinOwlQl { tbox } => {
                let id = self.next_id;
                self.next_id += 1;
                self.rulesets.insert(
                    id,
                    RuleSet {
                        id,
                        name: "owl-ql".to_string(),
                        compiled: Arc::new(compile(Vec::new())?),
                        fail_on_conflict: false,
                        srl: None,
                        ql_tbox: Some(tbox),
                    },
                );
                return Ok(id);
            }
            RulesetSpec::SrlText(text) => {
                let parsed = crate::srl::parse_ruleset(&text)?;
                let merged = if parsed.imports.is_empty() {
                    parsed
                } else {
                    let resolver = self.srl_import_resolver.as_ref().ok_or_else(|| {
                        ReasonerError::Unsupported(format!(
                            "SRL IMPORTS {} 项未供给 SrlImportResolver——默认拒绝\
                             （ADR-S2-5 白名单/沙箱：引擎永不触网/触盘）",
                            parsed.imports.len()
                        ))
                    })?;
                    crate::srl::resolve_imports(
                        &parsed,
                        resolver.as_ref(),
                        &crate::srl::SrlImportLimits::default(),
                    )?
                };
                crate::srl::check_wellformed(&merged)?;
                let strata = crate::srl::stratify_ruleset(&merged)?;
                let id = self.next_id;
                self.next_id += 1;
                self.rulesets.insert(
                    id,
                    RuleSet {
                        id,
                        name: "srl".to_string(),
                        compiled: Arc::new(compile(Vec::new())?),
                        fail_on_conflict: false,
                        srl: Some(SrlCompiled {
                            ruleset: merged,
                            strata,
                        }),
                        ql_tbox: None,
                    },
                );
                return Ok(id);
            }
        };
        let compiled = match kind {
            BuiltinCompileKind::OwlRlDefault => {
                if let Some(cached) = OWL_RL_DEFAULT_COMPILED.get() {
                    Arc::clone(cached)
                } else {
                    let built =
                        Arc::new(compile(crate::owl_rl::owl_rl_rules(&RlConfig::default()))?);
                    let _ = OWL_RL_DEFAULT_COMPILED.set(Arc::clone(&built));
                    Arc::clone(OWL_RL_DEFAULT_COMPILED.get().unwrap_or(&built))
                }
            }
            BuiltinCompileKind::Rdfs => {
                if let Some(cached) = RDFS_COMPILED.get() {
                    Arc::clone(cached)
                } else {
                    let built = Arc::new(compile(crate::rdfs::rdfs_rules())?);
                    let _ = RDFS_COMPILED.set(Arc::clone(&built));
                    Arc::clone(RDFS_COMPILED.get().unwrap_or(&built))
                }
            }
            BuiltinCompileKind::OwlEl => {
                if let Some(cached) = OWL_EL_COMPILED.get() {
                    Arc::clone(cached)
                } else {
                    let built = Arc::new(compile(crate::profiles::owl_el_rules())?);
                    let _ = OWL_EL_COMPILED.set(Arc::clone(&built));
                    Arc::clone(OWL_EL_COMPILED.get().unwrap_or(&built))
                }
            }
            BuiltinCompileKind::Dynamic(rules) => Arc::new(compile(rules)?),
        };
        let id = self.next_id;
        self.next_id += 1;
        self.rulesets.insert(
            id,
            RuleSet {
                id,
                name,
                compiled,
                fail_on_conflict,
                srl: None,
                ql_tbox: None,
            },
        );
        Ok(id)
    }

    fn compose(&mut self, libraries: &[RulesetId]) -> Result<RulesetId, ReasonerError> {
        let mut rules = Vec::new();
        for id in libraries {
            let rs = self
                .rulesets
                .get(id)
                .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
            if rs.srl.is_some() {
                return Err(ReasonerError::Unsupported(format!(
                    "compose 不支持 SRL 规则集（ruleset {id}）：SRL 求值语义非 Datalog 规则\
                     并集——fail-closed 防静默空并（ADR-S2-1）"
                )));
            }
            if rs.ql_tbox.is_some() {
                return Err(ReasonerError::Unsupported(format!(
                    "compose 不支持 OWL QL 规则集（ruleset {id}）：QL 为查询重写模式，\
                     无物化规则可并（批 CE ADR-CE1）"
                )));
            }
            rules.extend(rs.compiled.rules.iter().cloned());
        }
        let mut seen = HashSet::new();
        for r in &rules {
            if !seen.insert(r.id) {
                return Err(ReasonerError::UnsafeRule {
                    rule: format!("compose:{libraries:?}"),
                    var: format!("规则 id 重复：{}", r.id),
                });
            }
        }
        self.register_ruleset(RulesetSpec::Custom {
            name: format!("compose:{libraries:?}"),
            rules,
        })
    }

    fn materialize(
        &mut self,
        base: &dyn ReadOnlySnapshot,
        id: RulesetId,
        limits: &MaterializeLimits,
    ) -> Result<ClosureResult, ReasonerError> {
        let rs = self
            .rulesets
            .get(&id)
            .ok_or_else(|| ReasonerError::Unsupported(format!("ruleset {id} 不存在")))?;
        if let Some(srl) = &rs.srl {
            let fne = self.srl_fn_eval()?;
            let mut srl_quads: Vec<Quad> = Vec::new();
            for q in base.quads(None, None, None) {
                if q.g.is_none() {
                    srl_quads.push(q);
                }
            }
            if let Some(err) = base.take_scan_error() {
                return Err(ReasonerError::Storage(err.to_string()));
            }
            return eval_srl_closure(srl, srl_quads.into_iter(), fne, limits);
        }
        if rs.ql_tbox.is_some() {
            return Ok(ql_identity_closure());
        }
        let base_quads = try_read_all_quads(base)?;
        run(&base_quads, &rs.compiled, rs.fail_on_conflict, limits, true)
    }

    fn rematerialize_delta(
        &mut self,
        base: &dyn ReadOnlySnapshot,
        id: RulesetId,
        delta: &[Quad],
        limits: &MaterializeLimits,
    ) -> Result<ClosureResult, ReasonerError> {
        let _ = delta;
        self.materialize(base, id, limits)
    }
}

/// 严格带 H5 扫描故障检验的提交态并集读视图：默认图 + 全部命名图
pub fn try_read_all_quads<G: Graph + ?Sized>(g: &G) -> Result<Vec<Quad>, ReasonerError> {
    let mut out: Vec<Quad> = g.quads(None, None, None).collect();
    if let Some(err) = g.take_scan_error() {
        return Err(ReasonerError::Storage(err.to_string()));
    }
    let ngs: Vec<NamedNode> = g.named_graphs().collect();
    if let Some(err) = g.take_scan_error() {
        return Err(ReasonerError::Storage(err.to_string()));
    }
    for ng in ngs {
        out.extend(g.quads_in_graph(&ng, None, None, None));
        if let Some(err) = g.take_scan_error() {
            return Err(ReasonerError::Storage(err.to_string()));
        }
    }
    out.sort_by(quad_cmp);
    out.dedup();
    Ok(out)
}

/// 提交态并集读视图：默认图 + 全部命名图
pub fn read_all_quads<G: Graph + ?Sized>(g: &G) -> Vec<Quad> {
    let mut out: Vec<Quad> = g.quads(None, None, None).collect();
    for ng in g.named_graphs() {
        out.extend(g.quads_in_graph(&ng, None, None, None));
    }
    out.sort_by(quad_cmp);
    out.dedup();
    out
}

/// Quad 全字段排序键（rena-rdf Quad 未 derive Ord——补器不改库，红线 4）
pub fn quad_cmp(a: &Quad, b: &Quad) -> Ordering {
    (&a.g, &a.s, &a.p, &a.o).cmp(&(&b.g, &b.s, &b.p, &b.o))
}

/// 批 CE（P2 #9）：QL 规则集恒等物化结果——空派生 + query_rewriting 诚实标记
///（QL = 查询重写，物化面不产任何派生；TBox 在 RuleSet::ql_tbox 取回供
/// ql_rewrite::rewrite_ql 消费）
fn ql_identity_closure() -> ClosureResult {
    ClosureResult {
        derived: Vec::new(),
        stats: MaterializeStats {
            query_rewriting: true,
            ..Default::default()
        },
        derivations: HashMap::new(),
    }
}

/// SRL 规则集物化（批 S2 T6）：默认图投影基 → 规范逐字解释器 → GI 差分集 =
/// ClosureResult.derived（g=None；conflicts 恒 0——SRL 无冲突头语义，ADR-S2-6 矩阵）
fn eval_srl_closure(
    srl: &SrlCompiled,
    base_quads: impl Iterator<Item = Quad>,
    fne: &dyn SrlFnEvaluator,
    limits: &MaterializeLimits,
) -> Result<ClosureResult, ReasonerError> {
    let mut g = crate::srl::SrlGraph::default();
    for q in base_quads {
        if q.g.is_none() {
            g.insert((q.s, q.p, q.o));
        }
    }
    let (gi, run_stats) =
        crate::srl::eval_ruleset_full(&srl.ruleset, &srl.strata, &g, fne, limits)?;
    let mut derived: Vec<Quad> = gi
        .iter()
        .map(|(s, p, o)| Quad {
            g: None,
            s: s.clone(),
            p: p.clone(),
            o: o.clone(),
        })
        .collect();
    derived.sort_by(quad_cmp);
    Ok(ClosureResult {
        stats: MaterializeStats {
            derived_new: derived.len() as u64,
            rounds: run_stats.rounds,
            conflicts: 0,
            retracted: 0,
            derivation_records_truncated: false,
            query_rewriting: false,
        },
        derived,
        // 批 AS ADR-AS5：SRL 解释器独立数据结构体系（Solution/SrlTriple 单图语义），
        // derivation 记录归后续批——恒空 map，explain 走会话层 SRL 门控 fail-closed
        derivations: HashMap::new(),
    })
}

/// 半朴素物化（独立入口：测试/模糊驱动）
pub fn compute_closure(
    base: &[Quad],
    rules: Vec<Rule>,
    limits: &MaterializeLimits,
) -> Result<ClosureResult, ReasonerError> {
    let compiled = compile(rules)?;
    run(base, &compiled, false, limits, true)
}

/// 朴素物化（差分对拍口，ADR-G7：与半朴素同 AST 同分层，仅无 delta 限制）
pub fn compute_closure_naive(
    base: &[Quad],
    rules: Vec<Rule>,
    limits: &MaterializeLimits,
) -> Result<ClosureResult, ReasonerError> {
    let compiled = compile(rules)?;
    run(base, &compiled, false, limits, false)
}

fn run(
    base: &[Quad],
    rs: &CompiledRules,
    fail_on_conflict: bool,
    limits: &MaterializeLimits,
    semi_naive: bool,
) -> Result<ClosureResult, ReasonerError> {
    let (res, _, _) = run_ids(base, rs, fail_on_conflict, limits, semi_naive)?;
    Ok(res)
}

/// 批 AS ADR-AS4：增量物化结果四元组（新派生 / seed 基数 / stats / 新派生
/// derivation 记录——run_incremental 与 compute_incremental 共用返回型）
pub(crate) type IncrementalOutcome = (
    Vec<Quad>,
    usize,
    MaterializeStats,
    HashMap<Quad, crate::provenance::Derivation>,
);

/// 批 X ADR-X2（Debt #73）：删除增量结果（compute_deletion_incremental 产出，
/// materialization.rs 消费——tx 双集与侧表更新在会话层）
pub(crate) struct DeletionOutcome {
    /// 图终态闭包 total' = D'' ∪ R（排序稳定；|total'| = 会话哨兵投影）
    #[allow(dead_code)]
    pub total_prime: Vec<Quad>,
    /// 重推导集 R（= tx.insert 面：R ∩ D'' = ∅ 且 R ∩ (committed ∖ del) = ∅）
    pub rederived: Vec<Quad>,
    /// rounds = 标记轮 + 重推导轮；derived_new = |R|；retracted 由会话层回填
    pub stats: MaterializeStats,
    /// 批 AS ADR-AS4：重推导 R 的 derivation 记录（会话层合并——复活面记录覆盖
    /// 旧记录：删除后重推导的路径才是当前有效证明）
    pub derivations: HashMap<Quad, crate::provenance::Derivation>,
}

/// dt 族字面量求值（批 T ADR-T2 委托制重写，Debt #16 四项清偿：
/// 数值面 = rena-rdf value_cmp 四层+有理塔〔>i128 BigInt / 亚 f64 精度 decimal /
/// owl:rational 全精确，f64 回落面关闭——①④〕；dateTime 面 = rena-rdf datetime
/// 严格词法 + 时刻值序〔②〕；lang 字面量进值比较〔LangStr = (词法, 小写标签)——③〕）
pub mod literal_value {
    use rena_rdf::datetime::DateTime;
    use rena_rdf::term::Literal;
    use rena_rdf::value_cmp::{self, NumLex};
    use std::cmp::Ordering;

    const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
    const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";

    /// 规范化数据值（跨表示比较走 values_equal；Num 承载四层+有理塔精确比较）
    #[derive(Debug, Clone, PartialEq)]
    pub enum CanonicalValue {
        Num(NumLex),
        Bool(bool),
        Str(String),
        /// lang 字面量值 = (词法, 小写化语言标签)（RDF 1.1：标签大小写不敏感）
        LangStr(String, String),
        /// dateTime 时刻值（to_epoch_micros；无 tz = UTC——批 Q2 既定口径）
        DateTime(i64),
        /// 二进制值（hexBinary 归一小写 / base64Binary 去空白——值 = 八位组串）
        Octets(String),
    }

    /// 数据值相等（XSD/OWL 值空间语义）：数值经 value_cmp::compare_numeric
    /// 精确比较（NaN/不可比 → 不等）；布尔/字符串/八位组仅同族相等；
    /// LangStr 词法等 ∧ 标签等；dateTime 时刻等；跨族不相等
    pub fn values_equal(a: &CanonicalValue, b: &CanonicalValue) -> bool {
        match (a, b) {
            (CanonicalValue::Num(x), CanonicalValue::Num(y)) => {
                value_cmp::compare_numeric(x, y) == Some(Ordering::Equal)
            }
            (CanonicalValue::Bool(x), CanonicalValue::Bool(y)) => x == y,
            (CanonicalValue::Str(x), CanonicalValue::Str(y)) => x == y,
            (CanonicalValue::LangStr(lx, tx), CanonicalValue::LangStr(ly, ty)) => {
                lx == ly && tx == ty
            }
            (CanonicalValue::DateTime(x), CanonicalValue::DateTime(y)) => x == y,
            (CanonicalValue::Octets(x), CanonicalValue::Octets(y)) => x == y,
            _ => false,
        }
    }

    /// datatype IRI 归一（lang 字面量 = rdf:langString，RDF 1.1；plain 字面量 = None）
    fn dt_iri(l: &Literal) -> Option<String> {
        match (&l.datatype, &l.lang) {
            (Some(d), _) => Some(d.0.clone()),
            (None, Some(_)) => Some(format!("{RDF}langString")),
            (None, None) => None,
        }
    }

    /// 词法 + 值域良型判定（Table 8 全集 33 型逐族；数值面委托 value_cmp
    /// 〔>i128 BigInt 精确 + 派生值域 int_range_ok〕，dateTime 面委托 DateTime::parse）
    pub fn is_well_typed(l: &Literal) -> bool {
        let Some(dt) = dt_iri(l) else {
            return true; // plain 简单字面量（RDF 1.1 ≡ xsd:string 值）恒良型
        };
        // 数值族（integer 派生值域 + decimal/float/double + owl real/rational）
        if value_cmp::is_numeric_family(&dt) {
            return match value_cmp::parse_numeric(&dt, &l.lexical) {
                Some(n) => !value_cmp::is_integer_family(&dt) || value_cmp::int_range_ok(&dt, &n),
                None => false,
            };
        }
        match dt.strip_prefix(XSD) {
            Some("string") | Some("anyURI") => true, // XSD 1.1 anyURI 词法 = 任意串
            Some("boolean") => matches!(l.lexical.as_str(), "true" | "false" | "0" | "1"),
            Some("normalizedString") => !l
                .lexical
                .bytes()
                .any(|b| matches!(b, b'\t' | b'\n' | b'\r')),
            Some("token") => {
                let s = &l.lexical;
                !s.bytes().any(|b| matches!(b, b'\t' | b'\n' | b'\r'))
                    && !s.starts_with(' ')
                    && !s.ends_with(' ')
                    && !s.contains("  ")
            }
            Some("language") => is_language_lexical(&l.lexical),
            Some("Name") => is_xml_name(&l.lexical, true),
            Some("NCName") => is_xml_name(&l.lexical, false),
            Some("NMTOKEN") => {
                !l.lexical.is_empty() && l.lexical.chars().all(|c| is_name_char(c, true))
            }
            Some("hexBinary") => {
                l.lexical.len().is_multiple_of(2)
                    && l.lexical.bytes().all(|b| b.is_ascii_hexdigit())
            }
            Some("base64Binary") => is_base64_lexical(&l.lexical),
            Some("dateTime") => DateTime::parse(&l.lexical).is_some(),
            Some("dateTimeStamp") => DateTime::parse(&l.lexical).is_some_and(|d| d.tz.is_some()),
            _ => match dt.strip_prefix(RDF) {
                // rdf:langString 显式标注必须带标签（RDF 1.1）
                Some("langString") => l.lang.is_some(),
                Some("PlainLiteral") => plain_literal_value(&l.lexical).is_some(),
                _ => false,
            },
        }
    }

    /// 规范化数据值：病型/不支持 datatype → None（无数据值，dt-eq/diff 不触发）
    pub fn canonical_value(l: &Literal) -> Option<CanonicalValue> {
        let dt = dt_iri(l);
        if let (None, Some(lang)) = (&l.datatype, &l.lang) {
            return Some(CanonicalValue::LangStr(
                l.lexical.clone(),
                lang.to_lowercase(),
            ));
        }
        let Some(dt) = dt else {
            return Some(CanonicalValue::Str(l.lexical.clone())); // plain = xsd:string 值
        };
        if !is_well_typed(l) {
            return None; // 病型 = 无数据值（含派生整数超界——value_cmp 精确判定）
        }
        if value_cmp::is_numeric_family(&dt) {
            return value_cmp::parse_numeric(&dt, &l.lexical).map(CanonicalValue::Num);
        }
        match dt.strip_prefix(XSD) {
            Some("boolean") => match l.lexical.as_str() {
                "true" | "1" => Some(CanonicalValue::Bool(true)),
                "false" | "0" => Some(CanonicalValue::Bool(false)),
                _ => None,
            },
            Some("dateTime") | Some("dateTimeStamp") => {
                DateTime::parse(&l.lexical).map(|d| CanonicalValue::DateTime(d.to_epoch_micros()))
            }
            Some("hexBinary") => Some(CanonicalValue::Octets(l.lexical.to_lowercase())),
            Some("base64Binary") => Some(CanonicalValue::Octets(
                l.lexical.chars().filter(|c| !c.is_whitespace()).collect(),
            )),
            Some(_) => Some(CanonicalValue::Str(l.lexical.clone())), // 字符串面族 + anyURI
            None => match dt.strip_prefix(RDF) {
                Some("langString") => Some(CanonicalValue::LangStr(
                    l.lexical.clone(),
                    l.lang.as_ref()?.to_lowercase(),
                )),
                Some("PlainLiteral") => plain_literal_value(&l.lexical),
                _ => None,
            },
        }
    }

    /// rdf:PlainLiteral 词法 → 值（`abc` = 串 / `abc@en` = 带标签；尾部 @lang 段取
    /// 最后一个 '@' 右侧；裸 '@' 尾/空标签 = 病型）
    fn plain_literal_value(lex: &str) -> Option<CanonicalValue> {
        match lex.rfind('@') {
            None => Some(CanonicalValue::Str(lex.to_string())),
            Some(i) => {
                let (s, tag) = (&lex[..i], &lex[i + 1..]);
                if tag.is_empty() || !is_language_lexical(tag) {
                    None
                } else {
                    Some(CanonicalValue::LangStr(s.to_string(), tag.to_lowercase()))
                }
            }
        }
    }

    /// xsd:language 词法（RFC 4646 langtag 精简面：首段 1~8 alpha + 后续段 1~8
    /// alnum，'-' 分隔——与解析器 BCP47 口径同族）
    fn is_language_lexical(s: &str) -> bool {
        let mut parts = s.split('-');
        let Some(first) = parts.next() else {
            return false;
        };
        if first.is_empty() || first.len() > 8 || !first.bytes().all(|b| b.is_ascii_alphabetic()) {
            return false;
        }
        parts.all(|p| !p.is_empty() && p.len() <= 8 && p.bytes().all(|b| b.is_ascii_alphanumeric()))
    }

    /// XML Name 字符（XSD 1.1 精简面：字母/数字/_/-/.///·/组合符；NCName 排 ':'
    /// 由 allow_colon 控制）
    fn is_name_char(c: char, allow_colon: bool) -> bool {
        c == '_'
            || c == '-'
            || c == '.'
            || c == '\u{b7}'
            || (allow_colon && c == ':')
            || c.is_alphanumeric()
            || ('\u{0300}'..='\u{036f}').contains(&c)
            || c == '\u{203f}'
            || c == '\u{2040}'
    }

    fn is_xml_name(s: &str, allow_colon: bool) -> bool {
        let mut chars = s.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        // NameStartChar：字母/_/可选 ':'（数字与 '-' '.' 不可开首）
        let start_ok = first == '_' || (allow_colon && first == ':') || first.is_alphabetic();
        start_ok && chars.all(|c| is_name_char(c, allow_colon))
    }

    /// base64Binary 词法（XSD 1.1：base64 四元组面，组间空白可；padding ≤2 居尾）
    fn is_base64_lexical(s: &str) -> bool {
        let clean: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if clean.is_empty() || !clean.len().is_multiple_of(4) {
            return false;
        }
        let pad = clean.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 {
            return false;
        }
        clean[..clean.len() - pad]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/')
    }
}
