//! 批 AQ（rena-neurosym 骨架实化，ADR-AQ1~4）行为锁：NSY-001~006。
//!
//! - **NSY-001** trait 契约：embed_batch 条数/维度/model_id 三契约 +
//!   embed_one 默认实现（恰 1 条校验）；
//! - **NSY-002** 注册表：register/resolve + 枚举面（批 AP 教训）+
//!   同名覆盖（Jena 语义）+ 元数据漂移拒绝；
//! - **NSY-003** SSRF：endpoint 协议白名单（http/https/grpc）——
//!   file/ftp/UNC/裸主机名一律拒；
//! - **NSY-004** mock 确定性：同输入同输出（跨调用/跨实例/时间无关）；
//! - **NSY-005** 分数钳制：NaN→0 + 越界→[0,1]（裸函数 + 会话层）；
//! - **NSY-006** 失败策略两态：error 显式失败 | degrade_to_symbolic
//!   原序降级批次 + 软限超时事后检测 + 条数契约违反。

use rena_neurosym::circuit::{sanitize_scores, ScoreFailurePolicy, ScoreSession};
use rena_neurosym::mock::{mock_entry, mock_score, mock_vector, MockEmbeddingProvider, MockScorer};
use rena_neurosym::provider::{validate_embed_response, EmbedResponse, EmbeddingProvider};
use rena_neurosym::registry::{validate_endpoint, ModelEntry, NeurosymRegistry, ProviderKind};
use rena_neurosym::scorer::{
    Candidate, NeuralScorer, ScoreContext, ScoreOptions, ScoreRequest, ScoredBatch,
};
use rena_neurosym::NeurosymError;
use rena_rdf::term::{NamedNode, Term};
use std::sync::Arc;

fn node(name: &str) -> Term {
    Term::NamedNode(NamedNode::new(format!("urn:aq:{name}")))
}

fn req(nodes: &[Term]) -> ScoreRequest {
    ScoreRequest {
        candidates: nodes
            .iter()
            .map(|n| Candidate {
                node: n.clone(),
                triple_pattern: None,
                temporal: None,
            })
            .collect(),
        context: ScoreContext {
            tenant: "nsy".to_string(),
        },
        options: ScoreOptions::default(),
    }
}

// 覆盖:测试设计批 AQ 段 NSY-001（trait 契约——langchain4j ensureEq 同款
// 条数契约 + dim 注册声明 + model_id 强制，深查 §2.1）
#[test]
fn nsy001_trait_contracts() {
    // embed_one 默认实现：n=1 委托 + dim = 注册声明元数据（非运行时探测）
    let entry = mock_entry("emb", 1, Some(4), 8, 5000);
    let p = MockEmbeddingProvider::new(entry.clone());
    let v = p.embed_one("hello").expect("embed_one 默认实现");
    assert_eq!(v.len(), 4, "dim = 注册声明（4）");
    assert!(
        validate_embed_response(
            &entry,
            1,
            &EmbedResponse {
                vectors: vec![v],
                token_usage: Some(5),
                model_id: "emb@1".to_string(),
            }
        )
        .is_ok(),
        "合法响应（条数/维度/model_id 全过）"
    );

    // 条数契约：返回 2 条 vs 请求 1 条 → CountMismatch（包装层显式报错）
    let bad = EmbedResponse {
        vectors: vec![vec![0.0; 4], vec![0.0; 4]],
        token_usage: None,
        model_id: "emb@1".to_string(),
    };
    assert!(matches!(
        validate_embed_response(&entry, 1, &bad),
        Err(NeurosymError::CountMismatch {
            expected: 1,
            got: 2
        })
    ));

    // 维度契约：向量 dim ≠ 注册声明 → DimensionMismatch（计划期校验原则）
    let dimbad = EmbedResponse {
        vectors: vec![vec![0.0; 3]],
        token_usage: None,
        model_id: "emb@1".to_string(),
    };
    assert!(matches!(
        validate_embed_response(&entry, 1, &dimbad),
        Err(NeurosymError::DimensionMismatch {
            expected: 4,
            got: 3
        })
    ));

    // model_id 漂移（注册表 vs 响应）→ MetadataMismatch
    let drift = EmbedResponse {
        vectors: vec![vec![0.0; 4]],
        token_usage: None,
        model_id: "other@9".to_string(),
    };
    assert!(matches!(
        validate_embed_response(&entry, 1, &drift),
        Err(NeurosymError::MetadataMismatch(_))
    ));

    // embed_one 恰 1 条契约：坏 provider（1 请求返回 2 条）→ CountMismatch
    struct BadProvider {
        entry: ModelEntry,
    }
    impl EmbeddingProvider for BadProvider {
        fn embed_batch(&self, _texts: &[String]) -> Result<EmbedResponse, NeurosymError> {
            Ok(EmbedResponse {
                vectors: vec![vec![0.0; 4], vec![0.0; 4]],
                token_usage: None,
                model_id: self.entry.model_id(),
            })
        }
        fn metadata(&self) -> &ModelEntry {
            &self.entry
        }
    }
    let bad_p = BadProvider {
        entry: entry.clone(),
    };
    assert!(matches!(
        bad_p.embed_one("x"),
        Err(NeurosymError::CountMismatch {
            expected: 1,
            got: 2
        })
    ));

    // 批量通路：合法 batch（2 请求 2 响应）
    let ok = p
        .embed_batch(&["a".to_string(), "b".to_string()])
        .expect("batch");
    validate_embed_response(&entry, 2, &ok).expect("契约满足");
}

// 覆盖:测试设计批 AQ 段 NSY-002（注册表 resolve + 枚举面 + 覆盖 warn +
// 元数据漂移拒绝）
#[test]
fn nsy002_registry_resolve_enumerate_overwrite() {
    let mut reg = NeurosymRegistry::new();
    let s_entry = mock_entry("sc", 1, None, 8, 5000);
    let key = reg
        .register_scorer(s_entry.clone(), Arc::new(MockScorer::new(s_entry.clone())))
        .expect("register");
    assert_eq!(key, "sc@1", "键 = name@version");
    assert!(reg.resolve_scorer("sc@1").is_some(), "resolve 命中");
    assert!(
        reg.resolve_scorer("sc@9").is_none(),
        "未注册 → None（调用方 fail-closed 报错，不静默）"
    );
    assert!(
        reg.resolve_provider("sc@1").is_none(),
        "scorer/provider 命名空间独立"
    );

    // 枚举面（批 AP 教训：一等公民）——条目含完整元数据
    let p_entry = mock_entry("emb", 2, Some(8), 4, 1000);
    reg.register_provider(
        p_entry.clone(),
        Arc::new(MockEmbeddingProvider::new(p_entry)),
    )
    .expect("register provider");
    let scorers = reg.list_scorers();
    assert_eq!(scorers.len(), 1);
    assert_eq!(scorers[0].0, "sc@1");
    assert_eq!(scorers[0].1.kind, ProviderKind::InProcess);
    let providers = reg.list_providers();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].0, "emb@2");
    assert_eq!(providers[0].1.dim, Some(8), "枚举条目含 dim 声明");

    // 同名同版本覆盖 + warn（Jena 语义对齐）：覆盖后 resolve 到新实例
    //（Failing 模式可观测——旧 Deterministic 实例已被替换）
    let fail = Arc::new(MockScorer::failing(s_entry.clone()));
    reg.register_scorer(s_entry, fail).expect("同名覆盖合法");
    let resolved = reg.resolve_scorer("sc@1").expect("覆盖后仍可解析");
    assert!(
        resolved.score_batch(req(&[node("a")])).is_err(),
        "覆盖生效——解析到 Failing 新实例"
    );
    assert_eq!(reg.list_scorers().len(), 1, "覆盖不增条目");

    // 元数据漂移拒绝：entry 与 provider.metadata() name 不一致 → fail-closed
    let drift_entry = mock_entry("other", 1, None, 8, 5000);
    let m = MockScorer::new(mock_entry("sc", 1, None, 8, 5000));
    assert!(matches!(
        reg.register_scorer(drift_entry, Arc::new(m)),
        Err(NeurosymError::MetadataMismatch(_))
    ));
}

// 覆盖:测试设计批 AQ 段 NSY-003（SSRF：endpoint 协议白名单拒绝）
#[test]
fn nsy003_ssrf_endpoint_whitelist() {
    // 白名单通过：空（进程内）+ http/https/grpc
    assert!(validate_endpoint("").is_ok(), "空 = 进程内（无网络面）");
    assert!(validate_endpoint("http://127.0.0.1:8080/v1/embeddings").is_ok());
    assert!(validate_endpoint("https://api.example.com/embeddings").is_ok());
    assert!(validate_endpoint("grpc://localhost:50051").is_ok());
    // 一律拒绝：file/ftp/gopher/UNC/裸主机名/元数据地址形态
    for bad in [
        "file:///etc/passwd",
        "ftp://attacker/x",
        "gopher://x",
        "\\\\host\\share",
        "example.com:8080",
        "169.254.169.254/latest/meta-data",
    ] {
        assert!(
            matches!(
                validate_endpoint(bad),
                Err(NeurosymError::InvalidEndpoint(_))
            ),
            "必须拒：{bad}"
        );
    }
    // 注册入口强制（不只裸函数）：endpoint 坏 → 注册被拒
    let mut reg = NeurosymRegistry::new();
    let mut e = mock_entry("s", 1, None, 8, 100);
    e.endpoint = "file:///etc/passwd".to_string();
    assert!(matches!(
        reg.register_scorer(e.clone(), Arc::new(MockScorer::new(e))),
        Err(NeurosymError::InvalidEndpoint(_))
    ));
}

// 覆盖:测试设计批 AQ 段 NSY-004（mock 确定性：同输入同输出——跨调用/
// 跨实例/时间无关，SplitMix64 内容种子单源）
#[test]
fn nsy004_mock_determinism() {
    let a = node("alice");
    let b = node("bob");
    assert_eq!(mock_score(&a), mock_score(&a), "同输入同输出");
    assert_ne!(
        mock_score(&a),
        mock_score(&b),
        "不同输入不同分（hash 散布）"
    );

    // 跨实例确定性
    let s1 = MockScorer::new(mock_entry("m", 1, None, 8, 100));
    let s2 = MockScorer::new(mock_entry("m", 1, None, 8, 100));
    let b1 = s1.score_batch(req(&[a.clone(), b.clone()])).expect("s1");
    let b2 = s2.score_batch(req(&[a.clone(), b.clone()])).expect("s2");
    assert_eq!(b1.scores, b2.scores, "跨实例确定性");
    assert_eq!(b1.model_id, "m@1", "model_id 强制（非 unknown 缺省）");
    assert_eq!(b1.nodes, vec![a.clone(), b.clone()], "nodes 与候选同序");
    for s in &b1.scores {
        assert!((0.0..1.0).contains(s), "分值域 [0,1)：{s}");
    }

    // 同实例重复调用恒等（无时间/rand 种子）
    assert_eq!(
        s1.score_batch(req(std::slice::from_ref(&a)))
            .unwrap()
            .scores,
        s1.score_batch(req(&[a])).unwrap().scores
    );

    // 向量确定性 + 维度
    let v1 = mock_vector("text", 8);
    let v2 = mock_vector("text", 8);
    assert_eq!(v1, v2, "同文本同向量");
    assert_eq!(v1.len(), 8);
    assert_ne!(v1, mock_vector("other", 8), "不同文本不同向量");
}

// 覆盖:测试设计批 AQ 段 NSY-005（score 钳制：NaN→0 + 越界→[0,1]，
// 深查 §6.1「scorer 返回 NaN/越界」行）
#[test]
fn nsy005_score_clamp() {
    // 裸函数：NaN→0.0、1.5→1.0、-0.2→0.0、0.7 直通；钳制计数 = 3
    let (out, n) = sanitize_scores(vec![f64::NAN, 1.5, -0.2, 0.7]);
    assert_eq!(out, vec![0.0, 1.0, 0.0, 0.7]);
    assert_eq!(n, 3, "钳制计数进 stats.sanitized");
    // 全合法值零钳制
    let (out2, n2) = sanitize_scores(vec![0.0, 0.5, 1.0]);
    assert_eq!(out2, vec![0.0, 0.5, 1.0]);
    assert_eq!(n2, 0);

    // 会话层：Unruly mock（NaN/1.5/-0.5 交替）经包装层全落 [0,1]
    let entry = mock_entry("u", 1, None, 8, 5000);
    let s = MockScorer::unruly(entry);
    let sess = ScoreSession::new(&s, ScoreFailurePolicy::Error);
    let batch = sess
        .score(req(&[node("a"), node("b"), node("c")]))
        .expect("Unruly 不是失败——钳制后放行");
    assert_eq!(
        batch.scores,
        vec![0.0, 1.0, 0.0],
        "NaN→0.0 / 1.5→1.0 / -0.5→0.0"
    );
    assert_eq!(batch.stats.sanitized, 3, "stats.sanitized 回填");
    assert!(!batch.stats.degraded, "钳制 ≠ 降级");
}

// 覆盖:测试设计批 AQ 段 NSY-006（失败策略两态：error 显式失败 |
// degrade_to_symbolic 原序降级；软限超时事后检测；条数契约违反同策略）
#[test]
fn nsy006_failure_policy_two_states() {
    let entry = mock_entry("f", 1, None, 8, 5000);
    let nodes = [node("a"), node("b"), node("c")];

    // Error（默认）：scorer 失败 → 显式 Err（不静默）
    let f = MockScorer::failing(entry.clone());
    let sess = ScoreSession::new(&f, ScoreFailurePolicy::Error);
    assert!(sess.score(req(&nodes)).is_err(), "Error 策略 = 显式失败");

    // DegradeToSymbolic：候选原序 + scores 空 + degraded/failure 标注
    let sess_d = ScoreSession::new(&f, ScoreFailurePolicy::DegradeToSymbolic);
    let batch = sess_d.score(req(&nodes)).expect("降级批次");
    assert_eq!(batch.nodes, nodes.to_vec(), "候选原序返回");
    assert!(batch.scores.is_empty(), "分数不可用（scores 空）");
    assert!(batch.stats.degraded, "stats.degraded 标注");
    assert!(
        batch
            .stats
            .failure
            .as_deref()
            .unwrap_or_default()
            .contains("mock"),
        "降级原因可观测：{:?}",
        batch.stats.failure
    );

    // 软限超时（同步调用无从强杀——事后 elapsed 检测，ADR-AQ4）：
    // 慢 mock（每调用睡 5ms）+ 限 1ms
    let slow = MockScorer::new(entry).with_delay(std::time::Duration::from_millis(5));
    let t_err = ScoreSession::new(&slow, ScoreFailurePolicy::Error).with_timeout(1);
    assert!(
        matches!(t_err.score(req(&nodes)), Err(NeurosymError::Timeout(1))),
        "超限 + Error 策略 = Timeout"
    );
    let t_deg = ScoreSession::new(&slow, ScoreFailurePolicy::DegradeToSymbolic).with_timeout(1);
    let tb = t_deg.score(req(&nodes)).expect("超限降级批次");
    assert!(
        tb.stats.degraded && tb.scores.is_empty(),
        "超限 + Degrade = 原序无分"
    );
    assert_eq!(tb.nodes, nodes.to_vec(), "超限降级同原序语义");

    // 条数契约违反（返回 0 分 vs 2 候选）→ 按失败策略（Error 显式失败）
    struct ShortScorer {
        entry: ModelEntry,
    }
    impl NeuralScorer for ShortScorer {
        fn score_batch(&self, _req: ScoreRequest) -> Result<ScoredBatch, NeurosymError> {
            Ok(ScoredBatch {
                nodes: Vec::new(),
                scores: Vec::new(),
                model_id: self.entry.model_id(),
                stats: Default::default(),
            })
        }
        fn metadata(&self) -> &ModelEntry {
            &self.entry
        }
    }
    let short = ShortScorer {
        entry: mock_entry("short", 1, None, 8, 5000),
    };
    let s_err = ScoreSession::new(&short, ScoreFailurePolicy::Error);
    assert!(
        matches!(
            s_err.score(req(&[node("x"), node("y")])),
            Err(NeurosymError::CountMismatch { expected: 2, .. })
        ),
        "条数契约违反 = 失败按策略（Error）"
    );
    let s_deg = ScoreSession::new(&short, ScoreFailurePolicy::DegradeToSymbolic);
    let sb = s_deg
        .score(req(&[node("x"), node("y")]))
        .expect("条数违反降级批次");
    assert_eq!(sb.nodes, vec![node("x"), node("y")], "降级原序兜底");
}
