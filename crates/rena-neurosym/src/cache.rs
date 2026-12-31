//! 批 AU（ADR-AU1）：打分缓存——`(candidate_hash, "name@version") → score`。
//!
//! 批 AQ §8 v3 项「打分缓存」归口清偿（深查 §8.3 量化意义 + §10.3 cache.rs
//! 模块位 + §11 风险表「外部服务稳定性」四缓解之一）。**库级装饰器形态**
//! ——fuseki/CLI 装配接线归主会话后续批（本批不触碰 crate 外任何文件）。
//!
//! - **[`ScoreCache`]**：条目表 + TTL（默认 1h——深查 §8.3「TTL 小时级」）
//!   + 容量上限（默认 100_000，防无界膨胀）；
//! - **[`CachedScorer`]**：[`crate::scorer::NeuralScorer`] 装饰器——逐候选
//!   查缓存 + **未命中子集批量调 inner**（批量摊销保持——绝不退化成逐个
//!   调用，深查 §2.1 embedAll 批量一等公民思想）+ 评估值钳制后回填；
//! - **缓存前提**：scorer 对同输入基本确定（TTL 上界陈旧度——LLM 温度
//!   类非确定 scorer 的缓存陈旧性由 TTL 兜底，深查 §8.3）。
//!
//! ## 键面裁决（ADR-AU1——注释即契约）
//!
//! 候选哈希 = `ScoreRequest` 暴露给 inner scorer 的**全部输入**的结构化
//! 哈希，fail-closed 取向（**宁可少命中，不可错命中**）：
//! 1. `Candidate` 结构化全形（node + triple_pattern + temporal）——**非**
//!    [`crate::provider_http::term_text`] 文本形态：装饰器包装任意
//!    `NeuralScorer`，InProcess 实现可区分同文本异类型 term（如
//!    `"1"^^xsd:integer` vs `"1"^^xsd:string`——文本形态折叠类型信息 =
//!    潜在跨输入串分）；
//! 2. `context.tenant`（多租户 scorer 可能按租户差异化打分——不变量 5）；
//! 3. `options`（top_k/include_explanation——trait 契约未排除其影响打分
//!    输出，纳入键面）。
//!
//! ## 失效语义（三路，无显式钩子）
//!
//! 1. **模型键隔离**：缓存键第二元 = "name@version"（防版本漂移，深查
//!    §8.3）——同名覆盖重注册产生新实例 + 新缓存，旧缓存随旧实例 Arc
//!    丢弃自然回收（**无需显式失效钩子**）；
//! 2. **TTL 惰性剔除**：命中检查时 `at + ttl <= now` → 视为 miss 并移除；
//! 3. **容量上限驱逐**：插入时超限 → 先剔过期、仍满则逐出最旧 `at`
//!    （简化 LRU 近似——O(n) 扫描在驱逐路径非热路径，100k 量级 μs 级）。

use crate::circuit::clamp_score;
use crate::registry::ModelEntry;
use crate::scorer::{
    Candidate, NeuralScorer, ScoreContext, ScoreExplainer, ScoreOptions, ScoreRequest, ScoreStats,
    ScoredBatch,
};
use crate::NeurosymError;
use rena_rdf::term::Term;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 默认 TTL（深查 §8.3「TTL 小时级」）
pub const DEFAULT_TTL: Duration = Duration::from_secs(3600);
/// 默认容量上限（防无界膨胀——10 万候选量级覆盖单项目典型候选面）
pub const DEFAULT_MAX_ENTRIES: usize = 100_000;

// ---------------------------------------------------------------------------
// FNV-1a 64 hasher（手写零依赖——mock.rs hash_str 同款常量；两处独立：
// mock 是测试基座，生产模块不反向依赖测试基座）
// ---------------------------------------------------------------------------

/// FNV-1a 64 位哈希器（跨调用确定——无 std::hash 随机态；derived Hash
/// 全字段展开喂入，Term/Literal 逐层可区分）
struct Fnv1a(u64);

impl Fnv1a {
    fn new() -> Self {
        Fnv1a(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv1a {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= u64::from(*b);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// 候选哈希（键面裁决见模块注释）：context + options + 候选结构化全形
/// 联合 FNV-1a。域分隔前缀版本化——键面语义变更时 bump（旧缓存自然
/// miss，无需迁移）。
fn candidate_hash(context: &ScoreContext, options: &ScoreOptions, cand: &Candidate) -> u64 {
    let mut h = Fnv1a::new();
    h.write(b"rena:score-cache:v1");
    context.tenant.hash(&mut h);
    h.write_u8(0xFF);
    options.top_k.hash(&mut h);
    options.include_explanation.hash(&mut h);
    h.write_u8(0xFF);
    cand.node.hash(&mut h);
    h.write_u8(0xFF);
    // tuple (Term, NamedNode, Term) 派生 Hash 可用
    cand.triple_pattern.hash(&mut h);
    h.write_u8(0xFF);
    // TemporalContext 未 derive Hash（批 AQ 契约面）——字段级手写
    match &cand.temporal {
        Some(t) => {
            h.write_u8(1);
            t.valid_from.hash(&mut h);
            t.valid_until.hash(&mut h);
        }
        None => h.write_u8(0),
    }
    h.finish()
}

// ---------------------------------------------------------------------------
// ScoreCache
// ---------------------------------------------------------------------------

/// 缓存条目（`score` 恒在 [0,1]——写入方〔CachedScorer〕钳制后回填，
/// 命中路径直取免再钳；`at` = 写入时刻，TTL 判据基准）
struct CacheEntry {
    score: f64,
    at: Instant,
}

/// 批 AU（ADR-AU1）：打分缓存——键 `(candidate_hash, "name@version")` →
/// 条目。线程安全（`Mutex` 内部可变性——poison 容忍恢复：HashMap 单锁
/// 区内操作不跨锁维护不变量，中毒后恢复读取语义安全；不变量 8 精神）。
///
/// 独立原语形态（可直接 get/put——键任意 u64 由调用方解释，哈希语义只
/// 属 [`CachedScorer`]）；观测面 `len`/`is_empty`。
pub struct ScoreCache {
    inner: Mutex<HashMap<(u64, String), CacheEntry>>,
    ttl: Duration,
    /// 0 = 缓存关闭（put 不存）
    max_entries: usize,
}

impl Default for ScoreCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ScoreCache {
    /// 默认构造（TTL 1h + 100_000 条上限——深查 §8.3）
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_TTL, DEFAULT_MAX_ENTRIES)
    }

    /// 显式限制构造（测试/装配面——ttl/max_entries 可配）
    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
            ttl,
            max_entries,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(u64, String), CacheEntry>> {
        // poison 容忍（模块注释）：单锁区内无跨操作不变量，恢复读取安全
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 当前条目数（含未及惰性剔除的过期条目——精确存活面以 get 为准）
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    /// 是否空
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    /// 查缓存：命中且未过期 → `Some(score)`（[0,1] 钳制后值，直取免再
    /// 钳）；过期 → **惰性剔除**并返回 None；未命中 → None。
    pub fn get(&self, candidate_hash: u64, model_key: &str) -> Option<f64> {
        let mut map = self.lock();
        let key = (candidate_hash, model_key.to_string());
        // f64/bool 拷出后 map 借用即结束（过期臂内 remove 可变借用合法）
        let hit = map
            .get(&key)
            .map(|e| (e.score, e.at + self.ttl > Instant::now()));
        match hit {
            Some((score, true)) => Some(score),
            Some((_, false)) => {
                map.remove(&key);
                None
            }
            None => None,
        }
    }

    /// 写缓存（容量上限驱逐：新键插入时若 `len >= max_entries` → 先单遍
    /// 剔过期（retain），仍满则逐出最旧 `at`——简化 LRU 近似）。同键
    /// 覆盖不触发驱逐。
    pub fn put(&self, candidate_hash: u64, model_key: &str, score: f64) {
        if self.max_entries == 0 {
            return; // 缓存关闭
        }
        let mut map = self.lock();
        let key = (candidate_hash, model_key.to_string());
        if !map.contains_key(&key) && map.len() >= self.max_entries {
            let now = Instant::now();
            map.retain(|_, e| e.at + self.ttl > now);
            if map.len() >= self.max_entries {
                if let Some(oldest) = map.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone()) {
                    map.remove(&oldest);
                }
            }
        }
        map.insert(
            key,
            CacheEntry {
                score,
                at: Instant::now(),
            },
        );
    }
}

// ---------------------------------------------------------------------------
// CachedScorer 装饰器
// ---------------------------------------------------------------------------

/// 批 AU（ADR-AU1）：打分缓存装饰器——实现 [`NeuralScorer`]，逐候选查
/// 缓存 + 未命中子集（**批内同键去重后**）一次批量调 inner + 钳制后回填。
///
/// - `model_key` 构造时从 `inner.metadata()` 派生（防手传漂移——注册表
///   键与缓存键恒一致；同名覆盖重注册 = 新实例新缓存，旧缓存自然失效）；
/// - 部分命中批量语义：未命中子集**单次** inner 调用（批量摊销保持）；
/// - 钳制语义：inner 返回值经 [`crate::circuit::clamp_score`] 钳制后
///   **同时**进缓存与返回值（缓存不变量 = 存值恒 [0,1]，命中路径直取
///   免再钳；首调与后续命中返回值恒一致）；
/// - 失败语义：inner `Err` 上抛**不污染缓存**（该子集不回填，后续重试
///   仍 miss）；inner 降级批（scores 空 + stats.degraded）原样透传为
///   全批降级（绝不静默换语义，深查 §6.2）；条数契约违反 →
///   `CountMismatch` 显式报错；
/// - metadata()/explain() 透传 inner。
pub struct CachedScorer {
    inner: Arc<dyn NeuralScorer>,
    cache: Arc<ScoreCache>,
    model_key: String,
    /// 批 BC（ADR-BC3）：累计计数（new 兼容构造也持有——零成本）
    counters: Arc<CacheCounters>,
}

/// 批 BC（ADR-BC3）：缓存累计计数器（跨调用累计——EXPLAIN ANALYZE 观测面；
/// 既有 per-call ScoreStats.cache_hits/misses 语义不变）
#[derive(Debug, Default)]
pub struct CacheCounters {
    hits: std::sync::atomic::AtomicU64,
    misses: std::sync::atomic::AtomicU64,
}

impl CacheCounters {
    pub fn hits(&self) -> u64 {
        self.hits.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn misses(&self) -> u64 {
        self.misses.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl CachedScorer {
    /// 构造（model_key 从 inner 元数据派生；cache 共享——装配侧可多
    /// scorer 共池，池内按模型键隔离）
    pub fn new(inner: Arc<dyn NeuralScorer>, cache: Arc<ScoreCache>) -> Self {
        Self::new_with_counters(inner, cache).0
    }

    /// 批 BC（ADR-BC3）：带累计计数器构造——返回 (scorer, counters)：
    /// counters 装配侧注入 ExecConfig.score_cache_probe（analyze 输出消费）
    pub fn new_with_counters(
        inner: Arc<dyn NeuralScorer>,
        cache: Arc<ScoreCache>,
    ) -> (Self, Arc<CacheCounters>) {
        let model_key = inner.metadata().model_id();
        let counters = Arc::new(CacheCounters::default());
        (
            Self {
                inner,
                cache,
                model_key,
                counters: Arc::clone(&counters),
            },
            counters,
        )
    }
}

impl NeuralScorer for CachedScorer {
    fn score_batch(&self, req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
        let start = Instant::now();
        let n = req.candidates.len();
        let span =
            tracing::debug_span!("neurosym_score_cache", model = %self.model_key, candidates = n);
        let _guard = span.enter();
        let ScoreRequest {
            candidates,
            context,
            options,
        } = req;

        // ① 逐候选查缓存（命中直取；计数按候选位——含批内重复位）
        let mut keys: Vec<u64> = Vec::with_capacity(n);
        let mut cached: Vec<Option<f64>> = Vec::with_capacity(n);
        let mut n_hits = 0u64;
        for c in &candidates {
            let k = candidate_hash(&context, &options, c);
            let hit = self.cache.get(k, &self.model_key);
            if hit.is_some() {
                n_hits += 1;
            }
            keys.push(k);
            cached.push(hit);
        }
        let n_misses = (n as u64) - n_hits;
        // 批 BC（ADR-BC3）：累计计数（Relaxed——观测面无序可忍）
        self.counters
            .hits
            .fetch_add(n_hits, std::sync::atomic::Ordering::Relaxed);
        self.counters
            .misses
            .fetch_add(n_misses, std::sync::atomic::Ordering::Relaxed);

        // ② 未命中子集批内去重（同键首见位置——批内一致性 + inner 调用
        // 最小化；同键不同位取同一评估值）
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut eval: Vec<usize> = Vec::new();
        for i in 0..n {
            if cached[i].is_none() && seen.insert(keys[i]) {
                eval.push(i);
            }
        }

        // ③ 未命中（去重后）单次批量调 inner —— 批量摊销保持
        let mut evaluated: HashMap<u64, f64> = HashMap::new();
        let mut sanitized = 0u32;
        let mut token_usage = None;
        let mut inner_sanitized = 0u32;
        if !eval.is_empty() {
            let sub = ScoreRequest {
                candidates: eval.iter().map(|&i| candidates[i].clone()).collect(),
                context: context.clone(),
                options: options.clone(),
            };
            let batch = self.inner.score_batch(sub)?;
            inner_sanitized = batch.stats.sanitized;
            // 降级批透传（全候选原序 + 分数不可用——不缓存、不静默换语义）
            if batch.stats.degraded {
                let nodes = candidates.iter().map(|c| c.node.clone()).collect();
                return Ok(ScoredBatch {
                    nodes,
                    scores: Vec::new(),
                    model_id: self.model_key.clone(),
                    stats: ScoreStats {
                        degraded: true,
                        failure: batch.stats.failure,
                        token_usage: batch.stats.token_usage,
                        cache_hits: n_hits,
                        cache_misses: n_misses,
                        ..Default::default()
                    },
                });
            }
            // 条数契约（缓存回填前校验——错位回填 = 永久污染，fail-closed）
            if batch.scores.len() != eval.len() {
                return Err(NeurosymError::CountMismatch {
                    expected: eval.len(),
                    got: batch.scores.len(),
                });
            }
            token_usage = batch.stats.token_usage;
            for (j, &i) in eval.iter().enumerate() {
                // 钳制后进缓存 + 返回（缓存不变量 + 首调/命中值恒一致）
                let (clamped, hit_san) = clamp_score(batch.scores[j]);
                if hit_san {
                    sanitized += 1;
                }
                self.cache.put(keys[i], &self.model_key, clamped);
                evaluated.insert(keys[i], clamped);
            }
        }

        // ④ 归位（原序）：命中直取缓存值；未命中取评估值（不变量：miss 位
        // 的键必在 evaluated——②保证每个 miss 键有首见位入 ③）
        let scores: Vec<f64> = (0..n)
            .map(|i| match cached[i] {
                Some(s) => s,
                None => evaluated[&keys[i]],
            })
            .collect();
        let nodes: Vec<Term> = candidates.into_iter().map(|c| c.node).collect();
        let elapsed = start.elapsed();
        Ok(ScoredBatch {
            nodes,
            scores,
            model_id: self.model_key.clone(),
            stats: ScoreStats {
                latency_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                // 钳制计数累加（装饰器链语义——circuit.rs ScoreSession 同款
                // 口径）：本层缓存前钳制数 + inner 已报数
                sanitized: sanitized + inner_sanitized,
                token_usage,
                cache_hits: n_hits,
                cache_misses: n_misses,
                ..Default::default()
            },
        })
    }

    fn metadata(&self) -> &ModelEntry {
        self.inner.metadata()
    }

    fn explain(&self) -> Option<&dyn ScoreExplainer> {
        self.inner.explain()
    }
}
