//! 批 AQ（ADR-AQ1）：`EmbeddingProvider` trait——外部 embedding 模型接入。
//!
//! 源码级对标 langchain4j `EmbeddingModel`（深查 §2.1，快照行号 L48/L33-41/
//! L55-57/L67-69），逐条取舍：
//! - **embed_batch 是唯一必需方法**（embedAll L48 对标）——批量是一等公民
//!   （远程 API 按 RTT 摊销，单条只是 n=1 退化）；
//! - **embed_one 默认实现做条数契约校验**（L33-41 的 `ValidationUtils.
//!   ensureEq` 同款：返回恰 1 条，否则 CountMismatch/EmptyResponse）；
//! - **dim 是注册时声明的元数据**（metadata() -> &ModelEntry），**禁止运行时
//!   探测**——langchain4j `dimension()` 默认实现实发 `embed("test")` 网络
//!   请求（每次调用真实计费）的缺陷修正（深查 §2.1-1；GraphDB 部署期配置
//!   佐证，深查 §2.2）；
//! - **EmbedResponse 携带 token_usage**（计费资源观测进类型系统而非日志——
//!   对齐北极星不变量 6，深查 §2.1-2）；
//! - **model_id 强制**——langchain4j `modelName()` default "unknown" 不借鉴：
//!   多租户多模型共存下模型身份缺省 = 向量空间混淆 = 相似度语义崩坏
//!   （深查 §2.1-3）。
//!
//! 同步签名（ADR-AQ1 裁决）：见 lib.rs 模块注释——tokio 化归 v3。

use crate::registry::ModelEntry;
use crate::NeurosymError;

/// embedding 批量响应（观测进类型系统——token_usage 由调用方上报指标）
#[derive(Debug, Clone)]
pub struct EmbedResponse {
    /// 与请求逐条对应的向量（条数/维度契约由 [`validate_embed_response`]
    /// 包装层校验——不静默）
    pub vectors: Vec<Vec<f32>>,
    /// token 用量（远程 API 计费观测；本地/测试实现可 None）
    pub token_usage: Option<u64>,
    /// 产出模型标识 "name@version"（强制）
    pub model_id: String,
}

/// 外部 embedding 模型接入 trait（v2 实现方 = 测试 mock；HTTP provider
/// 归下批，深查 §10.4 降级项）
pub trait EmbeddingProvider: Send + Sync {
    /// 批量 embedding（唯一必需方法）。契约：`vectors.len() == texts.len()`
    /// 且每向量 dim == `metadata().dim`——违反由包装层
    /// [`validate_embed_response`] 显式报错（可报错不静默，深查 §2.1）。
    fn embed_batch(&self, texts: &[String]) -> Result<EmbedResponse, NeurosymError>;

    /// 单条便捷默认实现（langchain4j `embed(TextSegment)` L33-41 对标）：
    /// 委托 embed_batch n=1 + **条数契约校验**（恰 1 条）
    fn embed_one(&self, text: &str) -> Result<Vec<f32>, NeurosymError> {
        let mut resp = self.embed_batch(std::slice::from_ref(&text.to_string()))?;
        if resp.vectors.len() != 1 {
            return Err(NeurosymError::CountMismatch {
                expected: 1,
                got: resp.vectors.len(),
            });
        }
        resp.vectors.pop().ok_or(NeurosymError::EmptyResponse)
    }

    /// 模型元数据（注册时声明——dim/max_batch/timeout_ms/version；**禁止
    /// 运行时探测**，深查 §2.1）
    fn metadata(&self) -> &ModelEntry;
}

/// 批 AQ（ADR-AQ1）：embedding 响应包装层校验（批量消费方的统一检查点）：
/// ①条数契约（vectors.len() == texts_len）；②维度契约（每向量 ==
/// entry.dim——计划期校验原则，深查 §6.1「维度不匹配」行）；③model_id
/// 一致（resp.model_id == entry.model_id()——防注册表与 provider 元数据
/// 漂移）。任一违反 → 显式 Err（不静默）。
pub fn validate_embed_response(
    entry: &ModelEntry,
    texts_len: usize,
    resp: &EmbedResponse,
) -> Result<(), NeurosymError> {
    if resp.vectors.len() != texts_len {
        return Err(NeurosymError::CountMismatch {
            expected: texts_len,
            got: resp.vectors.len(),
        });
    }
    let expected = entry.dim.ok_or(NeurosymError::MissingDim)? as usize;
    for v in &resp.vectors {
        if v.len() != expected {
            return Err(NeurosymError::DimensionMismatch {
                expected,
                got: v.len(),
            });
        }
    }
    if resp.model_id != entry.model_id() {
        return Err(NeurosymError::MetadataMismatch(format!(
            "model_id drift: entry={}, response={}",
            entry.model_id(),
            resp.model_id
        )));
    }
    Ok(())
}
