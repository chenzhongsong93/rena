//! 批 K T2：Debt #57 EXISTS substitute 剖析 + 预注册矩阵裁决（护栏路线）测试
//! （SPQ-101，P1-K T2）
//!
//! ## 剖析报告（ADR-K3 Step 1，临时插桩测后还原不提交，exists_probe release 实测）
//!
//! 场景：MemoryDataset 20k/40k 三元组（`:s{i} :p :o{i}` + 10% `:arc`），查询
//! `SELECT ?s WHERE { ?s :p ?o . FILTER EXISTS { ?s :arc ?a . BIND(1 AS ?z) } }`
//! （内嵌 = 1 BGP + 1 BIND 中小型代表形态，exists_match 每行调用一次）。
//!
//! | 段 | 20k 档（ns/call） | 20k 占比 | 40k 档（ns/call） | 40k 占比 |
//! |----|------------------|---------|------------------|---------|
//! | clone（substitute_pattern） | 1062 | 0.6% | 2550 | 0.3% |
//! | plan（plan_with_graph） | 491 | 0.3% | 1185 | 0.2% |
//! | **execute（execute）** | 188471 | **99.2%** | 754770 | **99.5%** |
//!
//! 总耗时：20k = 3.84s / 40k = 30.5s（exec 段 O(行×数据集) 无索引点查，超线性）。
//! M-5 顺带观测（评审项）：substitute_pat Extend 臂每节点 shadows.clone() 开销
//! 面已被批 K T1 消除（双克隆 → 单一 current 表增量维护）——clone 段实测仅
//! 0.3~0.6% 证实该面不再显著，缓存路线（针对 clone+plan）收益不成立。
//!
//! ## 裁决（预注册矩阵，不临时改道）：execute 99.2~99.5% ≥ 50% → **护栏路线**
//!
//! 实施：ExprError::ResourceLimit 静态变体（is_static，与 UnknownFunction 同
//! 传播道）+ QueryError::ResourceLimit（HTTP 400）+ ExecCtx exists_evals
//! （&AtomicUsize，with_active_graph 影子共享 = 单次查询总预算）+
//! max_exists_evals 字段（默认 MAX_EXISTS_EVALS=200_000，定标 = 剖析合法负载
//! 20k 调用 ×10 余量，W3C 套件峰值 ≪）。
//!
//! ## 红绿证据
//!
//! 红步 = spq_k_exists_evals_guard_reject 在实现前 FAIL（exists_match 无计数
//! 点——类型面先行：ResourceLimit 双变体/ExecCtx 字段/MAX 常量红 commit 同提交，
//! 行为缺失实证）；绿步 = exists_match 入口计数 + 超预算 ResourceLimit 静态传播
//! 后转绿。spq_k_exists_evals_guard_within / default_budget_anchor 为回归锁
//! （红步即过：限内与默认预算不受护栏影响）。
//!
//! T2 双审修复（A-M-1 精确边界锁 + B-M-1 SPQ 改锚）：
//! - A-M-1：补 spq_k_exists_evals_guard_boundary 精确边界锁（预算=调用数恰界
//!   两档：150 行负载预算 150 放行 / 149 拒）——原 reject（100 拒）+ within
//!   （放行）两档对 off-by-one 变异（prev > max / prev+1 >= max）不敏感（150
//!   行负载行为不变、变异存活）；reject/within 构造改经 exec_with_budget
//!   helper 单一构造点；within 注释「预算 200」失真回刷（实际 = execute_query
//!   默认预算 200_000 入口）。
//! - B-M-1：SPQ 锚 097→096（子计划测试 ID 映射口径）；T4 重映射 094~098 →
//!   099~103（与批 D 占用冲突，测试设计 §2.2 留说明）→ 本文件锚 SPQ-101。
//!
//! 环境：NO_PROXY=127.0.0.1,localhost（本地测试无 HTTP，依门禁惯例）；
//! 批次 base commit：ffc4720（T1 双审修复后）。
//!
//! 覆盖:测试设计§2.2 SPQ-101（EXISTS 求值预算护栏：超限拒 400 + 限内放行 + 精确边界）

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::{self, GraphName};
use rena_sparql::error::ExprError;
use rena_sparql::exec::{physical, Bindings, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

/// 播种 n 三元组（:s{i} :p :o{i}，10% 带 :arc）
fn seed(n: usize) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    for i in 0..n {
        tx.insert(&Quad::triple(
            nn(&format!("http://e/s{i}")),
            NamedNode::new("http://e/p"),
            nn(&format!("http://e/o{i}")),
        ))
        .unwrap();
        if i % 10 == 0 {
            tx.insert(&Quad::triple(
                nn(&format!("http://e/s{i}")),
                NamedNode::new("http://e/arc"),
                nn(&format!("http://e/a{i}")),
            ))
            .unwrap();
        }
    }
    tx.commit().unwrap();
    ds
}

const PROFILE_QUERY: &str = "PREFIX : <http://e/> SELECT ?s WHERE { ?s :p ?o . FILTER EXISTS { ?s :arc ?a . BIND(1 AS ?z) } }";

/// 注入预算执行辅助（T2 双审修复 A-M-1 抽取：reject/boundary 单一构造点）：
/// 直构 ExecCtx（exists_evals 共享计数器 + max_exists_evals 注入）跑 plan+execute
fn exec_with_budget(ds: &MemoryDataset, max: usize) -> Result<Vec<Bindings>, ExprError> {
    let parsed = parse_query(PROFILE_QUERY).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let optimized = alg.pattern.clone();
    let g = ds.default_graph().unwrap();
    let exists_evals = std::sync::atomic::AtomicUsize::new(0);
    let rows_seen_cell = std::cell::Cell::new(0u64);
    let ctx = physical::ExecCtx {
        graph: &g,
        named_graphs: &[],
        service_executor: None,
        union_default: false,
        now_lexical: String::new(),
        active_graph: GraphName::Default,
        active_default_graph: None,
        from_default: Vec::new(),
        from_named: Vec::new(),
        exists_evals: &exists_evals,
        max_exists_evals: max,
        rows_seen: &rows_seen_cell,
        exec_deadline: std::time::Instant::now() + physical::MAX_EXEC_WALLCLOCK,
        union_view: std::rc::Rc::new(std::cell::RefCell::new(None)),
        knn_ann_cache: std::rc::Rc::default(),
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        // 批 BB（ADR-BB3）：统计槽默认 None（机械补行——批 AQ 先例）
        score_stats: None,
        // 批 BB：统计/统计槽默认 None（机械补行——批 AQ 先例）
    };
    let plan = physical::plan(&optimized).unwrap();
    physical::execute(&plan, &ctx)
}

/// 超限拒：150 行匹配（10% 弧 → 15 行 EXISTS true）+ 预算 100 → 第 101 次
/// exists_match 调用触发 ResourceLimit 静态传播（execute → Err 查询级，不逐行
/// 回落为 false）
#[test]
fn spq_k_exists_evals_guard_reject() {
    let ds = seed(150);
    let err = exec_with_budget(&ds, 100)
        .expect_err("150 行 × 预算 100 → 第 101 次 EXISTS 求值应触 ResourceLimit");
    assert!(
        err.is_static(),
        "ResourceLimit 应为查询级静态错误（不逐行回落），实际：{err}"
    );
    assert!(
        err.to_string().contains("resource limit"),
        "报错应为 resource limit exceeded 语义，实际：{err}"
    );
}

/// 精确边界锁（T2 双审修复 A-M-1）：预算=调用数恰界两档——150 行负载（每行
/// 1 次 exists_match = 150 调用）预算 150 恰界放行（prev=0..149 < 150，15 行
/// 结果锚）/ 预算 149 拒（第 150 次调用 prev=149 >= 149 触发）——off-by-one
/// 变异（prev > max 放行 151 次 / prev+1 >= max 仅放行 149 次）两档必红其一
#[test]
fn spq_k_exists_evals_guard_boundary() {
    let ds = seed(150);
    let rows = exec_with_budget(&ds, 150).expect("预算恰等于调用数（150）应放行");
    assert_eq!(
        rows.len(),
        15,
        "10% 弧 → 15 行 EXISTS true，实际 {}",
        rows.len()
    );
    let err =
        exec_with_budget(&ds, 149).expect_err("预算 149 → 第 150 次 EXISTS 求值应触 ResourceLimit");
    assert!(err.is_static(), "边界超限亦为静态传播，实际：{err}");
    assert!(err.to_string().contains("resource limit"), "实际：{err}");
}

/// 限内放行（回归锁，红步即过）：150 行匹配 << 默认预算（200_000，
/// execute_query 默认入口）→ 执行成功，15 行（10% 弧）EXISTS true 逐行正确
#[test]
fn spq_k_exists_evals_guard_within() {
    let ds = seed(150);
    let parsed = parse_query(PROFILE_QUERY).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let res = rena_sparql::exec::execute_query(&ds, &alg).expect("150 行 << 默认预算应放行");
    match res {
        QueryResult::Select(rows) => {
            assert_eq!(
                rows.len(),
                15,
                "10% 弧 → 15 行 EXISTS true，实际 {}",
                rows.len()
            );
        }
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}

/// 默认预算锚（回归锁，红步即过）：MAX_EXISTS_EVALS = 200_000（剖析合法负载
/// 20k 调用 ×10 余量定标）；默认入口（execute_query）计数器从零起、预算默认
#[test]
fn spq_k_exists_default_budget_anchor() {
    assert_eq!(
        physical::MAX_EXISTS_EVALS,
        200_000,
        "默认 EXISTS 求值预算 = 剖析负载×10 定标（ADR-K3）"
    );
    // 默认预算下小负载全放行（20 行 × 1 EXISTS = 20 调用 ≪ 200k）
    let ds = seed(20);
    let parsed = parse_query(PROFILE_QUERY).unwrap();
    let alg = algebra::translate(&parsed).unwrap();
    let res = rena_sparql::exec::execute_query(&ds, &alg).expect("默认预算下 20 行应放行");
    match res {
        QueryResult::Select(rows) => assert_eq!(rows.len(), 2),
        other => panic!("应 Select 形态，实际 {other:?}"),
    }
}
