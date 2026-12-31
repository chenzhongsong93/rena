//! 批 BY（流式摄入，ADR-BY1~BY9）HTTP/装配面行为锁——spec
//! `specs/2026-09-04-batchby-stream-ingestion-design/spec.md`。
//!
//! INT-226 摄入中并发读不阻塞一致（读只见已提交批，计数单调不减）/
//! INT-227 死信图 GSP 可读审计面（毒消息原文可审计 + 好行不受阻）/
//! INT-228 推理闭包增量更新端侧可见（OwlRl hook 注入——摄入触发派生，
//! HTTP 查询立见）/ INT-229 重启续传端到端（disk 引擎——kill → 重开 →
//! 游标恢复不重不漏）/ INT-230 指标端点流计数可见（Prometheus 四指标面）。
//!
//! 进程内 Mock 源（MemStreamSource）驱动——Kafka broker 真实消费归 e2e
//! （scripts/by-stream-e2e.sh）；INT 面锁「装配形态 + 引擎交互语义」。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test int_by_stream_http`——common::spawn 内建守卫；
//! disk 用例本地 spawn 前手动同值 set（幂等，int_bz_version 先例）。

mod common;

use common::spawn;
use rena_fuseki::state::{AppState, ReasonerConfig};
use rena_storage::stream::{deadletter_graph_iri, StreamBatchStats};
use rena_storage::{DiskDataset, MemoryDataset, StreamIngestor, StreamRecord, StreamSource};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

const DS: &str = "by";

type DatasetHandle<D> = Arc<RwLock<HashMap<String, Arc<D>>>>;

fn set_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

/// 内存假源（sto_by_stream 同型）：共享 Vec + 内部消费位；poll 游标内
/// 消费，源侧位置与引擎游标解耦（恢复点过滤语义的可控驱动件）
struct MemStreamSource {
    records: Arc<Mutex<Vec<StreamRecord>>>,
    pos: usize,
}

impl StreamSource for MemStreamSource {
    fn poll_batch(&mut self, max: usize) -> Result<Vec<StreamRecord>, String> {
        let records = self.records.lock().expect("mem source lock");
        let end = (self.pos + max).min(records.len());
        let out = records[self.pos..end].to_vec();
        self.pos = end;
        Ok(out)
    }

    fn describe(&self) -> String {
        format!("mem-stream pos={}", self.pos)
    }

    fn latest_offset(&self) -> Option<u64> {
        None
    }
}

/// NT 形态单三元组载荷（默认图落库）
fn nt_rec(offset: u64, s: &str) -> StreamRecord {
    StreamRecord {
        cursor: "c0".into(),
        offset,
        payload: format!("<http://ex/{s}> <http://ex/p> <http://ex/o> .\n").into_bytes(),
    }
}

/// SELECT 行数
async fn sparql_row_count(client: &reqwest::Client, base: &str, sparql: &str) -> usize {
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let j: Value =
        serde_json::from_str(&text).unwrap_or_else(|_| panic!("查询响应非 JSON：{text}"));
    assert_eq!(status, 200, "SELECT 非 200：{sparql}\n{j}");
    j["results"]["bindings"].as_array().unwrap().len()
}

/// 默认图 COUNT(*)
async fn default_graph_count(client: &reqwest::Client, base: &str) -> usize {
    let resp = client
        .post(format!("{base}/dataset/{DS}/sparql"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/sparql-results+json")
        .body("SELECT (COUNT(*) AS ?c) WHERE { ?s ?p ?o }")
        .send()
        .await
        .unwrap();
    let j: Value = resp.json().await.unwrap();
    j["results"]["bindings"][0]["c"]["value"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap()
}

/// 装配：AppState 直构 + routes::router，返回 (router, datasets 句柄)
///（句柄保留给流任务消费——Router 消费 state 后无取回面，rena
/// 周期 checkpoint 同型先例）
fn mem_app_with_handle() -> (axum::Router, DatasetHandle<MemoryDataset>) {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None);
    let dh = st.datasets.clone();
    (rena_fuseki::routes::router(st), dh)
}

// ============ INT-226 摄入中并发读不阻塞一致 ============

#[tokio::test]
async fn int226_concurrent_read_consistent_during_ingest() {
    let (app, dh) = mem_app_with_handle();
    let base = spawn(app).await;
    let client = reqwest::Client::new();

    // 100 条记录全部预置；摄入线程 batch=1 逐条提交
    let records = Arc::new(Mutex::new(
        (0..100u64)
            .map(|i| nt_rec(i, &format!("s{i}")))
            .collect::<Vec<_>>(),
    ));
    let src = MemStreamSource {
        records: records.clone(),
        pos: 0,
    };
    let mut ing = StreamIngestor::<MemoryDataset>::new("c226", Box::new(src))
        .unwrap()
        .with_batch_size(1); // 单条批——逐条提交拉长摄入窗口
    let dh2 = dh.clone();
    let ingester = std::thread::spawn(move || {
        loop {
            let stats = {
                let g = dh2.read().unwrap();
                let d = g.get(DS).expect("dataset");
                ing.run_batch(d).expect("run_batch")
            };
            if stats.polled == 0 {
                break;
            }
            // 节流：拉宽摄入窗口，保证并发读确实落在「摄入进行中」
            //（否则 100 批毫秒级跑完，用例退化为纯串行空转）
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
    });

    // 摄入进行中并发读：COUNT 单调不减（MVCC 快照——只见已提交整批，
    // 不见批内中间态）；全程 200（读不被写阻塞/拒绝）
    let mut last = 0usize;
    let mut observed = 0usize;
    while !ingester.is_finished() && observed < 200 {
        let c = default_graph_count(&client, &base).await;
        assert!(c >= last, "计数回退：{last} → {c}（MVCC 一致性破坏）");
        last = c;
        observed += 1;
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    ingester.join().expect("ingester thread");
    // 摄入完成：100 三元组全量可见
    assert_eq!(default_graph_count(&client, &base).await, 100);
    // 并发读确在摄入窗口内发生过（否则本用例退化为纯串行——空转防护）
    assert!(observed >= 2, "并发读次数过少（{observed}）——窗口未覆盖");
}

// ============ INT-227 死信图 GSP 可读审计面 ============

#[tokio::test]
async fn int227_deadletter_graph_gsp_readable() {
    let (app, dh) = mem_app_with_handle();
    let base = spawn(app).await;
    let client = reqwest::Client::new();

    // 一好一毒两条记录（毒 = 非法 Turtle 行——STO-131 语义：坏行不阻好行）
    let good = StreamRecord {
        cursor: "c0".into(),
        offset: 0,
        payload: b"@prefix ex: <http://ex/> .\nex:s ex:p ex:o .\n".to_vec(),
    };
    let poison = StreamRecord {
        cursor: "c0".into(),
        offset: 1,
        payload: b"this is not rdf at all !!!\n".to_vec(),
    };
    let src = MemStreamSource {
        records: Arc::new(Mutex::new(vec![good, poison])),
        pos: 0,
    };
    let mut ing = StreamIngestor::<MemoryDataset>::new("orders", Box::new(src))
        .unwrap()
        .with_format(rena_storage::StreamFormat::Turtle);
    let stats = {
        let g = dh.read().unwrap();
        let d = g.get(DS).expect("dataset");
        ing.run_batch(d).expect("run_batch")
    };
    assert_eq!(stats.parsed, 1, "好行解析");
    assert_eq!(stats.deadlettered, 1, "毒行死信");
    assert_eq!(stats.committed, 1, "好行入库");

    // ① 主图只见好行（毒消息不污染主图）
    assert_eq!(default_graph_count(&client, &base).await, 1);
    // ② 死信图 GSP 直读（运维审计面——毒消息原文可回溯）
    let dl = deadletter_graph_iri("orders").0;
    let resp = client
        .get(format!("{base}/dataset/{DS}/data?graph={dl}"))
        .header("Accept", "application/n-triples")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200, "死信图 GSP GET 非 200");
    let body = resp.text().await.unwrap();
    assert!(
        body.contains("this is not rdf at all"),
        "死信图应含毒消息原文 payload：\n{body}"
    );
    // ③ 死信图经 SPARQL GRAPH 同样可查（查询面一致性）
    let n = sparql_row_count(
        &client,
        &base,
        &format!("SELECT * WHERE {{ GRAPH <{dl}> {{ ?s ?p ?o }} }}"),
    )
    .await;
    assert!(n >= 2, "死信图至少含 payload/error 两谓词行（实得 {n}）");
}

// ============ INT-228 推理闭包增量更新端侧可见 ============

#[tokio::test]
async fn int228_reasoning_hook_derived_visible_via_http() {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_reasoner(Some(ReasonerConfig::OwlRl))
        .with_agent_perms(None);
    let st2 = st.clone();
    let dh = st.datasets.clone();
    let prepared = Arc::new(Mutex::new(None));
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();

    // 摄入 payload：实例类型 + 子类公理同批（ADR-BY2；批 CC 两阶段协议：
    // hook 在事务内 prepare，run_batch 返回后才 publish）
    let rec = StreamRecord {
        cursor: "c0".into(),
        offset: 0,
        payload: b"<http://ex/x> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://ex/A> .\n<http://ex/A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <http://ex/B> .\n".to_vec(),
    };
    let src = MemStreamSource {
        records: Arc::new(Mutex::new(vec![rec])),
        pos: 0,
    };
    let prepared2 = Arc::clone(&prepared);
    let mut ing = StreamIngestor::<MemoryDataset>::new("onto", Box::new(src))
        .unwrap()
        .with_reasoning_hook(Box::new(move |ds: &MemoryDataset, tx, del, ins| {
            let state = rena_fuseki::prepare_reasoning_write(&st2, DS, ds, tx, del, ins)?;
            *prepared2.lock().map_err(|_| "prepared lock".to_string())? = state;
            Ok(())
        }));
    let dataset = dh.read().unwrap().get(DS).cloned().expect("dataset");
    let reasoning_lock = st.reasoner_write_lock(DS).expect("reasoning lock");
    let _reasoning_guard = reasoning_lock.lock().expect("reasoning guard");
    let stats = ing.run_batch(dataset.as_ref()).expect("run_batch");
    let state = prepared.lock().expect("prepared lock").take();
    rena_fuseki::commit_reasoning_state(&st, DS, dataset.as_ref(), state)
        .expect("commit reasoning state");
    drop(_reasoning_guard);
    assert_eq!(stats.committed, 2, "两条原始断言入库");
    assert!(
        st.reasoner_states.read().unwrap().contains_key(DS),
        "事务成功后 DerivedState 才发布"
    );

    // 端侧可见：HTTP 查询立见派生（ex/x a ex/B ——CAX-SCO 子类传播）
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?x WHERE { ?x a <http://ex/B> }").await,
        1,
        "摄入后 OWL RL 派生（x a B）应经 HTTP 查询立即可见"
    );
    // 原始断言同在（派生不吞断言）
    assert_eq!(
        sparql_row_count(&client, &base, "SELECT ?x WHERE { ?x a <http://ex/A> }").await,
        1
    );
}

// ============ INT-229 重启续传端到端（disk）============

/// disk app + datasets 句柄本地 spawn（句柄回收：Windows 下先停 server 再
/// TempDir 清理——int_bz_version spawn_disk 时序先例；本用例额外返回
/// datasets 句柄供流任务消费）
async fn spawn_disk_with_handle(
    dir: &std::path::Path,
) -> (
    String,
    tokio::task::JoinHandle<()>,
    DatasetHandle<DiskDataset>,
) {
    set_no_proxy();
    let ds = DiskDataset::open(dir, 1).expect("disk dataset open");
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_agent_perms(None);
    let dh = st.datasets.clone();
    let app = rena_fuseki::routes::router(st);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), server, dh)
}

#[tokio::test]
async fn int229_restart_resume_no_replay_no_gap() {
    let dir = tempfile::tempdir().expect("tempdir");

    // —— 阶段 1：起服务 + 摄入 offset 0..1（两批）+ HTTP 可见 ——
    // client 须在 spawn 之后创建：reqwest 构建时捕获代理环境，先建 client
    // 会把 127.0.0.1 请求劫持到系统代理（批 S2 坑——226/230 同形先例）
    let (base1, server1, dh1) = spawn_disk_with_handle(dir.path()).await;
    let client = reqwest::Client::new();
    {
        let src = MemStreamSource {
            records: Arc::new(Mutex::new(vec![nt_rec(0, "a"), nt_rec(1, "b")])),
            pos: 0,
        };
        let mut ing = StreamIngestor::<DiskDataset>::new("s229", Box::new(src))
            .unwrap()
            .with_batch_size(1); // 单条批——两批各提交 1 条（游标逐批推进锚）
        for _ in 0..2 {
            let g = dh1.read().unwrap();
            let d = g.get(DS).expect("dataset");
            let stats = ing.run_batch(d).expect("run_batch phase1");
            assert_eq!(stats.committed, 1);
        }
    }
    assert_eq!(default_graph_count(&client, &base1).await, 2);

    // —— kill 模拟：停 server + 释放全部 Arc（DiskDataset 落盘关闭）——
    server1.abort();
    let _ = server1.await; // 确保任务体析构（Windows 文件锁时序）
    drop(dh1);
    drop(base1);

    // —— 阶段 2：重开同目录 + 源从 offset 0 全量重放 4 条——
    // 游标恢复：控制图 cursor=1 → 滤除 offset≤1，只提 2/3（不重不漏）
    let (base2, server2, dh2) = spawn_disk_with_handle(dir.path()).await;
    {
        let src = MemStreamSource {
            records: Arc::new(Mutex::new(
                (0..4u64)
                    .map(|i| nt_rec(i, &format!("r{i}")))
                    .collect::<Vec<_>>(),
            )),
            pos: 0,
        };
        let mut ing = StreamIngestor::<DiskDataset>::new("s229", Box::new(src)).unwrap();
        let stats = {
            let g = dh2.read().unwrap();
            let d = g.get(DS).expect("dataset");
            ing.run_batch(d).expect("run_batch phase2")
        };
        assert_eq!(stats.polled, 4, "源侧重放 4 条");
        assert_eq!(stats.committed, 2, "游标滤除已消费段，只净提 2 条");
        assert_eq!(stats.cursor_after, 4, "游标推进到 4");
    }
    // 终态：2（阶段 1）+ 2（阶段 2 净增）= 4，零重放零缺口
    assert_eq!(default_graph_count(&client, &base2).await, 4);
    server2.abort();
    let _ = server2.await;
    drop(dh2);
}

// ============ INT-230 指标端点流计数可见 ============

#[tokio::test]
async fn int230_stream_metrics_visible_on_metrics_endpoint() {
    let (app, _dh) = mem_app_with_handle();
    let base = spawn(app).await;
    let client = reqwest::Client::new();

    // ADR-BY5 四指标面（装配层每提交一批调用一次——本用例直调记账函数
    // 钉版「指标名/标签面/出口可见性」契约；数值语义在 STO 面已锁）
    let stats = StreamBatchStats {
        polled: 5,
        parsed: 4,
        deadlettered: 1,
        committed: 4,
        cursor_after: 41,
    };
    rena_fuseki::observability::record_stream_batch(
        "it230",
        "topicA:0",
        &stats,
        std::time::Duration::from_millis(7),
    );

    let body = client
        .get(format!("{base}/$/metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let line_has = |prefix: &str, frag: &str, tail: &str| -> bool {
        body.lines()
            .any(|l| l.starts_with(prefix) && l.contains(frag) && l.trim_end().ends_with(tail))
    };
    assert!(
        line_has("rena_stream_records_total", "\"it230\"", " 4"),
        "records_total 缺/值异：\n{body}"
    );
    assert!(
        line_has("rena_stream_deadletter_total", "\"it230\"", " 1"),
        "deadletter_total 缺/值异"
    );
    assert!(
        line_has("rena_stream_offset", "topicA:0", " 41"),
        "offset gauge 缺/值异"
    );
    assert!(
        body.lines()
            .any(|l| l.starts_with("rena_stream_batch_commit_ms") && l.contains("\"it230\"")),
        "batch_commit_ms 直方图缺"
    );
}
