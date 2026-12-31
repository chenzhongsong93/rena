//! 批 AQ（rena:score 神经打分属性函数，ADR-AQ3/AQ4）行为锁：SPQ-206~211。
//!
//! 形态（批 AD/AH/AO 参数形态同族）：`?node rena:score "model@version"`
//!（谓语 `https://rena.dev/fn#score`、宾语字面量模型标识）——叶算子对图内
//! 全部主语节点（首见序去重）经 ExecConfig.score_registry 注入句柄批量打分，
//! 输出 ?node + ?rena_score（**降序**——score 高=好，与 knn 距离升序相反，
//! ADR-AQ3 裁决）。
//!
//! - **SPQ-206** 基本形态：降序 + score 词法 + 分批摊销（max_batch 计数）+
//!   与常规模式 join；
//! - **SPQ-207** ScorerNotFound 报错非静默（未注册模型）+ 空图短路不调
//!   scorer（深查 §6.1）；
//! - **SPQ-208** 无注入 fail-closed（默认 ExecConfig → 报错）；
//! - **SPQ-209** 降级两态：DegradeToSymbolic 原序返回 + ?rena_score unbound；
//! - **SPQ-210** 分数钳制（NaN/越界 → [0,1]）+ 条数契约违反按策略；
//! - **SPQ-211** 软限超时（同步调用无从强杀——批间/批后 elapsed 检查）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::physical::{ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use rena_sparql::exec::{execute_query_with_config, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const NS: &str = "https://rena.dev/ns#";
const FN: &str = "https://rena.dev/fn#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

/// 播种：k 个主语节点（:n1..:nk 各挂一条 kind 三元组——BTreeMap 首见序
/// = n1 < n2 < ... < nk，确定性）
fn ds_with_nodes(k: usize) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for i in 1..=k {
        tx.insert(&Quad::triple(
            Term::NamedNode(nn(&format!("{NS}n{i}"))),
            nn(&format!("{NS}kind")),
            Term::NamedNode(nn(&format!("{NS}k{i}"))),
        ))
        .expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

fn run_with(
    ds: &MemoryDataset,
    q: &str,
    cfg: &ExecConfig,
) -> Result<Vec<(String, String)>, String> {
    let ast = parse_query(q).map_err(|e| e.to_string())?;
    let alg = algebra::translate(&ast).map_err(|e| e.to_string())?;
    match execute_query_with_config(ds, &alg, cfg) {
        Ok(QueryResult::Select(rows)) => Ok(rows
            .iter()
            .map(|b| {
                let node = b
                    .get("node")
                    .map(|t| match t {
                        Term::NamedNode(n) => n.0.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                // rena_score 未绑定（降级路径）→ 空串
                let score = b
                    .get("rena_score")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        _ => format!("{t:?}"),
                    })
                    .unwrap_or_default();
                (node, score)
            })
            .collect()),
        Ok(_) => Err("期望 Select 结果".to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 显式分值句柄（确定性测试：节点名 → 分数表）
fn table_handle(scores: HashMap<String, f64>, on_failure: ScoreFailurePolicy) -> Arc<ScoreHandle> {
    Arc::new(ScoreHandle {
        call: Arc::new(move |nodes: &[Term]| {
            Ok(nodes
                .iter()
                .map(|t| match t {
                    Term::NamedNode(n) => *scores.get(&n.0).unwrap_or(&0.5),
                    _ => 0.5,
                })
                .collect())
        }),
        on_failure,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    })
}

/// 恒失败句柄（失败策略测试）
fn failing_handle(on_failure: ScoreFailurePolicy) -> Arc<ScoreHandle> {
    Arc::new(ScoreHandle {
        call: Arc::new(|_nodes: &[Term]| Err("mock failure（测试预设）".to_string())),
        on_failure,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    })
}

fn registry(pairs: Vec<(&str, Arc<ScoreHandle>)>) -> Arc<ScoreResolver> {
    let m: HashMap<String, Arc<ScoreHandle>> =
        pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    Arc::new(move |name: &str| m.get(name).cloned())
}

fn cfg_with(resolver: Arc<ScoreResolver>) -> ExecConfig {
    ExecConfig {
        score_registry: Some(resolver),
        ..Default::default()
    }
}

// 覆盖:测试设计批 AQ 段 SPQ-206（叶算子基本形态：降序 + score 输出 +
// 分批摊销 + join 自然过滤）
#[test]
fn spq206_score_leaf_descending() {
    let ds = ds_with_nodes(3);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n1"), 0.9);
    table.insert(format!("{NS}n2"), 0.5);
    table.insert(format!("{NS}n3"), 0.1);
    let cfg = cfg_with(registry(vec![(
        "mock@1",
        table_handle(table, ScoreFailurePolicy::Error),
    )]));

    // 降序：n1(0.9) → n2(0.5) → n3(0.1)；score 词法六位小数（knn/ppr 同款）
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg,
    )
    .expect("exec");
    assert_eq!(
        rows,
        vec![
            (format!("{NS}n1"), "0.900000".to_string()),
            (format!("{NS}n2"), "0.500000".to_string()),
            (format!("{NS}n3"), "0.100000".to_string()),
        ],
        "score 高=好 → 降序（ADR-AQ3 裁决——与 knn 距离升序相反）"
    );

    // join 自然过滤：score 后接常规模式等值过滤
    let rows2 = run_with(
        &ds,
        &format!(
            "PREFIX ns: <{NS}> PREFIX fn: <{FN}> \
             SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" . ?node ns:kind ns:k2 }}"
        ),
        &cfg,
    )
    .expect("exec");
    assert_eq!(
        rows2,
        vec![(format!("{NS}n2"), "0.500000".to_string())],
        "join 等值过滤只留 kind=k2 的 n2"
    );

    // 分批摊销：5 候选 max_batch=2 → 3 次调用（批间不重扫）
    let ds5 = ds_with_nodes(5);
    let calls = Arc::new(AtomicUsize::new(0));
    let calls2 = Arc::clone(&calls);
    let counting = Arc::new(ScoreHandle {
        call: Arc::new(move |nodes: &[Term]| {
            calls2.fetch_add(1, Ordering::SeqCst);
            Ok(nodes.iter().map(|_| 0.5).collect())
        }),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 2,
        max_candidates: 0,
    });
    let rows5 = run_with(
        &ds5,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![("mock@1", counting)])),
    )
    .expect("exec");
    assert_eq!(rows5.len(), 5);
    assert_eq!(calls.load(Ordering::SeqCst), 3, "5 候选 max_batch=2 → 3 批");
}

// 覆盖:测试设计批 AQ 段 SPQ-207（ScorerNotFound 报错非静默 + 空图短路）
#[test]
fn spq207_scorer_not_found_error() {
    let ds = ds_with_nodes(2);
    // 注册表有 mock@1，查询引用 missing@1 → 报错（不静默空结果）
    let cfg = cfg_with(registry(vec![(
        "mock@1",
        table_handle(HashMap::new(), ScoreFailurePolicy::Error),
    )]));
    let err = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"missing@1\" }}"
        ),
        &cfg,
    )
    .expect_err("未注册模型必须报错");
    assert!(err.contains("scorer not found"), "错误语义可见：{err}");

    // 空图短路（深查 §6.1：无候选不调 scorer）——解析器句柄被调即 panic
    let empty = MemoryDataset::new(1);
    let panicky = Arc::new(move |_name: &str| -> Option<Arc<ScoreHandle>> {
        panic!("空图短路：resolver 不应被调用");
    });
    let rows = run_with(
        &empty,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(panicky),
    )
    .expect("空图 = 空结果（不报错）");
    assert!(rows.is_empty(), "零候选零调用零行");
}

// 覆盖:测试设计批 AQ 段 SPQ-208（无注入 fail-closed：默认 ExecConfig →
// ScorerNotFound 报错，绝不静默退化）
#[test]
fn spq208_no_injection_fail_closed() {
    let ds = ds_with_nodes(2);
    let err = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &ExecConfig::default(),
    )
    .expect_err("无注入必须报错（fail-closed）");
    assert!(
        err.contains("scorer not resolved"),
        "无注入错误语义可见：{err}"
    );

    // 形态不符 → 零行（plan 期 fail-closed，同批 AD/AH/AO 口径）：
    // 变量宾语 / 空模型标识 / 非字面量宾语
    let cfg = cfg_with(registry(vec![(
        "mock@1",
        table_handle(HashMap::new(), ScoreFailurePolicy::Error),
    )]));
    for bad in [
        "?node fn:score ?model",
        "?node fn:score \"  \"",
        "?node fn:score 42",
    ] {
        let rows = run_with(
            &ds,
            &format!("PREFIX fn: <{FN}> SELECT ?node WHERE {{ {bad} }}"),
            &cfg,
        )
        .unwrap_or_else(|e| panic!("形态不符按零行处理（不报错）：{bad} → {e}"));
        assert!(rows.is_empty(), "形态不符 → 零行：{bad}");
    }
}

// 覆盖:测试设计批 AQ 段 SPQ-209（降级两态：DegradeToSymbolic 原序返回 +
// ?rena_score unbound；Error 显式失败——绝不静默换语义）
#[test]
fn spq209_degrade_original_order_unbound() {
    let ds = ds_with_nodes(3);
    // Error 策略：scorer 失败 → 查询错误
    let err = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![(
            "mock@1",
            failing_handle(ScoreFailurePolicy::Error),
        )])),
    )
    .expect_err("Error 策略 = 显式失败");
    assert!(err.contains("scorer failure"), "错误语义：{err}");

    // DegradeToSymbolic：候选原序（BTreeMap 首见序 n1<n2<n3）+ rena_score
    // 不绑定（空串观测）
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![(
            "mock@1",
            failing_handle(ScoreFailurePolicy::DegradeToSymbolic),
        )])),
    )
    .expect("降级路径不失败");
    assert_eq!(
        rows,
        vec![
            (format!("{NS}n1"), String::new()),
            (format!("{NS}n2"), String::new()),
            (format!("{NS}n3"), String::new()),
        ],
        "原序返回 + ?rena_score unbound"
    );
}

// 覆盖:测试设计批 AQ 段 SPQ-210（分数钳制 NaN/越界 → [0,1] + 条数契约
// 违反按失败策略）
#[test]
fn spq210_clamp_and_count_contract() {
    let ds = ds_with_nodes(4);
    // 钳制：n1=NaN→0、n2=1.5→1、n3=-0.5→0、n4=0.7 直通；降序稳定排序
    //（同分 0.0 保持首见序 n1<n3）
    let unruly = Arc::new(ScoreHandle {
        call: Arc::new(|nodes: &[Term]| {
            Ok(nodes
                .iter()
                .enumerate()
                .map(|(i, _)| [f64::NAN, 1.5, -0.5, 0.7][i % 4])
                .collect())
        }),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![("mock@1", unruly)])),
    )
    .expect("exec");
    assert_eq!(
        rows,
        vec![
            (format!("{NS}n2"), "1.000000".to_string()), // 1.5 → 1.0
            (format!("{NS}n4"), "0.700000".to_string()), // 直通
            (format!("{NS}n1"), "0.000000".to_string()), // NaN → 0（同分稳定序）
            (format!("{NS}n3"), "0.000000".to_string()), // -0.5 → 0
        ],
        "NaN→0 / 越界→[0,1] + 降序稳定排序"
    );

    // 条数契约：返回条数 ≠ 候选条数 → Error 显式失败 / Degrade 原序
    let short = Arc::new(ScoreHandle {
        call: Arc::new(|_nodes: &[Term]| Ok(vec![0.5])),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let err = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![("mock@1", short)])),
    )
    .expect_err("条数契约违反 = 失败");
    assert!(err.contains("count contract"), "契约错误语义：{err}");

    let short_deg = Arc::new(ScoreHandle {
        call: Arc::new(|_nodes: &[Term]| Ok(vec![0.5])),
        on_failure: ScoreFailurePolicy::DegradeToSymbolic,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let rows_deg = run_with(
        &ds,
        &format!(
            "PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}"
        ),
        &cfg_with(registry(vec![("mock@1", short_deg)])),
    )
    .expect("条数违反降级路径");
    assert_eq!(rows_deg.len(), 4, "降级 = 全候选原序");
    assert!(rows_deg.iter().all(|(_, s)| s.is_empty()), "降级无分");
}

// 覆盖:测试设计批 AQ 段 SPQ-211（软限超时：同步调用无从强杀——批间/批后
// elapsed 检查按失败策略；ADR-AQ4）
#[test]
fn spq211_timeout_soft_limit() {
    let ds = ds_with_nodes(3);
    // 慢句柄（每批睡 5ms）+ 限 1ms：Error → 显式失败；Degrade → 原序无分
    let slow = |on_failure: ScoreFailurePolicy| {
        Arc::new(ScoreHandle {
            call: Arc::new(|nodes: &[Term]| {
                std::thread::sleep(std::time::Duration::from_millis(5));
                Ok(nodes.iter().map(|_| 0.5).collect())
            }),
            on_failure,
            timeout_ms: 1,
            max_batch: 8,
            max_candidates: 0,
        })
    };
    let q =
        format!("PREFIX fn: <{FN}> SELECT ?node ?rena_score WHERE {{ ?node fn:score \"mock@1\" }}");
    let err = run_with(
        &ds,
        &q,
        &cfg_with(registry(vec![("mock@1", slow(ScoreFailurePolicy::Error))])),
    )
    .expect_err("超软限 + Error = 失败");
    assert!(err.contains("timeout"), "超时语义：{err}");

    let rows = run_with(
        &ds,
        &q,
        &cfg_with(registry(vec![(
            "mock@1",
            slow(ScoreFailurePolicy::DegradeToSymbolic),
        )])),
    )
    .expect("超软限 + Degrade = 原序无分");
    assert_eq!(rows.len(), 3);
    assert!(rows.iter().all(|(_, s)| s.is_empty()));

    // timeout_ms=0 = 无软限：慢句柄也放行（0 = 无限契约）
    let no_limit = Arc::new(ScoreHandle {
        call: Arc::new(|nodes: &[Term]| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(nodes.iter().map(|_| 0.5).collect())
        }),
        on_failure: ScoreFailurePolicy::Error,
        timeout_ms: 0,
        max_batch: 8,
        max_candidates: 0,
    });
    let rows_ok = run_with(&ds, &q, &cfg_with(registry(vec![("mock@1", no_limit)])))
        .expect("timeout_ms=0 无软限");
    assert_eq!(rows_ok.len(), 3);
    assert!(rows_ok.iter().all(|(_, s)| s == "0.500000"));
}

// ---------------------------------------------------------------------------
// 批 AY（模式 A 候选流 PoC）：score × 子查询/BGP join 的组合语义锁。
// 模式 A 的现有语法等价表达 =「符号侧候选（子查询/BGP）× 神经打分 join +
// 降序」——非叶算子（NeuralScoreOp 消费输入流）的语义基线，实装改动面
// 评估见台账 batchAY-modeA-poc.md。
// ---------------------------------------------------------------------------

// 覆盖:SPQ-212——子查询候选 × score join：符号侧过滤后的候选集经打分
// 降序（模式 A 等价形态端到端）
#[test]
fn spq212_subquery_candidates_scored() {
    let ds = ds_with_nodes(5);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n2"), 0.9);
    table.insert(format!("{NS}n4"), 0.7);
    let h = table_handle(table, ScoreFailurePolicy::Error);
    let cfg = cfg_with(registry(vec![("m@1", h)]));
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> SELECT ?node ?rena_score WHERE {{ \
             {{ SELECT ?node WHERE {{ ?node ex:kind ?k . FILTER(?k IN (ex:k2, ex:k4)) }} }} \
             ?node rena:score \"m@1\" }}"
        ),
        &cfg,
    )
    .expect("模式 A 等价查询");
    assert_eq!(rows.len(), 2, "子查询候选两枚经打分：{:?}", rows);
    assert_eq!(rows[0].0, format!("{NS}n2"));
    assert_eq!(rows[1].0, format!("{NS}n4"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.9).abs() < 1e-9);
    assert!((rows[1].1.parse::<f64>().unwrap() - 0.7).abs() < 1e-9);
}

// 覆盖:SPQ-213——BGP 兄弟模式 join score（兄弟 pattern 过滤面 + 降序序保持）
#[test]
fn spq213_bgp_sibling_join_score() {
    let ds = ds_with_nodes(4);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n1"), 0.2);
    table.insert(format!("{NS}n3"), 0.8);
    let h = table_handle(table, ScoreFailurePolicy::Error);
    let cfg = cfg_with(registry(vec![("m@1", h)]));
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> SELECT ?node ?rena_score WHERE {{ \
             ?node ex:kind ex:k1 . ?node rena:score \"m@1\" }}"
        ),
        &cfg,
    )
    .expect("兄弟 join 查询");
    assert_eq!(rows.len(), 1, "兄弟模式过滤后单候选");
    assert_eq!(rows[0].0, format!("{NS}n1"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.2).abs() < 1e-9);
}
