//! 批 AQ（ADR-AQ4）：熔断/降级/观测——失败策略 + 打分会话包装层。
//!
//! - **两态失败策略**（深查 §6.2「外部服务宕机/超时」行）：
//!   `error`（默认——显式失败，查询面 = 报错）| `degrade_to_symbolic`
//!   （候选**原序返回** + 分数不可用 + stats.degraded 标注）——
//!   **绝不静默换语义**（静默退化 = 查询语义静默变化，红线 6 精神）；
//! - **软限超时**：std 同步调用无从强杀（ADR-AQ1 同步签名裁决——假超时
//!   比没有更危险）——会话层**事后 elapsed 检查**（调用成功但超预算 =
//!   按失败策略弃用结果）；批间预检查在 rena-sparql ScoreScan 算子层
//!   （分批摊销面，ADR-AQ3）；
//! - **钳制**（深查 §6.1「scorer 返回 NaN/越界」行）：NaN → 0、越界 →
//!   [0,1] 端点值，钳制计数进 stats.sanitized（对应「score_sanitized
//!   指标」锚——v2 以 stats 返回承载，调用方上报）；
//! - **观测**：tracing span/warn + stats 返回——neurosym 不引 metrics
//!   crate（Prometheus recorder 在 fuseki 装配侧），ADR-AQ4 裁决。
//!
//! 注：SPARQL ScoreScan 算子路径的失败策略应用在算子层（同语义两处单源
//! 不可行——rena-sparql 与 rena-neurosym 无依赖边〔红线 10 方向〕，装配层
//! 负责变体映射；ADR-AQ4 台账在册）。

use crate::scorer::{NeuralScorer, ScoreRequest, ScoreStats, ScoredBatch};
use crate::NeurosymError;
use rena_rdf::term::Term;
use std::time::Instant;

/// 打分失败策略两态（深查 §6.2；rena-sparql 侧
/// `exec::physical::ScoreFailurePolicy` 同语义镜像——两 crate 无依赖边，
/// 装配层映射，ADR-AQ4 台账在册）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScoreFailurePolicy {
    /// 显式失败（默认）：scorer 错误/超时/契约违反 → Err 上抛
    #[default]
    Error,
    /// 降级符号路径：候选原序返回、分数不可用（scores 空）、
    /// stats.degraded = true + failure 原因（可观测标注）
    DegradeToSymbolic,
}

/// 单分数钳制（深查 §6.1）：NaN → 0.0、越界 → [0,1] 端点值。
/// 返回 (钳制后分数, 是否钳制)。
pub fn clamp_score(score: f64) -> (f64, bool) {
    if score.is_nan() || score < 0.0 {
        (0.0, true)
    } else if score > 1.0 {
        (1.0, true)
    } else {
        (score, false)
    }
}

/// 批量钳制 + 统计（包装层入口——scores 列整体过 [0,1] 卫生带）
pub fn sanitize_scores(scores: Vec<f64>) -> (Vec<f64>, u32) {
    let mut sanitized = 0u32;
    let out = scores
        .into_iter()
        .map(|s| {
            let (v, hit) = clamp_score(s);
            if hit {
                sanitized += 1;
            }
            v
        })
        .collect();
    (out, sanitized)
}

/// 打分会话：应用失败策略的批量打分包装层（单次调用 + 事后软限 + 条数
/// 契约校验 + 钳制 + stats 回填）。**直接 API 消费方入口**；SPARQL
/// ScoreScan 算子路径的策略应用在算子层（同语义，ADR-AQ4）。
pub struct ScoreSession<'a> {
    scorer: &'a dyn NeuralScorer,
    policy: ScoreFailurePolicy,
    timeout_ms: u32,
}

impl<'a> ScoreSession<'a> {
    /// 以 scorer 自身元数据的 timeout_ms 建会话
    pub fn new(scorer: &'a dyn NeuralScorer, policy: ScoreFailurePolicy) -> Self {
        Self {
            scorer,
            policy,
            timeout_ms: scorer.metadata().timeout_ms,
        }
    }

    /// 显式 timeout_ms（覆盖元数据；0 = 无软限）
    pub fn with_timeout(mut self, timeout_ms: u32) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    /// 批量打分（策略应用）：
    /// - Ok：条数契约校验（nodes/scores 与候选数一致——违反按失败处理，
    ///   深查 §2.1）+ 软限事后检查（超预算结果弃用按策略处理）+ 钳制 +
    ///   stats 回填；
    /// - Err / 契约违反 / 超限：Error → Err；DegradeToSymbolic →
    ///   Ok(降级批次)。
    pub fn score(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
        let start = Instant::now();
        let n = req.candidates.len();
        let candidate_nodes: Vec<Term> = req.candidates.iter().map(|c| c.node.clone()).collect();
        let model_id = self.scorer.metadata().model_id();
        let span = tracing::debug_span!("neurosym_score", model = %model_id, candidates = n);
        let _guard = span.enter();
        let outcome = self.scorer.score_batch(req);
        let elapsed = start.elapsed();
        let latency_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        let batch = match outcome {
            Ok(b) => b,
            Err(e) => {
                return self.apply_failure(candidate_nodes, model_id, latency_ms, e);
            }
        };
        // 条数契约（包装层校验，深查 §2.1 ensureEq 同款）
        if batch.nodes.len() != n || batch.scores.len() != n {
            return self.apply_failure(
                candidate_nodes,
                model_id,
                latency_ms,
                NeurosymError::CountMismatch {
                    expected: n,
                    got: batch.nodes.len().max(batch.scores.len()),
                },
            );
        }
        // 软限事后检查（同步调用无从强杀——超预算结果弃用按策略处理）
        if self.timeout_ms > 0 && elapsed.as_millis() > u64::from(self.timeout_ms) as u128 {
            return self.apply_failure(
                candidate_nodes,
                model_id,
                latency_ms,
                NeurosymError::Timeout(u64::from(self.timeout_ms)),
            );
        }
        let (scores, sanitized) = sanitize_scores(batch.scores);
        Ok(ScoredBatch {
            nodes: batch.nodes,
            scores,
            model_id: batch.model_id,
            stats: ScoreStats {
                latency_ms,
                // 钳制计数**累加**（批 AU 装饰器链语义）：本层钳制数 +
                // 内层已报数——消毒装饰器（如 CachedScorer 缓存前预钳制）
                // 落地后本层计 0，内层数字不丢（既有 provider 内层恒 0，
                // 行为零变化）
                sanitized: sanitized + batch.stats.sanitized,
                token_usage: batch.stats.token_usage,
                // 缓存观测透传（批 AU）：CachedScorer 回填的命中/未命中
                // 计数（既有 provider 恒 0）
                cache_hits: batch.stats.cache_hits,
                cache_misses: batch.stats.cache_misses,
                ..Default::default()
            },
        })
    }

    /// 失败策略应用：Error → Err 上抛；DegradeToSymbolic → 原序降级批次
    /// （nodes = 候选原序、scores 空、stats.degraded + failure 原因）
    fn apply_failure(
        &self,
        candidate_nodes: Vec<Term>,
        model_id: String,
        latency_ms: u64,
        err: NeurosymError,
    ) -> Result<ScoredBatch, NeurosymError> {
        let reason = err.to_string();
        tracing::warn!(model = %model_id, %reason, policy = ?self.policy, "scorer 失败——按策略处理");
        match self.policy {
            ScoreFailurePolicy::Error => Err(err),
            ScoreFailurePolicy::DegradeToSymbolic => Ok(ScoredBatch {
                nodes: candidate_nodes,
                scores: Vec::new(),
                model_id,
                stats: ScoreStats {
                    latency_ms,
                    degraded: true,
                    failure: Some(reason),
                    ..Default::default()
                },
            }),
        }
    }
}
