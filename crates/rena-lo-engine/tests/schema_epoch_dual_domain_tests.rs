use rena_lo_engine::SchemaEpochService;
use rena_lo_spi::{LoError, RMETA_SRL};
use rena_rdf::parser::trig::TriGParser;
use rena_rdf::parser::{RdfFormat, RdfParser};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use std::collections::BTreeSet;

const XIANXIA_PACK: &str =
    include_str!("../../../tests/fixtures/build-with-packs/xianxia_pack.yamlld");
const ENTERPRISE_PACK: &str =
    include_str!("../../../tests/fixtures/build-with-packs/enterprise_strategy_pack.yamlld");

#[test]
fn boot_self_check_passes_with_3_live_negative_probes() {
    let svc = SchemaEpochService::new();
    svc.boot_self_check().expect(
        "boot_self_check must pass bidirectional vocab closure and 3 negative SHACL probes",
    );
}

#[test]
fn rejects_rmeta_overwrite_missing_valid_from_and_srl_negative_cycle() {
    let svc = SchemaEpochService::new();
    let ds = MemoryDataset::new(1);
    let v0 = ds.committed_version();

    // 1. 篡改只读 rmeta: 主语 -> RmetaVocabReadOnly
    let bad_rmeta = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
rmeta:Perspective rdfs:label "hijacked" .
"#;
    let err = svc
        .publish_epoch(
            &ds,
            1,
            "test",
            bad_rmeta.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, LoError::RmetaVocabReadOnly(_)));
    assert_eq!(ds.committed_version(), v0);

    // 2. 缺失 rmeta:validFrom -> SchemaShaclViolation
    let no_valid_from = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:R1 a rmeta:Rule ; rmeta:srl "RULE { ?a ex:p ?b } WHERE { ?a ex:q ?b }"^^rmeta:SRLText .
"#;
    let err = svc
        .publish_epoch(
            &ds,
            1,
            "test",
            no_valid_from.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, LoError::SchemaShaclViolation { .. }));
    assert_eq!(ds.committed_version(), v0);

    // 3. 跨 NOT 负依赖环 -> SrlRulesetError 且 Dataset 世代不推进
    let neg_cycle = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:RS a rmeta:RuleSet ; rmeta:prologue "PREFIX ex: <https://example.org/ns#>"^^rmeta:SRLText .
ex:R1 a rmeta:Rule ; rmeta:inRuleSet ex:RS ; rmeta:validFrom 0 ;
  rmeta:srl "RULE { ?x ex:p ?y } WHERE { ?x ex:seed ?y . NOT { ?x ex:q ?y } }"^^rmeta:SRLText .
ex:R2 a rmeta:Rule ; rmeta:inRuleSet ex:RS ; rmeta:validFrom 0 ;
  rmeta:srl "RULE { ?x ex:q ?y } WHERE { ?x ex:seed ?y . NOT { ?x ex:p ?y } }"^^rmeta:SRLText .
"#;
    let err = svc
        .publish_epoch(
            &ds,
            1,
            "test",
            neg_cycle.as_bytes(),
            RdfFormat::Turtle,
            false,
            None,
        )
        .unwrap_err();
    assert!(matches!(err, LoError::SrlRulesetError(_)));
    assert_eq!(ds.committed_version(), v0);
}

#[test]
fn emits_broad_predicate_scan_warning_for_unbound_predicate_rule() {
    let svc = SchemaEpochService::new();
    let ds = MemoryDataset::new(1);
    let pack = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:RS a rmeta:RuleSet ; rmeta:prologue "PREFIX ex: <https://example.org/ns#>"^^rmeta:SRLText .
ex:BroadRule a rmeta:Rule ; rmeta:inRuleSet ex:RS ; rmeta:validFrom 0 ;
  rmeta:srl "RULE { ?s ex:tagged ?o } WHERE { ?s ?p ?o }"^^rmeta:SRLText .
"#;
    let entry = svc
        .publish_epoch(
            &ds,
            1,
            "test",
            pack.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("broad predicate rule is valid but must warn");
    assert!(
        entry
            .snapshot
            .warnings
            .iter()
            .any(|w| w.contains("BROAD_PREDICATE_SCAN_RULE")),
        "expected BROAD_PREDICATE_SCAN_RULE warning, got {:?}",
        entry.snapshot.warnings
    );
}

#[test]
fn loads_xianxia_and_enterprise_packs_with_zero_data_migration_cas_and_cold_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("lo_dual_domain_db");
    let ds = DiskDataset::open(&db_path, 1).unwrap();

    // 预写入历史业务事实（检验纪元演进 0 数据迁移）
    let biz_quad = Quad::triple(
        Term::NamedNode(NamedNode::new("https://example.org/ent1")),
        NamedNode::new("https://example.org/legacyProp"),
        Term::NamedNode(NamedNode::new("https://example.org/val1")),
    );
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&biz_quad).unwrap();
        tx.commit().unwrap();
    }

    let svc = SchemaEpochService::new();
    // Epoch 1: 仙侠 YAML-LD 包
    let ep1 = svc
        .publish_epoch(
            &ds,
            10,
            "dual",
            XIANXIA_PACK.as_bytes(),
            RdfFormat::YamlLd,
            false,
            Some(0),
        )
        .expect("xianxia YAML-LD pack must load cleanly");
    assert_eq!(ep1.snapshot.epoch, 1);
    assert!(ep1
        .snapshot
        .bindings
        .copresence_props
        .contains("https://example.org/ns/xianxia#atPavilion"));

    // 过期 expected_epoch=0 -> 409 EpochConflict
    let cas_err = svc
        .publish_epoch(
            &ds,
            10,
            "dual",
            ENTERPRISE_PACK.as_bytes(),
            RdfFormat::YamlLd,
            true,
            Some(0),
        )
        .unwrap_err();
    assert!(matches!(
        cas_err,
        LoError::EpochConflict {
            expected: 0,
            actual: 1
        }
    ));

    // Epoch 2: PATCH 企业供应链战略 YAML-LD 包（同二进制 0 改 Rust）
    let ep2 = svc
        .publish_epoch(
            &ds,
            10,
            "dual",
            ENTERPRISE_PACK.as_bytes(),
            RdfFormat::YamlLd,
            true,
            Some(1),
        )
        .expect("enterprise strategy pack must patch cleanly");
    assert_eq!(ep2.snapshot.epoch, 2);
    assert!(ep2
        .snapshot
        .bindings
        .signal_dimensions
        .contains_key("https://example.org/ns/enterprise-strategy#SupplyRisk"));

    // 历史业务三元组 0 迁移且原样可读
    let default_quads: Vec<Quad> = ds
        .default_graph()
        .unwrap()
        .quads(None, None, None)
        .collect();
    assert!(default_quads.contains(&biz_quad));

    // TriG 1.2 无损回导与重解析断言 loss_ratio == 0
    let trig_text = svc.export_epoch_trig(&ds, 2).unwrap();
    let reparsed: Vec<Quad> = TriGParser
        .parse(trig_text.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("exported TriG 1.2 must reparse cleanly");
    let extract_srl = |qs: &[Quad]| -> BTreeSet<String> {
        qs.iter()
            .filter(|q| q.p.0 == RMETA_SRL)
            .filter_map(|q| match &q.o {
                Term::Literal(l) => Some(l.lexical.clone()),
                _ => None,
            })
            .collect()
    };
    assert_eq!(extract_srl(&ep2.raw_quads), extract_srl(&reparsed));
    assert_eq!(extract_srl(&reparsed).len(), 2);

    // 模拟冷重启：关闭并重新打开 DiskDataset + 新建空白 SchemaEpochService
    drop(ds);
    let ds_reopened = DiskDataset::open(&db_path, 1).unwrap();
    let svc_cold = SchemaEpochService::new();
    let recovered = svc_cold
        .active_epoch(&ds_reopened, 99, "dual")
        .unwrap()
        .expect("must recover active epoch 2 after cold restart");
    assert_eq!(recovered.snapshot.epoch, 2);
    assert_eq!(recovered.snapshot.schema_digest, ep2.snapshot.schema_digest);
}

#[test]
fn carbon_bug1_rdf12_turtle_trig_roundtrip_and_406_for_jsonld_yamlld() {
    use rena_rdf::parser::trig::TriGStarParser;
    use rena_rdf::parser::turtle_star::TurtleStarParser;

    let svc = SchemaEpochService::new();
    let ds = MemoryDataset::new(1);
    let rdf12_ttl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix ex:    <https://example.org/ns#> .

ex:Note1 rdf:reifies <<( ex:Sword ex:forgedBy ex:Master )>> ;
    ex:annotation "RDF 1.2 triple term in schema" .
"#;
    let ep = svc
        .publish_epoch(
            &ds,
            1,
            "rdf12",
            rdf12_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("RDF 1.2 Turtle with triple term must publish cleanly");
    assert_eq!(ep.snapshot.epoch, 1);

    // Turtle 1.2 导出必须去图名且可由 TurtleStarParser 无损重解析
    let exported_ttl = svc
        .export_epoch_with_format(&ds, 1, RdfFormat::Turtle)
        .expect("Turtle 1.2 export must succeed");
    let reparsed_ttl: Vec<Quad> = TurtleStarParser
        .parse(exported_ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("exported Turtle 1.2 must parse cleanly");
    assert!(reparsed_ttl.iter().any(|q| matches!(q.o, Term::Triple(_))));

    // TriG 1.2 导出必须保留具名图且可由 TriGStarParser 重解析
    let exported_trig = svc
        .export_epoch_with_format(&ds, 1, RdfFormat::TriG)
        .expect("TriG 1.2 export must succeed");
    let reparsed_trig: Vec<Quad> = TriGStarParser
        .parse(exported_trig.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("exported TriG 1.2 must parse cleanly");
    assert!(reparsed_trig
        .iter()
        .any(|q| matches!(q.o, Term::Triple(_)) && q.g.is_some()));

    // JSON-LD / YAML-LD 含 TripleTerm 必须返回 406 NotAcceptable
    let err_jsonld = svc
        .export_epoch_with_format(&ds, 1, RdfFormat::JsonLd)
        .unwrap_err();
    assert!(matches!(err_jsonld, LoError::NotAcceptable(_)));
    let err_yamlld = svc
        .export_epoch_with_format(&ds, 1, RdfFormat::YamlLd)
        .unwrap_err();
    assert!(matches!(err_yamlld, LoError::NotAcceptable(_)));
}

#[test]
fn carbon_bug5_rejects_invalid_valid_from_window_cyclic_chain_and_malformed_srl_rules() {
    let svc = SchemaEpochService::new();
    let ds = MemoryDataset::new(1);
    let v0 = ds.committed_version();

    // 1. 非整数 validFrom ("第51章") -> 422 SchemaShaclViolation
    let bad_valid_from = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:R1 a rmeta:Rule ; rmeta:validFrom "第51章" ;
  rmeta:srl "RULE { ?a ex:p ?b } WHERE { ?a ex:q ?b }"^^rmeta:SRLText .
"#;
    assert!(matches!(
        svc.publish_epoch(
            &ds,
            1,
            "bad",
            bad_valid_from.as_bytes(),
            RdfFormat::Turtle,
            false,
            None
        ),
        Err(LoError::SchemaShaclViolation { .. })
    ));

    // 2. validUntil <= validFrom -> 422 SchemaShaclViolation
    let inverted_window = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:R1 a rmeta:Rule ; rmeta:validFrom 10 ; rmeta:validUntil 10 ;
  rmeta:srl "RULE { ?a ex:p ?b } WHERE { ?a ex:q ?b }"^^rmeta:SRLText .
"#;
    assert!(matches!(
        svc.publish_epoch(
            &ds,
            1,
            "bad",
            inverted_window.as_bytes(),
            RdfFormat::Turtle,
            false,
            None
        ),
        Err(LoError::SchemaShaclViolation { .. })
    ));

    // 3. 环形/畸形 owl:propertyChainAxiom -> 422 SchemaShaclViolation
    let cyclic_chain = r#"
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix ex:  <https://example.org/ns#> .
ex:knowsVia owl:propertyChainAxiom _:n1 .
_:n1 rdf:first ex:p1 ; rdf:rest _:n2 .
_:n2 rdf:first ex:p2 ; rdf:rest _:n1 .
"#;
    assert!(matches!(
        svc.publish_epoch(
            &ds,
            1,
            "bad",
            cyclic_chain.as_bytes(),
            RdfFormat::Turtle,
            false,
            None
        ),
        Err(LoError::SchemaShaclViolation { .. })
    ));

    // 4. 匿名空白节点 rmeta:Rule -> 422 SrlRulesetError
    let bnode_rule = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
_:r a rmeta:Rule ; rmeta:validFrom 0 ;
  rmeta:srl "RULE { ?a ex:p ?b } WHERE { ?a ex:q ?b }"^^rmeta:SRLText .
"#;
    assert!(matches!(
        svc.publish_epoch(
            &ds,
            1,
            "bad",
            bnode_rule.as_bytes(),
            RdfFormat::Turtle,
            false,
            None
        ),
        Err(LoError::SrlRulesetError(_))
    ));

    // 5. 未声明 rdf:type rmeta:Rule 却偷带 rmeta:srl -> 422 SrlRulesetError
    let untyped_srl = r#"
@prefix rmeta: <https://rena.xingdongweitu.com/meta#> .
@prefix ex:    <https://example.org/ns#> .
ex:Sneaky rmeta:srl "RULE { ?a ex:p ?b } WHERE { ?a ex:q ?b }"^^rmeta:SRLText .
"#;
    assert!(matches!(
        svc.publish_epoch(
            &ds,
            1,
            "bad",
            untyped_srl.as_bytes(),
            RdfFormat::Turtle,
            false,
            None
        ),
        Err(LoError::SrlRulesetError(_))
    ));

    // 全部拒收后存储零脏写
    assert_eq!(ds.committed_version(), v0);
}

#[test]
fn carbon_bug6_empty_epoch_cold_restart_and_dedup_digest_consistency() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("lo_empty_and_dedup_db");
    let ds = DiskDataset::open(&db_path, 1).unwrap();
    let svc = SchemaEpochService::new();

    // 1. 合法空纪元冷重启不得报 NotFound
    let empty_ttl = "@prefix ex: <https://example.org/ns#> .\n";
    let ep1 = svc
        .publish_epoch(
            &ds,
            1,
            "empty_ds",
            empty_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(0),
        )
        .expect("empty schema epoch must publish cleanly");
    assert_eq!(ep1.snapshot.epoch, 1);

    drop(ds);
    let ds_reopened = DiskDataset::open(&db_path, 1).unwrap();
    let svc_cold = SchemaEpochService::new();
    let recovered_empty = svc_cold
        .active_epoch(&ds_reopened, 2, "empty_ds")
        .expect("cold restart read of empty epoch must not fail")
        .expect("empty epoch 1 must be recovered");
    assert_eq!(recovered_empty.snapshot.epoch, 1);
    assert_eq!(
        recovered_empty.snapshot.schema_digest,
        ep1.snapshot.schema_digest
    );

    // 2. 含重复三元组的输入在热路径与冷重启后 schema_digest 必须完全一致
    let dup_ttl = r#"
@prefix ex: <https://example.org/ns#> .
ex:A ex:rel ex:B .
ex:A ex:rel ex:B .
"#;
    let ep2 = svc_cold
        .publish_epoch(
            &ds_reopened,
            2,
            "empty_ds",
            dup_ttl.as_bytes(),
            RdfFormat::Turtle,
            false,
            Some(1),
        )
        .expect("duplicate triple schema must publish cleanly");
    let svc_cold2 = SchemaEpochService::new();
    let recovered_ep2 = svc_cold2
        .active_epoch(&ds_reopened, 3, "empty_ds")
        .unwrap()
        .unwrap();
    assert_eq!(
        recovered_ep2.snapshot.schema_digest,
        ep2.snapshot.schema_digest
    );
    assert_eq!(recovered_ep2.raw_quads.len(), 1);
}

#[test]
fn carbon_guardrail2_sparql_update_blocks_urn_rena_lo_and_clear_all_preserves_control_graph() {
    use rena_sparql::parser::parse_update;
    use rena_sparql::update::execute_update;

    let svc = SchemaEpochService::new();
    let ds = MemoryDataset::new(1);
    let ep = svc
        .publish_epoch(
            &ds,
            1,
            "guard",
            XIANXIA_PACK.as_bytes(),
            RdfFormat::YamlLd,
            false,
            Some(0),
        )
        .expect("initial epoch must publish");
    assert_eq!(ep.snapshot.epoch, 1);

    // 1. 直接写 / 删 / 建 urn:rena:lo:* 系统图必须 Fail-Closed 拒绝
    let forbidden_updates = [
        "INSERT DATA { GRAPH <urn:rena:lo:control> { <urn:rena:lo:dataset> <urn:rena:lo:sys#activeEpoch> 99 } }",
        "CLEAR GRAPH <urn:rena:lo:control>",
        "DROP GRAPH <urn:rena:lo:schema:epoch:1>",
        "CREATE GRAPH <urn:rena:lo:fake>",
    ];
    for upd_str in forbidden_updates {
        let upd = parse_update(upd_str).expect("update syntax valid");
        let res = execute_update(&ds, &upd);
        assert!(
            res.is_err(),
            "SPARQL Update targeting urn:rena:lo:* must be rejected: {upd_str}"
        );
    }

    // 2. 用户执行 CLEAR ALL / DROP ALL 绝不能破坏 urn:rena:lo:* 内部纪元与控制图
    let ins_user =
        parse_update("INSERT DATA { <https://example.org/u> <https://example.org/p> \"v\" }")
            .unwrap();
    execute_update(&ds, &ins_user).unwrap();
    let clear_all = parse_update("CLEAR ALL").unwrap();
    execute_update(&ds, &clear_all).unwrap();

    let svc_fresh = SchemaEpochService::new();
    let still_alive = svc_fresh
        .active_epoch(&ds, 2, "guard")
        .unwrap()
        .expect("CLEAR ALL must not wipe urn:rena:lo:control or urn:rena:lo:schema:epoch:1");
    assert_eq!(still_alive.snapshot.epoch, 1);
}
