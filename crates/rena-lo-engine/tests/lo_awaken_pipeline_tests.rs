use rena_lo_engine::{
    AwakenBudget, AwakenRequest, DefaultOpenCollapseOp, LoAwakenService, SchemaEpochService,
    SrlProofNodeDto,
};
use rena_lo_ops::serialize_open_slot_record;
use rena_lo_spi::{
    AblateParam, AblationSpec, JsonTerm, LoError, OpenLifecycleStatus, OpenSlotRecord, Truth4,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_sparql::parser::parse_update;
use rena_sparql::update::execute_update;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::path::PathBuf;
use std::sync::Arc;

fn fixture_pack_bytes(filename: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/build-with-packs")
        .join(filename);
    std::fs::read(&path).expect("read fixture pack")
}

fn insert_turtle_star(ds: &MemoryDataset, ttl: &str) {
    let quads: Vec<_> = TurtleStarParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("parse turtle 1.2 data");
    let mut tx = ds.begin_write().expect("begin_write");
    for q in quads {
        tx.insert(&q).expect("insert quad");
    }
    tx.commit().expect("commit data");
}

#[test]
fn dual_domain_awaken_json_proofpath_cache_and_sparql_update_sensing() {
    let epoch_svc = Arc::new(SchemaEpochService::new());
    epoch_svc.boot_self_check().expect("boot self-check");
    let svc = LoAwakenService::new(epoch_svc.clone());

    // 1. 领域 A：仙侠规则包（YAML-LD）
    let ds_a = MemoryDataset::new(1);
    let inc_a = (&ds_a as *const MemoryDataset) as usize;
    let pack_a = fixture_pack_bytes("xianxia_pack.yamlld");
    epoch_svc
        .publish_epoch(
            &ds_a,
            inc_a,
            "xianxia",
            &pack_a,
            RdfFormat::YamlLd,
            false,
            Some(0),
        )
        .expect("publish xianxia pack");

    insert_turtle_star(
        &ds_a,
        r#"
@prefix x:     <https://example.org/ns/xianxia#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .

x:LinQing a x:Cultivator ;
    x:holdsSecret x:AncientJade ;
    x:atPavilion x:JadeHall .
x:MuChen a x:Cultivator ;
    x:suspects x:LinQing ;
    x:atPavilion x:JadeHall .

x:AncientJade rmeta:worldTruth rmeta:True .
<< x:LinQing x:holdsSecret x:AncientJade ~ x:TruthReif >> rmeta:worldTruth rmeta:True .
x:BeliefMuFalse a rmeta:Belief ;
    rdf:reifies <<( x:LinQing x:holdsSecret x:AncientJade )>> ;
    rmeta:holder x:MuChen ;
    rmeta:truthValue rmeta:False .
"#,
    );

    let req_a = AwakenRequest {
        focus: vec!["https://example.org/ns/xianxia#LinQing".into()],
        target_anchors: vec!["https://example.org/ns/xianxia#MuChen".into()],
        perspectives: vec!["https://example.org/ns/xianxia#MuChen".into()],
        cursor: 1,
        ..Default::default()
    };
    let resp1 = svc
        .awaken_dataset(&ds_a, inc_a, "xianxia", &req_a, true, None)
        .expect("awaken xianxia");
    assert!(!resp1.meta.cache_hit);
    assert_eq!(resp1.meta.schema_epoch, 1);
    assert!(
        !resp1.signal_facets.is_empty(),
        "SRL signal facet must fire"
    );
    let crisis_facet = resp1
        .signal_facets
        .iter()
        .find(|f| f.dimension == "https://example.org/ns/xianxia#Crisis")
        .expect("Crisis top dimension");
    assert_eq!(crisis_facet.signals.len(), 1);
    assert!(matches!(
        crisis_facet.signals[0].proof_path,
        SrlProofNodeDto::Derived { .. }
    ));
    assert!(
        resp1
            .epistemic_gaps
            .iter()
            .any(|g| g.world_truth == Truth4::True && g.perspective_truth == Truth4::False),
        "must detect dramatic irony gap"
    );
    assert!(
        !resp1.convergences.is_empty(),
        "entities touched by OP1/OP2/OP5 must produce convergences"
    );

    // 重复读命中缓存
    let resp2 = svc
        .awaken_dataset(&ds_a, inc_a, "xianxia", &req_a, true, None)
        .expect("awaken cache hit");
    assert!(resp2.meta.cache_hit);

    // 更改 cursor 必须穿透缓存（防止异章串台）
    let mut req_cursor2 = req_a.clone();
    req_cursor2.cursor = 2;
    let resp3 = svc
        .awaken_dataset(&ds_a, inc_a, "xianxia", &req_cursor2, true, None)
        .expect("awaken cursor=2");
    assert!(!resp3.meta.cache_hit);
    assert_eq!(resp3.meta.cursor, 2);

    // 标准 W3C SPARQL Update 写入正典后，/lo/awaken 自动感知新世代并失效旧缓存
    let gen_before = resp1.meta.effective_state_generation;
    let upd = parse_update(
        "PREFIX x: <https://example.org/ns/xianxia#> \
         INSERT DATA { x:MuChen x:knowsSecret x:AncientJade . }",
    )
    .expect("parse SPARQL Update");
    execute_update(&ds_a, &upd).expect("standard SPARQL Update");
    let resp_after_update = svc
        .awaken_dataset(&ds_a, inc_a, "xianxia", &req_a, true, None)
        .expect("awaken after SPARQL update");
    assert!(!resp_after_update.meta.cache_hit);
    assert!(resp_after_update.meta.effective_state_generation > gen_before);
    assert!(
        resp_after_update.signal_facets.is_empty(),
        "once MuChen knows the secret, NOT guard fails and SecretLeak signal clears"
    );

    // 2. 领域 B：企业战略规则包（零业务词硬编码证明）
    let ds_b = MemoryDataset::new(1);
    let inc_b = (&ds_b as *const MemoryDataset) as usize;
    let pack_b = fixture_pack_bytes("enterprise_strategy_pack.yamlld");
    epoch_svc
        .publish_epoch(
            &ds_b,
            inc_b,
            "corp",
            &pack_b,
            RdfFormat::YamlLd,
            false,
            Some(0),
        )
        .expect("publish enterprise pack");
    insert_turtle_star(
        &ds_b,
        r#"
@prefix biz: <https://example.org/ns/enterprise-strategy#> .
biz:Acme a biz:Stakeholder ;
    biz:dependsOn biz:VendorX .
"#,
    );
    let req_b = AwakenRequest {
        focus: vec!["https://example.org/ns/enterprise-strategy#Acme".into()],
        cursor: 0,
        ..Default::default()
    };
    let resp_b = svc
        .awaken_dataset(&ds_b, inc_b, "corp", &req_b, true, None)
        .expect("awaken enterprise");
    assert!(resp_b
        .signal_facets
        .iter()
        .any(|f| f.dimension == "https://example.org/ns/enterprise-strategy#SupplyRisk"));
}

#[test]
fn carbon_guardrail_a7_fanout_cap_suspends_exposure_not_rules_without_blocking_pure_rules() {
    let epoch_svc = Arc::new(SchemaEpochService::new());
    let svc = LoAwakenService::new(epoch_svc.clone());
    let ds = MemoryDataset::new(1);
    let inc = (&ds as *const MemoryDataset) as usize;

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/a7#> .

ex:Member rdfs:subClassOf rmeta:Perspective .
ex:inOrg rdfs:subPropertyOf rmeta:membership ;
    rdfs:domain ex:Member .
ex:Org rmeta:maxFanout "4"^^xsd:nonNegativeInteger .

ex:ExposureCrisis rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.95"^^xsd:decimal .
ex:PureRisk rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.80"^^xsd:decimal .

ex:RuleSet a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/a7#>\nPREFIX rmeta: <https://rena.xingdongweitu.com/meta#>"^^rmeta:SRLText .

ex:RuleExposureNot a rmeta:Rule ;
    rmeta:inRuleSet ex:RuleSet ;
    rmeta:validFrom "0"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?a ex:ExposureCrisis ?b } WHERE { ?a ex:inOrg ?o . ?b ex:inOrg ?o . NOT { ?b rmeta:holder ?x } }"^^rmeta:SRLText .

ex:RulePureNot a rmeta:Rule ;
    rmeta:inRuleSet ex:RuleSet ;
    rmeta:validFrom "0"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?a ex:PureRisk ?b } WHERE { ?a ex:depends ?b . NOT { ?a ex:backup ?b } }"^^rmeta:SRLText .
"#;

    epoch_svc
        .publish_epoch(
            &ds,
            inc,
            "a7",
            schema_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("publish a7 schema");

    let mut data_ttl =
        String::from("@prefix ex: <https://example.org/a7#> .\nex:BigOrg a ex:Org .\n");
    for i in 0..10 {
        data_ttl.push_str(&format!("ex:M{i} a ex:Member ; ex:inOrg ex:BigOrg .\n"));
    }
    data_ttl.push_str("ex:M0 ex:depends ex:CoreAsset .\n");
    insert_turtle_star(&ds, &data_ttl);

    let req = AwakenRequest {
        focus: vec!["https://example.org/a7#M0".into()],
        perspectives: vec!["https://example.org/a7#M0".into()],
        cursor: 1,
        ..Default::default()
    };
    let resp = svc
        .awaken_dataset(&ds, inc, "a7", &req, true, None)
        .expect("awaken a7");

    assert_eq!(resp.truncations.exposure_fanout_capped.len(), 1);
    assert_eq!(
        resp.truncations.exposure_fanout_capped[0].observed_fanout,
        10
    );
    assert_eq!(resp.truncations.exposure_fanout_capped[0].max_fanout, 4);
    assert!(resp.truncations.not_rules_suspended_by_fanout_cap);
    assert!(resp
        .truncations
        .suspended_rule_iris
        .iter()
        .any(|iri| iri == "https://example.org/a7#RuleExposureNot"));

    // 依赖曝光的 NOT 规则已安全熔断，零假危机
    assert!(
        !resp
            .signal_facets
            .iter()
            .any(|f| f.dimension == "https://example.org/a7#ExposureCrisis"),
        "exposure-dependent NOT rule must not emit false crisis when fanout capped"
    );
    // 与曝光无关的纯规则仍正常产出信号
    assert!(
        resp.signal_facets
            .iter()
            .any(|f| f.dimension == "https://example.org/a7#PureRisk"),
        "unrelated non-exposure NOT rule must still evaluate"
    );
}

#[test]
fn op5_dual_focus_mitm_salience_zero_and_bridgeable_false() {
    let epoch_svc = Arc::new(SchemaEpochService::new());
    let svc = LoAwakenService::new(epoch_svc.clone());
    let ds = MemoryDataset::new(1);
    let inc = (&ds as *const MemoryDataset) as usize;

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/ppr#> .

ex:Agent rdfs:subClassOf rmeta:Perspective .
ex:dailyChat rmeta:salience "0.0"^^xsd:decimal .
ex:strongBond rmeta:salience "0.9"^^xsd:decimal .
ex:PublicHub rmeta:bridgeable false .
ex:OldAlly rmeta:stalenessWindow "5"^^xsd:nonNegativeInteger .
"#;
    epoch_svc
        .publish_epoch(
            &ds,
            inc,
            "ppr",
            schema_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("publish ppr schema");

    insert_turtle_star(
        &ds,
        r#"
@prefix ex:    <https://example.org/ppr#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .

ex:Start a ex:Agent ;
    ex:dailyChat ex:NoiseNode ;
    ex:strongBond ex:Mid1 ;
    ex:strongBond ex:GrandSquare .

ex:GrandSquare a ex:PublicHub ;
    ex:strongBond ex:Goal .

ex:Mid1 a ex:OldAlly ;
    rmeta:cursor "1"^^xsd:nonNegativeInteger ;
    ex:strongBond ex:Mid2 .

ex:Mid2 ex:strongBond ex:Goal .
"#,
    );

    let req = AwakenRequest {
        focus: vec!["https://example.org/ppr#Start".into()],
        target_anchors: vec!["https://example.org/ppr#Goal".into()],
        cursor: 10,
        budget: AwakenBudget {
            max_signals: 16,
            max_dormant_nodes: 16,
            max_bridges: 8,
        },
        ..Default::default()
    };
    let resp = svc
        .awaken_dataset(&ds, inc, "ppr", &req, true, None)
        .expect("awaken ppr");

    // 1. salience=0 的日常边不得唤醒 NoiseNode
    assert!(
        !resp
            .dormant_nodes
            .iter()
            .any(|n| n.iri == "https://example.org/ppr#NoiseNode"),
        "salience=0 edge must produce zero awakening noise"
    );

    // 2. bridgeable=false 的公共大枢纽 GrandSquare 不得作为中间桥梁节点
    assert!(
        resp.dual_focus_bridges.iter().all(|b| !b
            .nodes
            .iter()
            .any(|n| n == "https://example.org/ppr#GrandSquare")),
        "unbridgeable hub must never appear in dual-focus bridges"
    );

    // 3. 3 跳真暗线桥梁 Start -> Mid1 -> Mid2 -> Goal 必须被精准唤醒
    assert!(
        resp.dual_focus_bridges.iter().any(|b| {
            b.hop_count == 3
                && b.nodes
                    == vec![
                        "https://example.org/ppr#Start",
                        "https://example.org/ppr#Mid1",
                        "https://example.org/ppr#Mid2",
                        "https://example.org/ppr#Goal",
                    ]
        }),
        "expected 3-hop Start->Mid1->Mid2->Goal bridge, got {:?}",
        resp.dual_focus_bridges
    );

    // 4. 陈旧度增益 γ 生效（Mid1 在 cursor=1 出现、stalenessWindow=5，到 cursor=10 必有正增益）
    let mid1 = resp
        .dormant_nodes
        .iter()
        .find(|n| n.iri == "https://example.org/ppr#Mid1")
        .expect("Mid1 dormant node");
    assert!(mid1.staleness_gain > 0.0);
}

#[test]
fn single_actor_non_interference_and_cursor_window_filtering() {
    let epoch_svc = Arc::new(SchemaEpochService::new());
    let svc = LoAwakenService::new(epoch_svc.clone());
    let ds = MemoryDataset::new(1);
    let inc = (&ds as *const MemoryDataset) as usize;

    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/win#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:WindowAlert rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.9"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/win#>"^^rmeta:SRLText .

ex:WindowedRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "5"^^xsd:nonNegativeInteger ;
    rmeta:validUntil "10"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?a ex:WindowAlert ?b } WHERE { ?a ex:linked ?b }"^^rmeta:SRLText .
"#;
    epoch_svc
        .publish_epoch(
            &ds,
            inc,
            "win",
            schema_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("publish windowed schema");

    insert_turtle_star(
        &ds,
        r#"
@prefix ex:    <https://example.org/win#> .
@prefix cog:   <https://rena.xingdongweitu.com/ns/cognition#> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .

ex:Alice a ex:Actor ; ex:linked ex:Relic .
ex:Bob a ex:Actor .
ex:SecretPlan cog:visibility "private" ; ex:linked ex:HiddenVault .
"#,
    );

    // 游标窗口：4（未生效）、5（生效）、10（已失效）
    for (cursor, expect_fire) in [(4, false), (5, true), (9, true), (10, false)] {
        let req = AwakenRequest {
            focus: vec!["https://example.org/win#Alice".into()],
            cursor,
            ..Default::default()
        };
        let resp = svc
            .awaken_dataset(&ds, inc, "win", &req, true, None)
            .expect("awaken windowed");
        assert_eq!(
            !resp.signal_facets.is_empty(),
            expect_fire,
            "cursor={cursor} expected fire={expect_fire}"
        );
    }

    // 单角色隔离态：Bob 不得看到 epistemic_gaps，也不得看到标记为 private 的 SecretPlan 派生信号
    let scoped_req = AwakenRequest {
        focus: vec!["https://example.org/win#Bob".into()],
        cursor: 6,
        caller_scope_actor: Some("https://example.org/win#Bob".into()),
        ..Default::default()
    };
    let scoped_resp = svc
        .awaken_dataset(&ds, inc, "win", &scoped_req, false, None)
        .expect("scoped awaken");
    assert!(scoped_resp.epistemic_gaps.is_empty());
    let has_secret_signal = scoped_resp.signal_facets.iter().any(|f| {
        f.signals
            .iter()
            .any(|s| format!("{:?}", s.triple).contains("SecretPlan"))
    });
    assert!(
        !has_secret_signal,
        "single-actor scoped awaken must not leak private triple via OP2"
    );

    // 越权开启 disable_epistemic_mask 必须返 Forbidden
    let bad_req = AwakenRequest {
        focus: vec!["https://example.org/win#Bob".into()],
        cursor: 6,
        ablate: Some(AblateParam::Spec(AblationSpec {
            disable_epistemic_mask: true,
            ..Default::default()
        })),
        ..Default::default()
    };
    let err = svc
        .awaken_dataset(&ds, inc, "win", &bad_req, false, None)
        .expect_err("non-exempt caller must be denied disable_epistemic_mask");
    assert!(matches!(err, LoError::Forbidden(_)));
}

#[test]
fn t_final_05_scoped_actor_belief_materialization_op4_isolation_and_non_interference() {
    let schema_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
@prefix owl:   <http://www.w3.org/2002/07/owl#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
@prefix ex:    <https://example.org/t5#> .

ex:Actor rdfs:subClassOf rmeta:Perspective .
ex:sameRoom rdfs:subPropertyOf rmeta:coPresence ;
    rdfs:domain ex:Actor .
ex:WieldProp a owl:FunctionalProperty .

ex:AlertSig rdfs:subPropertyOf rmeta:signal ;
    rmeta:salience "0.8"^^xsd:decimal .

ex:RS a rmeta:RuleSet ;
    rmeta:prologue "PREFIX ex: <https://example.org/t5#>\n"^^rmeta:SRLText .

ex:LinkAlertRule a rmeta:Rule ;
    rmeta:inRuleSet ex:RS ;
    rmeta:validFrom "1"^^xsd:nonNegativeInteger ;
    rmeta:srl "RULE { ?s ex:AlertSig ?o } WHERE { ?s ex:linked ?o }"^^rmeta:SRLText .
"#;

    let build_world = |secret_val: &str, wt_iri: &str| {
        let epoch_svc = Arc::new(SchemaEpochService::new());
        let hook = Arc::new(DefaultOpenCollapseOp::new(epoch_svc.clone()));
        let svc = LoAwakenService::new(epoch_svc.clone()).with_open_collapse_hook(hook);
        let ds = MemoryDataset::new(1);
        let inc = (&ds as *const MemoryDataset) as usize;
        epoch_svc
            .publish_epoch(
                &ds,
                inc,
                "t5_ds",
                schema_ttl.as_bytes(),
                RdfFormat::Turtle,
                false,
                Some(0),
            )
            .expect("publish t5 schema");

        let data_ttl = format!(
            r#"
@prefix ex:    <https://example.org/t5#> .
@prefix cog:   <https://rena.xingdongweitu.com/ns/cognition#> .
@prefix cog2:  <urn:rena:cognition:> .
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .

ex:Bob a ex:Actor ; ex:sameRoom ex:Here .
ex:HereWitness ex:sameRoom ex:Here ; ex:linked ex:HereClue .
ex:AwayBare ex:sameRoom ex:Away ; ex:linked ex:{secret_val}_AwayObj .
ex:UnknownSec cog2:visibility "restricted_tier" ; ex:linked ex:{secret_val}_UnkObj .
ex:HttpsSec cog:visibility "private" ; ex:linked ex:{secret_val}_HttpsObj .

# 主体信念物化测试：True / False / Conflict
ex:BTrue a rmeta:Belief ;
    rdf:reifies <<( ex:BobTrueSubj ex:linked ex:TrueClue )>> ;
    rmeta:holder ex:Bob ;
    rmeta:truthValue rmeta:True .

ex:PublicTrap ex:linked ex:TrapClue .
ex:BFalse a rmeta:Belief ;
    rdf:reifies <<( ex:PublicTrap ex:linked ex:TrapClue )>> ;
    rmeta:holder ex:Bob ;
    rmeta:truthValue rmeta:False .

ex:BConflict a rmeta:Belief ;
    rdf:reifies <<( ex:ConflictSubj ex:linked ex:ConflictClue )>> ;
    rmeta:holder ex:Bob ;
    rmeta:truthValue rmeta:Conflict .

# 已送达通知 (cursor=6 <= 6) vs 未来通知 (cursor=9 > 6)
[ rdf:reifies <<( ex:DeliveredSubj ex:linked ex:DeliveredClue )>> ;
  cog:visibleTo ex:Bob ;
  rmeta:cursor "6"^^xsd:nonNegativeInteger ] .

[ rdf:reifies <<( ex:FutureSubj ex:linked ex:FutureClue )>> ;
  cog:visibleTo ex:Bob ;
  rmeta:cursor "9"^^xsd:nonNegativeInteger ] .

# 翻转隐藏 objective worldTruth
[ rdf:reifies <<( ex:HttpsSec ex:linked ex:{secret_val}_HttpsObj )>> ;
  rmeta:worldTruth {wt_iri} ] .
"#
        );
        insert_turtle_star(&ds, &data_ttl);

        // 注入一条 rmeta:Open 槽，确保全知作者可见而受限视角彻底隔离
        let slot = OpenSlotRecord {
            slot_iri: "https://example.org/t5#OpenSecretSlot".into(),
            about: JsonTerm::Iri {
                value: "https://example.org/t5#Blade".into(),
            },
            on_property: "https://example.org/t5#WieldProp".into(),
            candidates: vec![JsonTerm::Iri {
                value: format!("https://example.org/t5#{secret_val}_Cand"),
            }],
            keep_open: 1,
            collapse_guard: None,
            entangled_with: vec![],
            created_cursor: 1,
            collapsed_cursor: None,
            archived_cursor: None,
            collapsed_value: None,
            status: OpenLifecycleStatus::Active,
        };
        let mut tx = ds.begin_write().expect("begin slot write");
        for q in serialize_open_slot_record(&slot) {
            tx.insert(&q).expect("insert open slot");
        }
        tx.commit().expect("commit open slot");
        (svc, ds, inc)
    };

    let (svc_a, ds_a, inc_a) = build_world("Alpha", "rmeta:True");
    let (svc_b, ds_b, inc_b) = build_world("Beta", "rmeta:False");

    let req = AwakenRequest {
        focus: vec!["https://example.org/t5#Bob".into()],
        cursor: 6,
        caller_scope_actor: Some("https://example.org/t5#Bob".into()),
        ..Default::default()
    };
    let resp_a = svc_a
        .awaken_dataset(&ds_a, inc_a, "t5_ds", &req, false, None)
        .expect("scoped awaken a");
    let resp_b = svc_b
        .awaken_dataset(&ds_b, inc_b, "t5_ds", &req, false, None)
        .expect("scoped awaken b");

    // 全知作者基线必须能看到 open_slots（证明测试环境有效）
    let omni_req = AwakenRequest {
        focus: vec!["https://example.org/t5#Bob".into()],
        cursor: 6,
        ..Default::default()
    };
    let omni_resp = svc_a
        .awaken_dataset(&ds_a, inc_a, "t5_ds", &omni_req, true, None)
        .expect("omniscient awaken");
    assert!(!omni_resp.open_slots.is_empty());

    // 1. 受限角色必须封堵 OP4 旁路且清除世界势差
    assert!(
        resp_a.open_slots.is_empty(),
        "scoped caller must not receive OP4 open_slots bypass: {:?}",
        resp_a.open_slots
    );
    assert!(resp_a.epistemic_gaps.is_empty());

    // 2. 收集全部信号目标，精确检查正负控
    let sig_blob = serde_json::to_string(&resp_a.signal_facets).unwrap();
    assert!(sig_blob.contains("HereClue"), "Here bare witness missing");
    assert!(
        sig_blob.contains("TrueClue"),
        "Belief(True) must materialize into OP2 effective_quads: {sig_blob}"
    );
    assert!(
        sig_blob.contains("DeliveredClue"),
        "Delivered cursor<=6 reifier must trigger OP2: {sig_blob}"
    );
    for forbidden in [
        "AwayBare",
        "UnknownSec",
        "HttpsSec",
        "TrapClue",
        "ConflictClue",
        "FutureClue",
        "Alpha",
    ] {
        assert!(
            !sig_blob.contains(forbidden),
            "scoped signal_facets leaked forbidden token '{forbidden}': {sig_blob}"
        );
    }

    // 3. 保留 Belief(False) 主体信念
    assert!(resp_a.epistemic_views[0].beliefs.iter().any(|b| {
        b.truth_value == Truth4::False && format!("{:?}", b.triple).contains("TrapClue")
    }));

    // 4. 非干涉：切换隐藏密态字面量与 worldTruth 后，受限 JSON 字节级完全一致
    assert_eq!(
        serde_json::to_vec(&resp_a).unwrap(),
        serde_json::to_vec(&resp_b).unwrap(),
        "scoped response must be byte-identical across hidden flips"
    );
}
