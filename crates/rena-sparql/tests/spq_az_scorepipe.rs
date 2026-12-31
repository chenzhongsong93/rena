//! 批 AZ（模式 A 候选流 ScorePipe 非叶算子，ADR-AZ1/AZ2）行为锁：SPQ-214~218。
//!
//! ScorePipe = Join(L, ScoreScan) 的计划期等价改写（rewrite_score_joins——
//! plan 后 execute 前摘出 Join 脊柱内恰一个 ScoreScan 为非叶算子）：符号侧
//! input 物化为候选流，**只对候选打分**（打分数 c′ ≤ N 恒不劣，ADR-AZ1
//! 恒改写裁决）并附加 ?rena_score——join 语义逐字复刻（node ∈ 候选集过滤 /
//! ?rena_score 冲突词法等值 / 未绑定行笛卡尔路径 / 行序口径）。
//!
//! - **SPQ-214** 候选流核心价值锁：兄弟过滤后 scorer 恰收候选子集（不含
//!   全图其余主语）+ 结果正确 + 行序 = input 序（非 ScoreScan 单叶降序）；
//! - **SPQ-215** 未绑定 node_var 笛卡尔形态：行 × 全候选按分降序展开 +
//!   同 node 跨行去重打分（一次批量）；
//! - **SPQ-216** VALUES 注入图外 IRI：零匹配行丢弃（join 等值过滤等价）+
//!   图外节点不打分；
//! - **SPQ-217** ≥2 score 模式：本层不改写（?rena_score 等值 join 语义
//!   逐字保留）+ 下层 Join(IndexScan, ScoreScan) 仍 ScorePipe 化；
//! - **SPQ-218** 书写序 score 首位多模式 BGP：reorder 权重特案（score
//!   200 排最后）+ 改写后结果正确 + 打分数 = 候选数。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::physical::{ScoreFailurePolicy, ScoreHandle, ScoreResolver};
use rena_sparql::exec::{execute_query_with_config, ExecConfig, QueryResult};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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

/// 记录型句柄：分数表 + 收到的全部候选节点（跨调用累积——打分对象断言用）
struct Recording {
    seen: Mutex<Vec<String>>,
    table: HashMap<String, f64>,
}

impl Recording {
    fn handle(self: Arc<Self>, on_failure: ScoreFailurePolicy) -> Arc<ScoreHandle> {
        Arc::new(ScoreHandle {
            call: Arc::new(move |nodes: &[Term]| {
                let mut seen = self.seen.lock().expect("lock");
                for t in nodes {
                    if let Term::NamedNode(n) = t {
                        seen.push(n.0.clone());
                    }
                }
                Ok(nodes
                    .iter()
                    .map(|t| match t {
                        Term::NamedNode(n) => *self.table.get(&n.0).unwrap_or(&0.5),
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

    fn received(&self) -> Vec<String> {
        self.seen.lock().expect("lock").clone()
    }
}

fn recording_handle(table: HashMap<String, f64>) -> (Arc<Recording>, Arc<ScoreResolver>) {
    let rec = Arc::new(Recording {
        seen: Mutex::new(Vec::new()),
        table,
    });
    let h = Arc::clone(&rec).handle(ScoreFailurePolicy::Error);
    let resolver: Arc<ScoreResolver> = Arc::new(move |_| Some(Arc::clone(&h)));
    (rec, resolver)
}

fn cfg_with(resolver: Arc<ScoreResolver>) -> ExecConfig {
    ExecConfig {
        score_registry: Some(resolver),
        ..Default::default()
    }
}

// 覆盖:测试设计批 AZ 段 SPQ-214（候选流核心价值：兄弟过滤后只打候选子集）
#[test]
fn spq214_scorepipe_scores_candidates_only() {
    let ds = ds_with_nodes(10);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n3"), 0.3);
    table.insert(format!("{NS}n7"), 0.7);
    let (rec, resolver) = recording_handle(table);
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> \
             SELECT ?node ?rena_score WHERE {{ \
             ?node ex:kind ?k . FILTER(?k IN (ex:k3, ex:k7)) . ?node rena:score \"m@1\" }}"
        ),
        &cfg_with(resolver),
    )
    .expect("候选流查询");
    // 结果正确：2 行候选各自带分
    assert_eq!(rows.len(), 2, "兄弟过滤后两候选：{rows:?}");
    // 行序 = input 序（IndexScan 首见序 n3 < n7）——非 ScoreScan 单叶降序
    assert_eq!(rows[0].0, format!("{NS}n3"));
    assert_eq!(rows[1].0, format!("{NS}n7"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.3).abs() < 1e-9);
    assert!((rows[1].1.parse::<f64>().unwrap() - 0.7).abs() < 1e-9);
    // 核心价值：scorer 恰收 2 候选（n3/n7），全图其余 8 主语零打分
    let mut received = rec.received();
    received.sort();
    assert_eq!(
        received,
        vec![format!("{NS}n3"), format!("{NS}n7")],
        "打分对象 = 候选流子集（模式 A 候选流效率兑现）"
    );
}

// 覆盖:测试设计批 AZ 段 SPQ-215（未绑定 node_var 笛卡尔形态：行 × 全候选
// 按分降序展开 + 同 node 跨行去重一次打分）
#[test]
fn spq215_scorepipe_unbound_cross_product() {
    let ds = ds_with_nodes(3);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n1"), 0.9);
    table.insert(format!("{NS}n2"), 0.5);
    table.insert(format!("{NS}n3"), 0.1);
    let (rec, resolver) = recording_handle(table);
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> \
             SELECT ?other ?node ?rena_score WHERE {{ \
             VALUES ?other {{ ex:a ex:b }} . ?node rena:score \"m@1\" }}"
        ),
        &cfg_with(resolver),
    )
    .expect("笛卡尔形态查询");
    // 2 行 × 3 候选 = 6 行；run_with 投影 ?node——node 序 = n1,n2,n3,n1,n2,n3
    //（每 other 行内候选按分降序 = ScoreScan 行序，行间 input 序 a 组先 b 组后）
    assert_eq!(rows.len(), 6, "2 VALUES 行 × 3 候选：{rows:?}");
    let expect: Vec<(String, String)> = [1, 2, 3, 1, 2, 3]
        .iter()
        .zip([
            "0.900000", "0.500000", "0.100000", "0.900000", "0.500000", "0.100000",
        ])
        .map(|(i, s)| (format!("{NS}n{i}"), s.to_string()))
        .collect();
    assert_eq!(rows, expect, "每行内候选降序、行间 input 序");
    // 打分数 = 3（候选去重一次——跨行不重复打分）
    assert_eq!(rec.received().len(), 3, "同 node 跨行去重打分");
}

// 覆盖:测试设计批 AZ 段 SPQ-216（图外 IRI 零匹配行丢弃 + 图外节点不打分）
#[test]
fn spq216_scorepipe_external_node_dropped() {
    let ds = ds_with_nodes(3);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n1"), 0.42);
    let (rec, resolver) = recording_handle(table);
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> \
             SELECT ?node ?rena_score WHERE {{ \
             VALUES ?node {{ ex:n1 ex:n99 }} . ?node rena:score \"m@1\" }}"
        ),
        &cfg_with(resolver),
    )
    .expect("图外混合查询");
    // n99 不在图内（候选集外）→ join 零匹配 → 行丢弃（Join 语义等价）
    assert_eq!(rows.len(), 1, "图外 IRI 行被丢弃：{rows:?}");
    assert_eq!(rows[0].0, format!("{NS}n1"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.42).abs() < 1e-9);
    // 图外节点不打分（打分对象 = 候选 ∩ input）
    assert_eq!(rec.received(), vec![format!("{NS}n1")]);
}

// 覆盖:测试设计批 AZ 段 SPQ-217（≥2 score 模式：本层不改写保 ?rena_score
// 等值 join 语义 + 下层恰-1 形态仍 ScorePipe 化）
#[test]
fn spq217_scorepipe_multi_score_fallback() {
    let ds = ds_with_nodes(3);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n1"), 0.6);
    table.insert(format!("{NS}n2"), 0.2);
    table.insert(format!("{NS}n3"), 0.8);
    let (rec, resolver) = recording_handle(table);
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> \
             SELECT ?node ?rena_score WHERE {{ \
             ?node ex:kind ex:k1 . ?node rena:score \"m@1\" . ?node rena:score \"m@1\" }}"
        ),
        &cfg_with(resolver),
    )
    .expect("双 score 查询");
    // 同 model 双写 = 同 node 同分 → ?rena_score 等值 join 恒匹配 → 单行
    assert_eq!(rows.len(), 1, "双 score 等值 join 单行：{rows:?}");
    assert_eq!(rows[0].0, format!("{NS}n1"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.6).abs() < 1e-9);
    // 打分账：下层 ScorePipe 恰收 n1（候选流）+ 上层 ScoreScan 全图 3 候选
    //（本层 ≥2 不改写——ScoreScan 叶保持，ADR-AZ1 回退语义）
    let mut received = rec.received();
    received.sort();
    assert_eq!(
        received,
        vec![
            format!("{NS}n1"),
            format!("{NS}n1"),
            format!("{NS}n2"),
            format!("{NS}n3"),
        ],
        "打分账 = 下层 pipe 1 + 上层 scan 3"
    );
}

// 覆盖:测试设计批 AZ 段 SPQ-218（书写序 score 首位：reorder 权重特案 +
// 改写后结果正确 + 打分数 = 候选数）
#[test]
fn spq218_scorepipe_leading_score_rewritten() {
    let ds = ds_with_nodes(4);
    let mut table = HashMap::new();
    table.insert(format!("{NS}n2"), 0.66);
    let (rec, resolver) = recording_handle(table);
    let rows = run_with(
        &ds,
        &format!(
            "PREFIX rena: <{FN}> PREFIX ex: <{NS}> \
             SELECT ?node ?rena_score WHERE {{ \
             ?node rena:score \"m@1\" . ?node ex:kind ex:k2 }}"
        ),
        &cfg_with(resolver),
    )
    .expect("score 首位查询");
    assert_eq!(rows.len(), 1, "兄弟过滤单候选：{rows:?}");
    assert_eq!(rows[0].0, format!("{NS}n2"));
    assert!((rows[0].1.parse::<f64>().unwrap() - 0.66).abs() < 1e-9);
    // score 书写在首位仍被摘出改写（权重特案排最后 / rewrite 任意位置）——
    // 打分数 = 候选数 1（非全图 4）
    assert_eq!(rec.received(), vec![format!("{NS}n2")]);
}
