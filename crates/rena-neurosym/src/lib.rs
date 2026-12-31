//! rena-neurosym — 神经-符号推理接口（批 AQ v2 骨架实化，ADR-AQ1~4）。
//!
//! 设计圣经：`docs/research/深查/06-rena-神经符号推理trait.md`。
//! 定位（深查 §一核心结论 1/2）：rena 在 NeSy 分类学中属「推理阶段集成 +
//! 松耦合 + 应用级 + 混合管道」——rena 只做**接口与批量契约**（trait +
//! 注册表 + 失败语义），外部模型经 trait 可插拔接入，**永不自研神经算法**
//! （红线 7/9 + NeSy 框架十年无生产级实现的学术证据，深查 §7.3 论证 3）。
//!
//! v2 骨架面（深查 §10.4 逐项对照，降级项见台账 batchAQ）：
//! - **provider.rs**：`EmbeddingProvider` trait——embed_batch 批量一等公民
//!   （langchain4j `embedAll` L48 源码级对标）+ embed_one 默认实现〔条数
//!   契约校验〕；**dim 是注册时声明的元数据，禁止运行时探测**（langchain4j
//!   `dimension()` 默认实现实发 embed("test") 网络探测的缺陷修正，深查 §2.1）；
//! - **scorer.rs**：`NeuralScorer` trait（结构化候选进 [0,1] 分出——rena
//!   不知其内部是 TransE、GNN 还是 LLM，深查 §3.7）+ `ScoreExplainer`
//!   （透明度面——数据级内建，非事后 LLM 自述，深查 §2.3）；
//! - **registry.rs**：`NeurosymRegistry`——"name@version" 解析 + 枚举一等
//!   公民（批 AP 教训）+ endpoint SSRF 协议白名单（深查 §6.1）；
//! - **circuit.rs**：`ScoreFailurePolicy`（error | degrade_to_symbolic 两态
//!   ——**绝不静默换语义**，深查 §6.2）+ `ScoreSession`（钳制/软限/降级
//!   包装层）；
//! - **mock.rs**：确定性 mock 测试基座（pub 供 fuseki e2e 复用）。
//!
//! **同步签名裁决（ADR-AQ1）**：深查 §10.1 trait 签名上的 `#[async_trait]`
//! 标注是设计提案——v2 落**同步签名**（std 线程无从强杀，假超时比没有更
//! 危险；批 AN ActionFunction 同款口径）；tokio 化归 v3。
//!
//! **批 AR（ADR-AR1）：HTTP provider 实化**——`provider_http.rs`：OpenAI
//! 兼容 `HttpEmbeddingProvider`（POST {endpoint}/v1/embeddings + index 序
//! 对齐）+ 自定最小协议 `HttpScorer`（POST {endpoint}/score）+ secret 双
//! 通道（构造器参数优先，`RENA_PROVIDER_KEY_{NAME}` env 兜底；key 永不进
//! Debug/日志）+ reqwest blocking × 同步签名冲突的 std 线程垫片消解
//! （reqwest blocking 在 tokio 上下文线程构造/调用均 panic——模块注释
//! 详证，ADR-AR1 台账在册）。
//!
//! **批 AU（ADR-AU1）：打分缓存**——`cache.rs`：`ScoreCache`
//! （`(candidate_hash, "name@version")` → score，TTL 惰性剔除 + 容量上限
//! 最旧逐出）+ `CachedScorer` 装饰器（未命中子集批量调 inner——摊销保持
//! 加批内同键去重 + 钳制后回填〔缓存存值恒 [0,1]〕+ Err/降级不污染缓存，
//! 附 `ScoreStats.cache_hits/cache_misses` 观测字段。gRPC provider 协议
//! **定版先行**（`docs/ledger/batchAU-grpc-protocol.md`）——实装归 protoc
//! 环境具备后的后续批（本机与 CI 均无 protoc，prost/tonic 构建链硬依赖
//! 实装即断 CI——零新依赖裁决，ADR-AU2）。

/// 跨模态对齐层（批 CE Wave 2b，P3 #14）——AlignmentSink + reifier 注解构造
pub mod alignment;
pub mod cache;
pub mod circuit;
pub mod combiner;
pub mod mock;
pub mod provider;
pub mod provider_http;
pub mod registry;
pub mod scorer;

use thiserror::Error;

/// 批 AQ：神经-符号面错误类型（不变量 8：错误返回不 panic；**可报错不静默**
/// 原则——深查 §6.1：神经语义静默变化比查询失败更难排查）
#[derive(Debug, Error)]
pub enum NeurosymError {
    /// 模型未注册/未找到（"name@version" 解析失败）
    #[error("model not found: {0}")]
    ModelNotFound(String),
    /// 注册表元数据与实现元数据不一致（name/version 漂移——fail-closed）
    #[error("registry metadata mismatch: {0}")]
    MetadataMismatch(String),
    /// endpoint 协议不在白名单（SSRF 防护，深查 §6.1：http/https/grpc）
    #[error("invalid endpoint (whitelist http/https/grpc): {0}")]
    InvalidEndpoint(String),
    /// 批量条数契约违反（返回条数 ≠ 请求条数——langchain4j ensureEq 同款，深查 §2.1）
    #[error("count contract violated: expected {expected}, got {got}")]
    CountMismatch { expected: usize, got: usize },
    /// 空响应（embed_one 弹出失败等）
    #[error("empty response")]
    EmptyResponse,
    /// 维度不匹配（向量 dim ≠ 注册声明 dim——计划期校验原则，深查 §6.1）
    #[error("dimension mismatch: expected {expected}, got {got}")]
    DimensionMismatch { expected: usize, got: usize },
    /// 打分/embedding 调用失败（外部服务错误等）
    #[error("provider failure: {0}")]
    ProviderFailure(String),
    /// 软限超时（同步调用无从强杀——事后 elapsed 检测，ADR-AQ4）
    #[error("timeout after {0}ms (soft limit)")]
    Timeout(u64),
    /// embedding provider 条目缺 dim 声明（禁止运行时探测——深查 §2.1）
    #[error("embedding model entry must declare dim (no runtime probing)")]
    MissingDim,
}
