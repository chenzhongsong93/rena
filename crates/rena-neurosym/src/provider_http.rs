//! 批 AR（ADR-AR1）：HTTP provider 实化——批 AQ 降级项归口清偿。
//!
//! 深查 §2.2 GraphDB 三模式之「远程 HTTP（OpenAI）」内置 provider 落地：
//! - **`HttpEmbeddingProvider`**：OpenAI 兼容 embedding API（POST
//!   `{endpoint}/v1/embeddings`，深查论证 4「OpenAI embedding API 已成事实
//!   标准」）——响应 **index 序对齐**（按 `index` 字段重排，不依赖响应序，
//!   OpenAI 协议不保证 data 数组与请求 input 序一致）；
//! - **`HttpScorer`**：自定最小 JSON 协议（POST `{endpoint}/score`，深查
//!   论证 4「自建 scorer 套 FastAPI 半小时可成」——协议定版见台账批 AR，
//!   接口文档口径由台账给结论）；
//! - **secret 双通道**（不变量 7：API key 不进代码/文档——深查 6.3-7）：
//!   构造器显式 key 参数优先，env `RENA_PROVIDER_KEY_{NAME}` 兜底（name
//!   大写化 + 非字母数字折叠下划线）；key **永不进 Debug 输出/日志**
//!   （手写 redacted Debug——NSY-009 锁）；
//! - **超时**：reqwest 总超时 + 连接超时（`ModelEntry.timeout_ms` 元数据
//!   消费点——ADR-AQ1 裁决「v2 同步签名下 timeout_ms 由 HTTP provider 批
//!   实消费」兑现；0 = 无限，与软限语义一致）。
//!
//! ## reqwest blocking × 同步签名的冲突消解（ADR-AR1 裁决，任务预告的
//! trait 契约缺口）
//!
//! trait 契约是同步签名（ADR-AQ1，零改动——不越界升 v3 tokio 化）。但
//! reqwest blocking 的 **client 构造与请求调用在 tokio 上下文线程上均会
//! panic**（「Cannot drop a runtime in a context where blocking is not
//! allowed」——实测 reqwest 0.12.28 + tokio debug 构建复现；生产调用链
//! axum handler（async）→ run_query（同步）恰在 tokio worker 线程上）。
//! 消解：**provider 内部 std 线程垫片**（[`run_blocking`]）——全部 blocking
//! 工作（client 惰性构造 + 请求）在垫片线程上执行，同步 trait 签名保持、
//! 调用方上下文无关（线程派生 ~几十 µs，相对 scorer RTT ms 级可忽略）。

use crate::provider::{EmbedResponse, EmbeddingProvider};
use crate::registry::ModelEntry;
use crate::scorer::{Candidate, NeuralScorer, ScoreRequest, ScoreStats, ScoredBatch};
use crate::NeurosymError;
use rena_rdf::term::Term;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// secret 环境变量名（双通道兜底臂）：`RENA_PROVIDER_KEY_{NAME}`——name
/// 大写化 + 非字母数字段折叠为单下划线（如 "text-embedding-3-large" →
/// `RENA_PROVIDER_KEY_TEXT_EMBEDDING_3_LARGE`）
pub fn provider_key_env_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 20);
    // prev_us = true 起步：折叠连续分隔符 + 去首尾下划线
    let mut prev_us = true;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
            prev_us = false;
        } else if !prev_us {
            out.push('_');
            prev_us = true;
        }
    }
    format!("RENA_PROVIDER_KEY_{out}")
}

/// reqwest blocking 垫片（模块注释「冲突消解」段）：blocking 工作（client
/// 构造 + 请求）在独立 std 线程上执行——tokio 上下文线程上构造/调用均
/// panic（实测复现），同步 trait 签名（ADR-AQ1）经此垫片对调用方上下文
/// 无关化。panic 语义：垫片线程 panic → join Err → ProviderFailure（不
/// 跨线程传播 panic，不变量 8）。
fn run_blocking<T, F>(f: F) -> Result<T, NeurosymError>
where
    F: FnOnce() -> Result<T, NeurosymError> + Send + 'static,
    T: Send + 'static,
{
    std::thread::Builder::new()
        .name("rena-nsym-http".to_string())
        .spawn(f)
        .map_err(|e| NeurosymError::ProviderFailure(format!("HTTP 工作线程启动失败：{e}")))?
        .join()
        .unwrap_or_else(|_| {
            Err(NeurosymError::ProviderFailure(
                "HTTP 工作线程 panic".to_string(),
            ))
        })
}

/// 共享内部（Clone 廉价——Arc 单源；client 惰性构造且跨调用复用连接池）
struct HttpInner {
    entry: ModelEntry,
    /// API key（双通道解析产物：构造器参数优先，env 兜底——构造时一次性
    /// 解析定值；None = 无凭证〔本地/免鉴权端点合法形态〕不发 Authorization）
    key: Option<String>,
    /// reqwest blocking client（**惰性构造**——构造点在 run_blocking 垫片
    /// 线程上首调时完成；失败语义缓存——构造错误不重复尝试，缓存 String
    /// 形态避免公开错误类型加 Clone）
    client: OnceLock<Result<reqwest::blocking::Client, String>>,
}

impl HttpInner {
    fn new(entry: ModelEntry, key: Option<String>) -> Self {
        Self {
            entry,
            key,
            client: OnceLock::new(),
        }
    }

    /// client 取用（惰性构造单源）：`.no_proxy()` = **egress 显式性裁决**
    /// （ADR-AR1）——不消费系统代理环境变量：①SSRF/流量路径可预期（深查
    /// §6.1「统一 egress 策略」精神）；②Windows 系统代理劫持 127.0.0.1
    /// 的环境坑对本 provider 结构性免疫；③反代部署形态的代理支持归 v3
    /// 显式配置面（--proxy），台账在册。
    /// 超时：timeout_ms > 0 → 总超时 + 连接超时同值（软限语义的硬截止面
    /// ——HTTP 等待由 reqwest 截止，会话/算子层软限（ADR-AQ4）捕获总量）。
    fn client(&self) -> Result<&reqwest::blocking::Client, NeurosymError> {
        let cached = self.client.get_or_init(|| {
            let mut b = reqwest::blocking::Client::builder().no_proxy();
            if self.entry.timeout_ms > 0 {
                let d = Duration::from_millis(u64::from(self.entry.timeout_ms));
                b = b.timeout(d).connect_timeout(d);
            }
            b.build().map_err(|e| format!("HTTP client 构造失败：{e}"))
        });
        cached
            .as_ref()
            .map_err(|e| NeurosymError::ProviderFailure(e.clone()))
    }

    /// 公共请求发送：Authorization（有 key 时）+ 非 2xx 显式失败（可报错
    /// 不静默，深查 §6.1——状态码与截断错误体进失败消息）
    fn send_json<T: for<'de> serde::Deserialize<'de>>(
        &self,
        url: &str,
        body: &impl serde::Serialize,
    ) -> Result<T, NeurosymError> {
        let mut rb = self.client()?.post(url).json(body);
        if let Some(k) = &self.key {
            rb = rb.bearer_auth(k);
        }
        let resp = rb
            .send()
            .map_err(|e| NeurosymError::ProviderFailure(format!("HTTP 请求失败（{url}）：{e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().unwrap_or_default();
            return Err(NeurosymError::ProviderFailure(format!(
                "端点非 2xx（{status}）：{}",
                truncate(&text)
            )));
        }
        resp.json::<T>().map_err(|e| {
            NeurosymError::ProviderFailure(format!("响应 JSON 解析失败（{url}）：{e}"))
        })
    }

    /// OpenAI 兼容 embedding 批量调用（垫片线程内执行体）
    fn embed_batch_blocking(&self, texts: &[String]) -> Result<EmbedResponse, NeurosymError> {
        let url = join_url(&self.entry.endpoint, "v1/embeddings");
        let parsed: EmbeddingsResponse = self.send_json(
            &url,
            &EmbeddingsRequest {
                model: &self.entry.name,
                input: texts,
            },
        )?;
        // 条数契约（可报错不静默，深查 §2.1 ensureEq 同款）
        if parsed.data.len() != texts.len() {
            return Err(NeurosymError::CountMismatch {
                expected: texts.len(),
                got: parsed.data.len(),
            });
        }
        // index 序对齐：data 数组序不保证与请求 input 序一致——按 index
        // 重排（index 序列必须恰为 0..n 置换，否则协议破坏显式报错）
        let mut indexed: Vec<(usize, Vec<f32>)> = parsed
            .data
            .into_iter()
            .map(|d| (d.index, d.embedding))
            .collect();
        let mut seq: Vec<usize> = indexed.iter().map(|(i, _)| *i).collect();
        seq.sort_unstable();
        if seq != (0..texts.len()).collect::<Vec<_>>() {
            return Err(NeurosymError::ProviderFailure(format!(
                "embedding 响应 index 序列非 0..n 置换：{seq:?}"
            )));
        }
        indexed.sort_unstable_by_key(|(i, _)| *i);
        let vectors: Vec<Vec<f32>> = indexed.into_iter().map(|(_, v)| v).collect();
        // 维度契约（计划期校验原则——注册声明 dim，深查 §6.1「维度不匹配」行）
        if let Some(dim) = self.entry.dim {
            let expected = usize::from(dim);
            for v in &vectors {
                if v.len() != expected {
                    return Err(NeurosymError::DimensionMismatch {
                        expected,
                        got: v.len(),
                    });
                }
            }
        }
        Ok(EmbedResponse {
            vectors,
            token_usage: parsed
                .usage
                .and_then(|u| u.total_tokens.or(u.prompt_tokens)),
            model_id: self.entry.model_id(),
        })
    }

    /// scorer 最小协议调用（垫片线程内执行体）
    fn score_batch_blocking(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
        let url = join_url(&self.entry.endpoint, "score");
        let nodes: Vec<Term> = req.candidates.iter().map(|c| c.node.clone()).collect();
        let body = ScorerRequestJson {
            candidates: req
                .candidates
                .iter()
                .map(ScorerCandidateJson::from)
                .collect(),
            context: ScorerContextJson {
                tenant: &req.context.tenant,
            },
        };
        let parsed: ScorerResponseJson = self.send_json(&url, &body)?;
        // 条数契约（同 embedding 口径——包装层校验之外的 provider 自检）
        if parsed.scores.len() != req.candidates.len() {
            return Err(NeurosymError::CountMismatch {
                expected: req.candidates.len(),
                got: parsed.scores.len(),
            });
        }
        Ok(ScoredBatch {
            nodes,
            scores: parsed.scores,
            model_id: self.entry.model_id(),
            stats: ScoreStats {
                token_usage: parsed.token_usage,
                ..Default::default()
            },
        })
    }
}

/// endpoint 基地址 + 路径拼接（尾斜杠归一）
fn join_url(endpoint: &str, path: &str) -> String {
    format!("{}/{path}", endpoint.trim_end_matches('/'))
}

/// 错误体截断（非 2xx 消息面——上限 200 字符，防超大错误体进错误消息）
fn truncate(s: &str) -> &str {
    match s.char_indices().nth(200) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// Term → scorer 协议文本形态（v2 最小协议，ADR-AR1 定版）：IRI 原串 /
/// 字面量词法 / bnode `_:label` / quoted triple Debug 形态——类型信息不进
/// 最小协议（需结构化语义的 provider 归 v3 gRPC 面，深查 §2.2 三模式）
pub fn term_text(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => n.0.clone(),
        Term::BlankNode(b) => format!("_:{b}"),
        Term::Literal(l) => l.lexical.clone(),
        Term::Triple(tr) => format!("{tr:?}"),
    }
}

// ---------------------------------------------------------------------------
// OpenAI 兼容 embedding 协议 DTO
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct EmbeddingsRequest<'a> {
    model: &'a str,
    input: &'a [String],
}

#[derive(serde::Deserialize)]
struct EmbeddingsResponse {
    data: Vec<EmbeddingData>,
    #[serde(default)]
    usage: Option<EmbeddingsUsage>,
}

#[derive(serde::Deserialize)]
struct EmbeddingData {
    embedding: Vec<f32>,
    index: usize,
}

#[derive(serde::Deserialize)]
struct EmbeddingsUsage {
    #[serde(default)]
    total_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens: Option<u64>,
}

// ---------------------------------------------------------------------------
// scorer 自定最小协议 DTO（ADR-AR1 定版——接口文档口径见台账批 AR）
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct ScorerRequestJson<'a> {
    candidates: Vec<ScorerCandidateJson<'a>>,
    context: ScorerContextJson<'a>,
}

/// 候选：`text` 恒在（term 文本形态）；triple_pattern/temporal 仅在存在时
/// 序列化（skip None——最小协议不铺空字段）。temporal 借用 Candidate 的
/// 词法串（序列化在垫片闭包内完成，借用合法）
#[derive(serde::Serialize)]
struct ScorerCandidateJson<'a> {
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    triple_pattern: Option<[String; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temporal: Option<ScorerTemporalJson<'a>>,
}

impl<'a> From<&'a Candidate> for ScorerCandidateJson<'a> {
    fn from(c: &'a Candidate) -> Self {
        Self {
            text: term_text(&c.node),
            triple_pattern: c
                .triple_pattern
                .as_ref()
                .map(|(s, p, o)| [term_text(s), p.0.clone(), term_text(o)]),
            temporal: c.temporal.as_ref().map(|t| ScorerTemporalJson {
                valid_from: t.valid_from.as_deref(),
                valid_until: t.valid_until.as_deref(),
            }),
        }
    }
}

#[derive(serde::Serialize)]
struct ScorerContextJson<'a> {
    tenant: &'a str,
}

#[derive(serde::Serialize)]
struct ScorerTemporalJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_from: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    valid_until: Option<&'a str>,
}

/// 响应：`{"scores": [f64...]}`（+ 可选 token_usage 计费观测——缺席 = None）
#[derive(serde::Deserialize)]
struct ScorerResponseJson {
    scores: Vec<f64>,
    #[serde(default)]
    token_usage: Option<u64>,
}

// ---------------------------------------------------------------------------
// 手写 redacted Debug（不变量 7：key 不进日志/Debug——NSY-009 锁）
// ---------------------------------------------------------------------------

macro_rules! redacted_debug {
    ($t:ty) => {
        impl std::fmt::Debug for $t {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!($t))
                    .field("entry", &self.inner.entry)
                    // key 永不进 Debug 输出——仅 redacted 占位（派生 Debug 会
                    // 展开 key 明文，故手写）
                    .field("key", &self.inner.key.as_ref().map(|_| "<redacted>"))
                    .finish()
            }
        }
    };
}

/// 批 AR（ADR-AR1）：OpenAI 兼容 embedding provider（`ProviderKind::Http`）。
/// endpoint = 服务基地址（**不含** `/v1/embeddings` 路径——provider 拼接）。
pub struct HttpEmbeddingProvider {
    inner: Arc<HttpInner>,
}

impl HttpEmbeddingProvider {
    /// 构造（secret 双通道）：`key = Some(显式凭证)` 优先；None → 读 env
    /// [`provider_key_env_name`]（`RENA_PROVIDER_KEY_{NAME}`，缺席 = 无凭证
    /// ——本地/免鉴权端点合法形态，不发 Authorization 头）。
    /// env 读取在构造时一次性完成（调用时无环境依赖——确定性）
    pub fn new(entry: ModelEntry, key: Option<String>) -> Self {
        let key = key.or_else(|| std::env::var(provider_key_env_name(&entry.name)).ok());
        Self {
            inner: Arc::new(HttpInner::new(entry, key)),
        }
    }

    /// key 配置状态（管理端点可见性——布尔，key 本体不外泄）
    pub fn has_key(&self) -> bool {
        self.inner.key.is_some()
    }
}

redacted_debug!(HttpEmbeddingProvider);

impl EmbeddingProvider for HttpEmbeddingProvider {
    fn embed_batch(&self, texts: &[String]) -> Result<EmbedResponse, NeurosymError> {
        let inner = Arc::clone(&self.inner);
        let texts = texts.to_vec();
        run_blocking(move || inner.embed_batch_blocking(&texts))
    }

    fn metadata(&self) -> &ModelEntry {
        &self.inner.entry
    }
}

/// 批 AR（ADR-AR1）：HTTP scorer（自定最小 JSON 协议——深查论证 4 的
/// 「自建 scorer 套 FastAPI 半小时可成」协议面）。endpoint = 服务基地址
/// （**不含** `/score` 路径——provider 拼接）。
pub struct HttpScorer {
    inner: Arc<HttpInner>,
}

impl HttpScorer {
    /// 构造（secret 双通道——同 [`HttpEmbeddingProvider::new`] 口径）
    pub fn new(entry: ModelEntry, key: Option<String>) -> Self {
        let key = key.or_else(|| std::env::var(provider_key_env_name(&entry.name)).ok());
        Self {
            inner: Arc::new(HttpInner::new(entry, key)),
        }
    }

    /// key 配置状态（管理端点可见性——布尔，key 本体不外泄）
    pub fn has_key(&self) -> bool {
        self.inner.key.is_some()
    }
}

redacted_debug!(HttpScorer);

impl NeuralScorer for HttpScorer {
    fn score_batch(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
        let inner = Arc::clone(&self.inner);
        run_blocking(move || inner.score_batch_blocking(req))
    }

    fn metadata(&self) -> &ModelEntry {
        &self.inner.entry
    }
}
