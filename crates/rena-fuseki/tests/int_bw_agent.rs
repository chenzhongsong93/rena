//! 批 BW（Agent-KG 协同 v2 骨架，ADR-BW1~BW6）HTTP 行为锁 + **批 BW2
//! 定位处置适配**（ADR-BW2-3/BW2-4——spec
//! `specs/2026-09-04-batchbw2-bx2-positioning-mcp2-design/spec.md`）。
//!
//! INT-213~219 + 218b：会话生命周期（批 BW2 去 turnCount）/ 快照钉扎
//!（disk 钉扎语义 + mem 降级诚实断言）/ ~~append·recall~~〔INT-215 随端面
//! 移除退役——编号墓碑不复用；404 锁 = int_218b〕/ draft·权限 / promote
//! 全流程（**终决型**——直接 approve + modify 400 精确文案）/ reject·边界 /
//! 审计**三写**（urn:rena:oag:audit 图——批 AP ToolCall 面复用；append 审计
//! 随端点移除）。
//!
//! 运行前置（Windows 系统代理环境）：`NO_PROXY=127.0.0.1,localhost cargo
//! test -p rena-fuseki --test int_bw_agent`——common::spawn 内建守卫；
//! disk 用例（INT-214）本地 spawn 前手动同值 set（幂等）。

mod common;

use common::spawn;
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, StorageError, TenantId, WriteTx};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DS: &str = "bw";
/// agent: 词汇（spec §1 ADR-BW1 钉版）
const AGT: &str = "https://rena.dev/agent#";
/// oag: 词汇（批 AP 定版）
const OAG: &str = "https://rena.dev/oag#";
/// 八图记忆布局（spec §1：`urn:rena:agent:{ds}:{kind}`）
const SEMANTIC_G: &str = "urn:rena:agent:bw:semantic";
const TEMPORAL_G: &str = "urn:rena:agent:bw:temporal";
const AGENT_AUDIT_G: &str = "urn:rena:agent:bw:audit";
/// ToolCall 审计图（批 AP ADR-AP3——agent 四写复用同图）
const OAG_AUDIT_G: &str = "urn:rena:oag:audit";

const TURTLE_3: &str = "<urn:t:x1> <urn:t:knows> <urn:t:x2> .\n\
                        <urn:t:x1> <urn:t:knows> <urn:t:x3> .\n\
                        <urn:t:x1> <urn:t:name> \"iron-city\" .";

const TURTLE_2: &str = "<urn:t:y1> <urn:t:knows> <urn:t:y2> .\n\
                        <urn:t:y1> <urn:t:name> \"北镇抚司\" .";

/// 四端点 blocking-pool 回归探针：仅武装后的下一次 begin_write 阻塞；由独立
/// OS 线程定时释放，单线程 Tokio runtime 的心跳增量可辨业务段是否误跑 worker。
#[derive(Default)]
struct WriteBlockProbe {
    armed: AtomicBool,
    entered: AtomicBool,
    release: AtomicBool,
    runtime_ticks: AtomicU64,
}

impl WriteBlockProbe {
    fn arm(self: &Arc<Self>) -> std::thread::JoinHandle<bool> {
        self.runtime_ticks.store(0, Ordering::SeqCst);
        self.entered.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
        let probe = Arc::clone(self);
        std::thread::spawn(move || {
            for _ in 0..2_000 {
                if probe.entered.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                    probe.release.store(true, Ordering::SeqCst);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            probe.release.store(true, Ordering::SeqCst);
            false
        })
    }

    fn block_next_write(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// MemoryDataset 透明装饰器，仅在测试武装时给 begin_write 注入可控阻塞。
struct BlockingDataset {
    inner: MemoryDataset,
    probe: Arc<WriteBlockProbe>,
}

struct BlockingTx(Box<<MemoryDataset as Dataset>::Tx>);

impl WriteTx for BlockingTx {
    fn insert(&mut self, quad: &rena_storage::Quad) -> Result<bool, StorageError> {
        self.0.insert(quad)
    }

    fn remove(&mut self, quad: &rena_storage::Quad) -> Result<bool, StorageError> {
        self.0.remove(quad)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        let BlockingTx(inner) = *self;
        inner.commit()
    }
}

impl Dataset for BlockingDataset {
    type G = <MemoryDataset as Dataset>::G;
    type Tx = BlockingTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        self.inner.default_graph()
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        self.probe.block_next_write();
        self.inner
            .begin_write()
            .map(|tx| Box::new(BlockingTx(tx)) as Box<Self::Tx>)
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

#[derive(Default)]
struct ReadBlockProbe {
    armed: AtomicBool,
    entered: AtomicBool,
    release: AtomicBool,
    runtime_ticks: AtomicU64,
}

impl ReadBlockProbe {
    fn arm(self: &Arc<Self>) -> std::thread::JoinHandle<bool> {
        self.runtime_ticks.store(0, Ordering::SeqCst);
        self.entered.store(false, Ordering::SeqCst);
        self.release.store(false, Ordering::SeqCst);
        self.armed.store(true, Ordering::SeqCst);
        let probe = Arc::clone(self);
        std::thread::spawn(move || {
            for _ in 0..2_000 {
                if probe.entered.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(100));
                    probe.release.store(true, Ordering::SeqCst);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            probe.release.store(true, Ordering::SeqCst);
            false
        })
    }

    fn block_next_scan(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        self.entered.store(true, Ordering::SeqCst);
        while !self.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

struct ReadBlockingGraph {
    inner: <MemoryDataset as Dataset>::G,
    probe: Arc<ReadBlockProbe>,
}

impl Graph for ReadBlockingGraph {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = rena_storage::Quad> + '_> {
        self.probe.block_next_scan();
        self.inner.quads(s, p, o)
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = rena_storage::Quad> + '_> {
        self.probe.block_next_scan();
        self.inner.quads_in_graph(g, s, p, o)
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.inner.named_graphs()
    }

    fn len(&self) -> usize {
        self.inner.len()
    }

    fn snapshot_txid(&self) -> Option<u64> {
        self.inner.snapshot_txid()
    }
}

struct ReadBlockingDataset {
    inner: MemoryDataset,
    probe: Arc<ReadBlockProbe>,
}

impl Dataset for ReadBlockingDataset {
    type G = ReadBlockingGraph;
    type Tx = <MemoryDataset as Dataset>::Tx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        Ok(ReadBlockingGraph {
            inner: self.inner.default_graph()?,
            probe: Arc::clone(&self.probe),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        self.inner.begin_write()
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

/// 装配：AppState 直构 + routes::router（agent_perms 可选注入——INT-216
/// 权限面消费 with_agent_perms builder）
fn agent_app(perms: Option<Arc<rena_oag::permission::AgentPermissions>>) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    )
    .with_agent_perms(perms);
    rena_fuseki::routes::router(st)
}

fn blocking_agent_app() -> (axum::Router, Arc<WriteBlockProbe>, Arc<AtomicU64>) {
    let probe = Arc::new(WriteBlockProbe::default());
    let mut datasets = HashMap::new();
    datasets.insert(
        DS.to_string(),
        BlockingDataset {
            inner: MemoryDataset::new(1),
            probe: Arc::clone(&probe),
        },
    );
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    );
    let data_version = Arc::clone(&st.data_version);
    (rena_fuseki::routes::router(st), probe, data_version)
}

fn read_blocking_agent_app() -> (axum::Router, Arc<ReadBlockProbe>) {
    let probe = Arc::new(ReadBlockProbe::default());
    let mut datasets = HashMap::new();
    datasets.insert(
        DS.to_string(),
        ReadBlockingDataset {
            inner: MemoryDataset::new(1),
            probe: Arc::clone(&probe),
        },
    );
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    );
    (rena_fuseki::routes::router(st), probe)
}

fn two_dataset_agent_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    datasets.insert("other".to_string(), MemoryDataset::new(1));
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    );
    rena_fuseki::routes::router(st)
}

async fn assert_runtime_progress_while_write<F, T>(probe: &Arc<WriteBlockProbe>, request: F) -> T
where
    F: Future<Output = T>,
{
    let releaser = probe.arm();
    let ticking = Arc::new(AtomicBool::new(true));
    let ticker_running = Arc::clone(&ticking);
    let ticker_probe = Arc::clone(probe);
    let ticker = tokio::spawn(async move {
        while ticker_running.load(Ordering::SeqCst) {
            if ticker_probe.entered.load(Ordering::SeqCst)
                && !ticker_probe.release.load(Ordering::SeqCst)
            {
                ticker_probe.runtime_ticks.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let output = tokio::time::timeout(Duration::from_secs(3), request)
        .await
        .expect("端点应在探针释放后完成");
    ticking.store(false, Ordering::SeqCst);
    ticker.await.expect("runtime 心跳任务完成");
    assert!(
        releaser.join().expect("探针释放线程完成"),
        "业务段进入写事务"
    );
    assert!(
        probe.runtime_ticks.load(Ordering::SeqCst) > 0,
        "存储写阻塞期间单线程 Tokio runtime 仍可推进"
    );
    output
}

async fn assert_runtime_progress_while_read<F, T>(probe: &Arc<ReadBlockProbe>, request: F) -> T
where
    F: Future<Output = T>,
{
    let releaser = probe.arm();
    let ticking = Arc::new(AtomicBool::new(true));
    let ticker_running = Arc::clone(&ticking);
    let ticker_probe = Arc::clone(probe);
    let ticker = tokio::spawn(async move {
        while ticker_running.load(Ordering::SeqCst) {
            if ticker_probe.entered.load(Ordering::SeqCst)
                && !ticker_probe.release.load(Ordering::SeqCst)
            {
                ticker_probe.runtime_ticks.fetch_add(1, Ordering::SeqCst);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let output = tokio::time::timeout(Duration::from_secs(3), request)
        .await
        .expect("读端点应在探针释放后完成");
    ticking.store(false, Ordering::SeqCst);
    ticker.await.expect("runtime 心跳任务完成");
    assert!(
        releaser.join().expect("读探针释放线程完成"),
        "读路径进入 Graph 扫描"
    );
    assert!(
        probe.runtime_ticks.load(Ordering::SeqCst) > 0,
        "Graph 扫描阻塞期间单线程 Tokio runtime 仍可推进"
    );
    output
}

/// NO_PROXY 幂等设置（disk 用例本地 spawn 前置——common::spawn 同值）
fn set_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

async fn post_json(client: &reqwest::Client, url: String, body: String) -> (u16, Value) {
    let resp = client
        .post(url)
        .header("Content-Type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, v)
}

async fn get_json(client: &reqwest::Client, url: String) -> (u16, Value) {
    let resp = client.get(url).send().await.unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, v)
}

/// 开会话 → sessionId（断言 201）
async fn open_session(client: &reqwest::Client, base: &str, agent_id: &str) -> String {
    let (code, j) = post_json(
        client,
        format!("{base}/dataset/{DS}/agent/sessions"),
        json!({ "agentId": agent_id }).to_string(),
    )
    .await;
    assert_eq!(code, 201, "会话开启 201：{j}");
    j["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("响应缺 sessionId：{j}"))
        .to_string()
}

/// GSP POST 默认图一笔（外部写通道——会话外的世界演进）
async fn gsp_post_default(client: &reqwest::Client, base: &str, turtle: &str) {
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("Content-Type", "text/turtle")
        .body(turtle.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "GSP 默认图写入失败");
}

/// SELECT COUNT 标量
async fn sparql_count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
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
    assert_eq!(status, 200, "COUNT 查询非 200：{sparql}\n{j}");
    j["results"]["bindings"][0]["n"]["value"]
        .as_str()
        .unwrap_or_else(|| panic!("COUNT 响应缺 n.value：{j}"))
        .parse()
        .unwrap()
}

// 覆盖：测试设计批 BW 段 INT-213（会话生命周期：创建 201 + snapshotVersion
// 数值 → meta 机制五字段〔批 BW2 ADR-BW2-3 摘除 turnCount 语义糖〕→ 外部写
// → refresh 版本推进 → DELETE 204 → GET 404；未知 dataset 404；缺 agentId 400）
#[tokio::test]
async fn int213_session_lifecycle() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    // 未知 dataset → 404
    let resp = client
        .post(format!("{base}/dataset/no-such/agent/sessions"))
        .header("Content-Type", "application/json")
        .body(json!({ "agentId": "a" }).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "未知 dataset 404");
    // 缺 agentId → 400
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions"),
        "{}".to_string(),
    )
    .await;
    assert_eq!(code, 400, "缺 agentId 400");

    // 创建：201 + snapshotVersion 数值
    let sid = open_session(&client, &base, "a1").await;
    let (code, j) = get_json(&client, format!("{base}/dataset/{DS}/agent/sessions/{sid}")).await;
    assert_eq!(code, 200, "GET meta 200");
    assert_eq!(j["agentId"], "a1", "meta agentId：{j}");
    // 批 BW2：turnCount 字段已摘除（机制元数据五字段——缺席即 Null）
    assert!(j.get("turnCount").is_none(), "turnCount 已摘除：{j}");
    let v0 = j["snapshotVersion"].as_u64().expect("snapshotVersion 数值");

    // 外部写一笔 → refresh 版本推进
    gsp_post_default(&client, &base, "<urn:t:s> <urn:t:p> <urn:t:o> .").await;
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/refresh"),
        "{}".to_string(),
    )
    .await;
    assert_eq!(code, 200, "refresh 200：{j}");
    let v1 = j["snapshotVersion"]
        .as_u64()
        .expect("refresh snapshotVersion");
    assert!(v1 > v0, "refresh 后版本推进：{v0} → {v1}");

    // DELETE 204 → GET 404
    let resp = client
        .delete(format!("{base}/dataset/{DS}/agent/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 204, "DELETE 204");
    let (code, _) = get_json(&client, format!("{base}/dataset/{DS}/agent/sessions/{sid}")).await;
    assert_eq!(code, 404, "关闭后 GET 404");
    // 再 DELETE → 404
    let resp = client
        .delete(format!("{base}/dataset/{DS}/agent/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404, "重复 DELETE 404");
}

// 覆盖：测试设计批 BW 段 INT-214（快照钉扎 disk 形态：会话开启 → 外部写
// 主图 → 会话 context 看不到新三元组 → refresh 后看到——DiskGraph 持有即
// 钉住 Arc<Snapshot>，spec ADR-BW3 决策 a）
#[tokio::test]
async fn int214_snapshot_pinning_disk() {
    set_no_proxy();
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("disk dataset open");
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), ds);
    let st = rena_fuseki::state::AppState::with_admin(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
    )
    .with_agent_perms(None);
    let app = rena_fuseki::routes::router(st);
    // 本地 spawn（句柄回收：Windows 下先停 server 再 TempDir 清理——
    // disk_http.rs M-4 时序先例）
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // 会话开启前的既有数据（初始可见）
    gsp_post_default(&client, &base, "<urn:t:a> <urn:t:p> <urn:t:b> .").await;
    let sid = open_session(&client, &base, "pinned").await;
    // 外部写新三元组（会话开启后）
    gsp_post_default(&client, &base, "<urn:t:c> <urn:t:p> <urn:t:d> .").await;

    // 钉扎：context 看不到新三元组
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:c&depth=1"),
    )
    .await;
    assert_eq!(code, 200, "context 200：{j}");
    let nodes = j["nodes"].as_array().expect("nodes 数组");
    assert!(
        !nodes.contains(&json!("<urn:t:d>")),
        "快照钉扎：会话视图不含开启后写入的 urn:t:d：{j}"
    );
    // seed 自身可见（开启前数据在视图内——对照组）
    assert!(
        nodes.contains(&json!("<urn:t:a>")) || nodes.contains(&json!("<urn:t:c>")),
        "seed 节点在结果内（BFS 起点）：{j}"
    );

    // refresh → 版本推进 + 新三元组可见
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/refresh"),
        "{}".to_string(),
    )
    .await;
    assert_eq!(code, 200);
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:c&depth=1"),
    )
    .await;
    assert_eq!(code, 200);
    assert!(
        j["nodes"].as_array().unwrap().contains(&json!("<urn:t:d>")),
        "refresh 后新三元组可见：{j}"
    );

    // 句柄回收先于 TempDir drop（Windows）
    server.abort();
    let _ = server.await;
}

// 覆盖：测试设计批 BW 段 INT-214 mem 降级形态（诚实断言：不崩 + refresh
// 版本推进——MemoryDataset 无 MVCC 快照钉扎〔共享 Store 写入即时可见为
// 合法态〕，钉扎语义仅 disk 原生成立，spec ADR-BW3 标注）
#[tokio::test]
async fn int214_memory_form_degraded() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    gsp_post_default(&client, &base, "<urn:t:a> <urn:t:p> <urn:t:b> .").await;
    let sid = open_session(&client, &base, "mem-agent").await;
    gsp_post_default(&client, &base, "<urn:t:c> <urn:t:p> <urn:t:d> .").await;
    // 不 500（降级不崩——写入是否可见不作断言）
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:c&depth=1"),
    )
    .await;
    assert_eq!(code, 200, "mem 形态 context 不 500：{j}");
    // refresh 版本推进（commit_epoch 记录面）
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/sessions/{sid}/refresh"),
        "{}".to_string(),
    )
    .await;
    assert_eq!(code, 200);
    assert!(
        j["snapshotVersion"].as_u64().is_some(),
        "mem 形态版本号呈现：{j}"
    );
}

// INT-215（append/recall HTTP 面）**批 BW2 随端点移除退役**（ADR-BW2-3：
// 语义端面迁 rena-agent-sdk 库层面——SSOT 编号墓碑，不复用；语义面覆盖
// 随迁 rena-agent-sdk/tests/sdk_memory.rs AGSDK-001~005）。移除后路由面
// 404 锁见 int_218b_removed_endpoints_404。

// 覆盖：测试设计批 BW 段 INT-216（draft + 权限：图 IRI 布局含
// :draft:{agentId}:{commandId} + count + 幂等；显式授予仅 ReadMemory 的
// perms 挂载后 draft → 403；他人 agentId draft 布局 submit → 400/403；
// 会话不存在 404 / turtle 坏 400）
#[tokio::test]
async fn int216_draft_and_permissions() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "agent1").await;

    // draft 3 条：201 + 图 IRI 布局 + count
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c1", "turtle": TURTLE_3 }).to_string(),
    )
    .await;
    assert_eq!(code, 201, "draft 201：{j}");
    let dg = j["draftGraph"].as_str().expect("draftGraph");
    assert!(
        dg.contains(":draft:agent1:c1"),
        "draft 图 IRI 含 :draft:{{agentId}}:{{commandId}} 布局：{dg}"
    );
    assert_eq!(j["count"], 3, "count=3：{j}");

    // 幂等：同 commandId 重复 upsert count 仍 3
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c1", "turtle": TURTLE_3 }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    assert_eq!(j["count"], 3, "幂等 insert——重复 upsert count 仍 3：{j}");

    // 他人 agentId 的 draft 布局 submit（owner 校验拒）
    let evil = format!("urn:rena:agent:{DS}:draft:agent2:c9");
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({ "sessionId": sid, "draftGraph": evil, "summary": "越权提交" }).to_string(),
    )
    .await;
    assert!(
        code == 400 || code == 403,
        "他人 agentId draft 布局 submit 拒（400/403，收到 {code}）：{j}"
    );

    // 会话不存在 → 404；turtle 坏 → 400
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": "no-such", "commandId": "c", "turtle": TURTLE_3 }).to_string(),
    )
    .await;
    assert_eq!(code, 404, "未知会话 draft 404");
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c-bad", "turtle": "not turtle {" }).to_string(),
    )
    .await;
    assert_eq!(code, 400, "turtle 解析失败 400");

    // —— 权限面：显式授予空集（agent1=ReadMemory 仅读）→ draft 403 ——
    let perms = rena_oag::permission::parse_permissions("agent1=ReadMemory").expect("perms 解析");
    let base2 = spawn(agent_app(Some(Arc::new(perms)))).await;
    let sid2 = open_session(&client, &base2, "agent1").await;
    let (code, j) = post_json(
        &client,
        format!("{base2}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid2, "commandId": "c1", "turtle": TURTLE_3 }).to_string(),
    )
    .await;
    assert_eq!(
        code, 403,
        "WriteDraft 未授予（显式授予即全量替代基线）→ 403：{j}"
    );
}

// 覆盖：测试设计批 BW 段 INT-217（promote 全流程——批 BW2 ADR-BW2-4 终决型：
// draft 3 条 → submit pending + 列表含之 → review **直接 approve**
//（annotate 默认 true）→ state=executed + tripleCount=3 → semantic 图 3 条
// 与 draft 全等 + temporal 图 3 条 recordedAt → 再 review 409；**modify
// decision → 400 精确文案指认**「打回修改 = reject + 修改 draft + 重新
// submit」）
#[tokio::test]
async fn int217_promote_full_flow() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "a4").await;

    // draft 3 条 → submit
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c217", "turtle": TURTLE_3 }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    let dg = j["draftGraph"].as_str().unwrap().to_string();
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({ "sessionId": sid, "draftGraph": dg, "summary": "首批世界知识" }).to_string(),
    )
    .await;
    assert_eq!(code, 201, "submit 201：{j}");
    assert_eq!(
        j["state"].as_str().unwrap().to_lowercase(),
        "pending",
        "submit 后 pending：{j}"
    );
    let pid = j["proposalId"].as_str().unwrap().to_string();

    // pending 列表含之（批 BW2：modifyCount 呈现字段已摘除）
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=pending"),
    )
    .await;
    assert_eq!(code, 200);
    let props = j["proposals"].as_array().unwrap().clone();
    let me = props
        .iter()
        .find(|p| p["proposalId"] == pid.as_str())
        .unwrap_or_else(|| panic!("pending 列表含新提案：{j}"));
    assert!(
        me.get("modifyCount").is_none(),
        "modifyCount 呈现字段随 Modify 摘除退役：{me}"
    );
    assert_eq!(me["tripleCount"], 3, "初始 tripleCount=3");

    // 批 BW2（ADR-BW2-4）：modify decision → 400 + 精确文案指认
    let resp = client
        .post(format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"))
        .header("Content-Type", "application/json")
        .body(
            json!({
                "decision": "modify",
                "removeTurtle": "<urn:t:x1> <urn:t:knows> <urn:t:x3> ."
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    let code = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    assert_eq!(code, 400, "modify decision 400：{text}");
    assert!(
        text.contains("modify 已移除：打回修改 = reject + 修改 draft + 重新 submit"),
        "400 文案精确指认应用侧等价模式：{text}"
    );
    // 400 不改状态：proposal 仍 pending
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=pending"),
    )
    .await;
    assert_eq!(code, 200);
    assert!(
        j["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["proposalId"] == pid.as_str()),
        "modify 400 后仍 pending：{j}"
    );

    // review approve（annotate 缺省 true）→ executed + tripleCount=3
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "approve" }).to_string(),
    )
    .await;
    assert_eq!(code, 200, "approve 200：{j}");
    assert_eq!(
        j["state"].as_str().unwrap().to_lowercase(),
        "executed",
        "approve 后 executed：{j}"
    );
    assert_eq!(j["tripleCount"], 3, "提交 tripleCount=3：{j}");

    // semantic 图：3 条且与 draft 逐条全等
    let n = sparql_count(
        &client,
        &base,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_G}> {{ ?s ?p ?o }} }}"),
    )
    .await;
    assert_eq!(n, 3, "semantic 图恰 3 条");
    let one = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_G}> {{ <urn:t:x1> <urn:t:knows> <urn:t:x2> }} }}"
        ),
    )
    .await;
    assert_eq!(one, 1, "三元组①在 semantic");
    let name = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_G}> {{ <urn:t:x1> <urn:t:name> \"iron-city\" }} }}"
        ),
    )
    .await;
    assert_eq!(name, 1, "三元组②在 semantic");
    let third = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_G}> {{ <urn:t:x1> <urn:t:knows> <urn:t:x3> }} }}"
        ),
    )
    .await;
    assert_eq!(third, 1, "三元组③在 semantic");

    // temporal 图：3 条 recordedAt（annotate 默认 true）
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{TEMPORAL_G}> {{ ?s <{AGT}recordedAt> ?t }} }}"
        ),
    )
    .await;
    assert_eq!(n, 3, "temporal 图 3 条 recordedAt：{n}");

    // 再 review → 409（幂等拒——已决）
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "approve" }).to_string(),
    )
    .await;
    assert_eq!(code, 409, "已决 proposal 再 review 409");
    // pending 列表不再含之
    let (_, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=pending"),
    )
    .await;
    assert!(
        !j["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["proposalId"] == pid.as_str()),
        "executed 后不在 pending 列表：{j}"
    );
}

// 覆盖：测试设计批 BW 段 INT-218（reject + 边界：reject 状态+reason 落
// audit 图、semantic 图零变化；空 draft submit 400；未知 proposal 404；
// depth>3 400；reject 缺 reason 400）
#[tokio::test]
async fn int218_reject_and_boundaries() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "a5").await;

    // 新 draft 2 条 → submit
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c218", "turtle": TURTLE_2 }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    let dg = j["draftGraph"].as_str().unwrap().to_string();
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({ "sessionId": sid, "draftGraph": dg, "summary": "待审" }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    let pid = j["proposalId"].as_str().unwrap().to_string();

    // review reject（reason）→ 200 rejected
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "reject", "reason": "数据来源不可靠" }).to_string(),
    )
    .await;
    assert_eq!(code, 200, "reject 200：{j}");
    assert_eq!(
        j["state"].as_str().unwrap().to_lowercase(),
        "rejected",
        "reject 后 rejected：{j}"
    );

    // proposals?state=all：状态 rejected + reason quad 在 audit 图
    let (code, j) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals?state=all"),
    )
    .await;
    assert_eq!(code, 200);
    let me = j["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["proposalId"] == pid.as_str())
        .unwrap_or_else(|| panic!("all 列表含已决提案：{j}"));
    assert_eq!(
        me["state"].as_str().unwrap().to_lowercase(),
        "rejected",
        "列表状态 rejected：{me}"
    );
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{AGENT_AUDIT_G}> {{ <{pid}> <{AGT}rejectReason> \"数据来源不可靠\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 1, "rejectReason quad 落 audit 图");

    // semantic 图零变化（reject 不提交数据）
    let n = sparql_count(
        &client,
        &base,
        &format!("SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{SEMANTIC_G}> {{ ?s ?p ?o }} }}"),
    )
    .await;
    assert_eq!(n, 0, "reject 后 semantic 图零变化");

    // 空 draft submit → 400（新 commandId 从未写入，直接 submit）
    let empty = format!("urn:rena:agent:{DS}:draft:a5:c-empty");
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({ "sessionId": sid, "draftGraph": empty, "summary": "空" }).to_string(),
    )
    .await;
    assert_eq!(code, 400, "空 draft submit 400");

    // 未知 proposal review → 404
    let unknown = "urn:rena:agent:proposal:1-424242";
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{unknown}/review"),
        json!({ "decision": "approve" }).to_string(),
    )
    .await;
    assert_eq!(code, 404, "未知 proposal 404");

    // context depth=4 → 400（缺省 depth=1 合法 200）
    let (code, _) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:a&depth=4"),
    )
    .await;
    assert_eq!(code, 400, "depth>3 400");
    let (code, _) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:a&depth=3"),
    )
    .await;
    assert_eq!(code, 200, "depth=3 合法");
    // seed 非法 IRI → 400
    let (code, _) = get_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=not-an-iri"),
    )
    .await;
    assert_eq!(code, 400, "seed 非法 IRI 400");

    // reject 缺 reason → 400；已决再 review → 409
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "reject" }).to_string(),
    )
    .await;
    assert_eq!(code, 400, "reject 缺 reason 400");
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "approve" }).to_string(),
    )
    .await;
    assert_eq!(code, 409, "已决再 review 409");
}

// 覆盖：批 BW2（ADR-BW2-3）端面收缩锁——INT-215 退役编号的 404 行为面：
// POST /agent/memory/append 与 /agent/memory/recall 对已知 dataset 返回
// 404（路由摘除 → axum 无匹配；append/recall 语义面迁 rena-agent-sdk）
#[tokio::test]
async fn int_218b_removed_endpoints_404() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "a218b").await;
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/append"),
        json!({ "sessionId": sid, "observation": "端面已移除" }).to_string(),
    )
    .await;
    assert_eq!(code, 404, "POST /agent/memory/append 已移除 → 404");
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/recall"),
        json!({ "sessionId": sid }).to_string(),
    )
    .await;
    assert_eq!(code, 404, "POST /agent/memory/recall 已移除 → 404");
}

// 覆盖：测试设计批 BW 段 INT-213/216/217/219（终审阻断#3 回归：refresh、
// draft、promote-submit、proposal-review 的同步存储写/OAG 审计整体在 blocking
// pool；单线程 runtime 在写事务阻塞窗口仍推进；响应与 data_version touch 不变）
#[tokio::test(flavor = "current_thread")]
async fn int219b_agent_writes_use_blocking_pool() {
    let (app, probe, data_version) = blocking_agent_app();
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "blocking-agent").await;
    // 慢 open 提交期间，既有 session GET 不得被会话表写锁阻塞。
    let releaser = probe.arm();
    let base_open = base.clone();
    let client_open = client.clone();
    let open_task =
        tokio::spawn(
            async move { open_session(&client_open, &base_open, "blocking-agent-2").await },
        );
    for _ in 0..100 {
        if probe.entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(probe.entered.load(Ordering::SeqCst), "第二个 open 进入慢写");
    let (status, _) = tokio::time::timeout(
        Duration::from_millis(50),
        get_json(&client, format!("{base}/dataset/{DS}/agent/sessions/{sid}")),
    )
    .await
    .expect("慢 open 不得阻塞既有 session GET");
    assert_eq!(status, 200);
    assert!(releaser.join().expect("open releaser"));
    let _ = open_task.await.expect("second open task");
    let initial_version = data_version.load(Ordering::SeqCst);

    let (code, refreshed) = assert_runtime_progress_while_write(
        &probe,
        post_json(
            &client,
            format!("{base}/dataset/{DS}/agent/sessions/{sid}/refresh"),
            "{}".to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "refresh 仍正常：{refreshed}");
    assert!(refreshed["snapshotVersion"].as_u64().is_some());
    assert_eq!(
        data_version.load(Ordering::SeqCst),
        initial_version,
        "refresh 不触发统计缓存 touch"
    );

    let (code, drafted) = assert_runtime_progress_while_write(
        &probe,
        post_json(
            &client,
            format!("{base}/dataset/{DS}/agent/memory/draft"),
            json!({
                "sessionId": sid,
                "commandId": "blocking-c1",
                "turtle": TURTLE_2,
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "draft 仍正常：{drafted}");
    assert_eq!(drafted["count"], 2);
    assert_eq!(
        data_version.load(Ordering::SeqCst),
        initial_version + 1,
        "draft 成功恰 touch 一次"
    );
    let draft_graph = drafted["draftGraph"].as_str().unwrap().to_string();

    let (code, submitted) = assert_runtime_progress_while_write(
        &probe,
        post_json(
            &client,
            format!("{base}/dataset/{DS}/agent/promote"),
            json!({
                "sessionId": sid,
                "draftGraph": draft_graph,
                "summary": "blocking-pool regression",
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(code, 201, "promote submit 仍正常：{submitted}");
    assert_eq!(submitted["state"], "pending");
    assert_eq!(
        data_version.load(Ordering::SeqCst),
        initial_version + 1,
        "promote submit 保持不 touch"
    );
    let proposal_id = submitted["proposalId"].as_str().unwrap().to_string();

    let (code, reviewed) = assert_runtime_progress_while_write(
        &probe,
        post_json(
            &client,
            format!("{base}/dataset/{DS}/agent/proposals/{proposal_id}/review"),
            json!({ "decision": "approve" }).to_string(),
        ),
    )
    .await;
    assert_eq!(code, 200, "proposal review 仍正常：{reviewed}");
    assert_eq!(reviewed["state"], "Executed");
    assert_eq!(reviewed["tripleCount"], 2);
    assert_eq!(
        data_version.load(Ordering::SeqCst),
        initial_version + 2,
        "review 成功恰再 touch 一次"
    );

    for tool in [
        "agent-draft",
        "agent-promote-submit",
        "agent-promote-review",
    ] {
        let count = sparql_count(
            &client,
            &base,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ ?c <{OAG}tool> \"{tool}\" }} }}"
            ),
        )
        .await;
        assert_eq!(count, 1, "tool={tool} OAG 审计随业务完成");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn int219c_agent_read_scans_use_blocking_pool() {
    let (app, probe) = read_blocking_agent_app();
    let base = spawn(app).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "read-blocking-agent").await;

    let (code, context) = assert_runtime_progress_while_read(
        &probe,
        get_json(
            &client,
            format!(
                "{base}/dataset/{DS}/agent/memory/context?sessionId={sid}&seed=urn:t:seed&depth=1"
            ),
        ),
    )
    .await;
    assert_eq!(code, 200, "context 扫描仍正常：{context}");

    let (code, proposals) = assert_runtime_progress_while_read(
        &probe,
        get_json(
            &client,
            format!("{base}/dataset/{DS}/agent/proposals?state=all"),
        ),
    )
    .await;
    assert_eq!(code, 200, "proposals 扫描仍正常：{proposals}");
}

#[tokio::test]
async fn int219d_session_ids_are_dataset_scoped() {
    let base = spawn(two_dataset_agent_app()).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "scoped-agent").await;

    let (code, _) = get_json(
        &client,
        format!("{base}/dataset/other/agent/sessions/{sid}"),
    )
    .await;
    assert_eq!(code, 400, "跨库 GET session 必须拒绝");

    for path in ["refresh", "resume"] {
        let (code, _) = post_json(
            &client,
            format!("{base}/dataset/other/agent/sessions/{sid}/{path}"),
            "{}".to_string(),
        )
        .await;
        assert_eq!(code, 400, "跨库 {path} 必须拒绝");
    }

    let response = client
        .delete(format!("{base}/dataset/other/agent/sessions/{sid}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400, "跨库 close 必须拒绝");

    let (code, _) = get_json(
        &client,
        format!(
            "{base}/dataset/other/agent/memory/context?sessionId={sid}&seed=urn:t:seed&depth=1"
        ),
    )
    .await;
    assert_eq!(code, 400, "跨库 context 必须拒绝");

    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/other/agent/memory/draft"),
        json!({
            "sessionId": sid,
            "commandId": "cross-dataset",
            "turtle": TURTLE_2,
        })
        .to_string(),
    )
    .await;
    assert_eq!(code, 400, "跨库 draft 必须拒绝");

    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/other/agent/promote"),
        json!({
            "sessionId": sid,
            "draftGraph": "urn:rena:agent:other:draft:scoped-agent:cross-dataset",
        })
        .to_string(),
    )
    .await;
    assert_eq!(code, 400, "跨库 promote 必须拒绝");

    let (code, _) = get_json(&client, format!("{base}/dataset/{DS}/agent/sessions/{sid}")).await;
    assert_eq!(code, 200, "跨库拒绝不得关闭原库会话");
}

// 覆盖：测试设计批 BW 段 INT-219（审计**三写**——批 BW2 ADR-BW2-3：
// draft/promote-submit/promote-review 各留 ToolCall 记录〔append 审计随
// 端点移除〕——urn:rena:oag:audit 图，tool 名钉版）
#[tokio::test]
async fn int219_audit_three_writes() {
    let base = spawn(agent_app(None)).await;
    let client = reqwest::Client::new();
    let sid = open_session(&client, &base, "a6").await;

    // 三写全链：draft → submit → review
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/memory/draft"),
        json!({ "sessionId": sid, "commandId": "c219", "turtle": TURTLE_2 }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    let dg = j["draftGraph"].as_str().unwrap().to_string();
    let (code, j) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/promote"),
        json!({ "sessionId": sid, "draftGraph": dg, "summary": "审计" }).to_string(),
    )
    .await;
    assert_eq!(code, 201);
    let pid = j["proposalId"].as_str().unwrap().to_string();
    let (code, _) = post_json(
        &client,
        format!("{base}/dataset/{DS}/agent/proposals/{pid}/review"),
        json!({ "decision": "reject", "reason": "演练" }).to_string(),
    )
    .await;
    assert_eq!(code, 200);

    // 审计断言：三 tool 名各 ≥1 条（urn:rena:oag:audit——批 AP ToolCall 面）
    for tool in [
        "agent-draft",
        "agent-promote-submit",
        "agent-promote-review",
    ] {
        let n = sparql_count(
            &client,
            &base,
            &format!(
                "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ ?c <{OAG}tool> \"{tool}\" }} }}"
            ),
        )
        .await;
        assert!(n >= 1, "tool={tool} 审计 ≥1 条（实际 {n}）");
    }
    // 批 BW2 负向锁：agent-append 审计面随端点移除——零条
    let n = sparql_count(
        &client,
        &base,
        &format!(
            "SELECT (COUNT(*) AS ?n) WHERE {{ GRAPH <{OAG_AUDIT_G}> {{ ?c <{OAG}tool> \"agent-append\" }} }}"
        ),
    )
    .await;
    assert_eq!(n, 0, "agent-append 审计随端点移除——零条");
}
