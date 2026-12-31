mod common;

use rena_world_compiler::{
    anonymize_draft, compile_isomorphic_draft, extract_l0_outline, load_and_verify_private_mount,
    IsomorphicBenchmarkDraft, ProgressiveLevel,
};
use sha2::{Digest, Sha256};
use std::fs;
use std::time::{SystemTime, UNIX_EPOCH};

fn load_jueqinggu_draft() -> IsomorphicBenchmarkDraft {
    let raw = include_str!(
        "../../../tests/fixtures/world-benchmarks-v1/jueqinggu-epistemic-v1/isomorphic-counterfactual.json"
    );
    serde_json::from_str(raw).expect("valid jueqinggu isomorphic draft fixture")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(64);
    for b in Sha256::digest(bytes) {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[test]
fn compiles_anchor3_draft_with_hosts_sanctuaries_units_and_epistemic_ledger() {
    let draft = load_jueqinggu_draft();
    let pkg = compile_isomorphic_draft(&draft, "urn:rena:benchmark:jueqinggu:")
        .expect("compiles anchor 3 draft");

    assert_eq!(pkg.level, ProgressiveLevel::L2ExecutableBundle);
    assert_eq!(pkg.prefix, "jg");
    assert_eq!(
        pkg.host_entities,
        vec!["Maiden_Isolate", "Outcast_Apprentice"]
    );
    assert_eq!(pkg.sanctuary_entities, vec!["Valley_Sanctuary"]);

    // Verify emotion_stress stays unseeded in property_units so rate arithmetic parses cleanly
    assert!(!pkg
        .mechanism_bundle
        .dimensions
        .property_units
        .contains_key("emotion_stress"));
    assert_eq!(
        pkg.mechanism_bundle
            .dimensions
            .property_units
            .get("toxicity")
            .map(String::as_str),
        Some("toxicity")
    );
    assert_eq!(pkg.mechanism_bundle.flow_templates.len(), 1);
    assert_eq!(pkg.mechanism_bundle.threshold_rules.len(), 1);
    assert!(pkg
        .turtle
        .contains("jg:Outcast_Apprentice a jg:Actor, jg:Host"));
    assert!(pkg
        .turtle
        .contains("jg:SixteenYear_Savior_Exists a cog:Claim ;\n    cog:worldTruth \"F\" ."));
}

#[test]
fn private_mount_verifies_sha256_extracts_l0_and_blocks_tamper_and_traversal() {
    let uniq = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rena-mount-test-{uniq}"));
    fs::create_dir_all(dir.join("chapters")).unwrap();

    let ch_text = "Valley_Lord guarded Valley_Sanctuary while Outcast_Apprentice and Maiden_Isolate awaited botanist relief.";
    let ch_path = dir.join("chapters/ch38.txt");
    fs::write(&ch_path, ch_text.as_bytes()).unwrap();
    let digest = sha256_hex(ch_text.as_bytes());

    let manifest = serde_json::json!({
        "contract": "rena-private-corpus-mount/1",
        "work_id": "test-anchor3-private",
        "mount_env_var": "RENA_PRIVATE_BENCHMARK_CORPUS_DIR",
        "chapters": [{
            "id": "ch38",
            "title": "Valley Crisis",
            "relative_txt_path": "chapters/ch38.txt",
            "sha256": digest
        }],
        "expected_entities": ["Valley_Lord", "Outcast_Apprentice", "Maiden_Isolate", "Botanist_Monk"],
        "expected_claims": [{
            "id": "CrimsonHerb_Cures_Toxin",
            "holder": "Outcast_Apprentice",
            "kind": "Knowledge",
            "truth": "U"
        }]
    })
    .to_string();

    let verified = load_and_verify_private_mount(&manifest, &dir).expect("valid mount passes");
    let l0 = extract_l0_outline(&verified);
    assert_eq!(l0.level, ProgressiveLevel::L0TextDraft);
    assert_eq!(l0.chapter_count, 1);
    assert_eq!(l0.entity_mentions.get("Outcast_Apprentice"), Some(&1));
    assert_eq!(l0.entity_mentions.get("Botanist_Monk"), Some(&0));

    // Tampered file fails SHA-256 verification
    fs::write(&ch_path, b"tampered prose content").unwrap();
    let tamper_err = load_and_verify_private_mount(&manifest, &dir)
        .expect_err("tampered chapter must be rejected");
    assert!(format!("{tamper_err:?}").contains("SHA-256 mismatch"));

    // Traversal path is rejected before filesystem access
    let traversal_manifest = manifest.replace("chapters/ch38.txt", "../outside.txt");
    let trav_err = load_and_verify_private_mount(&traversal_manifest, &dir)
        .expect_err("traversal path must be rejected");
    assert!(format!("{trav_err:?}").contains("traversal"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn anonymize_draft_produces_bijective_isomorphic_symbols() {
    let draft = load_jueqinggu_draft();
    let (anon, mapping) = anonymize_draft(&draft, "Iso");

    assert_ne!(anon.benchmark_id, draft.benchmark_id);
    assert_eq!(anon.actors.len(), draft.actors.len());
    assert_eq!(anon.initial_stocks.len(), draft.initial_stocks.len());
    assert_eq!(
        anon.initial_epistemic_ledger.len(),
        draft.initial_epistemic_ledger.len()
    );
    assert!(!anon.actors.iter().any(|a| draft.actors.contains(a)));
    assert!(mapping.contains_key("Outcast_Apprentice"));
    assert!(mapping.contains_key("CrimsonHerb_Cures_Toxin"));

    let pkg = compile_isomorphic_draft(&anon, "urn:rena:benchmark:iso:")
        .expect("anonymized draft must still compile cleanly");
    assert_eq!(pkg.host_entities.len(), 2);
}

#[test]
fn compiles_non_jueqinggu_generic_isomorphic_draft_domain() {
    use serde_json::json;

    let draft_json = json!({
        "contract": "rena-world-isomorphic-benchmark/1",
        "benchmark_id": "reactor-cooling-v1",
        "prefix": "nuc",
        "description": "Generic reactor cooling domain with zero literary defaults",
        "dimensions": { "base": ["K", "min"] },
        "clock": { "time_unit": "min", "integration_dt": 0.5, "horizon_days": 5.0 },
        "actors": ["Unit_Alpha"],
        "entity_types": { "Unit_Alpha": ["ReactorUnit"], "Pool_West": ["CoolantPool"] },
        "default_scalars": { "Unit_Alpha": { "core_temp": 420.0 } },
        "initial_stocks": { "Unit_Alpha.core_temp": { "value": 420.0, "unit": "K" } },
        "flow_templates": [{
            "id": "nuclear_decay_heating",
            "match": { "entity_type": "nuc:ReactorUnit", "bindings": {}, "var": "unit" },
            "rate_expression": "2.0",
            "rate_unit": "K/min",
            "inflow": { "target": "unit", "stock": "nuc:core_temp" }
        }],
        "action_schemas": [{
            "id": "InjectCoolant",
            "parameters": [
                { "name": "unit", "type": "nuc:ReactorUnit" },
                { "name": "dose", "type": "double", "unit": "K", "domain": { "min": 10.0, "max": 30.0, "step": 10.0 } }
            ],
            "preconditions": ["unit.core_temp >= 300.0"],
            "effects": [{ "op": "jump_stock", "target": "unit", "stock": "core_temp", "delta_param": "dose", "delta_factor": -1.0 }]
        }]
    });
    let draft: IsomorphicBenchmarkDraft =
        serde_json::from_value(draft_json).expect("valid reactor draft");
    let pkg = compile_isomorphic_draft(&draft, "https://rena.dev/reactor/")
        .expect("compiles generic non-jueqinggu draft");

    assert_eq!(pkg.prefix, "nuc");
    assert_eq!(pkg.mechanism_bundle.clock.time_unit, "min");
    assert!(pkg
        .turtle
        .contains("@prefix nuc: <https://rena.dev/reactor/>"));
    assert!(pkg
        .turtle
        .contains("nuc:Unit_Alpha a nuc:Actor, nuc:ReactorUnit"));
    assert!(!pkg.turtle.contains("jg:"));
    assert_eq!(pkg.mechanism_bundle.flow_templates.len(), 1);
    assert_eq!(pkg.mechanism_bundle.action_schemas.len(), 1);
}

#[test]
fn compiles_six_primitive_narrative_world_and_rejects_bad_references() {
    use common::{compile_narrative_world, NarrativeWorldDraft};
    use serde_json::json;

    let draft_json = json!({
        "contract": "rena-narrative-world/1",
        "world_id": "escape-manor-v1",
        "prefix": "em",
        "clock": { "time_unit": "min", "integration_dt": 0.25, "horizon_days": 10.0 },
        "locations": [
            { "id": "Study", "tags": ["Interior"] },
            { "id": "Vault", "tags": ["Exit"] }
        ],
        "actors": [
            { "id": "Detective", "roles": ["Investigator"], "location": "Study" },
            { "id": "Suspect", "roles": ["Witness"], "location": "Study" }
        ],
        "doors": [{
            "id": "VaultDoor",
            "from": "Study",
            "to": "Vault",
            "bidirectional": true,
            "locked": true,
            "key_item": "BrassKey",
            "required_claim": "VaultCode"
        }],
        "items": [{ "id": "BrassKey", "location": "Study", "unlocks_door": "VaultDoor" }],
        "clues": [{
            "id": "VaultCode",
            "kind": "Clue",
            "world_truth": "T",
            "location": "Study",
            "discoverable_truth": "T",
            "assertions": [{ "holder": "Suspect", "kind": "Report", "truth": "F", "note": "Alibi misdirection" }]
        }],
        "timers": [{
            "id": "OxygenTimer",
            "property": "oxygen_level",
            "initial": 60.0,
            "unit": "kPa",
            "rate": 2.0,
            "armed": true,
            "trigger_at": 0.0,
            "direction": "down_inclusive",
            "emit_event": "oxygen_depleted",
            "location": "Study"
        }]
    });
    let draft: NarrativeWorldDraft =
        serde_json::from_value(draft_json).expect("valid narrative draft");
    let pkg = compile_narrative_world(&draft, "https://rena.dev/escape/")
        .expect("compiles 6-primitive narrative world");

    assert_eq!(pkg.prefix, "em");
    assert!(pkg.turtle.contains("em:Study a em:Location"));
    assert!(pkg
        .turtle
        .contains("em:Detective a em:Actor, em:Investigator"));
    assert!(pkg.turtle.contains("em:VaultDoor a em:Door"));
    assert!(pkg.turtle.contains("em:BrassKey a em:Item"));
    assert!(pkg.turtle.contains("em:VaultCode a em:Clue, cog:Claim"));
    assert!(pkg.turtle.contains("em:OxygenTimer a em:Timer"));
    assert!(pkg.mechanism_bundle.flow_templates.len() == 1);
    assert!(pkg.mechanism_bundle.threshold_rules.len() == 1);
    assert!(pkg
        .mechanism_bundle
        .action_schemas
        .iter()
        .any(|a| a.id == "MoveThroughDoor"));
    assert!(pkg
        .mechanism_bundle
        .action_schemas
        .iter()
        .any(|a| a.id == "InspectClue"));

    // Invalid door destination must fail compilation cleanly
    let mut bad = draft.clone();
    bad.doors[0].to = "MissingRoom".into();
    assert!(compile_narrative_world(&bad, "https://rena.dev/escape/").is_err());
}

#[test]
fn compiles_narrative_mutation_with_new_entities_assertions_and_timer_patch() {
    use common::{compile_narrative_mutation, NarrativeWorldMutation};
    use serde_json::json;

    let mut_json = json!({
        "contract": "rena-narrative-mutation/1",
        "add_locations": [{ "id": "SecretCellar" }],
        "add_doors": [{
            "id": "TrapDoor",
            "from": "Study",
            "to": "SecretCellar",
            "locked": false
        }],
        "add_clues": [{
            "id": "LedgerForaged",
            "kind": "Secret",
            "world_truth": "F",
            "location": "SecretCellar",
            "assertions": [{ "holder": "Detective", "kind": "Belief", "truth": "T" }]
        }],
        "add_assertions": [{
            "claim": "VaultCode",
            "holder": "Detective",
            "kind": "Observed",
            "truth": "T"
        }],
        "add_timers": [{
            "id": "FuseTimer",
            "property": "fuse_sec",
            "initial": 15.0,
            "unit": "min",
            "rate": 1.0,
            "trigger_at": 0.0,
            "direction": "down_inclusive",
            "emit_event": "fuse_blown",
            "location": "SecretCellar"
        }],
        "set_stocks": { "OxygenTimer.oxygen_level": { "value": 45.0, "unit": "kPa" } },
        "set_properties": [{ "subject": "VaultDoor", "predicate": "lockState", "value": "Unlocked" }]
    });
    let mutation: NarrativeWorldMutation =
        serde_json::from_value(mut_json).expect("valid narrative mutation");
    let compiled =
        compile_narrative_mutation(&mutation, "https://rena.dev/escape/", "em", "min", 2.5)
            .expect("compiles runtime narrative mutation");

    assert!(compiled
        .turtle_inserts
        .contains("em:SecretCellar a em:Location"));
    assert!(compiled.turtle_inserts.contains("em:TrapDoor a em:Door"));
    assert!(compiled.turtle_inserts.contains("em:FuseTimer a em:Timer"));
    assert_eq!(compiled.double_updates.len(), 1);
    assert_eq!(
        compiled.double_updates[0],
        (
            "https://rena.dev/escape/OxygenTimer".into(),
            "https://rena.dev/escape/oxygen_level".into(),
            45.0
        )
    );
    assert_eq!(
        compiled.property_updates,
        vec![(
            "https://rena.dev/escape/VaultDoor".into(),
            "https://rena.dev/escape/lockState".into(),
            "https://rena.dev/escape/Unlocked".into(),
        )]
    );
    assert_eq!(compiled.cognition_adds.len(), 2);
    let patch = compiled
        .mechanism_patch
        .expect("add_timers must generate a MechanismPatch");
    assert_eq!(patch.added_flows.len(), 1);
    assert_eq!(patch.added_thresholds.len(), 1);
    assert_eq!(
        patch
            .added_property_units
            .get("fuse_sec")
            .map(String::as_str),
        Some("min")
    );
}
