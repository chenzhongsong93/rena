//! 批 AQ：确定性 mock 测试基座（**pub 供 fuseki e2e / 装配层复用**——
//! v2 内置 provider 只有此 mock，HTTP provider 归下批，ADR-AQ1 降级裁决）。
//!
//! 确定性（NSY-004 锚）：向量/分数 = 输入内容 hash 种子伪随机——
//! **SplitMix64 单源**（rena-storage hnsw 模块同源——HNSW 建图确定性同款，
//! 无时间/rand 依赖）：同输入同输出（跨实例、跨调用）；不同输入按 hash
//! 散布。行为模式三态 + 可选延迟（失败/越界/软限测试面）。

use crate::provider::{EmbedResponse, EmbeddingProvider};
use crate::registry::{ModelEntry, ProviderKind};
use crate::scorer::{NeuralScorer, ScoreRequest, ScoreStats, ScoredBatch};
use crate::NeurosymError;
use rena_rdf::term::Term;
use rena_storage::hnsw::SplitMix64;

/// FNV-1a 64 哈希（内容种子——无 std::hash 随机态，跨进程确定）
fn hash_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// 节点键（Term 规范字符串形态——Debug 派生全字段展开，不同 term 形态
/// 不碰撞：NamedNode/BlankNode/Literal/Triple 逐层可区分）
fn term_key(t: &Term) -> String {
    format!("{t:?}")
}

/// mock 分数：term 内容 hash → SplitMix64 → [0,1)（确定性）
pub fn mock_score(node: &Term) -> f64 {
    let mut rng = SplitMix64::new(hash_str(&term_key(node)));
    rng.next_u64() as f64 / u64::MAX as f64
}

/// mock 向量：text hash → SplitMix64 → dim 维 [0,1) f32（确定性）
pub fn mock_vector(text: &str, dim: usize) -> Vec<f32> {
    let mut rng = SplitMix64::new(hash_str(text));
    (0..dim)
        .map(|_| rng.next_u64() as f32 / u64::MAX as f32)
        .collect()
}

/// 测试条目便捷构造（InProcess / 空 endpoint = 无网络面）
pub fn mock_entry(
    name: &str,
    version: u32,
    dim: Option<u16>,
    max_batch: u16,
    timeout_ms: u32,
) -> ModelEntry {
    ModelEntry {
        name: name.to_string(),
        kind: ProviderKind::InProcess,
        endpoint: String::new(),
        dim,
        max_batch,
        timeout_ms,
        version,
    }
}

/// mock scorer 行为模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockMode {
    /// 正常：确定性 [0,1) 分
    Deterministic,
    /// 恒失败（失败策略/降级测试）
    Failing,
    /// 越界值（NaN / 1.5 / -0.5 交替——钳制测试，深查 §6.1）
    Unruly,
}

/// 确定性 mock scorer（测试基座）
pub struct MockScorer {
    entry: ModelEntry,
    mode: MockMode,
    delay: Option<std::time::Duration>,
}

impl MockScorer {
    /// 正常模式（确定性打分）
    pub fn new(entry: ModelEntry) -> Self {
        Self {
            entry,
            mode: MockMode::Deterministic,
            delay: None,
        }
    }

    /// 恒失败模式（失败策略两态测试）
    pub fn failing(entry: ModelEntry) -> Self {
        Self {
            mode: MockMode::Failing,
            ..Self::new(entry)
        }
    }

    /// 越界模式（NaN/1.5/-0.5 交替——钳制测试）
    pub fn unruly(entry: ModelEntry) -> Self {
        Self {
            mode: MockMode::Unruly,
            ..Self::new(entry)
        }
    }

    /// 每调用睡眠 delay（软限超时测试——同步调用无从强杀的事后检测面）
    pub fn with_delay(mut self, delay: std::time::Duration) -> Self {
        self.delay = Some(delay);
        self
    }
}

impl NeuralScorer for MockScorer {
    fn score_batch(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
        if let Some(d) = self.delay {
            std::thread::sleep(d);
        }
        if matches!(self.mode, MockMode::Failing) {
            return Err(NeurosymError::ProviderFailure(
                "mock scorer: 预设失败（测试）".to_string(),
            ));
        }
        let nodes: Vec<Term> = req.candidates.into_iter().map(|c| c.node).collect();
        let scores: Vec<f64> = match self.mode {
            MockMode::Unruly => (0..nodes.len())
                .map(|i| [f64::NAN, 1.5, -0.5][i % 3])
                .collect(),
            _ => nodes.iter().map(mock_score).collect(),
        };
        Ok(ScoredBatch {
            nodes,
            scores,
            model_id: self.entry.model_id(),
            stats: ScoreStats::default(),
        })
    }

    fn metadata(&self) -> &ModelEntry {
        &self.entry
    }
}

/// 确定性 mock embedding provider（测试基座）
pub struct MockEmbeddingProvider {
    entry: ModelEntry,
}

impl MockEmbeddingProvider {
    pub fn new(entry: ModelEntry) -> Self {
        Self { entry }
    }
}

impl EmbeddingProvider for MockEmbeddingProvider {
    fn embed_batch(&self, texts: &[String]) -> Result<EmbedResponse, NeurosymError> {
        let dim = usize::from(self.entry.dim.ok_or(NeurosymError::MissingDim)?);
        Ok(EmbedResponse {
            vectors: texts.iter().map(|t| mock_vector(t, dim)).collect(),
            // mock token 计量 = 字符数和（观测面非空——计费资源进类型系统）
            token_usage: Some(texts.iter().map(|t| t.len() as u64).sum()),
            model_id: self.entry.model_id(),
        })
    }

    fn metadata(&self) -> &ModelEntry {
        &self.entry
    }
}
