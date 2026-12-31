//! 批 BJ（ADR-BJ4，工单 R3）：查询资源护栏锁：SPQ-235~238。
//!
//! 工单 R3 验收：①任意查询超墙钟上限被服务端终止（含 count-all 纯扫型——
//! 旧 MAX_EXEC_WALLCLOCK 仅 EXISTS/闭包两检查点）；②单查询物化行配额可配
//! 且超限终止；③取消标志（客户端断开 Drop 守卫置位）→ 查询终止。
//! 护栏形态 = 线程局部 QueryGuard（装配层 spawn_blocking 线程上 RAII set），
//! 消费点 = ExecCtx::row_checkpoint（扫描/join 行产循环每 1024 行硬检）。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::guard::{set_query_guard, QueryGuard};
use rena_sparql::exec::{execute_query_with_config, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_sparql::QueryError;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn seeded(n: u64) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().unwrap();
    let p = NamedNode::new("http://ex/p");
    for i in 0..n {
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("http://ex/s{i}"))),
            p.clone(),
            Term::NamedNode(NamedNode::new(format!("http://ex/o{i}"))),
        ))
        .unwrap();
    }
    tx.commit().unwrap();
    ds
}

fn run_select(ds: &MemoryDataset, sparql: &str) -> Result<usize, String> {
    let q = parse_query(sparql).unwrap();
    let alg = algebra::translate(&q).unwrap();
    let cfg = ExecConfig {
        union_default: false,
        prebound: None,
        custom_fn: None,
        embedding_index: None,
        score_registry: None,
        stats: None,
        score_stats_sink: None,
        score_cache_probe: None,
        service_executor: None,
        disable_wcoj: false,
    };
    match execute_query_with_config(ds, &alg, &cfg) {
        Ok(QueryResult::Select(rows)) => Ok(rows.len()),
        Ok(_) => Err("非 Select 结果".to_string()),
        Err(QueryError::ResourceLimit(m)) => Err(format!("ResourceLimit: {m}")),
        Err(e) => Err(format!("其他错误: {e}")),
    }
}

fn run_count_all(ds: &MemoryDataset) -> Result<usize, String> {
    run_select(ds, "SELECT (COUNT(*) AS ?n) WHERE { ?s ?p ?o }")
}

/// SPQ-235：墙钟超限终止——deadline 置于过去，count-all（纯扫型、无 EXISTS/
/// 闭包——工单点名不可中断形态）在行产检查点被终止并返回明确 ResourceLimit。
#[test]
fn spq235_deadline_terminates_count_all() {
    let ds = seeded(60_000); // >1024 行——检查点必触发
    let _g = set_query_guard(QueryGuard {
        deadline: rena_sparql::exec::physical::WallInstant::now() - Duration::from_millis(1), // 已过期
        timeout_ms: 1,
        cancel: None,
        max_records: u64::MAX,
        memory_lease: None,
    });
    let out = run_select(&ds, "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }");
    assert!(
        out.as_ref().err().is_some_and(|e| e.contains("墙钟")),
        "超时 count-all 应被 ResourceLimit 终止（含明确墙钟文案），实际：{out:?}"
    );
    drop(_g);
    // 护栏清除后同查询正常完成（RAII 清理面——线程复用不泄漏）
    let ok = run_count_all(&ds);
    assert_eq!(ok.unwrap(), 1, "护栏清除后 count-all 正常");
}

/// SPQ-236：取消标志终止——cancel 预置位（客户端断开 Drop 守卫的等价面），
/// 扫描在检查点观察到 → ResourceLimit（取消文案）。
#[test]
fn spq236_cancel_flag_terminates() {
    let ds = seeded(60_000);
    let cancel = Arc::new(AtomicBool::new(false));
    cancel.store(true, Ordering::Relaxed); // 预置位：首个检查点即终止
    let _g = set_query_guard(QueryGuard {
        deadline: rena_sparql::exec::physical::WallInstant::now() + Duration::from_secs(60),
        timeout_ms: 60_000,
        cancel: Some(cancel),
        max_records: u64::MAX,
        memory_lease: None,
    });
    let out = run_select(&ds, "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }");
    assert!(
        out.as_ref().err().is_some_and(|e| e.contains("取消")),
        "取消标志应终止查询（取消文案），实际：{out:?}"
    );
}

/// SPQ-237：行配额终止——max_records 远小于数据量，物化行超配额即终止
///（内存配额的行数代理量纲，工单 R3②）。
#[test]
fn spq237_records_quota_terminates() {
    let ds = seeded(60_000);
    let _g = set_query_guard(QueryGuard {
        deadline: rena_sparql::exec::physical::WallInstant::now() + Duration::from_secs(60),
        timeout_ms: 60_000,
        cancel: None,
        max_records: 2_048, // ≈ 两个检查点窗
        memory_lease: None,
    });
    let out = run_select(&ds, "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }");
    assert!(
        out.as_ref().err().is_some_and(|e| e.contains("配额")),
        "物化行超配额应终止（配额文案），实际：{out:?}"
    );
}

/// SPQ-238：无护栏零行为差——同数据量同查询正常完成（库级调用方/嵌入式
/// 形态不设护栏时仅既有 60s 墙钟兜底）。
#[test]
fn spq238_no_guard_unchanged() {
    let ds = seeded(60_000);
    let out = run_select(&ds, "SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE { ?s ?p ?o }");
    assert_eq!(out.unwrap(), 1, "无护栏 count-all 正常完成");
}
