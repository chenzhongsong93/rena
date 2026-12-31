//! 批 AV（OWL RL 生产装配 + explain 端点，ADR-AV1~AV3）行为锁：
//! 请求作用域临时 session + DerivedState 侧表装配 + update 物化 hook 接线
//! + explain 端点 + 漂移自愈 + 未启用对照。INT-171~175。

mod common;

use common::spawn;
use rena_fuseki::state::{AppState, ReasonerConfig};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, TenantId, WriteTx};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const DS: &str = "d";

struct FailNthCommitDataset {
    inner: MemoryDataset,
    commits: Arc<AtomicUsize>,
    fail_at: usize,
}

struct FailNthCommitTx {
    inner: Box<<MemoryDataset as Dataset>::Tx>,
    commits: Arc<AtomicUsize>,
    fail_at: usize,
}

impl WriteTx for FailNthCommitTx {
    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.inner.insert(quad)
    }

    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        self.inner.remove(quad)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        let FailNthCommitTx {
            inner,
            commits,
            fail_at,
        } = *self;
        let attempt = commits.fetch_add(1, Ordering::SeqCst) + 1;
        if attempt == fail_at {
            return Err(StorageError::Corruption(format!(
                "injected commit failure #{attempt}"
            )));
        }
        inner.commit()
    }
}

impl Dataset for FailNthCommitDataset {
    type G = <MemoryDataset as Dataset>::G;
    type Tx = FailNthCommitTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        self.inner.default_graph()
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Ok(Box::new(FailNthCommitTx {
            inner: self.inner.begin_write()?,
            commits: Arc::clone(&self.commits),
            fail_at: self.fail_at,
        }))
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

struct DelayedCheckpointDataset {
    inner: MemoryDataset,
    delay_next: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
    release: Arc<AtomicBool>,
}

impl Dataset for DelayedCheckpointDataset {
    type G = <MemoryDataset as Dataset>::G;
    type Tx = <MemoryDataset as Dataset>::Tx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        self.inner.default_graph()
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        self.inner.begin_write()
    }

    fn maybe_checkpoint(&self) -> Result<(), String> {
        if self.delay_next.swap(false, Ordering::SeqCst) {
            self.entered.store(true, Ordering::SeqCst);
            while !self.release.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
}

fn reasoning_app(cfg: ReasonerConfig) -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router_full_with_reasoning(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(cfg),
        0,
        0,
        0,
        None,
    )
}

fn plain_app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router_full_with_reasoning(
        datasets,
        Vec::new(),
        HashSet::new(),
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        0,
        0,
        0,
        None,
    )
}

async fn update(client: &reqwest::Client, base: &str, body: &str) -> reqwest::StatusCode {
    client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("content-type", "application/sparql-update")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
        .status()
}

async fn count(client: &reqwest::Client, base: &str, sparql: &str) -> i64 {
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("content-type", "application/sparql-query")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body = resp.text().await.unwrap();
    // sparql-results+json 的 COUNT 绑定抽取："value": "N"（pretty JSON 多行）
    let i = body.find("\"value\"").expect("value 键");
    let tail = &body[i..];
    let colon = tail.find(':').expect("冒号");
    let rest = &tail[colon + 1..];
    let o1 = rest.find('"').expect("开引号") + 1;
    let o2 = o1 + rest[o1..].find('"').expect("闭引号");
    rest[o1..o2].parse().unwrap()
}

async fn explain(client: &reqwest::Client, base: &str, qs: &str) -> (reqwest::StatusCode, String) {
    let resp = client
        .get(format!("{base}/dataset/{DS}/explain?{qs}"))
        .send()
        .await
        .unwrap();
    let sc = resp.status();
    (sc, resp.text().await.unwrap())
}

// ---------------------------------------------------------------------------
// INT-171：update 物化全链——写入 subClassOf 链 → SELECT 见传递派生 +
// 二次写增量（侧表 restore 路径）+ 删除级联回收
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int171_update_materialization_e2e() {
    let base = spawn(reasoning_app(ReasonerConfig::OwlRl)).await;
    let client = reqwest::Client::new();
    // 首写：c1⊑c2, c2⊑c3 → 物化闭包含 c1⊑c3（scm-sco 传递）
    let sc = update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/c1> rdfs:subClassOf <http://ex/c2> . \
                       <http://ex/c2> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NO_CONTENT);
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(n, 1, "传递派生可见（scm-sco）");
    // 二次写：增量路径（侧表 restore + 纯插入增量）
    let sc = update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/c3> rdfs:subClassOf <http://ex/c4> }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NO_CONTENT);
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c4> }",
    )
    .await;
    assert_eq!(n, 1, "增量后传递闭包可见");
    // 删除级联：删 c2⊑c3 → c1⊑c3 失去支撑回收
    let sc = update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         DELETE DATA { <http://ex/c2> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NO_CONTENT);
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(n, 0, "删除级联回收（DRed）");
}

// ---------------------------------------------------------------------------
// INT-172：explain 端点——派生 quad → Turtle proof 输出（derivedBy/basedOn）；
// 断言 quad → 404
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int172_explain_endpoint() {
    let base = spawn(reasoning_app(ReasonerConfig::OwlRl)).await;
    let client = reqwest::Client::new();
    update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/c1> rdfs:subClassOf <http://ex/c2> . \
                       <http://ex/c2> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    // 派生 quad 的证明链（c1⊑c3 = scm-sco〔c1⊑c2, c2⊑c3〕）
    let (sc, body) = explain(
        &client,
        &base,
        "s=%3Chttp%3A%2F%2Fex%2Fc1%3E&p=%3Chttp%3A%2F%2Fwww.w3.org%2F2000%2F01%2Frdf-schema%23subClassOf%3E&o=%3Chttp%3A%2F%2Fex%2Fc3%3E",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::OK, "explain 应 200：{body}");
    assert!(
        body.contains("derivedBy") && body.contains("urn:rena:rule:scm-sco"),
        "证明含规则 IRI：{body}"
    );
    assert!(body.contains("basedOn"), "证明含前提边：{body}");
    // 断言 quad → 404（非派生）
    let (sc, body) = explain(
        &client,
        &base,
        "s=%3Chttp%3A%2F%2Fex%2Fc1%3E&p=%3Chttp%3A%2F%2Fwww.w3.org%2F2000%2F01%2Frdf-schema%23subClassOf%3E&o=%3Chttp%3A%2F%2Fex%2Fc2%3E",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NOT_FOUND, "断言 quad 404：{body}");
}

// ---------------------------------------------------------------------------
// INT-173：未启用对照——无 reasoner 时 update 行为逐字现状 + explain 404
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int173_disabled_zero_change() {
    let base = spawn(plain_app()).await;
    let client = reqwest::Client::new();
    let sc = update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/c1> rdfs:subClassOf <http://ex/c2> . \
                       <http://ex/c2> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NO_CONTENT);
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    assert_eq!(n, 0, "未启用 = 无物化");
    let (sc, _) = explain(
        &client,
        &base,
        "s=%3Chttp%3A%2F%2Fex%2Fc1%3E&p=%3Chttp%3A%2F%2Fex%2Fc2%3E&o=%3Chttp%3A%2F%2Fex%2Fc3%3E",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::NOT_FOUND, "未启用 explain 404");
}

// ---------------------------------------------------------------------------
// INT-174：漂移自愈——GSP 写入（不经 hook）后 update 触发重算（派生面收敛）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int174_gsp_immediate_materialization() {
    let base = spawn(reasoning_app(ReasonerConfig::OwlRl)).await;
    let client = reqwest::Client::new();
    update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/c1> rdfs:subClassOf <http://ex/c2> . \
                       <http://ex/c2> rdfs:subClassOf <http://ex/c3> }",
    )
    .await;
    // GSP 写入 c3⊑c4（不经 hook——已知边界：派生面滞后）
    let resp = client
        .post(format!("{base}/dataset/{DS}/data?default"))
        .header("content-type", "text/turtle")
        .body(
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n<http://ex/c3> rdfs:subClassOf <http://ex/c4> .\n"
                .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "GSP 写入应成功");
    // 批 AX 翻转：GSP 写即时物化（全写面 hook 统一后滞后窗口消除）
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c4> }",
    )
    .await;
    assert_eq!(n, 1, "GSP 写后即时物化（批 AX 收口）");
    // 下一次 update：漂移哨兵（synced_size ≠ 图规模）触发全量重算自愈
    update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         INSERT DATA { <http://ex/d1> rdfs:subClassOf <http://ex/d2> }",
    )
    .await;
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/c1> rdfs:subClassOf <http://ex/c4> }",
    )
    .await;
    assert_eq!(n, 1, "update 触发漂移自愈（重算收敛）");
}

// ---------------------------------------------------------------------------
// INT-175：RDFS 档 + 侧表跨请求持久（增量路径与旧派生保持）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int175_rdfs_profile_and_persistence() {
    let base = spawn(reasoning_app(ReasonerConfig::Rdfs)).await;
    let client = reqwest::Client::new();
    update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
         PREFIX ex: <http://ex/> \
         INSERT DATA { ex:Dog rdfs:subClassOf ex:Animal . ex:rex rdf:type ex:Dog }",
    )
    .await;
    // rdfs 档（cax-sco 在 15 条子集内）：rex a Animal 派生可见
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/rex> a <http://ex/Animal> }",
    )
    .await;
    assert_eq!(n, 1, "rdfs 档 cax-sco 派生可见");
    // 侧表跨请求持久：第二写走增量（restore 命中——非首次全量）
    update(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
         PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
         PREFIX ex: <http://ex/> \
         INSERT DATA { ex:Cat rdfs:subClassOf ex:Animal . ex:mia rdf:type ex:Cat }",
    )
    .await;
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/mia> a <http://ex/Animal> }",
    )
    .await;
    assert_eq!(n, 1, "增量写后新派生可见");
    // 旧派生仍在（侧表 restore 正确——未丢标记）
    let n = count(
        &client,
        &base,
        "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> SELECT (COUNT(*) AS ?n) WHERE { <http://ex/rex> a <http://ex/Animal> }",
    )
    .await;
    assert_eq!(n, 1, "旧派生保持");
}

#[tokio::test]
async fn cc_failed_second_operation_publishes_only_committed_reasoning_state() {
    let mut datasets = HashMap::new();
    datasets.insert(
        DS.to_string(),
        FailNthCommitDataset {
            inner: MemoryDataset::new(1),
            commits: Arc::new(AtomicUsize::new(0)),
            fail_at: 2,
        },
    );
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_reasoner(Some(ReasonerConfig::Rdfs));
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/dataset/{DS}/update"))
        .header("content-type", "application/sparql-update")
        .body(
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
             PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
             INSERT DATA { <urn:cc:A> rdfs:subClassOf <urn:cc:B> . \
                           <urn:cc:x> rdf:type <urn:cc:A> } ; \
             INSERT DATA { <urn:cc:C> rdfs:subClassOf <urn:cc:D> . \
                           <urn:cc:y> rdf:type <urn:cc:C> }",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );

    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:cc:x> a <urn:cc:B> }",
        )
        .await,
        1,
        "首 operation 原始事实与派生已提交"
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:cc:y> a <urn:cc:D> }",
        )
        .await,
        0,
        "第二 operation commit 失败须整操作回滚"
    );
    let dataset = st.datasets.read().unwrap().get(DS).cloned().unwrap();
    let graph = dataset.default_graph().unwrap();
    let state = st
        .reasoner_states
        .read()
        .unwrap()
        .get(DS)
        .cloned()
        .expect("首 operation 的 DerivedState 必须发布");
    assert_eq!(state.committed_size, graph.len(), "侧表只对应已提交图");
    assert!(
        state.derived.contains(&Quad::triple(
            Term::NamedNode(NamedNode::new("urn:cc:x")),
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            Term::NamedNode(NamedNode::new("urn:cc:B")),
        )),
        "首 operation 派生标记保留"
    );
    assert!(
        !state.derived.contains(&Quad::triple(
            Term::NamedNode(NamedNode::new("urn:cc:y")),
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            Term::NamedNode(NamedNode::new("urn:cc:D")),
        )),
        "未提交 operation 的临时派生状态不得发布"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cc_concurrent_updates_serialize_reasoning_state_until_publish() {
    let delay_next = Arc::new(AtomicBool::new(true));
    let entered = Arc::new(AtomicBool::new(false));
    let release = Arc::new(AtomicBool::new(false));
    let mut datasets = HashMap::new();
    datasets.insert(
        DS.to_string(),
        DelayedCheckpointDataset {
            inner: MemoryDataset::new(1),
            delay_next: Arc::clone(&delay_next),
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        },
    );
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_reasoner(Some(ReasonerConfig::Rdfs));
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();
    let a = {
        let client = client.clone();
        let base = base.clone();
        tokio::spawn(async move {
            update(
                &client,
                &base,
                "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
                 PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                 INSERT DATA { <urn:cc:A1> rdfs:subClassOf <urn:cc:B1> . \
                               <urn:cc:x1> rdf:type <urn:cc:A1> }",
            )
            .await
        })
    };
    for _ in 0..2_000 {
        if entered.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert!(
        entered.load(Ordering::SeqCst),
        "A 已 commit 并阻塞在 publish 前 checkpoint"
    );

    let b = {
        let client = client.clone();
        let base = base.clone();
        tokio::spawn(async move {
            update(
                &client,
                &base,
                "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
                 PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
                 INSERT DATA { <urn:cc:A2> rdfs:subClassOf <urn:cc:B2> . \
                               <urn:cc:x2> rdf:type <urn:cc:A2> }",
            )
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dataset = st.datasets.read().unwrap().get(DS).cloned().unwrap();
    assert_eq!(
        dataset.committed_version(),
        Some(1),
        "A 未发布前 B 必须被推理门阻挡，不能先 commit"
    );
    release.store(true, Ordering::SeqCst);
    assert_eq!(a.await.unwrap(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(b.await.unwrap(), reqwest::StatusCode::NO_CONTENT);

    for (subject, class) in [("urn:cc:x1", "urn:cc:B1"), ("urn:cc:x2", "urn:cc:B2")] {
        assert_eq!(
            count(
                &client,
                &base,
                &format!("SELECT (COUNT(*) AS ?n) WHERE {{ <{subject}> a <{class}> }}"),
            )
            .await,
            1,
            "并发终态须含 {subject} a {class}"
        );
    }
    let graph = dataset.default_graph().unwrap();
    let state = st.reasoner_states.read().unwrap().get(DS).cloned().unwrap();
    assert_eq!(
        state.committed_size,
        graph.len(),
        "最终侧表与双方提交后的图同代"
    );
}

#[tokio::test]
async fn cc_same_count_external_replace_forces_conservative_resync() {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_reasoner(Some(ReasonerConfig::Rdfs));
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();
    assert_eq!(
        update(
            &client,
            &base,
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
             PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> \
             INSERT DATA { <urn:cc:A> rdfs:subClassOf <urn:cc:B> . \
                           <urn:cc:x> rdf:type <urn:cc:A> }",
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );

    let dataset = st.datasets.read().unwrap().get(DS).cloned().unwrap();
    let rdf_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let mut tx = dataset.begin_write().unwrap();
    tx.remove(&Quad::triple(
        Term::NamedNode(NamedNode::new("urn:cc:x")),
        rdf_type.clone(),
        Term::NamedNode(NamedNode::new("urn:cc:A")),
    ))
    .unwrap();
    tx.insert(&Quad::triple(
        Term::NamedNode(NamedNode::new("urn:cc:y")),
        rdf_type,
        Term::NamedNode(NamedNode::new("urn:cc:A")),
    ))
    .unwrap();
    tx.commit().unwrap();

    assert_eq!(
        update(
            &client,
            &base,
            "INSERT DATA { <urn:cc:marker> <urn:cc:note> <urn:cc:value> }",
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:cc:x> a <urn:cc:B> }",
        )
        .await,
        0,
        "外部替换后旧派生必须由全量重同步回收"
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:cc:y> a <urn:cc:B> }",
        )
        .await,
        1,
        "同计数新断言必须参与全量重同步并产生派生"
    );
}

#[tokio::test]
async fn i152_hot_reasoner_cache_warm_hit_mixed_graphs_and_op2_fail_isolation() {
    let mut datasets = HashMap::new();
    datasets.insert(
        DS.to_string(),
        FailNthCommitDataset {
            inner: MemoryDataset::new(1),
            commits: Arc::new(AtomicUsize::new(0)),
            fail_at: 4, // 1=seed, 2=named-graph write, 3=op1 of multi-op, 4=op2 (fails!)
        },
    );
    let st = AppState::with_admin(datasets, Vec::new(), HashSet::new(), None, false, None)
        .with_reasoner(Some(ReasonerConfig::Rdfs))
        .with_aux_cache_limits(8 * 1024 * 1024, 64);
    let base = spawn(rena_fuseki::routes::router(st.clone())).await;
    let client = reqwest::Client::new();

    // Commit #1: seed default graph schema + initial instance
    assert_eq!(
        update(
            &client,
            &base,
            "PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> \
             INSERT DATA { <urn:i152:C1> rdfs:subClassOf <urn:i152:Root> . <urn:i152:x1> a <urn:i152:C1> }",
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert_eq!(
        st.aux_cache_extra_counts().1,
        1,
        "first reasoning commit must populate hot_reasoner_cache inside AuxCacheBudget"
    );
    assert!(st.aux_cache_stats().total_bytes > 0);

    // Commit #2: named graph write mixed with default graph write (HotIdFacts tracks full universe without leaking named graph into default derivations)
    assert_eq!(
        update(
            &client,
            &base,
            "INSERT DATA { GRAPH <http://ex/meta> { <urn:i152:ng1> a <urn:i152:C1> } . <urn:i152:x2> a <urn:i152:C1> }",
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { ?x a <urn:i152:Root> }",
        )
        .await,
        2,
        "only default-graph x1 & x2 derive Root, not named-graph ng1"
    );

    // Commit #3 succeeds, Commit #4 (op 2) fails -> must keep op 1 snapshot in hot_reasoner_cache without op 2 pollution
    let r_fail = update(
        &client,
        &base,
        "INSERT DATA { <urn:i152:x3> a <urn:i152:C1> } ; \
         INSERT DATA { <urn:i152:x4_abort> a <urn:i152:C1> }",
    )
    .await;
    assert_eq!(r_fail, reqwest::StatusCode::INTERNAL_SERVER_ERROR);

    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:i152:x3> a <urn:i152:Root> }",
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { <urn:i152:x4_abort> a <urn:i152:Root> }",
        )
        .await,
        0
    );

    // Commit #5: subsequent write uses op-1 hot snapshot cleanly without crashing on drifted HotIdFacts
    assert_eq!(
        update(
            &client,
            &base,
            "INSERT DATA { <urn:i152:x5> a <urn:i152:C1> }",
        )
        .await,
        reqwest::StatusCode::NO_CONTENT
    );
    assert_eq!(
        count(
            &client,
            &base,
            "SELECT (COUNT(*) AS ?n) WHERE { ?x a <urn:i152:Root> }",
        )
        .await,
        4
    );
    let dataset = st.datasets.read().unwrap().get(DS).cloned().unwrap();
    let total_def = dataset.default_graph().unwrap().len();
    let total_named: usize = dataset
        .default_graph()
        .unwrap()
        .named_graphs()
        .map(|ng| {
            dataset
                .default_graph()
                .unwrap()
                .count_quads_in_graph(&ng, None, None, None)
        })
        .sum();
    assert_eq!(
        st.reasoner_states
            .read()
            .unwrap()
            .get(DS)
            .unwrap()
            .committed_size,
        total_def + total_named
    );
}
