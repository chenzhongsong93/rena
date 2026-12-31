//! CF-SD-001~006: real HTTP scenario B/D/A semantics and lifecycle.
use rena_fuseki::state::AppState;
use rena_storage::{Dataset, DiskDataset, SnapshotTicket, StorageError, WriteTx};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

struct Fixture {
    url: String,
    client: Client,
    server: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}
impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let dataset = DiskDataset::open(dir.path(), 1).unwrap();
        Self::with_dataset(dir, dataset).await
    }
    async fn with_dataset<D>(dir: tempfile::TempDir, dataset: D) -> Self
    where
        D: Dataset + Send + Sync + 'static,
        D::G: Send + Sync,
    {
        let state = AppState::with_admin(
            HashMap::from([("cg".into(), dataset)]),
            Vec::new(),
            HashSet::new(),
            None,
            false,
            None,
        )
        .with_agent_perms(None);
        Self::with_state(dir, state).await
    }
    async fn with_state<D>(dir: tempfile::TempDir, state: AppState<D>) -> Self
    where
        D: Dataset + Send + Sync + 'static,
        D::G: Send + Sync,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/dataset/cg", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, rena_fuseki::routes::router(state))
                .await
                .unwrap()
        });
        Self {
            url,
            client: Client::builder().no_proxy().build().unwrap(),
            server,
            _dir: dir,
        }
    }
    async fn update(&self, text: &str) {
        let r = self
            .client
            .post(format!("{}/update", self.url))
            .header("content-type", "application/sparql-update")
            .body(text.to_string())
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
    }
    async fn ask(&self, pattern: &str) -> bool {
        let r = self
            .client
            .get(format!("{}/query", self.url))
            .query(&[("query", format!("ASK {{ {pattern} }}"))])
            .header("accept", "application/sparql-results+json")
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        r.json::<Value>().await.unwrap()["boolean"]
            .as_bool()
            .unwrap()
    }
    async fn create(&self, params: &[(&str, &str)]) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}/scenario", self.url))
            .query(params)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
    async fn merge(&self) -> (u16, Value) {
        let r = self
            .client
            .post(format!("{}/scenario/merge", self.url))
            .json(&json!({"name":"urn:sc"}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
}

/// The injected commit happens after the old snapshot is acquired and before
/// default_graph returns. This deterministically exposes a post-materialization
/// committed_version read without relying on scheduler timing or sleeps.
struct InterleavedDataset {
    inner: DiskDataset,
    control: std::sync::Arc<std::sync::atomic::AtomicU8>,
}
impl InterleavedDataset {
    fn injected_commit(&self) {
        let q = rena_rdf::Quad {
            s: rena_rdf::Term::NamedNode(rena_rdf::NamedNode::new("urn:a")),
            p: rena_rdf::NamedNode::new("urn:p"),
            o: rena_rdf::Term::NamedNode(rena_rdf::NamedNode::new("urn:concurrent")),
            g: None,
        };
        let mut tx = self.inner.begin_write().unwrap();
        tx.insert(&q).unwrap();
        tx.commit().unwrap();
    }
}
impl Dataset for InterleavedDataset {
    type G = <DiskDataset as Dataset>::G;
    type Tx = <DiskDataset as Dataset>::Tx;
    fn tenant(&self) -> u32 {
        self.inner.tenant()
    }
    fn default_graph(&self) -> Result<Self::G, StorageError> {
        let snapshot = self.inner.default_graph()?;
        if self
            .control
            .compare_exchange(
                1,
                0,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            self.injected_commit();
        }
        Ok(snapshot)
    }
    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        self.inner.begin_write()
    }
    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }
    fn pin_snapshot(&self) -> Result<SnapshotTicket, StorageError> {
        let ticket = self.inner.pin_snapshot()?;
        if self
            .control
            .compare_exchange(
                2,
                0,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            )
            .is_ok()
        {
            self.injected_commit();
        }
        Ok(ticket)
    }
    fn read_pinned(&self, id: u64) -> Result<Self::G, StorageError> {
        self.inner.read_pinned(id)
    }
    fn release_pinned(&self, id: u64) -> Result<(), StorageError> {
        self.inner.release_pinned(id)
    }
    fn pinned_count(&self) -> usize {
        self.inner.pinned_count()
    }
}

#[tokio::test]
async fn cf_sd005_snapshot_version_window_is_revalidated() {
    let dir = tempfile::tempdir().unwrap();
    let control = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
    let dataset = InterleavedDataset {
        inner: DiskDataset::open(dir.path(), 1).unwrap(),
        control: control.clone(),
    };
    let f = Fixture::with_dataset(dir, dataset).await;
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 201);
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:a> <urn:p> <urn:branch> } }")
        .await;
    control.store(1, std::sync::atomic::Ordering::SeqCst);
    let (status, body) = f.merge().await;
    assert_eq!(
        control.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "injection consumed"
    );
    assert_eq!(
        status, 409,
        "fresh replan must detect concurrent (s,p) conflict: {body}"
    );
    assert!(f.ask("<urn:a> <urn:p> <urn:concurrent>").await);
    assert!(!f.ask("<urn:a> <urn:p> <urn:branch>").await);
}

#[tokio::test]
async fn cf_sd006_fork_version_is_ticket_version() {
    let dir = tempfile::tempdir().unwrap();
    let control = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(2));
    let inner = DiskDataset::open(dir.path(), 1).unwrap();
    let expected = inner.committed_version().unwrap();
    let f = Fixture::with_dataset(dir, InterleavedDataset { inner, control }).await;
    let (status, body) = f.create(&[("name", "urn:sc")]).await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        body["forkTxid"], expected,
        "ticket coordinate must survive an intervening commit"
    );
}

#[tokio::test]
async fn cf_sd001_merge_preserves_baseline_and_is_idempotent() {
    let f = Fixture::new().await;
    f.update("INSERT DATA { <urn:a> <urn:p> <urn:b> }").await;
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 201);
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:x> <urn:p> <urn:y> } }")
        .await;
    let (status, body) = f.merge().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["appliedDels"], 0);
    assert!(f.ask("<urn:a> <urn:p> <urn:b>").await);
    assert!(f.ask("<urn:x> <urn:p> <urn:y>").await);
    let (_, body) = f.merge().await;
    assert_eq!(body["appliedAdds"], 0);
    assert_eq!(body["appliedDels"], 0);
}

#[tokio::test]
async fn cf_sd002_named_base_delete_add_and_get() {
    let f = Fixture::new().await;
    f.update("INSERT DATA { <urn:untouched> <urn:p> <urn:v> . GRAPH <urn:base> { <urn:a> <urn:p> <urn:old> . <urn:keep> <urn:p> <urn:v> } }").await;
    let (status, body) = f
        .create(&[
            ("name", "urn:sc"),
            ("baseGraph", "urn:base"),
            ("deleteGraph", "urn:del"),
        ])
        .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["baseGraph"], "urn:base");
    f.update("INSERT DATA { GRAPH <urn:del> { <urn:a> <urn:p> <urn:old> } GRAPH <urn:sc> { <urn:a> <urn:p> <urn:new> } }").await;
    let r = f
        .client
        .get(format!("{}/scenario", f.url))
        .query(&[("name", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let turtle = r.text().await.unwrap();
    assert!(
        turtle.contains("urn:keep") && turtle.contains("urn:new"),
        "{turtle}"
    );
    assert!(!turtle.contains("urn:old"), "{turtle}");
    let (status, body) = f.merge().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["appliedDels"], 1);
    assert!(
        f.ask("GRAPH <urn:base> { <urn:a> <urn:p> <urn:new> . <urn:keep> <urn:p> <urn:v> }")
            .await
    );
    assert!(
        !f.ask("GRAPH <urn:base> { <urn:a> <urn:p> <urn:old> }")
            .await
    );
    assert!(f.ask("<urn:untouched> <urn:p> <urn:v>").await);
}

#[tokio::test]
async fn cf_sd003_duplicate_alias_nonempty_and_delete_preserves_graphs() {
    let f = Fixture::new().await;
    assert_eq!(
        f.create(&[("name", "urn:sc"), ("deleteGraph", "urn:sc")])
            .await
            .0,
        400
    );
    assert_eq!(f.create(&[("name", "relative")]).await.0, 400);
    assert_eq!(
        f.create(&[("name", "urn:sc"), ("deleteGraph", "urn:del")])
            .await
            .0,
        201
    );
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 409);
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:a> <urn:p> <urn:b> } GRAPH <urn:del> { <urn:x> <urn:p> <urn:y> } }").await;
    let r = f
        .client
        .delete(format!("{}/scenario", f.url))
        .query(&[("name", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.json::<Value>().await.unwrap()["graphsPreserved"]
        .as_bool()
        .unwrap());
    assert!(f.ask("GRAPH <urn:sc> { <urn:a> <urn:p> <urn:b> }").await);
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 409);
    assert_eq!(
        f.create(&[("name", "urn:fresh"), ("deleteGraph", "urn:del")])
            .await
            .0,
        409
    );
}

#[tokio::test]
async fn cf_sd004_same_subject_predicate_conflict() {
    let f = Fixture::new().await;
    f.update("INSERT DATA { <urn:a> <urn:p> <urn:old> }").await;
    assert_eq!(
        f.create(&[("name", "urn:sc"), ("deleteGraph", "urn:del")])
            .await
            .0,
        201
    );
    f.update("INSERT DATA { <urn:a> <urn:p> <urn:base-new> . GRAPH <urn:sc> { <urn:a> <urn:p> <urn:branch-new> } }").await;
    assert_eq!(f.merge().await.0, 409);
    assert!(!f.ask("<urn:a> <urn:p> <urn:branch-new>").await);
}

#[tokio::test]
async fn cf_sd007_get_and_ec_share_effective_deletions() {
    let f = Fixture::new().await;
    f.update(r#"PREFIX ec: <https://rena.dev/ec#>
      PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
      INSERT DATA {
        <urn:f> ec:fluentOf <urn:room>; ec:prop <urn:door>; ec:value "open" .
        <urn:start> a ec:Event; ec:happensAt "2026-01-01T00:00:00Z"^^xsd:dateTime; ec:initiates <urn:f> .
        <urn:end> a ec:Event; ec:happensAt "2026-01-01T01:00:00Z"^^xsd:dateTime; ec:terminates <urn:f> .
      }"#).await;
    assert_eq!(
        f.create(&[("name", "urn:sc"), ("deleteGraph", "urn:del")])
            .await
            .0,
        201
    );
    f.update(
        "INSERT DATA { GRAPH <urn:del> { <urn:end> <https://rena.dev/ec#terminates> <urn:f> } }",
    )
    .await;
    let r = f
        .client
        .get(format!("{}/scenario", f.url))
        .query(&[("name", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(!text.contains("terminates"), "{text}");
    let r = f
        .client
        .get(format!("{}/ec/intervals", f.url))
        .query(&[("scenario", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["fluents"].as_array().unwrap().len(), 1);
    assert_eq!(
        body["fluents"][0]["intervals"][0][0],
        "2026-01-01T00:00:00Z"
    );
    assert!(body["fluents"][0]["intervals"][0][1].is_null());
    assert!(
        f.ask("<urn:end> <https://rena.dev/ec#terminates> <urn:f>")
            .await
    );
}

#[tokio::test]
async fn cf_sd008_merge_updates_reasoning_and_empty_branch() {
    let dir = tempfile::tempdir().unwrap();
    let data = DiskDataset::open(dir.path(), 1).unwrap();
    let state = AppState::new(HashMap::from([("cg".into(), data)]), Vec::new())
        .with_reasoner(Some(rena_fuseki::state::ReasonerConfig::Rdfs));
    let f = Fixture::with_state(dir, state).await;
    f.update("INSERT DATA { <urn:A> <http://www.w3.org/2000/01/rdf-schema#subClassOf> <urn:B> }")
        .await;
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 201);
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:person> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:A> } }").await;
    let (status, body) = f.merge().await;
    assert_eq!(status, 200, "{body}");
    assert!(
        f.ask("<urn:person> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <urn:B>")
            .await
    );
    // Changes after Merged cannot replay the old fork.
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:late> <urn:p> <urn:v> } }")
        .await;
    assert_eq!(f.merge().await.1["appliedAdds"], 0);
    assert!(!f.ask("<urn:late> <urn:p> <urn:v>").await);
}

#[tokio::test]
async fn cf_sd009_removing_addition_is_not_a_baseline_deletion() {
    let f = Fixture::new().await;
    f.update("INSERT DATA { <urn:a> <urn:p> <urn:b> }").await;
    assert_eq!(
        f.create(&[("name", "urn:sc"), ("deleteGraph", "urn:del")])
            .await
            .0,
        201
    );
    f.update("INSERT DATA { GRAPH <urn:sc> { <urn:a> <urn:p> <urn:b> } }")
        .await;
    f.update("DELETE DATA { GRAPH <urn:sc> { <urn:a> <urn:p> <urn:b> } }")
        .await;
    let (status, body) = f.merge().await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["appliedDels"], 0);
    assert_eq!(body["appliedAdds"], 0);
    assert!(f.ask("<urn:a> <urn:p> <urn:b>").await);
}

#[tokio::test]
async fn cg_get_preserves_rdf12_triple_terms() {
    let f = Fixture::new().await;
    f.update("INSERT DATA { <urn:a> <urn:p> <<( <urn:s> <urn:p> <urn:o> )>> }")
        .await;
    assert_eq!(f.create(&[("name", "urn:sc")]).await.0, 201);
    let r = f
        .client
        .get(format!("{}/scenario", f.url))
        .query(&[("name", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let text = r.text().await.unwrap();
    assert!(text.contains("<<( <urn:s> <urn:p> <urn:o> )>>"), "{text}");
}
