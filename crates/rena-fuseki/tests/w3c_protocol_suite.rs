//! W3C 2026-11 HTTP 协议全面对齐端到端一致性套件（Wave B B1）
//!
//! 覆盖：
//! 1. SPARQL 1.2 Service Description（无参 `GET /sparql|query`、`GET /service-description`、`Link: rel="service-desc"`、`Auth/ACL`）
//! 2. HTTP `; version=1.1|1.2|1.2-basic` 媒体参数协商、RDF 1.2 六格式序列化与 `@direction`、不兼容项 `406`、Query 版本解析门控
//! 3. GSP 1.2 `HEAD /data`、缺失具名图 `404`（含空图保真）、单事务原子 `PUT` 解析失败零损回滚
//! 4. SPARQL 1.2 Update `; version=` 与 `using-graph-uri` / `using-named-graph-uri` 覆盖及冲突拒绝
//! 5. 联邦 `SERVICE` JSON 1.2 递归 `triple` 与 `its:dir` 解码
//! 6. `/shacl` 标准 `q` 值降序协商（`q=0` 返 `406`）与 SHACL 1.2 `sh:condition` + `sh:SPARQLRuleTemplate` HTTP 验证
//! 7. SPARQL 1.2 RL `application/sparql-rl` CRUD 与 `NOT GROUND` / `WHERE GROUND` / `GROUP` 只读评估

use rena_fuseki::auth::{AclPolicy, AuthPolicy, Op, VerifiedUser, DEFAULT_TENANT};
use rena_fuseki::routes::router;
use rena_fuseki::service_http::{HttpServiceExecutor, ServiceAllowedHosts};
use rena_fuseki::state::AppState;
use rena_rdf::term::{BaseDir, Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::task::JoinHandle;

const EX: &str = "http://ex.org/";
const SD: &str = "http://www.w3.org/ns/sparql-service-description#";

fn ensure_no_proxy() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
        std::env::set_var("no_proxy", "127.0.0.1,localhost");
    });
}

fn no_proxy_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder().no_proxy().build().unwrap()
}

async fn spawn_router(app: axum::Router) -> (String, JoinHandle<()>) {
    ensure_no_proxy();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), handle)
}

fn build_state(
    ds: MemoryDataset,
    union_default: bool,
    with_service: bool,
) -> AppState<MemoryDataset> {
    let mut datasets = HashMap::new();
    datasets.insert("demo".to_string(), ds);
    let mut union_set = HashSet::new();
    if union_default {
        union_set.insert("demo".to_string());
    }
    let mut st = AppState::with_admin(datasets, Vec::new(), union_set, None, false, None);
    if with_service {
        st = st.with_service_executor(Some(Arc::new(HttpServiceExecutor::new(
            ServiceAllowedHosts::default(),
        ))));
    }
    st
}

fn assert_service_desc_link(headers: &reqwest::header::HeaderMap, ds: &str) {
    let expected = format!("</dataset/{ds}/service-description>; rel=\"service-desc\"");
    let got = headers
        .get("link")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert_eq!(got, expected, "Link header mismatch: {got}");
}

struct HeaderUserAuth;

impl AuthPolicy for HeaderUserAuth {
    fn verify(&self, headers: &axum::http::HeaderMap) -> Result<(), String> {
        if headers.get("x-user").is_some() {
            Ok(())
        } else {
            Err("missing x-user".into())
        }
    }

    fn authenticate(&self, headers: &axum::http::HeaderMap) -> Result<VerifiedUser, String> {
        let user = headers
            .get("x-user")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| "missing x-user".to_string())?;
        Ok(VerifiedUser {
            tenant: DEFAULT_TENANT.to_string(),
            user: user.to_string(),
        })
    }
}

struct ReadOnlyAcl;

impl AclPolicy for ReadOnlyAcl {
    fn authorize(&self, _tenant: &str, user: &str, dataset: &str, op: Op) -> bool {
        dataset == "demo" && user == "reader" && op == Op::Read
    }
}

#[tokio::test]
async fn w3c_service_description_link_and_acl() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad {
            g: Some(NamedNode::new(format!("{EX}g1"))),
            s: Term::NamedNode(NamedNode::new(format!("{EX}s1"))),
            p: NamedNode::new(format!("{EX}p1")),
            o: Term::NamedNode(NamedNode::new(format!("{EX}o1"))),
        })
        .unwrap();
        tx.commit().unwrap();
    }
    let st = build_state(ds, true, true);
    let (base, h) = spawn_router(router(st)).await;
    let client = no_proxy_client();

    // 创建真实空具名图，验证 SD 仅列出真实存在的图
    let put_empty = client
        .put(format!("{base}/dataset/demo/data?graph={EX}empty"))
        .header("Content-Type", "text/turtle")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(put_empty.status(), 201);

    // 无 query 参数 GET /sparql 与 GET /query 均返回 200 Service Description + Link 头
    for ep in ["sparql", "query"] {
        let resp = client
            .get(format!("{base}/dataset/demo/{ep}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(resp.headers().get("content-type").unwrap(), "text/turtle");
        assert_service_desc_link(resp.headers(), "demo");
        let ttl = resp.text().await.unwrap();
        for expected_iri in [
            format!("{SD}Service"),
            format!("{SD}SPARQL11Query"),
            format!("{SD}SPARQL12Query"),
            format!("{SD}SPARQL11Update"),
            format!("{SD}SPARQL12Update"),
            format!("{SD}UnionDefaultGraph"),
            format!("{SD}BasicFederatedQuery"),
            format!("{EX}g1"),
            format!("{EX}empty"),
        ] {
            assert!(
                ttl.contains(&expected_iri),
                "SD missing {expected_iri} on /{ep}:\n{ttl}"
            );
        }
        assert!(
            !ttl.contains("nonexistent"),
            "SD must not fabricate nonexistent graphs:\n{ttl}"
        );
    }

    // 显式只读 /service-description 端点支持 Accept 协商与 406
    let sd_jsonld = client
        .get(format!("{base}/dataset/demo/service-description"))
        .header("Accept", "application/ld+json")
        .send()
        .await
        .unwrap();
    assert_eq!(sd_jsonld.status(), 200);
    assert_eq!(
        sd_jsonld.headers().get("content-type").unwrap(),
        "application/ld+json"
    );
    let parsed: Value = sd_jsonld.json().await.unwrap();
    assert!(parsed.get("@graph").is_some());

    let sd_406 = client
        .get(format!("{base}/dataset/demo/service-description"))
        .header("Accept", "text/plain")
        .send()
        .await
        .unwrap();
    assert_eq!(sd_406.status(), 406);

    // 带空 ?query= 与 POST 缺正文继续返回 400（同时带 Link 头）
    let empty_q = client
        .get(format!("{base}/dataset/demo/sparql?query="))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_q.status(), 400);
    assert_service_desc_link(empty_q.headers(), "demo");

    let empty_post = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .body("")
        .send()
        .await
        .unwrap();
    assert_eq!(empty_post.status(), 400);
    assert_service_desc_link(empty_post.headers(), "demo");

    // POST /update 携带 Link 头
    let upd = client
        .post(format!("{base}/dataset/demo/update"))
        .header("Content-Type", "application/sparql-update")
        .body(format!("INSERT DATA {{ <{EX}u1> <{EX}p> <{EX}v1> }}"))
        .send()
        .await
        .unwrap();
    assert_eq!(upd.status(), 204);
    assert_service_desc_link(upd.headers(), "demo");

    // 缺失 dataset 返回 404
    assert_eq!(
        client
            .get(format!("{base}/dataset/missing/service-description"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        client
            .get(format!("{base}/dataset/missing/sparql"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    h.abort();

    // Auth + ACL：/service-description 与 HEAD /data 归类 Read
    let mut auth_ds = HashMap::new();
    auth_ds.insert("demo".to_string(), MemoryDataset::new(1));
    let mut auth_st = AppState::new(auth_ds, Vec::new());
    auth_st.auth = Some(Arc::new(HeaderUserAuth));
    auth_st.acl = Some(Arc::new(ReadOnlyAcl));
    let (auth_base, ah) = spawn_router(router(auth_st)).await;
    assert_eq!(
        client
            .get(format!("{auth_base}/dataset/demo/service-description"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(format!("{auth_base}/dataset/demo/service-description"))
            .header("x-user", "reader")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .head(format!("{auth_base}/dataset/demo/data?default"))
            .header("x-user", "reader")
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        client
            .put(format!("{auth_base}/dataset/demo/data?default"))
            .header("x-user", "reader")
            .header("Content-Type", "text/turtle")
            .body("")
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    ah.abort();
}

#[tokio::test]
async fn w3c_version_negotiation_rdf12_six_formats_and_406() {
    let ds = MemoryDataset::new(1);
    {
        let mut tx = ds.begin_write().unwrap();
        let tt = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new(format!("{EX}a"))),
            NamedNode::new(format!("{EX}b")),
            Term::NamedNode(NamedNode::new(format!("{EX}c"))),
        )));
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{EX}s"))),
            NamedNode::new(format!("{EX}claim")),
            tt,
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{EX}s"))),
            NamedNode::new(format!("{EX}label")),
            Term::Literal(Literal {
                lexical: "مرحبا".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let st = build_state(ds, false, false);
    let (base, h) = spawn_router(router(st)).await;
    let client = no_proxy_client();

    let construct_all = "CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }";
    for (accept, expected_ct, snippet) in [
        ("text/turtle; VERSION=\"1.2\"", "text/turtle", "<<("),
        (
            "application/n-triples; version=1.2",
            "application/n-triples",
            "@ar--rtl",
        ),
        ("application/trig", "application/trig", "<<("),
        ("application/n-quads", "application/n-quads", "@ar--rtl"),
        (
            "application/rdf+xml",
            "application/rdf+xml",
            "parseType=\"Triple\"",
        ),
    ] {
        let resp = client
            .post(format!("{base}/dataset/demo/query"))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", accept)
            .body(construct_all)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "accept={accept}");
        assert_eq!(resp.headers().get("content-type").unwrap(), expected_ct);
        let body = resp.text().await.unwrap();
        assert!(
            body.contains(snippet),
            "expected {snippet} for {accept}:\n{body}"
        );
    }

    // JSON-LD 遇到 Term::Triple 返 406；有兼容候选时顺延匹配
    let jld_406 = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/ld+json")
        .body(construct_all)
        .send()
        .await
        .unwrap();
    assert_eq!(jld_406.status(), 406);

    let jld_fallback = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/ld+json, text/turtle;q=0.5")
        .body(construct_all)
        .send()
        .await
        .unwrap();
    assert_eq!(jld_fallback.status(), 200);
    assert_eq!(
        jld_fallback.headers().get("content-type").unwrap(),
        "text/turtle"
    );

    // ; version=1.1 / 1.2-basic 遇 TripleTerm 返 406；同格式 1.2 候选顺延匹配；未知 version= 返 406
    for acc in [
        "text/turtle; version=1.1",
        "text/turtle; version=1.2-basic",
        "text/turtle; version=\"9.9\"",
    ] {
        let r = client
            .post(format!("{base}/dataset/demo/query"))
            .header("Content-Type", "application/sparql-query")
            .header("Accept", acc)
            .body(construct_all)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 406, "expected 406 for Accept: {acc}");
    }

    let ver_fallback = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header(
            "Accept",
            "text/turtle; version=1.1, text/turtle; version=\"1.2\"; q=0.5",
        )
        .body(construct_all)
        .send()
        .await
        .unwrap();
    assert_eq!(ver_fallback.status(), 200);

    // 仅含 @ar--rtl 的 CONSTRUCT：JSON-LD 产出 @direction；1.2-basic 放行；1.1 返 406
    let construct_dir =
        format!("CONSTRUCT {{ <{EX}s> <{EX}label> ?l }} WHERE {{ <{EX}s> <{EX}label> ?l }}");
    let jld_dir = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "application/ld+json")
        .body(construct_dir.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(jld_dir.status(), 200);
    let jld_text = jld_dir.text().await.unwrap();
    assert!(jld_text.contains("\"@direction\": \"rtl\""), "{jld_text}");

    let basic_dir = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header(
            "Accept",
            "text/turtle; VERSION=\"1.2-BASIC\"; charset=utf-8",
        )
        .body(construct_dir.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(basic_dir.status(), 200);

    let v11_dir = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .header("Accept", "text/turtle; version=1.1")
        .body(construct_dir.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(v11_dir.status(), 406);

    // Query 解析版本门控：Content-Type & Accept -> parse_query_with_version
    let ct_11_reject = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query; version=\"1.1\"")
        .body(format!(
            "SELECT ?t WHERE {{ BIND(<<( <{EX}a> <{EX}b> <{EX}c> )>> AS ?t) }}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(ct_11_reject.status(), 400);

    let ct_bad_ver = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query; version=9.9")
        .body("ASK {}")
        .send()
        .await
        .unwrap();
    assert_eq!(ct_bad_ver.status(), 400);

    let get_basic_reject = client
        .get(format!("{base}/dataset/demo/query"))
        .query(&[(
            "query",
            format!("SELECT ?t WHERE {{ BIND(<<( <{EX}a> <{EX}b> <{EX}c> )>> AS ?t) }}"),
        )])
        .header(
            "Accept",
            "application/sparql-results+json; version=1.2-basic",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(get_basic_reject.status(), 400);

    // 合法 1.1 查询命中库内 1.2 结果项，Accept version=1.1 返 406
    let select_11_out_406 = client
        .get(format!("{base}/dataset/demo/query"))
        .query(&[("query", "SELECT ?o WHERE { ?s ?p ?o }")])
        .header("Accept", "application/sparql-results+json; version=1.1")
        .send()
        .await
        .unwrap();
    assert_eq!(select_11_out_406.status(), 406);

    h.abort();
}

#[tokio::test]
async fn w3c_gsp_head_404_and_atomic_put_rollback() {
    let st = build_state(MemoryDataset::new(1), false, false);
    let (base, h) = spawn_router(router(st)).await;
    let client = no_proxy_client();

    let missing_url = format!("{base}/dataset/demo/data?graph={EX}missing");
    assert_eq!(client.get(&missing_url).send().await.unwrap().status(), 404);
    assert_eq!(
        client.head(&missing_url).send().await.unwrap().status(),
        404
    );
    assert_eq!(
        client.delete(&missing_url).send().await.unwrap().status(),
        404
    );

    // ?default 恒存在
    let head_def = client
        .head(format!("{base}/dataset/demo/data?default"))
        .send()
        .await
        .unwrap();
    assert_eq!(head_def.status(), 200);
    assert_eq!(
        head_def.headers().get("content-type").unwrap(),
        "text/turtle"
    );
    assert!(head_def.bytes().await.unwrap().is_empty());
    assert_eq!(
        client
            .delete(format!("{base}/dataset/demo/data?default"))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // PUT 创建具名图 → 201，HEAD 返回协商 Content-Type 与空体
    let g1_url = format!("{base}/dataset/demo/data?graph={EX}g1");
    let put_create = client
        .put(&g1_url)
        .header("Content-Type", "text/turtle")
        .body(format!("<{EX}orig> <{EX}p> \"keep\" ."))
        .send()
        .await
        .unwrap();
    assert_eq!(put_create.status(), 201);

    let head_g1 = client
        .head(&g1_url)
        .header("Accept", "application/n-triples")
        .send()
        .await
        .unwrap();
    assert_eq!(head_g1.status(), 200);
    assert_eq!(
        head_g1.headers().get("content-type").unwrap(),
        "application/n-triples"
    );
    assert!(head_g1.bytes().await.unwrap().is_empty());

    // 坏载荷 PUT 与版本违例 PUT 均失败 400 且原图零损保留
    let bad_put = client
        .put(&g1_url)
        .header("Content-Type", "text/turtle")
        .body("not valid turtle {{{")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_put.status(), 400);

    let ver_bad_put = client
        .put(&g1_url)
        .header("Content-Type", "text/turtle; version=1.1")
        .body(format!("<{EX}s> <{EX}p> <<( <{EX}a> <{EX}b> <{EX}c> )>> ."))
        .send()
        .await
        .unwrap();
    assert_eq!(ver_bad_put.status(), 400);

    let get_g1 = client
        .get(&g1_url)
        .header("Accept", "application/n-triples")
        .send()
        .await
        .unwrap();
    assert_eq!(get_g1.status(), 200);
    let body = get_g1.text().await.unwrap();
    assert!(
        body.contains("<http://ex.org/orig>"),
        "original data lost:\n{body}"
    );

    // 空具名图身份：创建 201 -> HEAD/GET 200 -> DELETE 204 -> 后续 GET/HEAD/DELETE 均 404
    let empty_url = format!("{base}/dataset/demo/data?graph={EX}empty");
    assert_eq!(
        client
            .put(&empty_url)
            .header("Content-Type", "text/turtle")
            .body("")
            .send()
            .await
            .unwrap()
            .status(),
        201
    );
    assert_eq!(client.head(&empty_url).send().await.unwrap().status(), 200);
    assert_eq!(client.get(&empty_url).send().await.unwrap().status(), 200);
    assert_eq!(
        client.delete(&empty_url).send().await.unwrap().status(),
        204
    );
    assert_eq!(client.get(&empty_url).send().await.unwrap().status(), 404);
    assert_eq!(client.head(&empty_url).send().await.unwrap().status(), 404);
    assert_eq!(
        client.delete(&empty_url).send().await.unwrap().status(),
        404
    );

    h.abort();
}

#[tokio::test]
async fn w3c_update_version_and_protocol_using() {
    let st = build_state(MemoryDataset::new(1), false, false);
    let (base, h) = spawn_router(router(st)).await;
    let client = no_proxy_client();

    let upd_url = format!("{base}/dataset/demo/update");
    let seed = format!(
        r#"
        PREFIX ex: <{EX}>
        INSERT DATA {{
            ex:sd ex:src "from-def" .
            GRAPH ex:g1 {{ ex:s1 ex:src "from-g1" }}
            GRAPH ex:g2 {{ ex:s2 ex:src "from-g2" }}
        }}
        "#
    );
    assert_eq!(
        client
            .post(&upd_url)
            .header("Content-Type", "application/sparql-update")
            .body(seed)
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // Content-Type ; version= 校验
    assert_eq!(
        client
            .post(&upd_url)
            .header("Content-Type", "application/sparql-update; version=1.1")
            .body(format!("INSERT DATA {{ <{EX}x> <{EX}p> \"hi\"@en--ltr }}"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        client
            .post(&upd_url)
            .header("Content-Type", "application/sparql-update; version=9.9")
            .body(format!("INSERT DATA {{ <{EX}x> <{EX}p> \"ok\" }}"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        client
            .post(&upd_url)
            .header(
                "Content-Type",
                "application/sparql-update; version=\"1.2-basic\""
            )
            .body(format!("INSERT DATA {{ <{EX}x> <{EX}p> \"hi\"@en--ltr }}"))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // URL query using-graph-uri（默认分派）
    assert_eq!(
        client
            .post(&upd_url)
            .query(&[("using-graph-uri", format!("{EX}g1"))])
            .header("Content-Type", "application/sparql-update")
            .body(format!(
                "PREFIX ex: <{EX}> INSERT {{ ?s ex:copied ?o }} WHERE {{ ?s ex:src ?o }}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // URL query using-graph-uri（atomic 单事务分派）
    assert_eq!(
        client
            .post(&upd_url)
            .query(&[("using-graph-uri", format!("{EX}g2"))])
            .header("Content-Type", "application/sparql-update")
            .header("X-Rena-Transaction", "atomic")
            .body(format!(
                "PREFIX ex: <{EX}> INSERT {{ ?s ex:copiedAtomic ?o }} WHERE {{ ?s ex:src ?o }}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // form-urlencoded 传 using-named-graph-uri
    assert_eq!(
        client
            .post(&upd_url)
            .form(&[
                (
                    "update",
                    format!(
                        "PREFIX ex: <{EX}> INSERT {{ ?s ex:namedCopied ?o }} WHERE {{ GRAPH ?g {{ ?s ex:src ?o }} }}"
                    )
                ),
                ("using-named-graph-uri", format!("{EX}g1")),
            ])
            .send()
            .await
            .unwrap()
            .status(),
        204
    );

    // 验证选图精准覆盖
    let q_res: Value = client
        .post(format!("{base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .body(format!(
            "PREFIX ex: <{EX}> SELECT ?c ?ca ?nc WHERE {{ OPTIONAL {{ ?s1 ex:copied ?c }} OPTIONAL {{ ?s2 ex:copiedAtomic ?ca }} OPTIONAL {{ ?s3 ex:namedCopied ?nc }} }}"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = &q_res["results"]["bindings"][0];
    assert_eq!(row["c"]["value"], "from-g1");
    assert_eq!(row["ca"]["value"], "from-g2");
    assert_eq!(row["nc"]["value"], "from-g1");

    // 与 WITH / USING 冲突 → 400
    assert_eq!(
        client
            .post(&upd_url)
            .query(&[("using-graph-uri", format!("{EX}g1"))])
            .header("Content-Type", "application/sparql-update")
            .body(format!(
                "PREFIX ex: <{EX}> WITH ex:g2 INSERT {{ ?s ex:x ?o }} WHERE {{ ?s ex:src ?o }}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    // 非法 IRI → 400
    assert_eq!(
        client
            .post(&upd_url)
            .query(&[("using-graph-uri", "not-an-iri")])
            .header("Content-Type", "application/sparql-update")
            .body(format!(
                "PREFIX ex: <{EX}> INSERT {{ ?s ex:x ?o }} WHERE {{ ?s ex:src ?o }}"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );

    h.abort();
}

#[tokio::test]
async fn w3c_federated_service_rdf12_json_decode() {
    let remote_ds = MemoryDataset::new(1);
    {
        let mut tx = remote_ds.begin_write().unwrap();
        let tt = Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new(format!("{EX}a"))),
            NamedNode::new(format!("{EX}b")),
            Term::NamedNode(NamedNode::new(format!("{EX}c"))),
        )));
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{EX}s"))),
            NamedNode::new(format!("{EX}claim")),
            tt,
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{EX}s"))),
            NamedNode::new(format!("{EX}label")),
            Term::Literal(Literal {
                lexical: "مرحبا".into(),
                datatype: None,
                lang: Some("ar".into()),
                dir: Some(BaseDir::Rtl),
            }),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    let (remote_base, rh) = spawn_router(router(build_state(remote_ds, false, false))).await;
    let (local_base, lh) =
        spawn_router(router(build_state(MemoryDataset::new(1), false, true))).await;
    let client = no_proxy_client();

    let query = format!(
        "PREFIX ex: <{EX}> SELECT ?t ?l WHERE {{ SERVICE <{remote_base}/dataset/demo/query> {{ ?s ex:claim ?t ; ex:label ?l }} }}"
    );
    let resp = client
        .post(format!("{local_base}/dataset/demo/query"))
        .header("Content-Type", "application/sparql-query")
        .body(query)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await.unwrap();
    let row = &json["results"]["bindings"][0];
    assert_eq!(row["t"]["type"], "triple");
    assert_eq!(row["t"]["value"]["subject"]["value"], format!("{EX}a"));
    assert_eq!(row["t"]["value"]["predicate"]["value"], format!("{EX}b"));
    assert_eq!(row["t"]["value"]["object"]["value"], format!("{EX}c"));
    assert_eq!(row["l"]["xml:lang"], "ar");
    assert_eq!(row["l"]["its:dir"], "rtl");

    lh.abort();
    rh.abort();
}

#[tokio::test]
async fn w3c_shacl_q_negotiation_condition_and_rule_template() {
    let ds = MemoryDataset::new(1);
    let rdf_type = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let xsd_bool = NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean");
    {
        let mut tx = ds.begin_write().unwrap();
        let bool_lit = |v: &str| {
            Term::Literal(Literal {
                lexical: v.into(),
                datatype: Some(xsd_bool.clone()),
                lang: None,
                dir: None,
            })
        };
        let str_lit = |v: &str| {
            Term::Literal(Literal {
                lexical: v.into(),
                datatype: None,
                lang: None,
                dir: None,
            })
        };
        for q in [
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}alice"))),
                rdf_type.clone(),
                Term::NamedNode(NamedNode::new(format!("{EX}Person"))),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}alice"))),
                NamedNode::new(format!("{EX}active")),
                bool_lit("true"),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}alice"))),
                NamedNode::new(format!("{EX}raw")),
                str_lit("Alice"),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}bob"))),
                rdf_type,
                Term::NamedNode(NamedNode::new(format!("{EX}Person"))),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}bob"))),
                NamedNode::new(format!("{EX}active")),
                bool_lit("false"),
            ),
        ] {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let (base, h) = spawn_router(router(build_state(ds, false, false))).await;
    let client = no_proxy_client();
    let url = format!("{base}/dataset/demo/shacl");

    let shapes = format!(
        r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix ex: <{EX}> .
        ex:G a sh:ShapesGraph ;
            sh:entailment sh:Rules ;
            sh:declare [ sh:prefix "ex" ; sh:namespace "{EX}" ] .

        ex:CopyPropTemplate a sh:SPARQLRuleTemplate ;
            sh:declare [ sh:prefix "ex" ; sh:namespace "{EX}" ] ;
            sh:parameter [ sh:path ex:targetProp ] ;
            sh:construct """
                CONSTRUCT {{ $this $targetProp ?val . }}
                WHERE {{ $this ex:raw ?val . }}
            """ .

        ex:ActiveCondition a sh:NodeShape ;
            sh:property [ sh:path ex:active ; sh:hasValue true ] .

        ex:PersonShape a sh:NodeShape ;
            sh:targetClass ex:Person ;
            sh:condition ex:ActiveCondition ;
            sh:rule [ a ex:CopyPropTemplate ; ex:targetProp ex:derivedName ] ;
            sh:property [ sh:path ex:derivedName ; sh:minCount 1 ] ;
            sh:sparql [
                sh:declare [ sh:prefix "ex" ; sh:namespace "{EX}" ] ;
                sh:select """
                    PREFIX ex: <{EX}>
                    SELECT $this WHERE {{
                        $this ex:derivedName ?n .
                        VALUES ?allowed {{ "Alice" }}
                        FILTER(?n != ?allowed)
                    }}
                """
            ] .
        "#
    );

    // 1. json;q=0.9 > turtle;q=0.1 → 返回 JSON（旧实现错按 contains("text/turtle") 返 Turtle）
    let r_json = client
        .post(&url)
        .header("Content-Type", "text/turtle")
        .header(
            "Accept",
            "application/sparql-results+json;q=0.9, text/turtle;q=0.1",
        )
        .body(shapes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_json.status(), 200);
    assert_eq!(
        r_json.headers().get("content-type").unwrap(),
        "application/sparql-results+json"
    );
    let report: Value = r_json.json().await.unwrap();
    assert_eq!(report["head"]["conforms"], true);

    // 2. turtle;q=0.9 > json;q=0.1 → 返回 Turtle
    let r_ttl = client
        .post(&url)
        .header("Content-Type", "text/turtle")
        .header(
            "Accept",
            "text/turtle;q=0.9, application/sparql-results+json;q=0.1",
        )
        .body(shapes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_ttl.status(), 200);
    assert_eq!(r_ttl.headers().get("content-type").unwrap(), "text/turtle");

    // 3. q=0 无可接受候选 → 406
    let r_406 = client
        .post(&url)
        .header("Content-Type", "text/turtle")
        .header("Accept", "text/turtle; q=0")
        .body(shapes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_406.status(), 406);

    // 4. ?format=turtle 优先覆盖 Accept JSON；未知 ?format= 返 400
    let r_fmt = client
        .post(format!("{url}?format=turtle"))
        .header("Content-Type", "text/turtle")
        .header("Accept", "application/sparql-results+json")
        .body(shapes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r_fmt.status(), 200);
    assert_eq!(r_fmt.headers().get("content-type").unwrap(), "text/turtle");

    let r_bad_fmt = client
        .post(format!("{url}?format=yaml"))
        .header("Content-Type", "text/turtle")
        .body(shapes)
        .send()
        .await
        .unwrap();
    assert_eq!(r_bad_fmt.status(), 400);

    h.abort();
}

#[tokio::test]
async fn w3c_sparql_rl_text_media_and_group_eval() {
    let ds = MemoryDataset::new(1);
    let xsd_int = NamedNode::new("http://www.w3.org/2001/XMLSchema#integer");
    let xsd_bool = NamedNode::new("http://www.w3.org/2001/XMLSchema#boolean");
    {
        let mut tx = ds.begin_write().unwrap();
        let int_lit = |n: i64| {
            Term::Literal(Literal {
                lexical: n.to_string(),
                datatype: Some(xsd_int.clone()),
                lang: None,
                dir: None,
            })
        };
        let bool_lit = |b: &str| {
            Term::Literal(Literal {
                lexical: b.into(),
                datatype: Some(xsd_bool.clone()),
                lang: None,
                dir: None,
            })
        };
        for q in [
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}a"))),
                NamedNode::new(format!("{EX}seed")),
                bool_lit("true"),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}i1"))),
                NamedNode::new(format!("{EX}group")),
                Term::NamedNode(NamedNode::new(format!("{EX}g1"))),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}i1"))),
                NamedNode::new(format!("{EX}val")),
                int_lit(3),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}i2"))),
                NamedNode::new(format!("{EX}group")),
                Term::NamedNode(NamedNode::new(format!("{EX}g1"))),
            ),
            Quad::triple(
                Term::NamedNode(NamedNode::new(format!("{EX}i2"))),
                NamedNode::new(format!("{EX}val")),
                int_lit(4),
            ),
        ] {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    let st = build_state(ds, false, false);
    let (base, h) = spawn_router(router(st)).await;
    let client = no_proxy_client();

    let srl = format!(
        r#"
PREFIX ex: <{EX}>
RULE ex:r_seed {{ ex:d ex:seed true }} WHERE {{ }}
RULE ex:r_ground {{ ?x ex:groundSeen ?x }} WHERE GROUND {{
    ?x ex:seed true .
    NOT GROUND {{ ?x ex:blocked true }}
}}
RULE ex:r_sum {{ ?g ex:total ?s }} WHERE {{
    GROUP BY ?g {{
        ?item ex:group ?g .
        ?item ex:val ?v .
        FILTER(?v > 0)
    }} [ ?s := SUM(?v) ]
}}
"#
    );

    // POST application/sparql-rl（缺 ?id= 400；带 ?id= 201）
    assert_eq!(
        client
            .post(format!("{base}/$/datasets/demo/rulesets"))
            .header("Content-Type", "application/sparql-rl")
            .body(srl.clone())
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    let post_res = client
        .post(format!("{base}/$/datasets/demo/rulesets?id=rl-group"))
        .header("Content-Type", "application/sparql-rl")
        .body(srl.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(post_res.status(), 201);
    let post_json: Value = post_res.json().await.unwrap();
    assert_eq!(post_json["id"], "rl-group");
    assert_eq!(post_json["ruleCount"], 3);

    // GET Accept: application/sparql-rl 返回纯文本源码
    let get_srl = client
        .get(format!("{base}/$/datasets/demo/rulesets/rl-group"))
        .header("Accept", "application/sparql-rl")
        .send()
        .await
        .unwrap();
    assert_eq!(get_srl.status(), 200);
    assert!(get_srl
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/sparql-rl"));
    assert_eq!(get_srl.text().await.unwrap(), srl);

    // GET 默认 JSON 契约完整保留
    let get_json: Value = client
        .get(format!("{base}/$/datasets/demo/rulesets/rl-group"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_json["srl"], srl);

    // PUT application/sparql-rl 覆写 → 200
    let put_res = client
        .put(format!("{base}/$/datasets/demo/rulesets/rl-group"))
        .header("Content-Type", "application/sparql-rl; charset=utf-8")
        .body(srl.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(put_res.status(), 200);

    let v_before: Value = client
        .get(format!("{base}/dataset/demo/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 只读评估 + ProofPath（groundOnly & GROUP filterGuards）
    let eval_res = client
        .post(format!("{base}/$/datasets/demo/rulesets/rl-group/evaluate"))
        .json(&json!({ "includeProofs": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(eval_res.status(), 200);
    let eval_json: Value = eval_res.json().await.unwrap();
    let derived = eval_json["derived"].as_array().unwrap();
    assert!(derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}a")
            && t["predicate"]["value"] == format!("{EX}groundSeen")
    }));
    assert!(!derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}d")
            && t["predicate"]["value"] == format!("{EX}groundSeen")
    }));
    assert!(derived.iter().any(|t| {
        t["subject"]["value"] == format!("{EX}g1")
            && t["predicate"]["value"] == format!("{EX}total")
            && t["object"]["value"] == "7"
    }));
    assert!(derived.iter().any(|t| {
        t["proof"]["negativeGuards"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|ng| ng["groundOnly"] == true))
    }));
    assert!(derived.iter().any(|t| {
        t["proof"]["filterGuards"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|fg| fg["kind"] == "group"))
    }));

    let v_after: Value = client
        .get(format!("{base}/dataset/demo/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(v_before["committedVersion"], v_after["committedVersion"]);

    h.abort();
}
