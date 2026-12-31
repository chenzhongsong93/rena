//! 批 AQ（ADR-AQ2）：模型注册表——"name@version" 解析 + 枚举面 + SSRF 防护。
//!
//! - **dataset 级注册表**（深查 §4.4/§6.1：模型注册表是 dataset 级——租户
//!   隔离经 dataset 边界自然继承，跨租户不可见；v2 = 进程内 HashMap 形态，
//!   持久化元数据命名图 `<urn:rena:sys:models>` 归 v3）；
//! - **枚举一等公民**（批 AP 教训：注册表无枚举面 = 装配层/管理端点盲区）；
//! - **SSRF 防护**（深查 §6.1「scorer endpoint 指向内网/元数据地址」行）：
//!   endpoint 协议白名单 http/https/grpc——v2 内置 provider 只有进程内
//!   mock，白名单先行是注册契约的一部分（file://、ftp://、UNC 路径一律拒）；
//! - **同名同版本覆盖 + warn**（Jena 语义对齐——rena-action ActionRegistry
//!   同款先例）；
//! - **dim 注册声明**（embedding provider 必填——禁止运行时探测，深查 §2.1；
//!   scorer 条目 dim = None 不适用）。

use crate::provider::EmbeddingProvider;
use crate::scorer::NeuralScorer;
use crate::NeurosymError;
use std::collections::HashMap;
use std::sync::Arc;

/// provider 接入形态（深查 §2.2 GraphDB 三模式 + InProcess 补充）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// OpenAI 兼容远程 API（批 AR ADR-AR1 已实装——`provider_http.rs`）
    Http,
    /// Triton/Graphwise 式本地推理服务（v3，深查 §10.5）
    Grpc,
    /// FFI 加载外部推理库（预留——rena 仓不出现模型权重/训练代码，红线 7，
    /// 深查 §6.3-5）
    Native,
    /// 进程内 trait 实现（测试 mock / 用户编译期装配）
    InProcess,
}

impl ProviderKind {
    /// 稳定字符串形态（批 AR ADR-AR2：管理端点 JSON 序列化单源——不直接
    /// 用 Debug 派生（变体名漂移会破坏端点契约））
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderKind::Http => "http",
            ProviderKind::Grpc => "grpc",
            ProviderKind::Native => "native",
            ProviderKind::InProcess => "in_process",
        }
    }
}

/// 模型注册条目（注册时声明——**dim 禁止运行时探测**〔langchain4j 缺陷
/// 修正，深查 §2.1〕；scorer 条目 dim = None 不适用）
#[derive(Debug, Clone)]
pub struct ModelEntry {
    /// 模型名（如 "text-embedding-3-large" / "plot-plausibility"）
    pub name: String,
    pub kind: ProviderKind,
    /// endpoint（URL/本地路径；InProcess 空 = 无网络面）。非空必须过
    /// [`validate_endpoint`] 协议白名单（SSRF 防护，深查 §6.1）
    pub endpoint: String,
    /// 向量维度（embedding provider 必填 Some——注册时校验；scorer = None）
    pub dim: Option<u16>,
    /// 单批上限（批量摊销 RTT 的批大小——langchain4j embedAll 批量一等
    /// 公民思想的注册表面，深查 §2.1）
    pub max_batch: u16,
    /// 调用软限毫秒（0 = 无限——ADR-AQ4：同步调用无从强杀，软限语义）
    pub timeout_ms: u32,
    /// 模型版本（模型切换 bump——向量空间/打分语义随版本隔离，深查 §4.4）
    pub version: u32,
}

impl ModelEntry {
    /// 模型标识 "name@version"（resolve 键形态）
    pub fn model_id(&self) -> String {
        format!("{}@{}", self.name, self.version)
    }
}

/// endpoint 协议白名单校验（SSRF 防护，深查 §6.1）：空 = 进程内（允许）；
/// 非空必须以 http:// / https:// / grpc:// 开头（file://、ftp://、UNC
/// 路径等一律拒——可报错不静默）。CIDR 黑名单 / 统一 egress 策略归 v3
/// （深查 §6.1「可选 CIDR 黑名单配置」）。
pub fn validate_endpoint(endpoint: &str) -> Result<(), NeurosymError> {
    if endpoint.is_empty() {
        return Ok(());
    }
    const WHITELIST: [&str; 3] = ["http://", "https://", "grpc://"];
    if WHITELIST.iter().any(|p| endpoint.starts_with(p)) {
        Ok(())
    } else {
        Err(NeurosymError::InvalidEndpoint(endpoint.to_string()))
    }
}

/// 批 AQ（ADR-AQ2）：dataset 级模型注册表（进程内形态；持久化元数据命名图
/// 归 v3）。键 = "name@version"；同名同版本**覆盖 + warn**（Jena 语义对齐）。
///
/// 深查 §10.1 的 `NeurosymRegistry` trait + u16 model_id 外键设计是存储期
/// 布局提案（§4.4）——v2 落具体结构体 + String 键（列存 u16 model_id 归
/// v3 向量段隔离），ADR-AQ2 台账在册。
#[derive(Default)]
pub struct NeurosymRegistry {
    providers: HashMap<String, Arc<dyn EmbeddingProvider>>,
    scorers: HashMap<String, Arc<dyn NeuralScorer>>,
}

impl NeurosymRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册 embedding provider。三重校验（fail-closed）：①entry.endpoint
    /// 协议白名单；②entry.dim 必填（禁止运行时探测）；③entry 与
    /// provider.metadata() 的 name/version 一致（防注册表与实现元数据漂移）。
    /// 通过 → 入表（键 "name@version"；同名覆盖 + warn）。返回键。
    pub fn register_provider(
        &mut self,
        entry: ModelEntry,
        provider: Arc<dyn EmbeddingProvider>,
    ) -> Result<String, NeurosymError> {
        validate_endpoint(&entry.endpoint)?;
        entry.dim.ok_or(NeurosymError::MissingDim)?;
        let m = provider.metadata();
        if m.name != entry.name || m.version != entry.version {
            return Err(NeurosymError::MetadataMismatch(format!(
                "entry {}@{} != provider metadata {}@{}",
                entry.name, entry.version, m.name, m.version
            )));
        }
        let key = entry.model_id();
        if self.providers.contains_key(&key) {
            tracing::warn!(model = %key, "embedding provider 已注册——覆盖（Jena 同名覆盖语义）");
        }
        self.providers.insert(key.clone(), provider);
        Ok(key)
    }

    /// 注册 scorer。校验：①endpoint 协议白名单；②name/version 一致
    /// （dim 对 scorer 不适用——None 合法）。通过 → 入表（覆盖 + warn）。
    pub fn register_scorer(
        &mut self,
        entry: ModelEntry,
        scorer: Arc<dyn NeuralScorer>,
    ) -> Result<String, NeurosymError> {
        validate_endpoint(&entry.endpoint)?;
        let m = scorer.metadata();
        if m.name != entry.name || m.version != entry.version {
            return Err(NeurosymError::MetadataMismatch(format!(
                "entry {}@{} != scorer metadata {}@{}",
                entry.name, entry.version, m.name, m.version
            )));
        }
        let key = entry.model_id();
        if self.scorers.contains_key(&key) {
            tracing::warn!(model = %key, "scorer 已注册——覆盖（Jena 同名覆盖语义）");
        }
        self.scorers.insert(key.clone(), scorer);
        Ok(key)
    }

    /// 按 "name@version" 解析 scorer（None = 未注册——调用方 fail-closed
    /// 报错，不静默退化，深查 §6.1）
    pub fn resolve_scorer(&self, model: &str) -> Option<Arc<dyn NeuralScorer>> {
        self.scorers.get(model).cloned()
    }

    /// 按 "name@version" 解析 embedding provider
    pub fn resolve_provider(&self, model: &str) -> Option<Arc<dyn EmbeddingProvider>> {
        self.providers.get(model).cloned()
    }

    /// 枚举面（批 AP 教训：一等公民）——已注册 scorer 条目（键序确定，
    /// 含 provider 自持 metadata 元数据）
    pub fn list_scorers(&self) -> Vec<(String, ModelEntry)> {
        let mut out: Vec<(String, ModelEntry)> = self
            .scorers
            .iter()
            .map(|(k, s)| (k.clone(), s.metadata().clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// 枚举面——已注册 embedding provider 条目（键序确定）
    pub fn list_providers(&self) -> Vec<(String, ModelEntry)> {
        let mut out: Vec<(String, ModelEntry)> = self
            .providers
            .iter()
            .map(|(k, p)| (k.clone(), p.metadata().clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}
