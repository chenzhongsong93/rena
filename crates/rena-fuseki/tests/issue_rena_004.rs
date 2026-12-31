//! ISSUE-RENA-004 / approved 0.3.1 design §7: InProc HTTP physical export.
use rena_fuseki::{routes::router, state::AppState};
use rena_storage::DiskDataset;
use serde_json::Value;
use std::collections::HashMap;

const FIXTURE: &str = r#"PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>
INSERT DATA {
 _:shared <urn:w6:link> <urn:w6:default-only> .
 <urn:w6:same> <urn:w6:p> "duplicate" .
 GRAPH <urn:w6:A> { _:shared <urn:w6:typed> "01"^^xsd:integer . <urn:w6:same> <urn:w6:p> "duplicate" . }
 GRAPH <urn:w6:B> { _:shared <urn:w6:label> "名字"@zh-Hans . }
 GRAPH <urn:w6:ontology> { <urn:w6:Class> a <http://www.w3.org/2002/07/owl#Class> . }
}"#;

async fn service(union: bool) -> (tempfile::TempDir, String, tokio::task::JoinHandle<()>) {
    service_config(union, false).await
}

async fn service_config(
    union: bool,
    secured: bool,
) -> (tempfile::TempDir, String, tokio::task::JoinHandle<()>) {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let mut datasets = HashMap::new();
    datasets.insert("fixture".to_string(), ds);
    let mut st = AppState::new(datasets, Vec::new());
    if secured {
        st.auth = Some(std::sync::Arc::new(HeaderAuth));
        st.acl = Some(std::sync::Arc::new(DatasetAcl));
    }
    if union {
        st.union_default_graphs
            .write()
            .unwrap()
            .insert("fixture".into());
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(st);
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (dir, base, handle)
}

struct HeaderAuth;
impl rena_fuseki::auth::AuthPolicy for HeaderAuth {
    fn verify(&self, h: &axum::http::HeaderMap) -> Result<(), String> {
        self.authenticate(h).map(|_| ())
    }
    fn authenticate(
        &self,
        h: &axum::http::HeaderMap,
    ) -> Result<rena_fuseki::auth::VerifiedUser, String> {
        let user = h
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .ok_or("missing identity")?;
        if !matches!(user, "reader" | "writer" | "other-tenant") {
            return Err("invalid identity".into());
        }
        Ok(rena_fuseki::auth::VerifiedUser {
            tenant: if user == "other-tenant" {
                "other"
            } else {
                "default"
            }
            .into(),
            user: user.into(),
        })
    }
}
struct DatasetAcl;
impl rena_fuseki::auth::AclPolicy for DatasetAcl {
    fn authorize(&self, tenant: &str, user: &str, ds: &str, op: rena_fuseki::auth::Op) -> bool {
        tenant == "default"
            && user == "reader"
            && ds == "fixture"
            && op == rena_fuseki::auth::Op::Read
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}
async fn update(c: &reqwest::Client, base: &str, text: &str) {
    let r = c
        .post(format!("{base}/dataset/fixture/update"))
        .header("Content-Type", "application/sparql-update")
        .body(text.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204, "{}", r.text().await.unwrap());
}

#[tokio::test]
async fn physical_export_preserves_graphs_terms_and_empty_inventory_in_both_union_modes() {
    for union in [false, true] {
        let (_dir, base, handle) = service(union).await;
        let c = client();
        update(&c, &base, FIXTURE).await;
        update(&c, &base, "CREATE GRAPH <urn:w6:empty>").await;
        let r = c
            .get(format!("{base}/dataset/fixture/export"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
        let j: Value = r.json().await.unwrap();
        assert_eq!(j["profile"], "rena-physical-dataset/1");
        assert_eq!(j["complete"], true);
        assert_eq!(j["quadCount"], 6);
        assert!(j["snapshotVersion"].is_u64());
        assert_eq!(j["namedGraphs"].as_array().unwrap().len(), 4);
        assert!(j["namedGraphs"]
            .as_array()
            .unwrap()
            .contains(&Value::String("urn:w6:empty".into())));
        let nq = j["nquads"].as_str().unwrap();
        assert_eq!(nq.lines().count(), 6);
        assert_eq!(nq.matches("\"duplicate\"").count(), 2);
        assert!(nq.contains("\"01\"^^<http://www.w3.org/2001/XMLSchema#integer>"));
        assert!(nq.contains("\"名字\"@zh-Hans"));
        let blank: Vec<_> = nq
            .lines()
            .filter(|s| s.starts_with("_:"))
            .map(|s| s.split_whitespace().next().unwrap())
            .collect();
        assert_eq!(blank.len(), 3);
        assert!(blank.iter().all(|b| *b == blank[0]));
        handle.abort();
        let _ = handle.await;
    }
}

#[tokio::test]
async fn pinned_export_stays_at_a_and_budget_failures_never_claim_complete() {
    let (_dir, base, handle) = service(true).await;
    let c = client();
    update(&c, &base, FIXTURE).await;
    let pin: Value = c
        .post(format!("{base}/dataset/fixture/pins"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ticket = pin["ticketId"]
        .as_u64()
        .or_else(|| pin["id"].as_u64())
        .expect("pin id");
    update(
        &c,
        &base,
        "INSERT DATA { <urn:after> <urn:p> <urn:o> }; CREATE GRAPH <urn:after-empty>",
    )
    .await;
    let old: Value = c
        .get(format!("{base}/dataset/fixture/export?version={ticket}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(old["quadCount"], 6);
    assert!(!old["nquads"].as_str().unwrap().contains("urn:after"));
    for param in ["maxQuads=5", "maxGraphs=1", "maxBytes=16"] {
        let r = c
            .get(format!("{base}/dataset/fixture/export?{param}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 413);
        assert!(!r.text().await.unwrap().contains("\"complete\":true"));
    }
    let r = c
        .get(format!("{base}/dataset/fixture/export?maxQuads=0"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = c
        .get(format!("{base}/dataset/fixture/export?version=999999"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 410);
    for accept in ["application/n-quads", "application/json;q=0, */*;q=1"] {
        let r = c
            .get(format!("{base}/dataset/fixture/export"))
            .header("Accept", accept)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 406);
    }
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn export_is_dataset_read_and_fails_closed_for_missing_or_cross_scope_identity() {
    let (_dir, base, handle) = service_config(false, true).await;
    let c = client();
    for (user, ds, expected) in [
        (None, "fixture", 401),
        (Some("invalid"), "fixture", 401),
        (Some("writer"), "fixture", 403),
        (Some("other-tenant"), "fixture", 403),
        (Some("reader"), "other", 403),
        (Some("reader"), "fixture", 200),
    ] {
        let mut req = c.get(format!("{base}/dataset/{ds}/export"));
        if let Some(user) = user {
            req = req.header("x-user", user);
        }
        let resp = req.send().await.unwrap();
        assert_eq!(
            resp.status().as_u16(),
            expected,
            "user={user:?}, dataset={ds}"
        );
    }
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn directional_literal_and_unsupported_backends_do_not_export_a_partial_dataset() {
    let (_dir, base, handle) = service(false).await;
    let c = client();
    update(
        &c,
        &base,
        "INSERT DATA { <urn:s> <urn:p> \"abc\"@en--ltr . }",
    )
    .await;
    let r = c
        .get(format!("{base}/dataset/fixture/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 422);
    handle.abort();
    let _ = handle.await;
    let mut datasets = HashMap::new();
    datasets.insert("memory".into(), rena_storage::MemoryDataset::new(1));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(AppState::new(datasets, Vec::new()));
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let r = c
        .get(format!("{base}/dataset/memory/export"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 501);
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn gsp_empty_named_creation_merge_and_delete_use_graph_identity() {
    let (_dir, base, handle) = service(false).await;
    let c = client();
    let url = format!("{base}/dataset/fixture/data?graph=urn%3Agsp%3Aempty");
    let r = c
        .put(&url)
        .header("Content-Type", "application/n-triples")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{}", r.text().await.unwrap());
    let j: Value = c
        .get(format!("{base}/dataset/fixture/export"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["quadCount"], 0);
    assert_eq!(j["namedGraphs"], serde_json::json!(["urn:gsp:empty"]));
    let r = c
        .post(&url)
        .header("Content-Type", "application/n-triples")
        .body("<urn:s> <urn:p> <urn:o> .")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(c.delete(&url).send().await.unwrap().status(), 204);
    assert_eq!(c.delete(&url).send().await.unwrap().status(), 404);
    let j: Value = c
        .get(format!("{base}/dataset/fixture/export"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["quadCount"], 0);
    assert_eq!(j["namedGraphs"], serde_json::json!([]));
    let r = c
        .post(&url)
        .header("Content-Type", "text/turtle")
        .body("# no triples\n")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);
    let j: Value = c
        .get(format!("{base}/dataset/fixture/export"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(j["namedGraphs"], serde_json::json!(["urn:gsp:empty"]));
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn migrated_unknown_history_allows_gsp_mutations_without_complete_export() {
    use rena_rdf::{NamedNode, Quad, Term};
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    let legacy_q = Quad {
        g: Some(NamedNode::new("urn:legacy")),
        s: Term::NamedNode(NamedNode::new("urn:s")),
        p: NamedNode::new("urn:p"),
        o: Term::NamedNode(NamedNode::new("urn:o")),
    };
    rena_storage::write_legacy_dir_for_tests(
        &source_path,
        1,
        5,
        1,
        0,
        std::slice::from_ref(&legacy_q),
        &[],
        false,
    )
    .unwrap();
    let source = DiskDataset::open_legacy_v5_readonly(&source_path, 1).unwrap();
    let target_path = dir.path().join("target");
    source.copy_legacy_to(&target_path).unwrap();
    drop(source);
    let mut datasets = HashMap::new();
    datasets.insert(
        "fixture".into(),
        DiskDataset::open(&target_path, 1).unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = router(AppState::new(datasets, Vec::new()));
    let handle = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let c = client();
    let url = format!("{base}/dataset/fixture/data?graph=urn%3Anew");
    assert_eq!(
        c.put(&url)
            .header("Content-Type", "application/n-triples")
            .body("<urn:new> <urn:p> <urn:o> .")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert_eq!(c.delete(&url).send().await.unwrap().status(), 204);
    assert_eq!(
        c.get(format!("{base}/dataset/fixture/export"))
            .send()
            .await
            .unwrap()
            .status(),
        501
    );
    let j: Value = c
        .get(format!("{base}/dataset/fixture/sparql"))
        .query(&[("query", "SELECT ?g WHERE { GRAPH ?g {} }")])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = j["results"]["bindings"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["g"]["value"], "urn:legacy");
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn physical_export_v2_exports_rdf12_roundtrip_and_preserves_v1_strict_rejection() {
    use rena_rdf::parser::{nquads_star::NQuadsStarParser, RdfParser};
    use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_storage::{Dataset, WriteTx};

    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("urn:w93:alice")),
        NamedNode::new("urn:w93:knows"),
        Term::NamedNode(NamedNode::new("urn:w93:bob")),
    );
    let q1 = Quad {
        g: Some(NamedNode::new("urn:w93:graph")),
        s: Term::NamedNode(NamedNode::new("urn:w93:claim")),
        p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
        o: Term::Triple(std::sync::Arc::new(inner.clone())),
    };
    let q2 = Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("urn:w93:greeting")),
        p: NamedNode::new("urn:w93:text"),
        o: Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    };
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&q1).unwrap();
        tx.insert(&q2).unwrap();
        tx.commit().unwrap();
    }

    let mut datasets = HashMap::new();
    datasets.insert("fixture".into(), ds);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(datasets, Vec::new())))
            .await
            .unwrap()
    });
    let c = client();

    // v1 default & explicit v1 fail closed with 422 on RDF 1.2 terms
    assert_eq!(
        c.get(format!("{base}/dataset/fixture/export"))
            .send()
            .await
            .unwrap()
            .status(),
        422
    );
    assert_eq!(
        c.get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F1"
        ))
        .send()
        .await
        .unwrap()
        .status(),
        422
    );
    // unknown profile -> 400
    assert_eq!(
        c.get(format!("{base}/dataset/fixture/export?profile=unknown%2F9"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // v2 with URL-encoded profile succeeds, sets rdfVersion 1.2, and roundtrips via NQuadsStarParser
    let res = c
        .get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["profile"], "rena-physical-dataset/2");
    assert_eq!(body["rdfVersion"], "1.2");
    assert_eq!(body["quadCount"], 2);
    let nq = body["nquads"].as_str().unwrap();
    let parsed: Vec<Quad> = NQuadsStarParser
        .parse(nq.as_bytes())
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(parsed.len(), 2);
    assert!(parsed.contains(&q1));
    assert!(parsed.contains(&q2));

    // Also test v2 fails closed (422) if a subject-position Term::Triple exists
    update(
        &c,
        &base,
        "INSERT DATA { <<( <urn:w93:a> <urn:w93:b> <urn:w93:c> )>> <urn:w93:p> \"x\" . }",
    )
    .await;
    let res_bad = c
        .get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res_bad.status(), 422);

    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn ec_intervals_renders_structured_triple_json() {
    use rena_rdf::term::{NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_storage::{Dataset, WriteTx};

    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let subj_tt = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        Term::NamedNode(NamedNode::new("urn:ec:s")),
        NamedNode::new("urn:ec:p"),
        Term::NamedNode(NamedNode::new("urn:ec:o")),
    )));
    let ev = Term::NamedNode(NamedNode::new("urn:ec:ev1"));
    let fluent = Term::NamedNode(NamedNode::new("urn:ec:f1"));
    {
        let mut tx = ds.begin_write().unwrap();
        let insert = |tx: &mut Box<<DiskDataset as Dataset>::Tx>, s, p: &str, o| {
            tx.insert(&Quad::triple(s, NamedNode::new(p), o)).unwrap();
        };
        insert(
            &mut tx,
            ev.clone(),
            "https://rena.dev/ec#happensAt",
            Term::Literal(rena_rdf::term::Literal {
                lexical: "10".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        );
        insert(&mut tx, ev, "https://rena.dev/ec#initiates", fluent.clone());
        insert(
            &mut tx,
            fluent.clone(),
            "https://rena.dev/ec#fluentOf",
            subj_tt,
        );
        insert(
            &mut tx,
            fluent.clone(),
            "https://rena.dev/ec#prop",
            Term::NamedNode(NamedNode::new("urn:ec:held")),
        );
        insert(
            &mut tx,
            fluent,
            "https://rena.dev/ec#value",
            Term::NamedNode(NamedNode::new("urn:ec:val")),
        );
        tx.commit().unwrap();
    }

    let mut datasets = HashMap::new();
    datasets.insert("fixture".into(), ds);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(datasets, Vec::new())))
            .await
            .unwrap()
    });
    let j: Value = client()
        .get(format!("{base}/dataset/fixture/ec/intervals"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fluents = j["fluents"].as_array().unwrap();
    assert_eq!(fluents.len(), 1);
    assert_eq!(fluents[0]["s"]["type"], "triple");
    assert_eq!(fluents[0]["s"]["subject"], "urn:ec:s");
    assert_eq!(fluents[0]["s"]["predicate"], "urn:ec:p");
    assert_eq!(fluents[0]["s"]["object"], "urn:ec:o");
    handle.abort();
    let _ = handle.await;
}

#[tokio::test]
async fn physical_export_v2_exports_gsp_uploaded_blank_nodes_and_rdf12_roundtrip() {
    use rena_rdf::parser::{nquads_star::NQuadsStarParser, RdfParser};

    let (_dir, base, handle) = service(false).await;
    let c = client();

    // Upload SHACL Turtle with anonymous blank node property shape via GSP PUT.
    let shapes_ttl = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <http://ex/> .
        ex:PersonShape a sh:NodeShape ;
            sh:targetClass ex:Person ;
            sh:property [ sh:path ex:name ; sh:minCount 1 ; ] .
    "#;
    let put_res = c
        .put(format!(
            "{base}/dataset/fixture/data?graph=http%3A%2F%2Fex%2Fshapes"
        ))
        .header("Content-Type", "text/turtle")
        .body(shapes_ttl)
        .send()
        .await
        .unwrap();
    assert!(put_res.status().is_success());

    // Add RDF 1.2 triple term & directional literal via SPARQL Update.
    update(
        &c,
        &base,
        r#"
        INSERT DATA {
            <urn:w93:greeting> <urn:w93:text> "مرحبا"@ar--rtl .
            GRAPH <urn:w93:graph> {
                <urn:w93:claim> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <urn:w93:alice> <urn:w93:knows> <urn:w93:bob> )>> .
            }
        }
        "#,
    )
    .await;

    // v1 rejects RDF 1.2 with 422, v2 exports both RDF 1.2 terms and GSP blank nodes cleanly.
    assert_eq!(
        c.get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F1"
        ))
        .send()
        .await
        .unwrap()
        .status(),
        422
    );
    let res = c
        .get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["profile"], "rena-physical-dataset/2");
    assert_eq!(body["rdfVersion"], "1.2");
    let nq = body["nquads"].as_str().unwrap();
    let parsed: Vec<_> = NQuadsStarParser
        .parse(nq.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(!parsed.is_empty());

    handle.abort();
    let _ = handle.await;
}

/// Issue #107 问题一回归：GSP PUT 匿名空白节点 + RDF 1.2 方向性字面量 →
/// `GET /export?profile=rena-physical-dataset/2` 不泄露 `_:__*` →
/// **零客户端标签改写**直接经 `POST /update` (`INSERT DATA`) 回喂第二数据集成功。
#[tokio::test]
async fn issue_107_gsp_put_physical_export_v2_roundtrips_directly_via_insert_data() {
    let (_dir1, base1, handle1) = service(false).await;
    let (_dir2, base2, handle2) = service(false).await;
    let c = client();

    let payload = "<urn:x:doc> <urn:x:note> [ <urn:x:v> \"shadow-7\"@en--ltr ] .\n";
    let put_res = c
        .put(format!("{base1}/dataset/fixture/data?graph=urn%3Ax%3Ag"))
        .header("Content-Type", "text/turtle")
        .body(payload)
        .send()
        .await
        .unwrap();
    assert!(put_res.status().is_success(), "{}", put_res.status());

    let export_res = c
        .get(format!(
            "{base1}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(export_res.status(), 200);
    let body: Value = export_res.json().await.unwrap();
    let nq = body["nquads"].as_str().unwrap();
    assert!(
        !nq.contains("_:__"),
        "exported nquads must not leak _:__ reserved blank node labels:\n{nq}"
    );

    // 按 N-Quads graph suffix 分组直接拼 INSERT DATA（不做任何客户端空白节点重映射）
    let mut default_lines = Vec::new();
    let mut graph_lines: HashMap<String, Vec<String>> = HashMap::new();
    for line in nq.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let trimmed = line.strip_suffix('.').unwrap_or(line).trim_end();
        if let Some(pos) = trimmed.rfind('<') {
            if trimmed[pos..].ends_with('>') && trimmed[..pos].ends_with(' ') {
                let candidate_graph = &trimmed[pos + 1..trimmed.len() - 1];
                let spo = trimmed[..pos].trim_end();
                // 仅当末尾 <...> 前已有 3 个 term 时才当作 graph（避免把宾语 <iri> 当成图）
                if spo.starts_with("<urn:") || spo.starts_with("_:") {
                    let count_spaces = spo.split_whitespace().count();
                    if count_spaces >= 3 && !spo.ends_with("^^") {
                        graph_lines
                            .entry(candidate_graph.to_string())
                            .or_default()
                            .push(format!("{spo} ."));
                        continue;
                    }
                }
            }
        }
        default_lines.push(line.to_string());
    }

    let mut insert_body = String::from("INSERT DATA {\n");
    for l in &default_lines {
        insert_body.push_str("  ");
        insert_body.push_str(l);
        insert_body.push('\n');
    }
    for (g, lines) in &graph_lines {
        insert_body.push_str(&format!("  GRAPH <{g}> {{\n"));
        for l in lines {
            insert_body.push_str("    ");
            insert_body.push_str(l);
            insert_body.push('\n');
        }
        insert_body.push_str("  }\n");
    }
    insert_body.push_str("}\n");

    let upd_res = c
        .post(format!("{base2}/dataset/fixture/update"))
        .header("Content-Type", "application/sparql-update")
        .body(insert_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(
        upd_res.status(),
        204,
        "direct INSERT DATA import must succeed without client bnode remapping; body=\n{insert_body}\nerr={}",
        upd_res.text().await.unwrap()
    );

    let sel: Value = c
        .get(format!("{base2}/dataset/fixture/sparql"))
        .query(&[(
            "query",
            "SELECT ?o WHERE { GRAPH <urn:x:g> { <urn:x:doc> <urn:x:note> ?n . ?n <urn:x:v> ?o } }",
        )])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = sel["results"]["bindings"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{sel}");
    assert_eq!(rows[0]["o"]["value"], "shadow-7");
    assert_eq!(rows[0]["o"]["xml:lang"], "en");
    assert_eq!(rows[0]["o"]["its:dir"], "ltr");

    // 验证 GSP GET Turtle 导出同样可无改写直接导入
    let gsp_ttl = c
        .get(format!("{base1}/dataset/fixture/data?graph=urn%3Ax%3Ag"))
        .header("Accept", "text/turtle")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!gsp_ttl.contains("_:__"), "{gsp_ttl}");
    let gsp_upd = c
        .post(format!("{base2}/dataset/fixture/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!(
            "INSERT DATA {{ GRAPH <urn:x:g2> {{\n{gsp_ttl}\n}} }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(gsp_upd.status(), 204);

    handle1.abort();
    handle2.abort();
    let _ = handle1.await;
    let _ = handle2.await;
}

/// Issue #107 历史遗留盘面回归：0.10.1/0.10.2 已落盘的 `_:__upd_*` 空白节点
/// （含普通位置、嵌套 `Term::Triple` 及已有 `exp_bn_0` 共存）在 v2 导出和 GSP GET 时
/// 自动无冲突重映射为合法 `exp_bn_*` 并可直接 `INSERT DATA` 往返；原始别名冲突仍 422。
#[tokio::test]
async fn issue_107_legacy_persisted_reserved_bnodes_remap_without_collision() {
    use rena_rdf::parser::{nquads_star::NQuadsStarParser, RdfParser};
    use rena_rdf::term::{NamedNode, Quad, Term};
    use rena_rdf::triple_term::TripleTerm;
    use rena_storage::{Dataset, WriteTx};

    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).unwrap();
    let legacy_bn = Term::BlankNode("__upd_0_0_0_b1-gen1".into());
    let existing_exp = Term::BlankNode("exp_bn_0".into());
    let nested = Term::Triple(std::sync::Arc::new(TripleTerm::new(
        legacy_bn.clone(),
        NamedNode::new("urn:x:inner"),
        Term::NamedNode(NamedNode::new("urn:x:val")),
    )));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:x:legacy")),
            s: Term::NamedNode(NamedNode::new("urn:x:s")),
            p: NamedNode::new("urn:x:link"),
            o: legacy_bn.clone(),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:x:legacy")),
            s: legacy_bn,
            p: NamedNode::new("urn:x:tag"),
            o: Term::NamedNode(NamedNode::new("urn:x:v1")),
        })
        .unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new("urn:x:legacy")),
            s: existing_exp,
            p: NamedNode::new("urn:x:occupied"),
            o: Term::NamedNode(NamedNode::new("urn:x:keep")),
        })
        .unwrap();
        tx.insert(&Quad {
            g: None,
            s: Term::NamedNode(NamedNode::new("urn:x:claim")),
            p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            o: nested,
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let mut datasets = HashMap::new();
    datasets.insert("fixture".into(), ds);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(AppState::new(datasets, Vec::new())))
            .await
            .unwrap()
    });
    let c = client();

    let res = c
        .get(format!(
            "{base}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let nq = body["nquads"].as_str().unwrap();
    assert!(!nq.contains("_:__"), "must remap legacy _:__upd_:\n{nq}");
    assert!(
        nq.contains("_:exp_bn_0 "),
        "must preserve existing exp_bn_0:\n{nq}"
    );
    assert!(
        nq.contains("_:exp_bn_1"),
        "must pick collision-free exp_bn_1 for legacy node:\n{nq}"
    );
    let parsed: Vec<_> = NQuadsStarParser
        .parse(nq.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(parsed.len(), 4);

    // 验证重映射后可经 SPARQL Update 解析直接回喂（含嵌套 TripleTerm）
    let (_dir2, base2, handle2) = service(false).await;
    let gsp_nt = c
        .get(format!(
            "{base}/dataset/fixture/data?graph=urn%3Ax%3Alegacy"
        ))
        .header("Accept", "application/n-triples")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        !gsp_nt.contains("_:__"),
        "GSP GET must also sanitize _:__:\n{gsp_nt}"
    );
    let upd = c
        .post(format!("{base2}/dataset/fixture/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!(
            "INSERT DATA {{ GRAPH <urn:x:reimported> {{\n{gsp_nt}\n}} }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(upd.status(), 204);

    // 原始别名冲突（"same" vs "_:same"）在重映射路径下仍须返回 422
    handle.abort();
    handle2.abort();
    let _ = handle.await;
    let _ = handle2.await;

    let dir_bad = tempfile::tempdir().unwrap();
    let ds_bad = DiskDataset::open(dir_bad.path(), 1).unwrap();
    {
        let mut tx = ds_bad.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::BlankNode("same".into()),
            NamedNode::new("urn:x:p"),
            Term::BlankNode("_:same".into()),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let mut bad_map = HashMap::new();
    bad_map.insert("fixture".into(), ds_bad);
    let listener_bad = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_bad = format!("http://{}", listener_bad.local_addr().unwrap());
    let handle_bad = tokio::spawn(async move {
        axum::serve(listener_bad, router(AppState::new(bad_map, Vec::new())))
            .await
            .unwrap()
    });
    assert_eq!(
        c.get(format!(
            "{base_bad}/dataset/fixture/export?profile=rena-physical-dataset%2F2"
        ))
        .send()
        .await
        .unwrap()
        .status(),
        422
    );
    handle_bad.abort();
    let _ = handle_bad.await;
}
