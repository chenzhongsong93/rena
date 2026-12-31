//! 批 AR（ADR-AR2/AR4）：neurosym HTTP 挂载面——fuseki 升 rena-neurosym
//! 正式依赖的装配单源（批 AQ「HTTP provider 批再升正式依赖」兑现）。
//!
//! - **`NeurosymMount`**：模型注册表（枚举面）+ score 注入（查询面）+
//!   key 配置状态（管理端点可见性——布尔，key 本体永不入挂载面）；
//! - **生产适配器**（批 AQ 测试装配 int_aq_score.rs 的升版单源）：
//!   `NeurosymRegistry` → rena-sparql `ScoreResolver`——ScoreCall 内层 =
//!   ScoreRequest 组装 + `NeuralScorer` 调用，外层 = **ADR-AR4 metrics
//!   包装**（调真实 scorer 前后计数/计时，上报 rena_neurosym_calls_total
//!   / rena_neurosym_latency_ms）。**包装在 fuseki 侧**（neurosym 不引
//!   metrics crate——批 AQ 口径维持）；
//! - **管理端点**（ADR-AR2）：`GET /$/neurosym/models` 只读发现（handler
//!   在 routes.rs；**运行期注册不做**——裁决：仅启动配置〔CLI 装配〕+
//!   端点只读，与 ActionType「装载即注册」v2 口径一致；运行期动态注册的
//!   鉴权/审计/事务语义归 v3，台账在册）。
//!
//! 失败策略：v2 恒 `Error`（显式失败不静默——深查 §6.2 缺省；CLI 不暴露
//! 策略配置面，ADR-AR3 台账在册）。

use crate::observability;
use rena_neurosym::registry::NeurosymRegistry;
use rena_neurosym::scorer::{Candidate, ScoreContext, ScoreOptions, ScoreRequest};
use rena_rdf::term::Term;
use rena_sparql::exec::physical::{ScoreCall, ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Instant;

/// 批 AR（ADR-AR2）：neurosym 挂载面（AppState.neurosym 的载荷）。
/// None（缺省）= 禁用：/$/neurosym/models 404 + 无 score 注入——既有
/// 部署零行为变化
pub struct NeurosymMount {
    /// 模型注册表（枚举面——管理端点消费；查询面 scorer 解析单源）
    pub registry: Arc<NeurosymRegistry>,
    /// rena:score 查询注入（生产适配 + ADR-AR4 metrics 包装的产物）
    pub score_registry: Option<Arc<ScoreResolver>>,
    /// 已配置 key 的 model_id 集（管理端点 "key": "redacted"|"unset" 可见性
    /// ——**布尔状态**，key 本体永不上端点/挂载面，不变量 7）
    pub key_configured: HashSet<String>,
    /// 批 BC（ADR-BC3）：打分缓存命中率探针（CLI --score-cache 装配点
    /// new_with_counters 取计数注入；None = analyze 输出省略 cache 字段）
    pub cache_probe: Option<Arc<rena_sparql::exec::ScoreCacheProbe>>,
}

impl NeurosymMount {
    /// 装配（score 注入随挂载物化——scorer 注册非空与否无关：解析闭包对
    /// 任意未注册名返回 None = 算子 ScorerNotFound fail-closed，深查 §6.1）
    pub fn new(registry: Arc<NeurosymRegistry>) -> Self {
        let score_registry = score_resolver_with_metrics(Arc::clone(&registry));
        Self {
            registry,
            score_registry: Some(score_registry),
            key_configured: HashSet::new(),
            cache_probe: None,
        }
    }

    /// key 配置状态注入（CLI 装配期由 provider.has_key() 回填——builder 链式）
    pub fn with_key_configured(mut self, keys: HashSet<String>) -> Self {
        self.key_configured = keys;
        self
    }

    /// 批 BC（ADR-BC3）：缓存探针注入（builder 链式）
    pub fn with_cache_probe(mut self, probe: Arc<rena_sparql::exec::ScoreCacheProbe>) -> Self {
        self.cache_probe = Some(probe);
        self
    }
}

/// 真实 scorer 调用计量。批 CC E2E-028 捕获：若在 CachedScorer 外层无条件
/// 包装，纯 cache hit 也会增加 calls_total，与“真实 provider 请求数”承诺冲突。
/// 因而成功面须在 ScoredBatch.stats 处判定：raw scorer 的 hits/misses 均 0，
/// 或缓存装饰器报告 misses>0 时才发生 inner 调用；Err 则恒来自实际 miss/调用。
fn record_external_scorer_call(model_id: &str, status: &'static str, start: Instant) {
    observability::record_neurosym_call(model_id, "scorer", status, start.elapsed());
}

/// 批 AR 生产适配器：`NeurosymRegistry` → `ScoreResolver`（批 AQ 测试装配
/// 的升版单源——NeuralScorer → ScoreHandle；策略变体映射：两 crate 无依赖
/// 边，同语义镜像，ADR-AQ4 台账口径延续）。
/// 超时/批量：entry 元数据直传（timeout_ms = 算子层软限——reqwest 硬截止
/// 在 provider 侧同值生效，双层语义，ADR-AR1）；max_candidates = 1000
///（深查 §10.2.1 预算硬闸 v2 取 truncate 策略——批 AQ 同值）
pub fn score_resolver_with_metrics(registry: Arc<NeurosymRegistry>) -> Arc<ScoreResolver> {
    Arc::new(move |name: &str| {
        let scorer = registry.resolve_scorer(name)?;
        let entry = scorer.metadata().clone();
        let model_id = entry.model_id();
        let s = Arc::clone(&scorer);
        let call: Arc<ScoreCall> = Arc::new(move |nodes: &[Term]| {
            let req = ScoreRequest {
                candidates: nodes
                    .iter()
                    .map(|t| Candidate {
                        node: t.clone(),
                        triple_pattern: None,
                        temporal: None,
                    })
                    .collect(),
                // v2 单租户口径（P0 tenant=1）——HTTP 查询面无租户上下文可取，
                // 多租户透传归 v3 查询面（ADR-AR2 台账注记）
                context: ScoreContext {
                    tenant: "default".to_string(),
                },
                options: ScoreOptions::default(),
            };
            let start = Instant::now();
            match s.score_batch(req) {
                Ok(batch) => {
                    if batch.stats.cache_hits == 0 || batch.stats.cache_misses > 0 {
                        record_external_scorer_call(&model_id, "ok", start);
                    }
                    Ok(batch.scores)
                }
                Err(error) => {
                    record_external_scorer_call(&model_id, "error", start);
                    Err(error.to_string())
                }
            }
        });
        Some(Arc::new(ScoreHandle {
            call,
            on_failure: ScoreFailurePolicy::Error,
            timeout_ms: u64::from(entry.timeout_ms),
            max_batch: usize::from(entry.max_batch),
            max_candidates: 1000,
        }))
    })
}
