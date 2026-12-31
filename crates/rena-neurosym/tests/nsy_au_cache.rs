//! 批 AU（打分缓存，ADR-AU1）行为锁：ScoreCache 键面/失效 + CachedScorer
//! 装饰器批量语义 + stats 观测。NSY-012~017。
//!
//! 既有 nsy_neurosym.rs / nsy_http_provider.rs 零退化（缓存是纯装饰器面）。

use rena_neurosym::cache::{CachedScorer, ScoreCache, DEFAULT_TTL};
use rena_neurosym::mock::{mock_entry, mock_score, MockScorer};
use rena_neurosym::scorer::{Candidate, NeuralScorer, ScoreContext, ScoreOptions, ScoreRequest};
use rena_neurosym::NeurosymError;
use rena_rdf::term::{NamedNode, Term};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn entry() -> rena_neurosym::registry::ModelEntry {
    mock_entry("cached-model", 1, Some(4), 64, 5_000)
}

fn cand(name: &str) -> Candidate {
    Candidate {
        node: Term::NamedNode(NamedNode::new(format!("https://ex.dev/{name}"))),
        triple_pattern: None,
        temporal: None,
    }
}

fn req(cands: Vec<Candidate>) -> ScoreRequest {
    ScoreRequest {
        candidates: cands,
        context: ScoreContext {
            tenant: "t1".to_string(),
        },
        options: ScoreOptions::default(),
    }
}

/// 计数 spy scorer（inner 调用次数 + 每次候选数观测）
struct SpyScorer {
    inner: MockScorer,
    calls: AtomicU64,
    last_batch_size: AtomicU64,
}

impl SpyScorer {
    fn new() -> Self {
        Self {
            inner: MockScorer::new(entry()),
            calls: AtomicU64::new(0),
            last_batch_size: AtomicU64::new(0),
        }
    }
    fn calls(&self) -> u64 {
        self.calls.load(Ordering::SeqCst)
    }
}

impl NeuralScorer for SpyScorer {
    fn score_batch(
        &self,
        req: ScoreRequest,
    ) -> Result<rena_neurosym::scorer::ScoredBatch, NeurosymError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.last_batch_size
            .store(req.candidates.len() as u64, Ordering::SeqCst);
        self.inner.score_batch(req)
    }
    fn metadata(&self) -> &rena_neurosym::registry::ModelEntry {
        self.inner.metadata()
    }
}

// ---------------------------------------------------------------------------
// NSY-012：基础命中——同输入二次调用第二次零 inner 调用 + stats 断言
// ---------------------------------------------------------------------------
#[test]
fn nsy012_cache_hit_second_call_zero_inner() {
    let spy = Arc::new(SpyScorer::new());
    let cached = CachedScorer::new(spy.clone(), Arc::new(ScoreCache::new()));
    let b1 = cached
        .score_batch(req(vec![cand("a"), cand("b")]))
        .expect("首调");
    assert_eq!(spy.calls(), 1, "首调全 miss → 1 次 inner");
    assert_eq!(b1.stats.cache_hits, 0);
    assert_eq!(b1.stats.cache_misses, 2);
    let b2 = cached
        .score_batch(req(vec![cand("a"), cand("b")]))
        .expect("二调");
    assert_eq!(spy.calls(), 1, "二调全命中 → 零 inner 调用");
    assert_eq!(b2.stats.cache_hits, 2);
    assert_eq!(b2.stats.cache_misses, 0);
    // 分数逐位一致（首调评估值 = 命中值）
    assert_eq!(b1.scores, b2.scores);
    // 与裸 mock 对拍（确定性 + 钳制后值）
    assert_eq!(b1.scores.len(), 2);
    let expect = |name: &str| {
        mock_score(&Term::NamedNode(NamedNode::new(format!(
            "https://ex.dev/{name}"
        ))))
    };
    assert!((b1.scores[0] - expect("a")).abs() < 1e-9);
    assert!((b1.scores[1] - expect("b")).abs() < 1e-9);
}

// ---------------------------------------------------------------------------
// NSY-013：部分命中——未命中子集批量调 inner（摊销保持，不退化逐个）
// ---------------------------------------------------------------------------
#[test]
fn nsy013_partial_hit_batch_inner() {
    let spy = Arc::new(SpyScorer::new());
    let cached = CachedScorer::new(spy.clone(), Arc::new(ScoreCache::new()));
    cached
        .score_batch(req(vec![cand("a"), cand("b")]))
        .expect("预热");
    assert_eq!(spy.calls(), 1);
    // 混合批：a 命中 + c/d 未命中 → 单次 inner 且只收 2 候选
    let b = cached
        .score_batch(req(vec![cand("a"), cand("c"), cand("d")]))
        .expect("混合批");
    assert_eq!(spy.calls(), 2, "未命中子集单次批量调用");
    assert_eq!(
        spy.last_batch_size.load(Ordering::SeqCst),
        2,
        "inner 只收未命中 2 候选"
    );
    assert_eq!(b.stats.cache_hits, 1);
    assert_eq!(b.stats.cache_misses, 2);
    assert_eq!(b.scores.len(), 3, "原序三候选归位");
    // 批内重复候选：同键去重后单评估 + 各计 miss
    let spy2 = Arc::new(SpyScorer::new());
    let cached2 = CachedScorer::new(spy2.clone(), Arc::new(ScoreCache::new()));
    let b2 = cached2
        .score_batch(req(vec![cand("x"), cand("x"), cand("x")]))
        .expect("重复批");
    assert_eq!(spy2.calls(), 1);
    assert_eq!(
        spy2.last_batch_size.load(Ordering::SeqCst),
        1,
        "批内同键去重后单评估"
    );
    assert_eq!(b2.stats.cache_misses, 3, "按候选位计数");
    assert_eq!(b2.scores[0], b2.scores[1]);
    assert_eq!(b2.scores[1], b2.scores[2]);
}

// ---------------------------------------------------------------------------
// NSY-014：TTL 过期——过期条目视为 miss（ScoreCache::get 惰性剔除）
// ---------------------------------------------------------------------------
#[test]
fn nsy014_ttl_expiry_is_miss() {
    // TTL=0：写入即过期 → 恒 miss
    let cache = ScoreCache::with_limits(Duration::from_secs(0), 100);
    cache.put(42, "m@1", 0.5);
    assert!(cache.get(42, "m@1").is_none(), "TTL=0 写入即过期");
    // DEFAULT_TTL 面内命中
    let cache2 = ScoreCache::new();
    cache2.put(42, "m@1", 0.5);
    assert_eq!(cache2.get(42, "m@1"), Some(0.5));
    assert!(
        DEFAULT_TTL >= Duration::from_secs(3600),
        "默认 TTL 小时级（深查 §8.3）"
    );
    // 装饰器全链：TTL=0 → 二次调用仍调 inner
    let spy = Arc::new(SpyScorer::new());
    let cached = CachedScorer::new(
        spy.clone(),
        Arc::new(ScoreCache::with_limits(Duration::ZERO, 100)),
    );
    cached.score_batch(req(vec![cand("a")])).expect("首调");
    cached.score_batch(req(vec![cand("a")])).expect("二调");
    assert_eq!(spy.calls(), 2, "TTL=0 无命中面——二次仍调 inner");
}

// ---------------------------------------------------------------------------
// NSY-015：容量上限——超限驱逐最旧（简化 LRU 近似）+ max_entries=0 关闭
// ---------------------------------------------------------------------------
#[test]
fn nsy015_capacity_eviction() {
    let cache = ScoreCache::with_limits(Duration::from_secs(3600), 2);
    cache.put(1, "m@1", 0.1);
    cache.put(2, "m@1", 0.2);
    assert_eq!(cache.len(), 2);
    cache.put(3, "m@1", 0.3); // 超限 → 最旧（key=1）被逐出
    assert_eq!(cache.len(), 2, "容量恒 ≤ 上限");
    assert!(cache.get(1, "m@1").is_none(), "最旧条目被逐出");
    assert_eq!(cache.get(2, "m@1"), Some(0.2));
    assert_eq!(cache.get(3, "m@1"), Some(0.3));
    // 同键覆盖不触发驱逐
    cache.put(3, "m@1", 0.33);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.get(3, "m@1"), Some(0.33));
    // max_entries=0 = 关闭（put 不存）
    let off = ScoreCache::with_limits(Duration::from_secs(3600), 0);
    off.put(9, "m@1", 0.9);
    assert!(off.is_empty());
}

// ---------------------------------------------------------------------------
// NSY-016：键隔离——不同 model_key / 候选形态 / tenant / options 互不命中
// ---------------------------------------------------------------------------
#[test]
fn nsy016_key_isolation() {
    let cache = ScoreCache::new();
    cache.put(100, "model-a@1", 0.1);
    assert!(
        cache.get(100, "model-b@1").is_none(),
        "模型键隔离（防版本漂移）"
    );
    assert_eq!(cache.get(100, "model-a@1"), Some(0.1));

    // 装饰器键面：同 node 不同 tenant / options → 不命中（宁可少命中不可错命中）
    let spy = Arc::new(SpyScorer::new());
    let cached = CachedScorer::new(spy.clone(), Arc::new(ScoreCache::new()));
    let mut r1 = req(vec![cand("a")]);
    r1.context.tenant = "t1".into();
    cached.score_batch(r1).expect("t1 首调");
    let mut r2 = req(vec![cand("a")]);
    r2.context.tenant = "t2".into();
    let b2 = cached.score_batch(r2).expect("t2 调用");
    assert_eq!(b2.stats.cache_hits, 0, "tenant 入键面");
    let mut r3 = req(vec![cand("a")]);
    r3.options.top_k = Some(5);
    let b3 = cached.score_batch(r3).expect("options 调用");
    assert_eq!(b3.stats.cache_hits, 0, "options 入键面");
    assert_eq!(spy.calls(), 3);

    // 候选结构化形态隔离：同词法 IRI 不同类型项（triple_pattern 有无）
    let spy2 = Arc::new(SpyScorer::new());
    let cached2 = CachedScorer::new(spy2.clone(), Arc::new(ScoreCache::new()));
    let plain = req(vec![cand("n")]);
    cached2.score_batch(plain).expect("plain 首调");
    let with_pattern = ScoreRequest {
        candidates: vec![Candidate {
            triple_pattern: Some((
                Term::NamedNode(NamedNode::new("https://ex.dev/s")),
                NamedNode::new("https://ex.dev/p"),
                Term::NamedNode(NamedNode::new("https://ex.dev/o")),
            )),
            ..cand("n")
        }],
        context: ScoreContext {
            tenant: "t1".to_string(),
        },
        options: ScoreOptions::default(),
    };
    let bp = cached2.score_batch(with_pattern).expect("pattern 调用");
    assert_eq!(bp.stats.cache_hits, 0, "候选结构化全形入键面（非文本折叠）");
}

// ---------------------------------------------------------------------------
// NSY-017：装饰器透传与失败语义——metadata 一致 + inner Err 不污染缓存
//（重试仍 miss）+ 降级批透传不缓存
// ---------------------------------------------------------------------------
#[test]
fn nsy017_passthrough_and_failure_semantics() {
    // metadata 透传
    let spy = Arc::new(SpyScorer::new());
    let cache = Arc::new(ScoreCache::new());
    let cached = CachedScorer::new(spy.clone(), cache.clone());
    assert_eq!(cached.metadata().model_id(), spy.metadata().model_id());
    assert_eq!(cached.metadata().model_id(), "cached-model@1");

    // inner 恒失败：Err 上抛 + 缓存零条目（后续重试仍 miss）
    let failing = Arc::new(MockScorer::failing(entry()));
    let cache2 = Arc::new(ScoreCache::new());
    let cached2 = CachedScorer::new(failing, cache2.clone());
    assert!(cached2.score_batch(req(vec![cand("a")])).is_err());
    assert!(cache2.is_empty(), "Err 不回填缓存");
    assert!(
        cached2.score_batch(req(vec![cand("a")])).is_err(),
        "重试仍调 inner（不缓存错误值）"
    );

    // Unruly（越界 NaN/1.5/-0.5 交替）：钳制后进缓存（存值恒 [0,1]）+
    // sanitized 计数累加（装饰器链口径：本层钳制 + inner 已报数）+ 命中值恒一致
    let unruly = Arc::new(MockScorer::unruly(entry()));
    let cache3 = Arc::new(ScoreCache::new());
    let cached3 = CachedScorer::new(unruly, cache3.clone());
    let b = cached3
        .score_batch(req(vec![cand("a"), cand("b"), cand("c"), cand("d")]))
        .expect("越界批钳制");
    assert!(
        b.scores.iter().all(|s| (0.0..=1.0).contains(s)),
        "钳制后值域 [0,1]"
    );
    assert!(b.stats.sanitized > 0, "钳制计数累加观测");
    assert!(!cache3.is_empty(), "钳制后回填缓存");
    let b2 = cached3
        .score_batch(req(vec![cand("a"), cand("b"), cand("c"), cand("d")]))
        .expect("命中批");
    assert_eq!(b2.stats.cache_hits, 4);
    assert_eq!(
        b2.scores, b.scores,
        "命中值 = 首调钳制值（首调/命中恒一致）"
    );
}
