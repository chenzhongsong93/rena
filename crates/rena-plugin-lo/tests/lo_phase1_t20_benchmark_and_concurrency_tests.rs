use rena_lo_engine::append_feed_events_in_tx;
use rena_lo_spi::{now_epoch_ms, LoFeedEventPayload};
use rena_plugin_lo::spec::{
    OP_ADMIN_QUOTA_PUT, OP_AWAKEN_POST, OP_COMMIT_POST, OP_FEED_GET, OP_REFS_DELETE, OP_REFS_FORK,
    OP_REFS_GET, OP_REFS_LIST, OP_REFS_SPARQL, OP_RIPPLE_POST, OP_SCHEMA_PUT,
};
use rena_plugin_lo::LivingOntologyPlugin;
use rena_plugin_spi::{
    ApiExtensionPlugin, CallerPrincipalKind, HttpVerb, PluginCaller, PluginRequest,
    RequestTransport,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, DatasetRegistry, DiskDataset, Graph, MemoryDataset, WriteTx};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}_{}_{}",
            std::process::id(),
            now_epoch_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn admin_caller() -> PluginCaller {
    PluginCaller {
        tenant: Some("default".into()),
        user: Some("admin".into()),
        authenticated: true,
        principal_kind: CallerPrincipalKind::SystemAdmin,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
fn req_with(
    ds: &str,
    op_id: &str,
    method: HttpVerb,
    resource: &str,
    path_params: &[(&str, &str)],
    query: &[(&str, &str)],
    headers: &[(&str, &str)],
    body: Value,
) -> PluginRequest {
    PluginRequest {
        operation_id: op_id.into(),
        group: "lo".into(),
        version: "v1".into(),
        resource: resource.into(),
        dataset: Some(ds.into()),
        http_method: method,
        path: format!("/v1/api/lo/v1/datasets/{ds}/{resource}"),
        path_params: path_params
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        query_params: query
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
        body,
        caller: admin_caller(),
        transport: RequestTransport::Http,
        request_id: None,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    }
}

const T20_SCHEMA_TTL: &str = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix sh:    <http://www.w3.org/ns/shacl#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/t20#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:Place rdfs:subClassOf rmeta:Perspective ;
    rmeta:maxFanout 12 ;
    rmeta:bridgeable true .
ex:inScene rdfs:subPropertyOf rmeta:coPresence ; rdfs:domain ex:Actor .
ex:wieldedBy a owl:FunctionalProperty .

ex:sigDim rdfs:subPropertyOf rmeta:signal .
ex:tensionSignal rdfs:subPropertyOf ex:sigDim ; rmeta:salience "0.85"^^xsd:decimal .
ex:allianceSignal rdfs:subPropertyOf ex:sigDim ; rmeta:salience "0.60"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/t20#>\nPREFIX rmeta: <https://rena.xingdongweitu.com/meta#>\n" .

ex:HostileRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?a ex:tensionSignal ?b } WHERE { ?a ex:hostileTo ?b . NOT { ?a ex:truceWith ?b } }" .

ex:AllianceRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?a ex:allianceSignal ?b } WHERE { ?a ex:alliedWith ?b . NOT { ?a ex:betrayedBy ?b } }" .

ex:ArtifactSuspicionRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom 1 ;
    rmeta:srl "RULE { ?a ex:tensionSignal ?c } WHERE { ?a ex:suspects ?c . ?c ex:holdsArtifact ?art . NOT { ?a ex:cleared ?c } }" .

ex:UniqueWielderShape a sh:NodeShape ;
    sh:targetClass ex:Relic ;
    rmeta:validFrom 1 ;
    sh:property ex:UniqueWielderProp .

ex:UniqueWielderProp a sh:PropertyShape ;
    sh:path ex:wieldedBy ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom 1 .

ex:SingleLocShape a sh:NodeShape ;
    sh:targetClass ex:Actor ;
    rmeta:validFrom 1 ;
    sh:property ex:SingleLocProp .

ex:SingleLocProp a sh:PropertyShape ;
    sh:path ex:currentLoc ;
    sh:maxCount 1 ;
    sh:severity sh:Violation ;
    rmeta:validFrom 1 .
"#;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn tn(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn lit_str(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn lit_uint(v: u64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#nonNegativeInteger")),
        lang: None,
        dir: None,
    })
}

fn ins(tx: &mut dyn WriteTx, g: &NamedNode, s: Term, p: &NamedNode, o: Term) {
    tx.insert(&Quad {
        g: Some(g.clone()),
        s,
        p: p.clone(),
        o,
    })
    .expect("insert quad");
}

#[allow(clippy::too_many_arguments)]
fn ins_with_cursor(
    tx: &mut dyn WriteTx,
    g: &NamedNode,
    s: Term,
    p: &NamedNode,
    o: Term,
    chapter: u64,
    rdf_reifies: &NamedNode,
    rmeta_cursor: &NamedNode,
    seq: &mut usize,
) {
    ins(tx, g, s.clone(), p, o.clone());
    *seq += 1;
    let reif = Term::NamedNode(nn(&format!("https://example.org/t20#r_{seq}")));
    let tt = Term::Triple(Arc::new(TripleTerm::new(s, p.clone(), o)));
    ins(tx, g, reif.clone(), rdf_reifies, tt);
    ins(tx, g, reif, rmeta_cursor, lit_uint(chapter));
}

fn percentile_ms(sorted: &[f64], p: f64) -> f64 {
    assert!(!sorted.is_empty());
    let idx = ((sorted.len() as f64) * p).ceil() as usize;
    sorted[idx.saturating_sub(1).min(sorted.len() - 1)]
}

fn summarize_latencies(label: &str, samples_ms: &mut [f64]) -> (f64, f64, f64, f64) {
    samples_ms.sort_by(|a, b| a.total_cmp(b));
    let p50 = percentile_ms(samples_ms, 0.50);
    let p95 = percentile_ms(samples_ms, 0.95);
    let p99 = percentile_ms(samples_ms, 0.99);
    let max = *samples_ms.last().unwrap();
    eprintln!(
        "[T-20 Benchmark] {label}: N={}, P50={p50:.2}ms, P95={p95:.2}ms, P99={p99:.2}ms, MAX={max:.2}ms",
        samples_ms.len()
    );
    (p50, p95, p99, max)
}

#[test]
fn t20_benchmark_200_chapters_20k_triples_p95_sla() {
    let ds = Arc::new(MemoryDataset::new(1));
    let mut datasets = HashMap::new();
    datasets.insert("t20_book".to_string(), Arc::clone(&ds));
    let registry = Arc::new(DatasetRegistry::new(datasets, "t20_book", None));
    let plugin = LivingOntologyPlugin::try_from_registry(registry).expect("boot LO plugin");

    let put = plugin
        .handle(req_with(
            "t20_book",
            OP_SCHEMA_PUT,
            HttpVerb::Put,
            "schema",
            &[],
            &[("expected_epoch", "0")],
            &[],
            json!({
                "payload": T20_SCHEMA_TTL,
                "format": "turtle",
                "authority_mode": "upstream",
                "canonical_graphs": ["urn:g:story", "urn:g:relations"]
            }),
        ))
        .expect("PUT T20 schema");
    assert_eq!(put.status, 200, "{:?}", put.body);

    // 构造 200 章 / >= 20,000 三元组真实叙事工作集
    let g_story = nn("urn:g:story");
    let g_rel = nn("urn:g:relations");
    let rdf_type = nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#type");
    let rdf_reifies = nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    let rmeta_cursor = nn("https://rena.xingdongweitu.com/meta#cursor");
    let c_actor = tn("https://example.org/t20#Actor");
    let c_place = tn("https://example.org/t20#Place");
    let c_relic = tn("https://example.org/t20#Relic");
    let p_in_scene = nn("https://example.org/t20#inScene");
    let p_current_loc = nn("https://example.org/t20#currentLoc");
    let p_wielded_by = nn("https://example.org/t20#wieldedBy");
    let p_holds_artifact = nn("https://example.org/t20#holdsArtifact");
    let p_hostile = nn("https://example.org/t20#hostileTo");
    let p_allied = nn("https://example.org/t20#alliedWith");
    let p_suspects = nn("https://example.org/t20#suspects");
    let p_chapter_note = nn("https://example.org/t20#chapterEvent");
    let p_scene_loc = nn("https://example.org/t20#scenePlace");

    {
        let mut tx = ds.begin_write().expect("begin bulk seed");
        let mut seq = 0usize;
        for p in 0..40 {
            let pl = tn(&format!("https://example.org/t20#Place_{p:02}"));
            ins(&mut *tx, &g_story, pl, &rdf_type, c_place.clone());
        }
        for a in 0..60 {
            let actor = tn(&format!("https://example.org/t20#Actor_{a:02}"));
            let pl = tn(&format!("https://example.org/t20#Place_{:02}", a % 40));
            ins(
                &mut *tx,
                &g_story,
                actor.clone(),
                &rdf_type,
                c_actor.clone(),
            );
            ins(&mut *tx, &g_story, actor.clone(), &p_current_loc, pl);
            ins(
                &mut *tx,
                &g_story,
                actor,
                &p_in_scene,
                tn(&format!("https://example.org/t20#Place_{:02}", a % 10)),
            );
        }
        for r in 0..20 {
            let relic = tn(&format!("https://example.org/t20#Relic_{r:02}"));
            let owner = tn(&format!("https://example.org/t20#Actor_{:02}", r % 60));
            ins(
                &mut *tx,
                &g_story,
                relic.clone(),
                &rdf_type,
                c_relic.clone(),
            );
            ins(
                &mut *tx,
                &g_story,
                relic.clone(),
                &p_wielded_by,
                owner.clone(),
            );
            ins(&mut *tx, &g_rel, owner, &p_holds_artifact, relic);
        }

        // 每章写入 ~105 quads（200 * 105 > 21,000 triples）
        for ch in 1..=200u64 {
            let a1 = tn(&format!(
                "https://example.org/t20#Actor_{:02}",
                (ch as usize) % 60
            ));
            let a2 = tn(&format!(
                "https://example.org/t20#Actor_{:02}",
                (ch as usize + 17) % 60
            ));
            let a3 = tn(&format!(
                "https://example.org/t20#Actor_{:02}",
                (ch as usize + 31) % 60
            ));
            let scene = tn(&format!("https://example.org/t20#Scene_{ch:03}"));
            let pl = tn(&format!(
                "https://example.org/t20#Place_{:02}",
                (ch as usize) % 40
            ));
            ins(&mut *tx, &g_story, scene.clone(), &p_scene_loc, pl);
            ins(
                &mut *tx,
                &g_story,
                scene.clone(),
                &p_chapter_note,
                lit_str(&format!("ch_{ch:03}_beat")),
            );
            for k in 0..32u64 {
                let s_ch = tn(&format!("https://example.org/t20#Beat_{ch:03}_{k:02}"));
                let pred = nn(&format!("https://example.org/t20#log_{:02}", k % 6));
                ins(
                    &mut *tx,
                    &g_story,
                    s_ch.clone(),
                    &pred,
                    lit_str(&format!("ev_{ch}_{k}")),
                );
                ins(
                    &mut *tx,
                    &g_story,
                    s_ch.clone(),
                    &p_scene_loc,
                    scene.clone(),
                );
                ins(&mut *tx, &g_story, s_ch, &rmeta_cursor, lit_uint(ch));
            }
            ins_with_cursor(
                &mut *tx,
                &g_rel,
                a1.clone(),
                &p_hostile,
                a2.clone(),
                ch,
                &rdf_reifies,
                &rmeta_cursor,
                &mut seq,
            );
            ins_with_cursor(
                &mut *tx,
                &g_rel,
                a2.clone(),
                &p_allied,
                a3.clone(),
                ch,
                &rdf_reifies,
                &rmeta_cursor,
                &mut seq,
            );
            ins_with_cursor(
                &mut *tx,
                &g_rel,
                a1,
                &p_suspects,
                a3,
                ch,
                &rdf_reifies,
                &rmeta_cursor,
                &mut seq,
            );
            for k in 0..5u64 {
                let b_s = tn(&format!(
                    "https://example.org/t20#Actor_{:02}",
                    (ch as usize + k as usize) % 60
                ));
                let b_o = tn(&format!(
                    "https://example.org/t20#Actor_{:02}",
                    (ch as usize + k as usize + 7) % 60
                ));
                let p_obs = nn(&format!("https://example.org/t20#observedMove_{k}"));
                ins_with_cursor(
                    &mut *tx,
                    &g_rel,
                    b_s,
                    &p_obs,
                    b_o,
                    ch,
                    &rdf_reifies,
                    &rmeta_cursor,
                    &mut seq,
                );
            }
        }
        tx.commit().expect("commit 20k chapters");
    }

    // 写入 120 条真实持久 /lo/feed 事件 + 追加 1 次正典更新触发追赶
    {
        let snap = ds.default_graph().expect("default graph");
        let txid = ds.committed_version().unwrap_or(1);
        let payloads: Vec<LoFeedEventPayload> = (0..120)
            .map(|i| LoFeedEventPayload::CanonicalUpdated {
                touched_graphs: BTreeMap::from([("urn:g:story".into(), i + 1)]),
            })
            .collect();
        let mut tx = ds.begin_write().expect("begin feed seed");
        append_feed_events_in_tx(&mut *tx, &snap, txid, Some(200), now_epoch_ms(), &payloads)
            .expect("append 120 feed events");
        tx.commit().expect("commit feed seed");
    }
    {
        let mut tx = ds.begin_write().expect("begin catchup update");
        ins(
            &mut *tx,
            &g_story,
            tn("https://example.org/t20#Chapter200Finale"),
            &p_chapter_note,
            lit_str("catchup_event"),
        );
        tx.commit().expect("commit catchup");
    }

    let snap = ds.default_graph().expect("count snap");
    let canonical_quad_count = snap.quads_in_graph(&g_story, None, None, None).count()
        + snap.quads_in_graph(&g_rel, None, None, None).count();
    eprintln!("[T-20 Benchmark] canonical_quad_count = {canonical_quad_count}");
    assert!(
        canonical_quad_count >= 20_000,
        "expected >= 20,000 canonical triples, got {canonical_quad_count}"
    );

    // Warmup 3 次
    for w in 0..3usize {
        let aw = plugin
            .handle(req_with(
                "t20_book",
                OP_AWAKEN_POST,
                HttpVerb::Post,
                "awaken",
                &[],
                &[],
                &[],
                json!({
                    "focus": [format!("https://example.org/t20#Actor_{:02}", w)],
                    "target_anchors": [format!("https://example.org/t20#Actor_{:02}", (w + 15) % 60)],
                    "cursor": 200
                }),
            ))
            .unwrap();
        assert_eq!(aw.status, 200, "warmup {w} failed: {:?}", aw.body);
    }

    let n_samples = if cfg!(not(debug_assertions)) { 25 } else { 3 };

    // 1. POST /lo/awaken (每次换不同 focus/target/cursor 确保 cache_hit == false)
    let mut awaken_ms = Vec::with_capacity(n_samples);
    for i in 0..n_samples {
        let body = json!({
            "focus": [format!("https://example.org/t20#Actor_{:02}", (i + 10) % 60)],
            "target_anchors": [format!("https://example.org/t20#Actor_{:02}", (i + 29) % 60)],
            "cursor": 200 - (i % 10)
        });
        let req = req_with(
            "t20_book",
            OP_AWAKEN_POST,
            HttpVerb::Post,
            "awaken",
            &[],
            &[],
            &[],
            body,
        );
        let t0 = Instant::now();
        let resp = plugin.handle(req).expect("awaken call");
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp.status, 200, "{:?}", resp.body);
        assert_eq!(
            resp.body["meta"]["cache_hit"], false,
            "sample {i} hit cache unexpectedly"
        );
        assert!(resp.body["epistemic_receipt"]["verdict"]["status"].is_string());
        awaken_ms.push(dt);
    }
    let (_, awaken_p95, _, _) = summarize_latencies("POST /lo/awaken", &mut awaken_ms);

    // 2. POST /lo/ripple (4 候选含 1 反例，严禁丢弃)
    let mut ripple_ms = Vec::with_capacity(n_samples);
    for i in 0..n_samples {
        let a_s = format!("https://example.org/t20#Actor_{:02}", (i + 5) % 60);
        let a_t = format!("https://example.org/t20#Actor_{:02}", (i + 23) % 60);
        let body = json!({
            "focus": [&a_s],
            "target_anchors": [&a_t],
            "cursor": 200,
            "candidates": [
                {
                    "id": "c1_escalate",
                    "adds": [{
                        "s": { "kind": "iri", "value": &a_s },
                        "p": "https://example.org/t20#hostileTo",
                        "o": { "kind": "iri", "value": &a_t }
                    }]
                },
                {
                    "id": "c2_ally",
                    "adds": [{
                        "s": { "kind": "iri", "value": &a_s },
                        "p": "https://example.org/t20#alliedWith",
                        "o": { "kind": "iri", "value": &a_t }
                    }]
                },
                {
                    "id": "c3_mitigate",
                    "adds": [{
                        "s": { "kind": "iri", "value": &a_s },
                        "p": "https://example.org/t20#truceWith",
                        "o": { "kind": "iri", "value": &a_t }
                    }]
                },
                {
                    "id": "c4_counterexample",
                    "adds": [{
                        "s": { "kind": "iri", "value": "https://example.org/t20#Relic_00" },
                        "p": "https://example.org/t20#wieldedBy",
                        "o": { "kind": "iri", "value": &a_t }
                    }]
                }
            ]
        });
        let req = req_with(
            "t20_book",
            OP_RIPPLE_POST,
            HttpVerb::Post,
            "ripple",
            &[],
            &[],
            &[],
            body,
        );
        let t0 = Instant::now();
        let resp = plugin.handle(req).expect("ripple call");
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp.status, 200, "{:?}", resp.body);
        let cands = resp.body["candidates"].as_array().unwrap();
        assert_eq!(
            cands.len(),
            4,
            "must retain all 4 candidates without dropping counterexample"
        );
        let ce = cands
            .iter()
            .find(|c| c["id"] == "c4_counterexample")
            .unwrap();
        assert_eq!(ce["conforms"], false);
        assert_eq!(
            ce["epistemic_receipt"]["verdict"]["status"],
            "REFUTED_OR_INCONSISTENT"
        );
        assert!(!resp.body["pareto_frontier"]
            .as_array()
            .unwrap()
            .iter()
            .any(|id| id == "c4_counterexample"));
        ripple_ms.push(dt);
    }
    let (_, ripple_p95, _, _) =
        summarize_latencies("POST /lo/ripple (4 candidates)", &mut ripple_ms);

    // 3. GET /lo/feed?since=...
    let mut feed_ms = Vec::with_capacity(n_samples);
    for i in 0..n_samples {
        let since_s = ((i * 3) % 100).to_string();
        let req = req_with(
            "t20_book",
            OP_FEED_GET,
            HttpVerb::Get,
            "feed",
            &[],
            &[("since", &since_s), ("limit", "32")],
            &[],
            Value::Null,
        );
        let t0 = Instant::now();
        let resp = plugin.handle(req).expect("feed call");
        let dt = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp.status, 200, "{:?}", resp.body);
        let evs = resp.body["events"].as_array().unwrap();
        assert!(!evs.is_empty());
        let mut prev_g = 0u64;
        for ev in evs {
            let g = ev["generation"].as_u64().unwrap();
            assert!(g > prev_g, "feed generation not monotonic: {prev_g} -> {g}");
            prev_g = g;
        }
        feed_ms.push(dt);
    }
    let (_, feed_p95, _, _) = summarize_latencies("GET /lo/feed", &mut feed_ms);

    #[cfg(not(debug_assertions))]
    {
        assert!(
            awaken_p95 <= 120.0,
            "T-20 SLA failed: awaken P95 {awaken_p95:.2}ms > 120ms"
        );
        assert!(
            ripple_p95 <= 500.0,
            "T-20 SLA failed: ripple P95 {ripple_p95:.2}ms > 500ms"
        );
        assert!(
            feed_p95 <= 50.0,
            "T-20 SLA failed: feed P95 {feed_p95:.2}ms > 50ms"
        );
    }
    #[cfg(debug_assertions)]
    {
        let _ = (awaken_p95, ripple_p95, feed_p95);
    }
}

#[test]
fn t20_20_concurrent_projects_mixed_rw_quota_and_ttl_gc() {
    let mut datasets = HashMap::new();
    let mut proj_names = Vec::with_capacity(20);
    for idx in 0..20usize {
        let name = format!("proj_{idx:02}");
        proj_names.push(name.clone());
        datasets.insert(name, Arc::new(MemoryDataset::new(1)));
    }
    let registry = Arc::new(DatasetRegistry::new(datasets, "proj_00", None));
    let plugin = Arc::new(LivingOntologyPlugin::try_from_registry(registry).expect("boot plugin"));

    // 为全部 20 个数据集发布 Mode R Schema 并设置基础数据 + 短 TTL 策略
    for (idx, name) in proj_names.iter().enumerate() {
        let put = plugin
            .handle(req_with(
                name,
                OP_SCHEMA_PUT,
                HttpVerb::Put,
                "schema",
                &[],
                &[("expected_epoch", "0")],
                &[],
                json!({ "payload": T20_SCHEMA_TTL, "format": "turtle", "authority_mode": "rena" }),
            ))
            .unwrap();
        assert_eq!(put.status, 200, "proj {name}: {:?}", put.body);

        let c_resp = plugin
            .handle(req_with(
                name,
                OP_COMMIT_POST,
                HttpVerb::Post,
                "commit",
                &[],
                &[],
                &[("if-match", "1")],
                json!({
                    "ref": "canonical",
                    "adds": [
                        { "s": { "kind": "iri", "value": "https://example.org/t20#Hero" }, "p": "http://www.w3.org/1999/02/22-rdf-syntax-ns#type", "o": { "kind": "iri", "value": "https://example.org/t20#Actor" } },
                        { "s": { "kind": "iri", "value": "https://example.org/t20#Hero" }, "p": "https://example.org/t20#hostileTo", "o": { "kind": "iri", "value": "https://example.org/t20#Rival" } }
                    ]
                }),
            ))
            .unwrap();
        assert_eq!(c_resp.status, 200, "seed {name}: {:?}", c_resp.body);

        let quota_body = if idx == 0 {
            json!({
                "max_active_branches": 2,
                "max_active_overlays": 4,
                "max_total_transient_refs": 6,
                "default_overlay_ttl_ms": 40,
                "max_overlay_ttl_ms": 10000,
                "default_branch_ttl_ms": 40,
                "max_branch_ttl_ms": 10000
            })
        } else {
            json!({
                "max_active_branches": 8,
                "max_active_overlays": 8,
                "max_total_transient_refs": 16,
                "default_overlay_ttl_ms": 40,
                "max_overlay_ttl_ms": 10000,
                "default_branch_ttl_ms": 40,
                "max_branch_ttl_ms": 10000
            })
        };
        let qp = plugin
            .handle(req_with(
                name,
                OP_ADMIN_QUOTA_PUT,
                HttpVerb::Put,
                "admin",
                &[],
                &[],
                &[],
                quota_body,
            ))
            .unwrap();
        assert_eq!(qp.status, 200);
    }

    // proj_00 占满 2 个 branch 配额
    for b in 1..=2 {
        let f = plugin
            .handle(req_with(
                "proj_00",
                OP_REFS_FORK,
                HttpVerb::Post,
                "refs",
                &[("ref", "canonical")],
                &[],
                &[],
                json!({ "kind": "branch", "name": format!("hold_{b}"), "ttl_ms": 5000 }),
            ))
            .unwrap();
        assert_eq!(f.status, 200);
    }

    // 20 个工作线程 + 1 个并发 GC 线程混合读写压测
    let stop_gc = Arc::new(AtomicBool::new(false));
    let t_start = Instant::now();
    std::thread::scope(|scope| {
        let gc_flag = Arc::clone(&stop_gc);
        let gc_plugin = Arc::clone(&plugin);
        let gc_handle = scope.spawn(move || {
            let mut swept_total = 0usize;
            while !gc_flag.load(Ordering::Relaxed) {
                swept_total += gc_plugin.sweep_expired_due(now_epoch_ms());
                std::thread::sleep(Duration::from_millis(5));
            }
            swept_total
        });

        let mut workers = Vec::with_capacity(20);
        for (idx, proj_name) in proj_names.iter().enumerate() {
            let name = proj_name.clone();
            let p_ref = Arc::clone(&plugin);
            workers.push(scope.spawn(move || {
                if idx == 0 {
                    // 单库配额超出返 429，不阻塞其它 19 个项目
                    let over = p_ref
                        .handle(req_with(
                            &name,
                            OP_REFS_FORK,
                            HttpVerb::Post,
                            "refs",
                            &[("ref", "canonical")],
                            &[],
                            &[],
                            json!({ "kind": "branch", "name": "over_cap", "ttl_ms": 1000 }),
                        ))
                        .unwrap();
                    assert_eq!(over.status, 429, "proj_00 expected 429, got {:?}", over.body);
                    let aw = p_ref
                        .handle(req_with(&name, OP_AWAKEN_POST, HttpVerb::Post, "awaken", &[], &[], &[], json!({ "cursor": 1 })))
                        .unwrap();
                    assert_eq!(aw.status, 200, "proj_00 awaken failed: {:?}", aw.body);
                } else {
                    for iter in 0..3usize {
                        let aw = p_ref
                            .handle(req_with(
                                &name,
                                OP_AWAKEN_POST,
                                HttpVerb::Post,
                                "awaken",
                                &[],
                                &[],
                                &[],
                                json!({ "focus": ["https://example.org/t20#Hero"], "cursor": iter + 1 }),
                            ))
                            .unwrap();
                        assert_eq!(aw.status, 200, "{name} iter {iter} failed: {:?}", aw.body);

                        let rp = p_ref
                            .handle(req_with(
                                &name,
                                OP_RIPPLE_POST,
                                HttpVerb::Post,
                                "ripple",
                                &[],
                                &[],
                                &[],
                                json!({
                                    "cursor": 1,
                                    "candidates": [
                                        { "id": "a", "adds": [{ "s": { "kind": "iri", "value": "https://example.org/t20#Hero" }, "p": "https://example.org/t20#truceWith", "o": { "kind": "iri", "value": "https://example.org/t20#Rival" } }] },
                                        { "id": "b", "adds": [{ "s": { "kind": "iri", "value": "https://example.org/t20#Hero" }, "p": "https://example.org/t20#alliedWith", "o": { "kind": "iri", "value": "https://example.org/t20#Ally" } }] },
                                        { "id": "c", "adds": [{ "s": { "kind": "iri", "value": "https://example.org/t20#Hero" }, "p": "https://example.org/t20#suspects", "o": { "kind": "iri", "value": "https://example.org/t20#Rival" } }] }
                                    ]
                                }),
                            ))
                            .unwrap();
                        assert_eq!(rp.status, 200);

                        let fd = p_ref
                            .handle(req_with(&name, OP_FEED_GET, HttpVerb::Get, "feed", &[], &[("since", "0")], &[], Value::Null))
                            .unwrap();
                        assert_eq!(fd.status, 200);

                        let br_name = format!("br_{idx}_{iter}");
                        let fk = p_ref
                            .handle(req_with(
                                &name,
                                OP_REFS_FORK,
                                HttpVerb::Post,
                                "refs",
                                &[("ref", "canonical")],
                                &[],
                                &[],
                                json!({ "kind": "branch", "name": br_name, "ttl_ms": 3000 }),
                            ))
                            .unwrap();
                        assert_eq!(fk.status, 200, "{name} fork failed: {:?}", fk.body);

                        let spq = p_ref
                            .handle(req_with(
                                &name,
                                OP_REFS_SPARQL,
                                HttpVerb::Post,
                                "refs",
                                &[("ref", &br_name)],
                                &[],
                                &[],
                                json!({ "update": format!("INSERT DATA {{ <https://example.org/t20#Hero> <https://example.org/t20#note> \"step_{iter}\" }}") }),
                            ))
                            .unwrap();
                        assert_eq!(spq.status, 200, "{name} sparql failed: {:?}", spq.body);

                        let del = p_ref
                            .handle(req_with(&name, OP_REFS_DELETE, HttpVerb::Delete, "refs", &[("ref", &br_name)], &[], &[], Value::Null))
                            .unwrap();
                        assert_eq!(del.status, 200);
                    }
                }
            }));
        }

        for w in workers {
            w.join().expect("worker panicked");
        }
        stop_gc.store(true, Ordering::Relaxed);
        let _ = gc_handle.join().expect("gc thread panicked");
    });
    let elapsed = t_start.elapsed();
    assert!(
        elapsed < Duration::from_secs(30),
        "20 concurrent projects took too long ({elapsed:?})"
    );

    // 验证短 TTL 自动 GC 与墓碑 409 ref_expired
    let ov_short = plugin
        .handle(req_with(
            "proj_01",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "overlay", "name": "short_ov", "ttl_ms": 25 }),
        ))
        .unwrap();
    let br_short = plugin
        .handle(req_with(
            "proj_01",
            OP_REFS_FORK,
            HttpVerb::Post,
            "refs",
            &[("ref", "canonical")],
            &[],
            &[],
            json!({ "kind": "branch", "name": "short_br", "ttl_ms": 25 }),
        ))
        .unwrap();
    assert_eq!(ov_short.status, 200);
    assert_eq!(br_short.status, 200);

    std::thread::sleep(Duration::from_millis(50));
    let swept = plugin.sweep_expired_due(now_epoch_ms());
    assert!(swept >= 2, "expected >= 2 expired refs swept, got {swept}");

    for rref in ["overlay:short_ov", "branch:short_br"] {
        let g = plugin
            .handle(req_with(
                "proj_01",
                OP_REFS_GET,
                HttpVerb::Get,
                "refs",
                &[("ref", rref)],
                &[],
                &[],
                Value::Null,
            ))
            .unwrap();
        assert_eq!(
            g.status, 409,
            "expected 409 ref_expired for {rref}, got {:?}",
            g.body
        );
        assert_eq!(g.body["error"]["code"], "ref_expired");
    }
    let list_after = plugin
        .handle(req_with(
            "proj_01",
            OP_REFS_LIST,
            HttpVerb::Get,
            "refs",
            &[],
            &[],
            &[],
            Value::Null,
        ))
        .unwrap();
    let non_canonical: Vec<_> = list_after.body["refs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] != "canonical")
        .collect();
    assert_eq!(
        non_canonical.len(),
        0,
        "expected 0 transient refs left: {non_canonical:?}"
    );

    // Real DiskDataset 校验 TTL GC 在表锁外完整释放 Pin（3 轮 x 50 并发分支 = 150 > MAX_PINNED_SNAPSHOTS=128）
    let tmp = TempDirGuard::new("rena_lo_t20_disk_pin");
    let disk_ds = Arc::new(DiskDataset::open(tmp.path(), 1).expect("open DiskDataset"));
    let mut disk_map = HashMap::new();
    disk_map.insert("disk_ds".to_string(), Arc::clone(&disk_ds));
    let disk_reg = Arc::new(DatasetRegistry::new(disk_map, "disk_ds", None));
    let disk_plugin = LivingOntologyPlugin::try_from_registry(disk_reg).expect("disk plugin");

    assert_eq!(
        disk_plugin
            .handle(req_with(
                "disk_ds",
                OP_ADMIN_QUOTA_PUT,
                HttpVerb::Put,
                "admin",
                &[],
                &[],
                &[],
                json!({
                    "max_active_overlays": 64,
                    "max_active_branches": 64,
                    "max_total_transient_refs": 128,
                    "default_overlay_ttl_ms": 5000,
                    "max_overlay_ttl_ms": 10000,
                    "default_branch_ttl_ms": 5000,
                    "max_branch_ttl_ms": 10000
                }),
            ))
            .unwrap()
            .status,
        200
    );

    for wave in 0..3usize {
        for j in 0..50usize {
            let o = disk_plugin
                .handle(req_with(
                    "disk_ds",
                    OP_REFS_FORK,
                    HttpVerb::Post,
                    "refs",
                    &[("ref", "canonical")],
                    &[],
                    &[],
                    json!({ "kind": "overlay", "name": format!("w{wave}_ov_{j}"), "ttl_ms": 5000 }),
                ))
                .unwrap();
            assert_eq!(o.status, 200, "wave {wave} ov {j}: {:?}", o.body);
        }
        for j in 0..10usize {
            let b = disk_plugin
                .handle(req_with(
                    "disk_ds",
                    OP_REFS_FORK,
                    HttpVerb::Post,
                    "refs",
                    &[("ref", "canonical")],
                    &[],
                    &[],
                    json!({ "kind": "branch", "name": format!("w{wave}_br_{j}"), "ttl_ms": 5000 }),
                ))
                .unwrap();
            assert_eq!(b.status, 200, "wave {wave} br {j}: {:?}", b.body);
        }
        assert_eq!(
            disk_ds.pinned_count(),
            60,
            "wave {wave} should hold 60 active snapshot pins (50 overlays + 10 branches)"
        );
        let gc_n = disk_plugin.sweep_expired_due(now_epoch_ms().saturating_add(6_000));
        assert_eq!(
            gc_n, 60,
            "wave {wave} sweep count (50 overlays + 10 branches)"
        );
        assert_eq!(
            disk_ds.pinned_count(),
            0,
            "wave {wave} DiskDataset pins must release completely after TTL GC"
        );
    }
}
