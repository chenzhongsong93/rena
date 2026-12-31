//! 批 BS（Event Calculus fuseki 装配，ADR-BS3/BS4；spec §2.3）行为锁：
//! EcFnResolver 三函数端到端（SPARQL FILTER/BIND）+ /ec/intervals 端点 +
//! EC 缓存世代对齐（写后查询即时反映）+ 未注入面零退化。INT-196~200。

mod common;

use common::spawn;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::GraphName;
use rena_storage::{Dataset, Graph, MemoryDataset, StorageError, WriteTx};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, RwLock};

const DS: &str = "d";

fn app() -> axum::Router {
    let mut datasets = HashMap::new();
    datasets.insert(DS.to_string(), MemoryDataset::new(1));
    rena_fuseki::build_router(datasets)
}

#[derive(Clone)]
struct EcTestDataset {
    contents: Arc<RwLock<EcTestContents>>,
    scans: Arc<AtomicUsize>,
    scan_barrier: Option<Arc<Barrier>>,
}

struct EcTestContents {
    snapshot_txid: Option<u64>,
    quads: Arc<[Quad]>,
}

struct EcTestGraph {
    snapshot_txid: Option<u64>,
    quads: Arc<[Quad]>,
    scans: Arc<AtomicUsize>,
    scan_barrier: Option<Arc<Barrier>>,
}

struct UnsupportedTx;

impl WriteTx for UnsupportedTx {
    fn insert(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn remove(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

impl EcTestDataset {
    fn new(snapshot_txid: Option<u64>, quads: Vec<Quad>) -> Self {
        Self {
            contents: Arc::new(RwLock::new(EcTestContents {
                snapshot_txid,
                quads: quads.into(),
            })),
            scans: Arc::new(AtomicUsize::new(0)),
            scan_barrier: None,
        }
    }

    fn with_scan_barrier(mut self, barrier: Arc<Barrier>) -> Self {
        self.scan_barrier = Some(barrier);
        self
    }

    fn replace(&self, snapshot_txid: Option<u64>, quads: Vec<Quad>) {
        *self.contents.write().expect("EC test contents") = EcTestContents {
            snapshot_txid,
            quads: quads.into(),
        };
    }
}

impl Dataset for EcTestDataset {
    type G = EcTestGraph;
    type Tx = UnsupportedTx;

    fn tenant(&self) -> u32 {
        0
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        let contents = self.contents.read().expect("EC test contents");
        Ok(EcTestGraph {
            snapshot_txid: contents.snapshot_txid,
            quads: Arc::clone(&contents.quads),
            scans: Arc::clone(&self.scans),
            scan_barrier: self.scan_barrier.clone(),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn committed_version(&self) -> Option<u64> {
        panic!("resolve_ec 必须从 Graph 快照本体读取世代")
    }
}

impl Graph for EcTestGraph {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        if let Some(barrier) = &self.scan_barrier {
            barrier.wait();
        }
        let matched: Vec<_> = self
            .quads
            .iter()
            .filter(|q| {
                s.is_none_or(|value| &q.s == value)
                    && p.is_none_or(|value| &q.p == value)
                    && o.is_none_or(|value| &q.o == value)
            })
            .cloned()
            .collect();
        Box::new(matched.into_iter())
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        Box::new(std::iter::empty())
    }

    fn len(&self) -> usize {
        self.quads.len()
    }

    fn snapshot_txid(&self) -> Option<u64> {
        self.snapshot_txid
    }
}

fn ec_test_iri(value: &str) -> Term {
    Term::NamedNode(NamedNode::new(value))
}

fn ec_test_quads(value: &str) -> Vec<Quad> {
    use rena_owl::ec::vocab::*;
    let event = ec_test_iri("http://ex/e1");
    let fluent = ec_test_iri("http://ex/f1");
    vec![
        Quad::triple(
            event.clone(),
            NamedNode::new(EC_HAPPENS_AT),
            Term::Literal(Literal {
                lexical: "1".to_string(),
                datatype: Some(NamedNode::new(XSD_INTEGER)),
                lang: None,
                dir: None,
            }),
        ),
        Quad::triple(event, NamedNode::new(EC_INITIATES), fluent.clone()),
        Quad::triple(
            fluent.clone(),
            NamedNode::new(EC_FLUENT_OF),
            ec_test_iri("http://ex/alice"),
        ),
        Quad::triple(
            fluent.clone(),
            NamedNode::new(EC_PROP),
            ec_test_iri("http://ex/at"),
        ),
        Quad::triple(fluent, NamedNode::new(EC_VALUE), ec_test_iri(value)),
    ]
}

fn ec_test_fluent(value: &str) -> rena_owl::ec::FluentKey {
    (
        ec_test_iri("http://ex/alice"),
        ec_test_iri("http://ex/at"),
        ec_test_iri(value),
    )
}

fn ec_test_state(dataset: EcTestDataset) -> rena_fuseki::state::AppState<EcTestDataset> {
    rena_fuseki::state::AppState::new(HashMap::from([(DS.to_string(), dataset)]), Vec::new())
}

/// 基础 EC 语料（默认图）：f1 = (alice, at, loc1)，区间 [01-01, 01-02)
const EC_TURTLE: &str = r#"
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .

ex:e1 ec:happensAt "2026-01-01T00:00:00Z"^^xsd:dateTime ;
     ec:initiates ex:f1 .
ex:e2 ec:happensAt "2026-01-02T00:00:00Z"^^xsd:dateTime ;
     ec:terminates ex:f1 .
ex:f1 ec:fluentOf ex:alice ;
     ec:prop ex:at ;
     ec:value ex:loc1 .
"#;

/// GSP POST（additive）——target: None = 默认图（?default）
async fn gsp_post_turtle(
    client: &reqwest::Client,
    base: &str,
    body: &str,
    graph: Option<&str>,
) -> reqwest::StatusCode {
    let url = match graph {
        Some(g) => format!("{base}/dataset/{DS}/data?graph={g}"),
        None => format!("{base}/dataset/{DS}/data?default"),
    };
    client
        .post(url)
        .header("content-type", "text/turtle")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
        .status()
}

/// SPARQL 查询 → (状态码, 响应 JSON 体)
async fn query(
    client: &reqwest::Client,
    base: &str,
    sparql: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("content-type", "application/sparql-query")
        .header("accept", "application/sparql-results+json")
        .body(sparql.to_string())
        .send()
        .await
        .unwrap();
    let sc = resp.status();
    (sc, resp.json().await.unwrap())
}

/// ASK 查询便捷（断言 200 + boolean 值）
async fn ask(client: &reqwest::Client, base: &str, sparql: &str) -> bool {
    let (sc, body) = query(client, base, sparql).await;
    assert_eq!(sc, reqwest::StatusCode::OK, "ASK 非 200：{body}");
    body["boolean"].as_bool().expect("boolean 键")
}

/// GET /dataset/{ds}/ec/intervals → (状态码, JSON 体)
async fn ec_intervals(
    client: &reqwest::Client,
    base: &str,
    qs: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = client
        .get(format!("{base}/dataset/{DS}/ec/intervals{qs}"))
        .send()
        .await
        .unwrap();
    let sc = resp.status();
    (sc, resp.json().await.unwrap())
}

// ---------------------------------------------------------------------------
// INT-196：SPARQL FILTER(rena:holdsAt(...)) 端到端——HTTP 装载事件 →
// 查询过滤（区间内 true / 区间外 false / 端点半开 / 未声明 fluent false）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int196_holds_at_filter_e2e() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let sc = gsp_post_turtle(&client, &base, EC_TURTLE, None).await;
    assert!(sc.is_success(), "装载失败: {sc}");

    let holds = |t: &str| {
        format!(
            "PREFIX rena: <https://rena.dev/fn#> \
             PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK {{ FILTER(rena:holdsAt(<http://ex/alice>, <http://ex/at>, <http://ex/loc1>, \"{t}\"^^xsd:dateTime)) }}"
        )
    };
    // 区间内成立
    assert!(ask(&client, &base, &holds("2026-01-01T12:00:00Z")).await);
    // 端点半开：start 含 / end 不含
    assert!(ask(&client, &base, &holds("2026-01-01T00:00:00Z")).await);
    assert!(!ask(&client, &base, &holds("2026-01-02T00:00:00Z")).await);
    // 区间外（前/后）
    assert!(!ask(&client, &base, &holds("2025-12-31T23:59:59Z")).await);
    assert!(!ask(&client, &base, &holds("2026-01-03T00:00:00Z")).await);
    // 未声明 fluent = false（恒不成立，非错误）
    let undeclared = "PREFIX rena: <https://rena.dev/fn#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
        ASK { FILTER(rena:holdsAt(<http://ex/bob>, <http://ex/at>, <http://ex/loc1>, \"2026-01-01T12:00:00Z\"^^xsd:dateTime)) }";
    assert!(!ask(&client, &base, undeclared).await);

    // 参数形态错 → resolver Err（fail-closed 值错误）。SPARQL 错误分层
    // 传播：FILTER 语境按标准语义行过滤（false，与合法 false 同形）；错误
    // 信号可观测面 = BIND 语境（表达式错误 → 变量 unbound，与合法调用的
    // "true"/"false" 可区分）——先锁正向 BIND，再锁形态错 unbound
    let ok_bind = "PREFIX rena: <https://rena.dev/fn#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
        SELECT ?h WHERE { BIND(rena:holdsAt(<http://ex/alice>, <http://ex/at>, <http://ex/loc1>, \"2026-01-01T12:00:00Z\"^^xsd:dateTime) AS ?h) }";
    let (sc, body) = query(&client, &base, ok_bind).await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(
        body["results"]["bindings"][0]["h"]["value"], "true",
        "正向 BIND：{body}"
    );
    // 时间类型不支持（plain literal "ch24-t003"）→ unbound（非 false 值）
    let bad_time = "PREFIX rena: <https://rena.dev/fn#> \
        SELECT ?h WHERE { BIND(rena:holdsAt(<http://ex/alice>, <http://ex/at>, <http://ex/loc1>, \"ch24-t003\") AS ?h) }";
    let (sc, body) = query(&client, &base, bad_time).await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert!(
        body["results"]["bindings"][0].get("h").is_none(),
        "形态错应 unbound（fail-closed 值错误，非假值）：{body}"
    );
    // 参数个数错 → 同样 unbound
    let bad_arity = "PREFIX rena: <https://rena.dev/fn#> \
        SELECT ?h WHERE { BIND(rena:holdsAt(<http://ex/alice>, <http://ex/at>) AS ?h) }";
    let (sc, body) = query(&client, &base, bad_arity).await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert!(
        body["results"]["bindings"][0].get("h").is_none(),
        "参数个数错应 unbound：{body}"
    );

    // 数据病态（事件缺 happensAt）→ 索引构建失败 fail-closed：resolve_ec
    // Err 传播（BIND unbound，非假值——不静默）。写后 Graph 快照 txid 推进
    // （无快照坐标实现则完整 quad 集精确 miss），触发缓存重建。
    let sc = gsp_post_turtle(
        &client,
        &base,
        r#"@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .
ex:noise ec:happensAt "2026-01-05T00:00:00Z"^^xsd:dateTime .
ex:bad ec:initiates ex:f9 .
ex:f9 ec:fluentOf ex:x ; ec:prop ex:p ; ec:value ex:v .
"#,
        None,
    )
    .await;
    assert!(sc.is_success(), "病态数据装载（构建期校验在查询面）: {sc}");
    let broken = "PREFIX rena: <https://rena.dev/fn#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
        SELECT ?h WHERE { BIND(rena:holdsAt(<http://ex/x>, <http://ex/p>, <http://ex/v>, \"2026-01-01T00:00:00Z\"^^xsd:dateTime) AS ?h) }";
    let (sc, body) = query(&client, &base, broken).await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert!(
        body["results"]["bindings"][0].get("h").is_none(),
        "病态数据（缺 happensAt）应 unbound（构建失败不静默）：{body}"
    );
}

// ---------------------------------------------------------------------------
// INT-197：/ec/intervals 端点——全量 + s/p/v 过滤 + 开区间 JSON 形态 +
// graph 参数（命名图数据源）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int197_ec_intervals_endpoint() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 两 fluent：闭区间（f1）+ 开区间（f2 无 terminates）——默认图
    let turtle = r#"
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .

ex:e1 ec:happensAt "2026-01-01T00:00:00Z"^^xsd:dateTime ;
     ec:initiates ex:f1 .
ex:e2 ec:happensAt "2026-01-02T00:00:00Z"^^xsd:dateTime ;
     ec:terminates ex:f1 .
ex:f1 ec:fluentOf ex:alice ; ec:prop ex:at ; ec:value ex:loc1 .
ex:e3 ec:happensAt "2026-01-03T00:00:00Z"^^xsd:dateTime ;
     ec:initiates ex:f2 .
ex:f2 ec:fluentOf ex:bob ; ec:prop ex:at ; ec:value ex:loc2 .
"#;
    let sc = gsp_post_turtle(&client, &base, turtle, None).await;
    assert!(sc.is_success());
    // 命名图独立语料（graph 参数数据源验证）
    let sc = gsp_post_turtle(&client, &base, EC_TURTLE, Some("urn:g")).await;
    assert!(sc.is_success());

    // 全量（默认图）
    let (sc, body) = ec_intervals(&client, &base, "").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    let fluents = body["fluents"].as_array().expect("fluents 数组");
    assert_eq!(fluents.len(), 2, "默认图两 fluent：{body}");
    // f1 闭区间：[from, to] 词法串
    let f1 = fluents
        .iter()
        .find(|f| f["s"] == "http://ex/alice")
        .expect("alice fluent");
    assert_eq!(f1["p"], "http://ex/at");
    assert_eq!(f1["v"], "http://ex/loc1");
    assert_eq!(
        f1["intervals"],
        serde_json::json!([["2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"]])
    );
    // f2 开区间：to = null（开区间 JSON 形态）
    let f2 = fluents
        .iter()
        .find(|f| f["s"] == "http://ex/bob")
        .expect("bob fluent");
    assert_eq!(
        f2["intervals"],
        serde_json::json!([["2026-01-03T00:00:00Z", null]])
    );

    // s/p/v 过滤：命中一条
    let (sc, body) = ec_intervals(
        &client,
        &base,
        "?s=http://ex/alice&p=http://ex/at&v=http://ex/loc1",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(body["fluents"].as_array().unwrap().len(), 1);
    assert_eq!(body["fluents"][0]["s"], "http://ex/alice");
    // 过滤不命中
    let (sc, body) = ec_intervals(&client, &base, "?s=http://ex/nobody").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(body["fluents"].as_array().unwrap().len(), 0);

    // graph 参数：命名图数据源（urn:g 的语料与默认图不同——bob fluent 不在）
    let (sc, body) = ec_intervals(&client, &base, "?graph=urn:g").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    let fluents = body["fluents"].as_array().unwrap();
    assert_eq!(fluents.len(), 1, "命名图仅 alice：{body}");
    assert_eq!(fluents[0]["s"], "http://ex/alice");

    // dataset 不存在 → 404
    let resp = client
        .get(format!("{base}/dataset/nope/ec/intervals"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// INT-198：缓存世代对齐——写新事件后查询结果即时反映（图快照 txid 变化
// 触发重建；写路径零失效）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int198_cache_generation_alignment() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let sc = gsp_post_turtle(&client, &base, EC_TURTLE, None).await;
    assert!(sc.is_success());

    let holds = |t: &str| {
        format!(
            "PREFIX rena: <https://rena.dev/fn#> \
             PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK {{ FILTER(rena:holdsAt(<http://ex/alice>, <http://ex/at>, <http://ex/loc1>, \"{t}\"^^xsd:dateTime)) }}"
        )
    };
    // 第一次查询：按当前 Graph 快照构建缓存
    assert!(ask(&client, &base, &holds("2026-01-01T12:00:00Z")).await);
    // 缓存命中（同世代二次查询）
    assert!(!ask(&client, &base, &holds("2026-01-04T00:00:00Z")).await);
    // 端点也走同缓存
    let (sc, body) = ec_intervals(&client, &base, "").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(body["fluents"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["fluents"][0]["intervals"],
        serde_json::json!([["2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"]])
    );

    // 写新事件（e3 initiates f1 @01-03——新区间 [01-03, +∞)）
    let more = r#"
@prefix ec: <https://rena.dev/ec#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
@prefix ex: <http://ex/> .

ex:e3 ec:happensAt "2026-01-03T00:00:00Z"^^xsd:dateTime ;
     ec:initiates ex:f1 .
"#;
    let sc = gsp_post_turtle(&client, &base, more, None).await;
    assert!(sc.is_success());

    // 图快照 txid 变化 → 缓存重建 → 查询即时反映
    assert!(
        ask(&client, &base, &holds("2026-01-04T00:00:00Z")).await,
        "写后新区间 [01-03,+∞) 应即时可见"
    );
    assert!(!ask(&client, &base, &holds("2026-01-02T12:00:00Z")).await);
    // 端点同样反映（两区间）
    let (sc, body) = ec_intervals(&client, &base, "").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(
        body["fluents"][0]["intervals"],
        serde_json::json!([
            ["2026-01-01T00:00:00Z", "2026-01-02T00:00:00Z"],
            ["2026-01-03T00:00:00Z", null]
        ])
    );
}

// 覆盖:测试设计批 BS 段 INT-198——图快照 txid 同源；命中不扫描全图；
// 同计数内容替换推进 txid 后精确重建。
#[test]
fn int198_snapshot_generation_hits_without_quad_scan() {
    let dataset = EcTestDataset::new(Some(7), ec_test_quads("http://ex/loc1"));
    let control = dataset.clone();
    let state = ec_test_state(dataset);

    let first = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("initial EC build");
    assert_eq!(control.scans.load(Ordering::SeqCst), 1);
    assert_eq!(first.holds_for(&ec_test_fluent("http://ex/loc1")).len(), 1);

    let hit = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("EC cache hit");
    assert!(Arc::ptr_eq(&first, &hit));
    assert_eq!(
        control.scans.load(Ordering::SeqCst),
        1,
        "snapshot txid 命中不得重复扫描 quad"
    );

    control.replace(Some(8), ec_test_quads("http://ex/loc2"));
    let replaced = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("EC rebuild");
    assert!(!Arc::ptr_eq(&first, &replaced));
    assert_eq!(control.scans.load(Ordering::SeqCst), 2);
    assert!(replaced
        .holds_for(&ec_test_fluent("http://ex/loc1"))
        .is_empty());
    assert_eq!(
        replaced.holds_for(&ec_test_fluent("http://ex/loc2")).len(),
        1
    );
}

// 覆盖:测试设计批 BS 段 INT-198——无 snapshot txid 的实现以完整 quad 集
// 精确判等：迭代顺序变化仍命中；同计数替换不得被有限位摘要误判。
#[test]
fn int198_unversioned_fallback_compares_exact_quad_set() {
    let original = ec_test_quads("http://ex/loc1");
    let dataset = EcTestDataset::new(None, original.clone());
    let control = dataset.clone();
    let state = ec_test_state(dataset);

    let first = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("initial EC build");
    let mut reordered = original;
    reordered.reverse();
    control.replace(None, reordered);
    let same = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("exact EC hit");
    assert!(Arc::ptr_eq(&first, &same), "集合相同只顺序变化应命中");

    control.replace(None, ec_test_quads("http://ex/loc2"));
    let replaced = state
        .resolve_ec(DS, &GraphName::Default)
        .expect("exact EC rebuild");
    assert!(!Arc::ptr_eq(&first, &replaced));
    assert!(replaced
        .holds_for(&ec_test_fluent("http://ex/loc1"))
        .is_empty());
    assert_eq!(
        replaced.holds_for(&ec_test_fluent("http://ex/loc2")).len(),
        1
    );
    assert_eq!(
        control.scans.load(Ordering::SeqCst),
        3,
        "无版本 fallback 每次扫描取得精确内容，但只在内容 miss 时重构"
    );
}

// 覆盖:测试设计批 BS 段 INT-198——并发 miss 发布前 double-check，调用方最终
// 复用缓存内同一 Arc；EC 构建不占用全局 ec_cache 锁。
#[test]
fn int198_concurrent_miss_double_checks_cached_entry() {
    const WORKERS: usize = 8;
    let scan_barrier = Arc::new(Barrier::new(WORKERS));
    let dataset = EcTestDataset::new(Some(11), ec_test_quads("http://ex/loc1"))
        .with_scan_barrier(scan_barrier);
    let state = Arc::new(ec_test_state(dataset));
    let barrier = Arc::new(Barrier::new(WORKERS));
    let handles: Vec<_> = (0..WORKERS)
        .map(|_| {
            let state = Arc::clone(&state);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                state
                    .resolve_ec(DS, &GraphName::Default)
                    .expect("concurrent EC resolve")
            })
        })
        .collect();
    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("EC worker"))
        .collect();
    assert!(results[1..]
        .iter()
        .all(|result| Arc::ptr_eq(&results[0], result)));
}

// ---------------------------------------------------------------------------
// INT-199：happenedBefore / intervalOverlap 函数端到端
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int199_happened_before_and_overlap() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    let sc = gsp_post_turtle(&client, &base, EC_TURTLE, None).await;
    assert!(sc.is_success());

    let hb = |e1: &str, e2: &str| {
        format!(
            "PREFIX rena: <https://rena.dev/fn#> \
             ASK {{ FILTER(rena:happenedBefore(<{e1}>, <{e2}>)) }}"
        )
    };
    // e1 (01-01) 严格先于 e2 (01-02)
    assert!(ask(&client, &base, &hb("http://ex/e1", "http://ex/e2")).await);
    // 反向 false
    assert!(!ask(&client, &base, &hb("http://ex/e2", "http://ex/e1")).await);
    // 缺 happensAt 的事件 → resolver Err（fail-closed 值错误）——BIND 语境
    // unbound 可观测（与合法 false 区分；FILTER 语境按标准错误语义行过滤）
    let missing = "PREFIX rena: <https://rena.dev/fn#> \
        SELECT ?h WHERE { BIND(rena:happenedBefore(<http://ex/e1>, <http://ex/eUnknown>) AS ?h) }";
    let (sc, body) = query(&client, &base, missing).await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert!(
        body["results"]["bindings"][0].get("h").is_none(),
        "缺 happensAt 应 unbound（fail-closed，非假值）：{body}"
    );

    // intervalOverlap：半开区间交 [01-01T00, 01-01T12) × [01-01T06, 01-02T00) = 交
    let ov = |s1: &str, e1: &str, s2: &str, e2: &str| {
        format!(
            "PREFIX rena: <https://rena.dev/fn#> \
             PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
             ASK {{ FILTER(rena:intervalOverlap(\"{s1}\"^^xsd:dateTime, \"{e1}\"^^xsd:dateTime, \"{s2}\"^^xsd:dateTime, \"{e2}\"^^xsd:dateTime)) }}"
        )
    };
    assert!(
        ask(
            &client,
            &base,
            &ov(
                "2026-01-01T00:00:00Z",
                "2026-01-01T12:00:00Z",
                "2026-01-01T06:00:00Z",
                "2026-01-02T00:00:00Z"
            )
        )
        .await
    );
    // 不相交（端点相接 = 半开空交：[a,b) × [b,c) 无交）
    assert!(
        !ask(
            &client,
            &base,
            &ov(
                "2026-01-01T00:00:00Z",
                "2026-01-01T12:00:00Z",
                "2026-01-01T12:00:00Z",
                "2026-01-02T00:00:00Z"
            )
        )
        .await
    );
    // 完全分离
    assert!(
        !ask(
            &client,
            &base,
            &ov(
                "2026-01-01T00:00:00Z",
                "2026-01-01T01:00:00Z",
                "2026-01-05T00:00:00Z",
                "2026-01-06T00:00:00Z"
            )
        )
        .await
    );
}

// ---------------------------------------------------------------------------
// INT-200：未注入面零退化——无 EC 数据的普通查询行为不变；未知函数仍
// UnknownFunction 静态拒绝（custom_fn 注入后其他函数路径不受影响）
// ---------------------------------------------------------------------------
#[tokio::test]
async fn int200_no_ec_zero_regression() {
    let base = spawn(app()).await;
    let client = reqwest::Client::new();
    // 无 EC 数据：普通数据 + 普通查询
    let turtle = r#"
@prefix ex: <http://ex/> .
ex:a ex:knows ex:b .
ex:b ex:knows ex:c .
"#;
    let sc = gsp_post_turtle(&client, &base, turtle, None).await;
    assert!(sc.is_success());
    // 普通查询正常（custom_fn 注入不影响标准函数/BGP 路径）
    let (sc, body) = query(
        &client,
        &base,
        "SELECT (COUNT(*) AS ?n) WHERE { ?s <http://ex/knows> ?o }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(
        body["results"]["bindings"][0]["n"]["value"], "2",
        "普通查询零退化：{body}"
    );
    // 标准 FILTER 函数正常
    let (sc, body) = query(
        &client,
        &base,
        "SELECT ?s WHERE { ?s ?p ?o FILTER(STRSTARTS(STR(?s), \"http://ex/\")) }",
    )
    .await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(body["results"]["bindings"].as_array().unwrap().len(), 2);

    // 未知函数（未注册 IRI）仍 400 UnknownFunction——knows 名单一致性不变式
    let unknown = "PREFIX rena: <https://rena.dev/fn#> \
        ASK { FILTER(rena:noSuchFn(?s)) }";
    let resp = client
        .post(format!("{base}/dataset/{DS}/query"))
        .header("content-type", "application/sparql-query")
        .body(unknown.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // 空 EC 索引下 holdsAt 未声明 fluent = false（非错误——200 面）
    let holds = "PREFIX rena: <https://rena.dev/fn#> \
        PREFIX xsd: <http://www.w3.org/2001/XMLSchema#> \
        ASK { FILTER(rena:holdsAt(<http://ex/a>, <http://ex/at>, <http://ex/loc1>, \"2026-01-01T00:00:00Z\"^^xsd:dateTime)) }";
    assert!(!ask(&client, &base, holds).await);

    // /ec/intervals 无 EC 数据 → 200 空 fluents
    let (sc, body) = ec_intervals(&client, &base, "").await;
    assert_eq!(sc, reqwest::StatusCode::OK);
    assert_eq!(body["fluents"].as_array().unwrap().len(), 0);
}
