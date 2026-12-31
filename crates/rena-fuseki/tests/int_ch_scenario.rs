//! CH-SC-001~004: enterprise scenario operations over real HTTP/storage.

use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser};
use rena_fuseki::state::AppState;
use rena_storage::DiskDataset;
use reqwest::{Client, Response};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[tokio::test]
async fn ch_sc005_patch_removes_both_graphs_and_duplicate_is_noop() {
    let f = Fixture::plain(&["a"]).await;
    f.update("a", "INSERT DATA { <urn:s> <urn:p> <urn:old> }")
        .await;
    assert_eq!(f.create("a", "urn:sc", "urn:del").await.status(), 201);
    let old = triple("urn:s", "urn:p", uri("urn:old"));
    let new = triple("urn:s", "urn:p", uri("urn:new"));
    let before = f.preview("a", "urn:sc").await;
    let r = f
        .client
        .post(f.url("a", "/scenario/patch"))
        .json(&patch(
            "urn:sc",
            &before,
            json!({"insert":[new],"remove":[]}),
            json!({"insert":[old],"remove":[]}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let fresh = f.preview("a", "urn:sc").await;
    let r = f
        .client
        .post(f.url("a", "/scenario/patch"))
        .json(&patch(
            "urn:sc",
            &fresh,
            json!({"insert":[new],"remove":[]}),
            json!({"insert":[old],"remove":[]}),
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        r["appliedInserts"], 0,
        "duplicate inserts must be a true no-op"
    );
    assert_eq!(r["version"], fresh["version"]);
    let r = f
        .client
        .post(f.url("a", "/scenario/patch"))
        .json(&patch(
            "urn:sc",
            &fresh,
            json!({"insert":[],"remove":[new]}),
            json!({"insert":[],"remove":[old]}),
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(r["appliedRemoves"], 2);
    assert!(!f.ask("a", "GRAPH <urn:sc> { ?s ?p ?o }").await);
    assert!(!f.ask("a", "GRAPH <urn:del> { ?s ?p ?o }").await);
}

#[tokio::test]
async fn ch_sc006_old_preview_cannot_authorize_recreated_registration() {
    let f = Fixture::plain(&["a"]).await;
    assert_eq!(f.create("a", "urn:sc", "urn:del").await.status(), 201);
    let before = f.preview("a", "urn:sc").await;
    assert_eq!(
        f.client
            .delete(f.url("a", "/scenario"))
            .query(&[("name", "urn:sc")])
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(f.create("a", "urn:sc", "urn:del").await.status(), 201);
    let after = f.preview("a", "urn:sc").await;
    assert_ne!(before["previewDigest"], after["previewDigest"]);
    let r = f
        .client
        .post(f.url("a", "/scenario/patch"))
        .json(&patch(
            "urn:sc",
            &before,
            json!({"insert":[triple("urn:s","urn:p",uri("urn:o"))],"remove":[]}),
            json!({"insert":[],"remove":[]}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
}

#[tokio::test]
async fn ch_sc007_managed_model_graphs_are_readable_bases_but_never_merge_targets() {
    let f = Fixture::plain(&["a"]).await;
    let r = f
        .client
        .post(f.url("a", "/scenario"))
        .query(&[
            ("name", "urn:sc"),
            ("deleteGraph", "urn:del"),
            ("baseGraph", "urn:rena:sd:model-revision:test"),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    assert_eq!(f.preview("a", "urn:sc").await["mergeable"], false);
    let r = f
        .client
        .post(f.url("a", "/scenario/merge"))
        .json(&json!({"name":"urn:sc"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 409);
    assert_eq!(
        f.create("a", "urn:rena:sd:catalog:forbidden", "urn:other-del")
            .await
            .status(),
        400
    );
}

#[tokio::test]
async fn ch_sc008_invalid_rdf_terms_never_enter_patch_graphs() {
    let f = Fixture::plain(&["a"]).await;
    assert_eq!(f.create("a", "urn:sc", "urn:del").await.status(), 201);
    let before = f.preview("a", "urn:sc").await;
    for object in [
        json!({"type":"bnode","value":"_:"}),
        json!({"type":"bnode","value":"a.#"}),
        json!({"type":"bnode","value":"bad!label"}),
        json!({"type":"literal","value":"x","xml:lang":""}),
        json!({"type":"literal","value":"x","xml:lang":"en--ltr"}),
        json!({"type":"literal","value":"x","xml:lang":"en--invalid"}),
        json!({"type":"literal","value":"x","datatype":"http://www.w3.org/1999/02/22-rdf-syntax-ns#langString"}),
    ] {
        let r = f
            .client
            .post(f.url("a", "/scenario/patch"))
            .json(&patch(
                "urn:sc",
                &before,
                json!({"insert":[triple("urn:s","urn:p",object)],"remove":[]}),
                json!({"insert":[],"remove":[]}),
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 400);
    }
    assert!(!f.ask("a", "GRAPH <urn:sc> { ?s ?p ?o }").await);
}

struct Fixture {
    base: String,
    client: Client,
    server: tokio::task::JoinHandle<()>,
    _directories: Vec<tempfile::TempDir>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn plain(names: &[&str]) -> Self {
        let mut directories = Vec::new();
        let mut datasets = HashMap::new();
        for name in names {
            let directory = tempfile::tempdir().unwrap();
            datasets.insert(
                (*name).to_string(),
                DiskDataset::open(directory.path(), 1).unwrap(),
            );
            directories.push(directory);
        }
        Self::serve(AppState::new(datasets, Vec::new()), directories).await
    }

    async fn secured() -> Self {
        let directories = vec![tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let datasets = HashMap::from([
            (
                "a".into(),
                DiskDataset::open(directories[0].path(), 1).unwrap(),
            ),
            (
                "b".into(),
                DiskDataset::open(directories[1].path(), 1).unwrap(),
            ),
        ]);
        let state = AppState::with_admin(
            datasets,
            Vec::new(),
            HashSet::new(),
            None,
            false,
            Some(Arc::new(AliceAuth)),
        )
        .with_acl(Some(Arc::new(ScenarioAcl)));
        Self::serve(state, directories).await
    }

    async fn serve(state: AppState<DiskDataset>, directories: Vec<tempfile::TempDir>) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, rena_fuseki::routes::router(state))
                .await
                .unwrap()
        });
        Self {
            base,
            client: Client::builder().no_proxy().build().unwrap(),
            server,
            _directories: directories,
        }
    }

    fn url(&self, dataset: &str, path: &str) -> String {
        format!("{}/dataset/{dataset}{path}", self.base)
    }

    async fn create(&self, dataset: &str, name: &str, delete_graph: &str) -> Response {
        self.client
            .post(self.url(dataset, "/scenario"))
            .query(&[("name", name), ("deleteGraph", delete_graph)])
            .send()
            .await
            .unwrap()
    }

    async fn update(&self, dataset: &str, update: &str) {
        let response = self
            .client
            .post(self.url(dataset, "/update"))
            .header("content-type", "application/sparql-update")
            .body(update.to_string())
            .send()
            .await
            .unwrap();
        assert!(
            response.status().is_success(),
            "{}",
            response.text().await.unwrap()
        );
    }

    async fn preview(&self, dataset: &str, name: &str) -> Value {
        let response = self
            .client
            .get(self.url(dataset, "/scenario/preview"))
            .query(&[("name", name), ("offset", "0"), ("limit", "200")])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
        response.json().await.unwrap()
    }

    async fn ask(&self, dataset: &str, pattern: &str) -> bool {
        self.client
            .get(self.url(dataset, "/query"))
            .query(&[("query", format!("ASK {{ {pattern} }}"))])
            .header("accept", "application/sparql-results+json")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["boolean"]
            .as_bool()
            .unwrap()
    }
}

struct AliceAuth;
impl AuthPolicy for AliceAuth {
    fn verify(&self, _headers: &axum::http::HeaderMap) -> Result<(), String> {
        Ok(())
    }

    fn authenticate(&self, _headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
        Ok(VerifiedUser {
            tenant: "tenant-a".into(),
            user: "alice".into(),
        })
    }
}

struct ScenarioAcl;
impl AclPolicy for ScenarioAcl {
    fn authorize(&self, tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        tenant == "tenant-a"
            && user == "alice"
            && (dataset == "a" || (dataset == "b" && op >= Op::Write))
    }
}

fn uri(value: &str) -> Value {
    json!({"type":"uri","value":value})
}

fn triple(subject: &str, predicate: &str, object: Value) -> Value {
    json!({"s":uri(subject),"p":uri(predicate),"o":object})
}

fn patch(name: &str, preview: &Value, adds: Value, deletes: Value) -> Value {
    json!({
        "name":name,
        "expectedVersion":preview["version"],
        "previewDigest":preview["previewDigest"],
        "adds":adds,
        "deletes":deletes
    })
}

// Covers: operations design §4.3/§5 CH-SC-001 — ACL classification, owner capture,
// dataset isolation and fail-closed unknown scenario paths/methods.
#[tokio::test]
async fn ch_sc001_list_is_authorized_isolated_and_audited() {
    let fixture = Fixture::secured().await;
    assert_eq!(
        fixture
            .create("a", "urn:scenario:a", "urn:delete:a")
            .await
            .status(),
        201
    );
    assert_eq!(
        fixture
            .create("b", "urn:scenario:b", "urn:delete:b")
            .await
            .status(),
        201,
        "write-only dataset can create but cannot list"
    );
    let response = fixture
        .client
        .get(fixture.url("a", "/scenario/list"))
        .query(&[("limit", "50")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["name"], "urn:scenario:a");
    assert_eq!(body["items"][0]["owner"]["tenant"], "tenant-a");
    assert_eq!(body["items"][0]["owner"]["user"], "alice");
    assert!(body["items"][0]["createdAt"].as_u64().unwrap() > 0);
    assert!(body["items"][0]["forkTxid"].is_string());
    body["items"][0]["forkTxid"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert_eq!(
        fixture
            .client
            .get(fixture.url("b", "/scenario/list"))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        fixture
            .client
            .post(fixture.url("a", "/scenario/list"))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    assert_eq!(
        fixture
            .client
            .get(fixture.url("a", "/scenario/unknown"))
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
}

// Covers: operations design §4.3 CH-SC-002 — real net diff, content digest,
// conditional merge and legacy CG create/merge compatibility.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ch_sc002_preview_patch_and_conditional_merge_preserve_real_state() {
    let fixture = Fixture::plain(&["a"]).await;
    fixture
        .update("a", "INSERT DATA { <urn:s> <urn:p> <urn:old> }")
        .await;
    let created = fixture.create("a", "urn:sc", "urn:del").await;
    assert_eq!(created.status(), 201);
    assert!(
        created.json::<Value>().await.unwrap()["forkTxid"].is_number(),
        "legacy create response keeps numeric CG coordinate"
    );
    let before = fixture.preview("a", "urn:sc").await;
    assert!(before["version"].is_string());
    let new = triple("urn:s", "urn:p", uri("urn:new"));
    let old = triple("urn:s", "urn:p", uri("urn:old"));
    let request = patch(
        "urn:sc",
        &before,
        json!({"insert":[new],"remove":[]}),
        json!({"insert":[old],"remove":[]}),
    );
    let response = fixture
        .client
        .post(fixture.url("a", "/scenario/patch"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let stale = fixture
        .client
        .post(fixture.url("a", "/scenario/patch"))
        .json(&request)
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 409);
    let preview = fixture.preview("a", "urn:sc").await;
    assert_eq!(preview["totalAdds"], 1);
    assert_eq!(preview["totalDeletes"], 1);
    assert_eq!(preview["adds"][0]["o"], uri("urn:new"));
    assert_eq!(preview["deletes"][0]["o"], uri("urn:old"));

    fixture
        .update(
            "a",
            "DELETE DATA { GRAPH <urn:sc> { <urn:s> <urn:p> <urn:new> } }; INSERT DATA { GRAPH <urn:sc> { <urn:s> <urn:p> <urn:replacement> } }",
        )
        .await;
    let replacement = fixture.preview("a", "urn:sc").await;
    assert_ne!(preview["previewDigest"], replacement["previewDigest"]);
    assert_eq!(preview["totalAdds"], replacement["totalAdds"]);
    let stale_merge = fixture
        .client
        .post(fixture.url("a", "/scenario/merge"))
        .json(&json!({"name":"urn:sc","expectedVersion":preview["version"],"previewDigest":preview["previewDigest"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_merge.status(), 409);

    let current = fixture.preview("a", "urn:sc").await;
    fixture
        .update("a", "INSERT DATA { <urn:outside> <urn:p> <urn:value> }")
        .await;
    let stale_baseline = fixture
        .client
        .post(fixture.url("a", "/scenario/merge"))
        .json(&json!({"name":"urn:sc","expectedVersion":current["version"],"previewDigest":current["previewDigest"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_baseline.status(), 409);
    let fresh = fixture.preview("a", "urn:sc").await;
    let merged = fixture
        .client
        .post(fixture.url("a", "/scenario/merge"))
        .json(&json!({"name":"urn:sc","expectedVersion":fresh["version"],"previewDigest":fresh["previewDigest"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(merged.status(), 200, "{}", merged.text().await.unwrap());
    assert!(!fixture.ask("a", "<urn:s> <urn:p> <urn:old>").await);
    assert!(fixture.ask("a", "<urn:s> <urn:p> <urn:replacement>").await);
    let legacy_merge = fixture
        .client
        .post(fixture.url("a", "/scenario/merge"))
        .json(&json!({"name":"urn:sc"}))
        .send()
        .await
        .unwrap();
    assert_eq!(legacy_merge.status(), 200);
    assert_eq!(
        legacy_merge.json::<Value>().await.unwrap()["appliedAdds"],
        0
    );
}

// Covers: operations design §4.3 CH-SC-003 — complete parse before transaction,
// RDF 1.2 result fidelity and deterministic stale-CAS under concurrent patches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ch_sc003_patch_is_atomic_rdf12_complete_and_concurrent_cas_safe() {
    let fixture = Fixture::plain(&["a"]).await;
    assert_eq!(fixture.create("a", "urn:sc", "urn:del").await.status(), 201);
    let initial = fixture.preview("a", "urn:sc").await;
    let valid = triple("urn:valid", "urn:p", uri("urn:o"));
    let invalid =
        json!({"s":uri("urn:invalid"),"p":{"type":"literal","value":"bad"},"o":uri("urn:o")});
    let response = fixture
        .client
        .post(fixture.url("a", "/scenario/patch"))
        .json(&patch(
            "urn:sc",
            &initial,
            json!({"insert":[valid,invalid],"remove":[]}),
            json!({"insert":[],"remove":[]}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(fixture.preview("a", "urn:sc").await["totalAdds"], 0);

    let initial = fixture.preview("a", "urn:sc").await;
    let quoted = json!({
        "type":"triple",
        "value":{
            "subject":uri("urn:quoted-s"),
            "predicate":uri("urn:quoted-p"),
            "object":{"type":"literal","value":"chat","xml:lang":"en","its:dir":"ltr"}
        }
    });
    let rdf12 = patch(
        "urn:sc",
        &initial,
        json!({"insert":[triple("urn:left","urn:p",quoted)],"remove":[]}),
        json!({"insert":[],"remove":[]}),
    );
    let response = fixture
        .client
        .post(fixture.url("a", "/scenario/patch"))
        .json(&rdf12)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let rdf12_preview = fixture.preview("a", "urn:sc").await;
    assert_eq!(rdf12_preview["adds"][0]["o"]["type"], "triple");
    assert_eq!(
        rdf12_preview["adds"][0]["o"]["value"]["object"]["its:dir"],
        "ltr"
    );

    let left = patch(
        "urn:sc",
        &rdf12_preview,
        json!({"insert":[triple("urn:concurrent-left","urn:p",uri("urn:o"))],"remove":[]}),
        json!({"insert":[],"remove":[]}),
    );
    let right = patch(
        "urn:sc",
        &rdf12_preview,
        json!({"insert":[triple("urn:right","urn:p",uri("urn:o"))],"remove":[]}),
        json!({"insert":[],"remove":[]}),
    );
    let (left, right) = tokio::join!(
        fixture
            .client
            .post(fixture.url("a", "/scenario/patch"))
            .json(&left)
            .send(),
        fixture
            .client
            .post(fixture.url("a", "/scenario/patch"))
            .json(&right)
            .send()
    );
    let mut statuses = [
        left.unwrap().status().as_u16(),
        right.unwrap().status().as_u16(),
    ];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 409]);
    let preview = fixture.preview("a", "urn:sc").await;
    assert_eq!(preview["totalAdds"], 2);
}

// Covers: operations design §4.3 CH-SC-004 — unregister releases only the pin;
// A/D graph content remains queryable and no process restart recovery is invented.
#[tokio::test]
async fn ch_sc004_close_preserves_addition_and_deletion_graphs() {
    let fixture = Fixture::plain(&["a"]).await;
    assert_eq!(fixture.create("a", "urn:sc", "urn:del").await.status(), 201);
    fixture
        .update(
            "a",
            "INSERT DATA { GRAPH <urn:sc> { <urn:a> <urn:p> <urn:v> } GRAPH <urn:del> { <urn:d> <urn:p> <urn:v> } }",
        )
        .await;
    let response = fixture
        .client
        .delete(fixture.url("a", "/scenario"))
        .query(&[("name", "urn:sc")])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.json::<Value>().await.unwrap()["graphsPreserved"]
        .as_bool()
        .unwrap());
    assert!(
        fixture
            .ask("a", "GRAPH <urn:sc> { <urn:a> <urn:p> <urn:v> }")
            .await
    );
    assert!(
        fixture
            .ask("a", "GRAPH <urn:del> { <urn:d> <urn:p> <urn:v> }")
            .await
    );
    assert_eq!(
        fixture
            .client
            .get(fixture.url("a", "/scenario/detail"))
            .query(&[("name", "urn:sc")])
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}
