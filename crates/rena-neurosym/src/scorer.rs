//! 批 AQ（ADR-AQ1）：`NeuralScorer` trait——神经打分器。
//!
//! 契约（深查 §3.7/§10.1，**实现无关**——rena 不知 scorer 内部是 TransE、
//! RotatE、GNN 还是 LLM，深查 §3.2 打分函数形态谱系）：**结构化候选进、
//! [0,1] 分出**。
//! - **候选不预序列化为文本**（MDPI 综述 §3.1.1「三元组→文本转换信息丢失」
//!   教训——序列化交给 provider，它最懂自己的输入格式，深查 §3.4）；
//! - **score 是单调序关系非校准概率**（文档化语义——深查 §十一风险表；
//!   消费方常按排序而非阈值）；
//! - **model_id 强制**（深查 §2.1-3——多模型共存下身份缺省 = 语义崩坏）；
//! - **explain 默认 None**（黑箱——实现方可给特征级/文本级解释；这是
//!   GraphDB "Explain response" 事后 LLM 自述的数据级内建对照，深查 §2.3）。
//!
//! 同步签名（ADR-AQ1 裁决）：见 lib.rs 模块注释。

use crate::registry::ModelEntry;
use crate::NeurosymError;
use rena_rdf::term::{NamedNode, Term};

/// 打分候选（结构化输入——节点 + 可选三元组模式 + 可选时态上下文）
#[derive(Debug, Clone)]
pub struct Candidate {
    /// 候选节点（v2 承载 = rena-rdf Term——与 HnswIndex<Term> 先例同口径；
    /// 深查 §4.3 的 NodeId 列存布局归 v3 存储期设计提案）
    pub node: Term,
    /// 可选三元组候选（GraIL 式边/子图打分归 v3——v2 叶算子形态恒 None，
    /// 字段预留契约面，深查 §10.1）
    pub triple_pattern: Option<(Term, NamedNode, Term)>,
    /// 可选时态上下文（TKG 支持——Liang 综述 §3.3：scorer 自行决定是否
    /// 利用；xsd:dateTime 词法串承载，强类型归 v3）
    pub temporal: Option<TemporalContext>,
}

/// 时态上下文（TKG 候选——validFrom/validUntil 词法串，深查 §3.3）
#[derive(Debug, Clone, Default)]
pub struct TemporalContext {
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
}

/// 打分请求上下文（v2 = 租户；MVCC 快照 id / rena-owl 类型闭包摘要
/// 〔Q-GNN 式符号先验，深查 §3.5〕归 v3——深查 §10.1 ScoreContext 的
/// snapshot/type_closure 字段 v2 不做）
#[derive(Debug, Clone, Default)]
pub struct ScoreContext {
    /// 租户上下文（不变量 5——多租户全链路；模型注册表 dataset 级，租户
    /// 隔离经 dataset 边界自然继承，深查 §6.1）
    pub tenant: String,
}

/// 打分选项（top_k = 截断〔None = 全量〕；include_explanation = 请求解释）
#[derive(Debug, Clone, Default)]
pub struct ScoreOptions {
    pub top_k: Option<usize>,
    pub include_explanation: bool,
}

/// 批量打分请求
#[derive(Debug, Clone)]
pub struct ScoreRequest {
    pub candidates: Vec<Candidate>,
    pub context: ScoreContext,
    pub options: ScoreOptions,
}

/// 批次统计（观测面——**neurosym 不引 metrics crate**：Prometheus recorder
/// 在 fuseki 装配侧；tracing span + stats 返回由调用方上报，ADR-AQ4 裁决）
#[derive(Debug, Clone, Default)]
pub struct ScoreStats {
    /// 打分调用耗时（毫秒）
    pub latency_ms: u64,
    /// 降级标注（true = 符号降级路径——原序返回、分数不可用，深查 §6.2）
    pub degraded: bool,
    /// 钳制次数（NaN/越界 → [0,1]，深查 §6.1「score_sanitized」指标锚）
    pub sanitized: u32,
    /// 降级原因（degraded=true 时必填——可观测标注）
    pub failure: Option<String>,
    /// token 用量（远程 scorer 计费观测；本地实现可 None）
    pub token_usage: Option<u64>,
    /// 打分缓存命中数（批 AU：[`crate::cache::CachedScorer`] 装饰器回填——
    /// 命中路径不再调 inner；既有 provider 恒 0〔不实现缓存面〕）。装饰器
    /// 路径不变量：`cache_hits + cache_misses == 候选条数`
    pub cache_hits: u64,
    /// 打分缓存未命中数（批 AU——**按候选位计数**：批内重复候选去重后仅
    /// 一次 inner 评估，但每个候选位各计一次 miss；口径 = 命中率分母对齐
    /// 请求候选总数）
    pub cache_misses: u64,
}

/// 打分批次输出（列式 SoA——深查 §4.3：nodes/scores 平行数组，打分后
/// TopK/Filter 只扫 scores 列，cache-line 友好）
#[derive(Debug, Clone)]
pub struct ScoredBatch {
    /// 候选节点（与请求候选同序）
    pub nodes: Vec<Term>,
    /// 每节点 [0,1] 分（**degraded=true 时为空**——分数不可用）
    pub scores: Vec<f64>,
    /// 产出模型标识 "name@version"（强制）
    pub model_id: String,
    pub stats: ScoreStats,
}

/// 打分依据解释器（透明度面——v2 骨架 = trait 定义 + NeuralScorer::explain
/// 默认 None；特征级/文本级解释归 v3 HTTP provider 批，深查 §10.1）
pub trait ScoreExplainer: Send + Sync {
    /// 单候选打分依据（实现方给出特征级/文本级解释）
    fn explain(&self, candidate: &Candidate, score: f64) -> Option<String>;
}

/// 神经打分器 trait（CQD 式 neural link predictor 的实现无关抽象——
/// 符号搜索 + 神经打分是模式 A 的算法原型，深查 §3.2）
pub trait NeuralScorer: Send + Sync {
    /// 批量打分：结构化候选进、[0,1] 分出。契约：`scores.len() ==
    /// candidates.len()` 且 `nodes` 与候选同序（条数契约由包装层
    /// [`crate::circuit::ScoreSession`] 校验）；NaN/越界分由包装层钳制
    /// （深查 §6.1）。
    fn score_batch(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError>;

    /// 模型元数据（注册时声明——同 EmbeddingProvider 口径）
    fn metadata(&self) -> &ModelEntry;

    /// 可选打分依据（默认 None 黑箱——深查 §10.1）
    fn explain(&self) -> Option<&dyn ScoreExplainer> {
        None
    }
}
