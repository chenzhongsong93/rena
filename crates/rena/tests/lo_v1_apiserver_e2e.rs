use reqwest::header;
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn ensure_no_proxy() {
    std::env::set_var("NO_PROXY", "127.0.0.1,localhost");
    std::env::set_var("no_proxy", "127.0.0.1,localhost");
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind free loopback port")
        .local_addr()
        .expect("local addr")
        .port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn http_client() -> reqwest::Client {
    ensure_no_proxy();
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .build()
        .expect("reqwest client")
}

async fn spawn_rena(args: &[String]) -> (ChildGuard, String) {
    ensure_no_proxy();
    let bin = env!("CARGO_BIN_EXE_rena");
    let port = free_port();
    let mut full = vec!["serve".to_string(), "--port".into(), port.to_string()];
    full.extend(args.iter().cloned());

    let child = Command::new(bin)
        .args(&full)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rena");
    let mut guard = ChildGuard(child);
    let base = format!("http://127.0.0.1:{port}");
    let client = http_client();

    for _ in 0..150 {
        if let Ok(Some(status)) = guard.0.try_wait() {
            panic!("rena exited unexpectedly ({status}) with args {full:?}");
        }
        if client
            .get(format!("{base}/v1/health"))
            .send()
            .await
            .is_ok_and(|r| r.status().as_u16() == 200)
        {
            return (guard, base);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("rena did not become healthy on /v1/health within 15s");
}

fn read_pack(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/build-with-packs")
        .join(name);
    std::fs::read_to_string(path).expect("read fixture pack")
}

#[tokio::test]
async fn lo_v1_schema_epoch_sparql_update_and_awaken_http_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    // 1. 网关插件发现与 OpenAPI 路由暴露
    let plugins: Value = client
        .get(format!("{base}/v1/plugins"))
        .send()
        .await
        .expect("GET /v1/plugins")
        .json()
        .await
        .expect("plugins json");
    assert!(
        plugins["plugins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["manifest"]["id"] == "rena.lo.v1"),
        "rena.lo.v1 must be registered in /v1/plugins"
    );

    let openapi: Value = client
        .get(format!("{base}/v1/openapi.json"))
        .send()
        .await
        .expect("GET /v1/openapi.json")
        .json()
        .await
        .expect("openapi json");
    let paths_str = openapi["paths"].to_string();
    assert!(paths_str.contains("/v1/api/lo/v1/datasets/{dataset}/schema"));
    assert!(paths_str.contains("/v1/api/lo/v1/datasets/{dataset}/awaken"));

    // 2. PUT /v1/api/lo/v1/datasets/default/schema（YAML-LD 仙侠包 -> epoch=1）
    let xianxia_yaml = read_pack("xianxia_pack.yamlld");
    let put_resp = client
        .put(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=0"
        ))
        .header(header::CONTENT_TYPE, "application/ld+yaml")
        .body(xianxia_yaml)
        .send()
        .await
        .expect("PUT /lo/schema");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_json: Value = put_resp.json().await.expect("put json");
    assert_eq!(put_json["epoch"], 1);
    assert_eq!(put_json["rule_count"], 1);

    // 3. PATCH 携带过期 expected_epoch -> 409 EPOCH_CONFLICT
    let stale_patch = client
        .patch(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=99"
        ))
        .header(header::CONTENT_TYPE, "text/turtle")
        .body("@prefix x: <https://example.org/ns/xianxia#> .\nx:Extra a x:Cultivator .")
        .send()
        .await
        .expect("stale PATCH");
    assert_eq!(stale_patch.status(), StatusCode::CONFLICT);
    let stale_json: Value = stale_patch.json().await.expect("stale json");
    assert_eq!(stale_json["error"]["code"], "EPOCH_CONFLICT");

    // 4. PATCH 合法 RDF 1.2 TripleTerm -> epoch=2，且 GET ?format=jsonld 返 406、?format=trig 返 200
    let rdf12_patch = r#"
@prefix x:     <https://example.org/ns/xianxia#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
x:NoteReif rdf:reifies <<( x:Dilemma rmeta:salience "0.90" )>> .
"#;
    let patch_resp = client
        .patch(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?expected_epoch=1"
        ))
        .header(header::CONTENT_TYPE, "text/turtle")
        .body(rdf12_patch)
        .send()
        .await
        .expect("valid PATCH");
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let patch_json: Value = patch_resp.json().await.expect("patch json");
    assert_eq!(patch_json["epoch"], 2);

    let jsonld_export = client
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?format=jsonld"
        ))
        .send()
        .await
        .expect("GET schema jsonld");
    assert_eq!(jsonld_export.status(), StatusCode::NOT_ACCEPTABLE);

    let trig_export = client
        .get(format!(
            "{base}/v1/api/lo/v1/datasets/default/schema?format=trig"
        ))
        .send()
        .await
        .expect("GET schema trig");
    assert_eq!(trig_export.status(), StatusCode::OK);
    let trig_json: Value = trig_export.json().await.expect("trig json");
    assert_eq!(trig_json["epoch"], 2);
    assert_eq!(trig_json["format"], "trig");
    assert!(trig_json["content"].as_str().unwrap().contains("<<("));

    // 5. 走既有标准 W3C SPARQL Update 写入正典（Mode U 零改造），在线 /lo/awaken 自动感知新世代
    let sparql_update = r#"
PREFIX x:     <https://example.org/ns/xianxia#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
INSERT DATA {
    x:Hero a x:Cultivator ;
        x:holdsSecret x:DragonSeal ;
        x:atPavilion x:CloudPeak .
    x:Rival a x:Cultivator ;
        x:suspects x:Hero ;
        x:atPavilion x:CloudPeak .
    x:RivalBelief a rmeta:Belief ;
        rdf:reifies <<( x:Hero x:holdsSecret x:DragonSeal )>> ;
        rmeta:holder x:Rival ;
        rmeta:truthValue rmeta:False .
    x:WorldRef rdf:reifies <<( x:Hero x:holdsSecret x:DragonSeal )>> ;
        rmeta:worldTruth rmeta:True .
}
"#;
    let upd_resp = client
        .post(format!("{base}/dataset/default/update"))
        .header(header::CONTENT_TYPE, "application/sparql-update")
        .body(sparql_update)
        .send()
        .await
        .expect("POST /default/update");
    assert!(
        upd_resp.status().is_success(),
        "SPARQL Update failed: {}",
        upd_resp.status()
    );

    let awaken_body = json!({
        "focus": ["https://example.org/ns/xianxia#Hero"],
        "target_anchors": ["https://example.org/ns/xianxia#Rival"],
        "perspectives": ["https://example.org/ns/xianxia#Rival"],
        "cursor": 1
    });
    let awk1 = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&awaken_body)
        .send()
        .await
        .expect("POST /lo/awaken");
    assert_eq!(awk1.status(), StatusCode::OK);
    let awk1_json: Value = awk1.json().await.expect("awaken json");
    assert_eq!(awk1_json["meta"]["schema_epoch"], 2);
    assert_eq!(awk1_json["meta"]["cache_hit"], false);
    assert!(!awk1_json["signal_facets"].as_array().unwrap().is_empty());
    assert!(!awk1_json["epistemic_gaps"].as_array().unwrap().is_empty());
    assert!(!awk1_json["dual_focus_bridges"]
        .as_array()
        .unwrap()
        .is_empty());

    // 二次调用命中读缓存
    let awk2_json: Value = client
        .post(format!("{base}/v1/api/lo/v1/datasets/default/awaken"))
        .json(&awaken_body)
        .send()
        .await
        .expect("POST /lo/awaken 2")
        .json()
        .await
        .expect("awaken json 2");
    assert_eq!(awk2_json["meta"]["cache_hit"], true);

    // 消融模式 ?ablate=true 独立隔离缓存并关闭 SRL 与 PPR
    let ablate_json: Value = client
        .post(format!(
            "{base}/v1/api/lo/v1/datasets/default/awaken?ablate=true"
        ))
        .json(&awaken_body)
        .send()
        .await
        .expect("POST /lo/awaken?ablate=true")
        .json()
        .await
        .expect("ablate json");
    assert_eq!(ablate_json["meta"]["ablation_active"], true);
    assert_eq!(ablate_json["meta"]["cache_hit"], false);
    assert!(ablate_json["signal_facets"].as_array().unwrap().is_empty());
    assert!(ablate_json["dual_focus_bridges"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn lo_v1_mode_u_bare_canonical_epistemic_gaps_and_ablate_modes_e2e() {
    let (_child, base) = spawn_rena(&[]).await;
    let client = http_client();

    let create_resp = client
        .post(format!("{base}/v1/datasets"))
        .json(&json!({ "name": "tq-op1" }))
        .send()
        .await
        .expect("POST /v1/datasets");
    assert!(create_resp.status().is_success());

    let schema_ttl = r#"
@prefix x:     <https://ex.test/ns#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .

x:Actor a owl:Class ; rdfs:subClassOf rmeta:Perspective .
x:sameRoom a owl:ObjectProperty ; rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain x:Actor .
x:Alert a owl:ObjectProperty ; rdfs:subPropertyOf rmeta:signal ; rmeta:salience "0.9"^^xsd:decimal .
x:RuleSet a rmeta:RuleSet ; rmeta:prologue """PREFIX x: <https://ex.test/ns#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
"""^^rmeta:SRLText .
x:RuleAlert a rmeta:Rule ;
    rmeta:inRuleSet x:RuleSet ;
    rmeta:validFrom "0"^^xsd:nonNegativeInteger ;
    rmeta:srl """RULE x:RuleAlert { ?a x:Alert ?b } WHERE {
  ?a x:suspects ?b .
}"""^^rmeta:SRLText .
"#;
    let put_resp = client
        .put(format!(
            "{base}/v1/datasets/tq-op1/lo/schema?expected_epoch=0"
        ))
        .json(&json!({
            "payload": schema_ttl,
            "format": "turtle",
            "authority_mode": "upstream",
            "canonical_graphs": ["urn:tq:data"]
        }))
        .send()
        .await
        .expect("PUT /lo/schema");
    let put_status = put_resp.status();
    let put_body = put_resp.text().await.expect("PUT /lo/schema body");
    assert_eq!(
        put_status,
        StatusCode::OK,
        "PUT /lo/schema body: {put_body}"
    );

    // 仅写入普通正典三元组（不写 rmeta:worldTruth rmeta:True）+ 角色误信 False + 私密正典事实
    let sparql_update = r#"
PREFIX x:     <https://ex.test/ns#>
PREFIX rmeta: <https://rena.xingdongweitu.com/meta#>
PREFIX rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
PREFIX cog:   <https://rena.xingdongweitu.com/ns/cognition#>
INSERT DATA {
    GRAPH <urn:tq:data> {
        x:Hero a x:Actor ;
            x:holdsSeal x:JadeSeal ;
            x:sameRoom x:Hall .
        x:Rival a x:Actor ;
            x:suspects x:Hero ;
            x:sameRoom x:Hall .
        x:Vault cog:visibility "private" ;
            x:secretPass "night" .
        x:RivalBelief a rmeta:Belief ;
            rdf:reifies <<( x:Hero x:holdsSeal x:JadeSeal )>> ;
            rmeta:holder x:Rival ;
            rmeta:truthValue rmeta:False .
        x:RivalVaultBelief a rmeta:Belief ;
            rdf:reifies <<( x:Vault x:secretPass "night" )>> ;
            rmeta:holder x:Rival ;
            rmeta:truthValue rmeta:False .
    }
}
"#;
    let upd_resp = client
        .post(format!("{base}/dataset/tq-op1/update"))
        .header(header::CONTENT_TYPE, "application/sparql-update")
        .body(sparql_update)
        .send()
        .await
        .expect("POST /dataset/tq-op1/update");
    assert!(upd_resp.status().is_success());

    let awaken_req = json!({
        "focus": ["https://ex.test/ns#Hero"],
        "target_anchors": ["https://ex.test/ns#Rival"],
        "perspectives": ["https://ex.test/ns#Rival"],
        "cursor": 2
    });
    let full_json: Value = client
        .post(format!("{base}/v1/datasets/tq-op1/lo/awaken"))
        .json(&awaken_req)
        .send()
        .await
        .expect("POST /v1/datasets/tq-op1/lo/awaken")
        .json()
        .await
        .expect("full awaken json");
    let gaps = full_json["epistemic_gaps"].as_array().unwrap();
    assert!(gaps.iter().any(|g| {
        g["kind"] == "world_true_holder_false"
            && g["triple"]["p"] == "https://ex.test/ns#holdsSeal"
            && g["world_truth"] == "T"
            && g["perspective_truth"] == "F"
    }));
    assert!(gaps.iter().any(|g| {
        g["kind"] == "world_true_holder_false"
            && g["triple"]["p"] == "https://ex.test/ns#secretPass"
            && g["world_truth"] == "T"
            && g["perspective_truth"] == "F"
    }));
    assert!(!full_json["signal_facets"].as_array().unwrap().is_empty());

    // ablate: true 关闭 SRL/PPR/Open，但保留 OP1（epistemic_gaps 非空）
    let mut bool_ablate_req = awaken_req.clone();
    bool_ablate_req["ablate"] = json!(true);
    let bool_ablate_json: Value = client
        .post(format!("{base}/v1/datasets/tq-op1/lo/awaken"))
        .json(&bool_ablate_req)
        .send()
        .await
        .expect("POST awaken ablate=true")
        .json()
        .await
        .expect("bool ablate json");
    assert_eq!(bool_ablate_json["meta"]["ablation_active"], true);
    assert!(bool_ablate_json["signal_facets"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(bool_ablate_json["dual_focus_bridges"]
        .as_array()
        .unwrap()
        .is_empty());
    assert!(!bool_ablate_json["epistemic_gaps"]
        .as_array()
        .unwrap()
        .is_empty());

    // 四字段全关对象（B-true-ablate）严格归零 0/0/0/0
    let mut true_ablate_req = awaken_req.clone();
    true_ablate_req["ablate"] = json!({
        "disable_epistemic_mask": true,
        "disable_srl_rules": true,
        "disable_ppr_awaken": true,
        "disable_open_collapse": true
    });
    let true_ablate_json: Value = client
        .post(format!("{base}/v1/datasets/tq-op1/lo/awaken"))
        .json(&true_ablate_req)
        .send()
        .await
        .expect("POST awaken true-ablate")
        .json()
        .await
        .expect("true ablate json");
    assert_eq!(
        true_ablate_json["dual_focus_bridges"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        true_ablate_json["dormant_nodes"].as_array().unwrap().len(),
        0
    );
    assert_eq!(
        true_ablate_json["signal_facets"].as_array().unwrap().len(),
        0
    );
    assert_eq!(
        true_ablate_json["epistemic_gaps"].as_array().unwrap().len(),
        0
    );

    // 受限 caller_scope_actor 下 epistemic_gaps 严格为空（零全知泄露）
    let mut scoped_req = awaken_req;
    scoped_req["caller_scope_actor"] = json!("https://ex.test/ns#Rival");
    let scoped_json: Value = client
        .post(format!("{base}/v1/datasets/tq-op1/lo/awaken"))
        .json(&scoped_req)
        .send()
        .await
        .expect("POST awaken scoped")
        .json()
        .await
        .expect("scoped json");
    assert!(scoped_json["epistemic_gaps"].as_array().unwrap().is_empty());
}
