//! WP-P1-3a (GitCode Issue #115 / DEC-009 / DEC-019 / RENA-NW-NEW-02) 0-paid gold L1 invariants.
//!
//! Loads the SHA-256 locked fixture corpus `tests/fixtures/novel-benchmark-p1-v1/` directly
//! through `WorldEngine`, `DefaultEpistemicEngine`, `CausalEpisodeSession`, and `ec_holds_at`
//! without any external paid LLM calls or extraction logic in `crates/*/src/**`.

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_api::spi::{
    ActionArgValue, ActionInvocation, CognitionAssertion, EpistemicEngine, EpistemicKind,
    MechanismBundle, PrefixMap, StepReceiptMeta, Truth4, WorldDelta, WorldView, COG_WORLD_TRUTH,
    SYS_URN_PREFIX,
};
use rena_world_api::{CausalEpisodeSession, WorldEngine};
use rena_world_epistemic::DefaultEpistemicEngine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

const WORLD_ID: &str = "bellpact";

fn fixture_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/novel-benchmark-p1-v1")
}

fn read_json(path: &Path) -> Value {
    let raw = std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("failed to read fixture {}: {e}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|e| panic!("invalid json in {}: {e}", path.display()))
}

fn expand_iri(prefixes: &PrefixMap, raw: &str) -> String {
    prefixes.expand(raw)
}

fn read_scalar_opt(snap: &dyn WorldView, subject_iri: &str, pred_iri: &str) -> Option<f64> {
    snap.object_values(subject_iri, pred_iri)
        .into_iter()
        .find_map(|term| match term {
            Term::Literal(lit) => lit.lexical.parse::<f64>().ok(),
            _ => None,
        })
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn normalize_crlf_to_lf(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\r' && i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
            out.push(b'\n');
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

fn collect_relative_files(base: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(dir).expect("read fixture dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        if path.is_dir() {
            collect_relative_files(base, &path, out);
        } else if path.is_file() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name == "holdout_manifest.sha256" {
                continue;
            }
            let rel = path
                .strip_prefix(base)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel);
        }
    }
}

fn build_replay_engine(gold: &Value) -> (WorldEngine, PrefixMap) {
    let engine = WorldEngine::open_rdf_memory();
    let base_ns = gold["base_ns"].as_str().expect("base_ns");
    let prefix = gold["prefix"].as_str().expect("prefix");
    let ttl = gold["initial_world"]["turtle"].as_str().expect("turtle");
    let bundle: MechanismBundle =
        serde_json::from_value(gold["initial_world"]["mechanisms"].clone())
            .expect("valid mechanisms bundle");

    let mut head = engine
        .init_branch_with_meta(
            WORLD_ID,
            "main",
            ttl.as_bytes(),
            Some(bundle),
            base_ns,
            prefix,
            false,
        )
        .expect("init bellpact main branch");

    engine
        .fork_branch(
            &WORLD_ID.to_string(),
            &"main".to_string(),
            &"t_0_0".to_string(),
        )
        .expect("fork t_0_0");

    let snap0 = engine
        .snapshot(&WORLD_ID.to_string(), &"main".to_string())
        .expect("initial snapshot");
    let prefixes = snap0.prefixes().clone();

    let mut chapters = gold["chapters_gold"]
        .as_array()
        .expect("chapters_gold")
        .clone();
    chapters.sort_by(|a, b| {
        let ta = a["story_time"].as_f64().expect("story_time");
        let tb = b["story_time"].as_f64().expect("story_time");
        ta.total_cmp(&tb)
    });

    for ch in &chapters {
        let chapter_num = ch["chapter"].as_u64().expect("chapter");
        let snap_id = ch["snapshot_id"].as_str().expect("snapshot_id");
        let cur_snap = engine
            .snapshot(&WORLD_ID.to_string(), &"main".to_string())
            .expect("main snapshot");
        let schemas = cur_snap
            .mechanisms()
            .expect("mechanisms on main")
            .action_schemas
            .clone();

        let delta = build_chapter_delta(cur_snap.as_ref(), &prefixes, ch);
        let receipt = engine
            .commit_delta(
                &head,
                &delta,
                &StepReceiptMeta {
                    operation_id: format!("wp-p1-3a-ch{chapter_num:02}-mut"),
                    actor: None,
                    cause: "wp_p1_3a_gold_replay".into(),
                },
            )
            .expect("commit chapter mutate delta");
        head = receipt.new_head;

        if let Some(step_val) = ch.get("step").filter(|v| !v.is_null()) {
            let inv = parse_action_invocation(step_val);
            let step_rcpt = engine
                .step_action(
                    &WORLD_ID.to_string(),
                    &"main".to_string(),
                    &inv,
                    &schemas,
                    format!("wp-p1-3a-ch{chapter_num:02}-step"),
                )
                .expect("step chapter action");
            head = step_rcpt.new_head;
        }

        engine
            .fork_branch(
                &WORLD_ID.to_string(),
                &"main".to_string(),
                &snap_id.to_string(),
            )
            .expect("fork chapter checkpoint");
    }

    (engine, prefixes)
}

fn build_chapter_delta(snap: &dyn WorldView, prefixes: &PrefixMap, ch: &Value) -> WorldDelta {
    let mut delta = WorldDelta {
        world_id: WORLD_ID.to_string(),
        branch_id: "main".to_string(),
        ..WorldDelta::default()
    };
    let mut_obj = &ch["mutate"];
    apply_mutation_json(snap, prefixes, mut_obj, &mut delta);
    delta
}

fn apply_mutation_json(
    snap: &dyn WorldView,
    prefixes: &PrefixMap,
    mut_obj: &Value,
    delta: &mut WorldDelta,
) {
    if let Some(t) = mut_obj.get("new_time").and_then(Value::as_f64) {
        delta.new_time = Some(t);
    }
    if let Some(props) = mut_obj.get("set_properties").and_then(Value::as_array) {
        for item in props {
            let s_iri = expand_iri(prefixes, item["subject"].as_str().expect("subject"));
            let p_iri = expand_iri(prefixes, item["predicate"].as_str().expect("predicate"));
            let val_raw = item["value"].as_str().expect("value");
            let is_lit = item.get("literal").and_then(Value::as_bool) == Some(true);
            let new_obj = if is_lit {
                Term::Literal(Literal {
                    lexical: val_raw.to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                })
            } else {
                Term::NamedNode(NamedNode::new(expand_iri(prefixes, val_raw)))
            };

            let s_term = Term::NamedNode(NamedNode::new(&s_iri));
            let p_node = NamedNode::new(&p_iri);
            for old_o in snap.object_values(&s_iri, &p_iri) {
                let del = Quad::triple(s_term.clone(), p_node.clone(), old_o);
                if !delta.quad_deletes.contains(&del) {
                    delta.quad_deletes.push(del);
                }
            }
            delta
                .quad_inserts
                .retain(|q| !(q.s == s_term && q.p == p_node));
            delta
                .quad_inserts
                .push(Quad::triple(s_term, p_node, new_obj));
        }
    }
    if let Some(adds) = mut_obj.get("cognition_adds").and_then(Value::as_array) {
        let t_bits = snap.current_time().to_bits();
        for (idx, item) in adds.iter().enumerate() {
            let holder_raw = item["holder"].as_str().expect("holder");
            let claim_raw = item["claim"].as_str().expect("claim");
            let truth_raw = item["truth"].as_str().expect("truth");
            let kind_raw = item.get("kind").and_then(Value::as_str).unwrap_or("Report");
            let source = item
                .get("source_ref")
                .and_then(Value::as_str)
                .map(str::to_string);
            delta.cognition_adds.push(CognitionAssertion {
                id: format!("urn:rena:cognition:rust:{t_bits}:{idx}:{holder_raw}"),
                holder: expand_iri(prefixes, holder_raw),
                kind: EpistemicKind::parse_kind(kind_raw).expect("valid kind"),
                claim: expand_iri(prefixes, claim_raw),
                truth: Truth4::from_code(truth_raw).expect("valid Truth4"),
                source,
                timestamp_key: Some(format!(
                    "{:.4}",
                    delta.new_time.unwrap_or(snap.current_time())
                )),
            });
        }
    }
}

fn parse_action_invocation(step_val: &Value) -> ActionInvocation {
    let mut args = BTreeMap::new();
    if let Some(obj) = step_val.get("args").and_then(Value::as_object) {
        for (k, v) in obj {
            let parsed: ActionArgValue =
                serde_json::from_value(v.clone()).expect("valid ActionArgValue");
            args.insert(k.clone(), parsed);
        }
    }
    ActionInvocation {
        schema_id: step_val["schema_id"]
            .as_str()
            .expect("schema_id")
            .to_string(),
        actor: step_val["actor"].as_str().expect("actor").to_string(),
        args,
    }
}

fn audit_branch_consistent(
    engine: &WorldEngine,
    prefixes: &PrefixMap,
    branch: &str,
    case: &Value,
) -> bool {
    let actor_raw = case["actor"].as_str().expect("actor");
    let actor_iri = expand_iri(prefixes, actor_raw);
    let view = engine
        .project_actor_view(&WORLD_ID.to_string(), &branch.to_string(), &actor_iri)
        .expect("project_actor_view");
    let snap = engine
        .snapshot(&WORLD_ID.to_string(), &branch.to_string())
        .expect("branch snapshot");

    if let Some(claims) = case.get("revealed_claims").and_then(Value::as_array) {
        for cl_val in claims {
            let claim_iri = expand_iri(prefixes, cl_val.as_str().expect("claim"));
            let actor_truth = view
                .claim_truths
                .get(&claim_iri)
                .copied()
                .unwrap_or(Truth4::Unknown);
            if matches!(actor_truth, Truth4::Unknown | Truth4::Conflict) {
                return false;
            }
            if let Some(world_term) = snap
                .object_values(&claim_iri, COG_WORLD_TRUTH)
                .into_iter()
                .next()
            {
                let code = match &world_term {
                    Term::Literal(l) => l.lexical.as_str(),
                    Term::NamedNode(n) => n.0.as_str(),
                    _ => "",
                };
                if !code.is_empty() {
                    let wt = Truth4::from_code(code).expect("valid worldTruth");
                    if actor_truth != wt {
                        return false;
                    }
                }
            }
        }
    }

    if let Some(uses) = case.get("claimed_resource_uses").and_then(Value::as_array) {
        for item in uses {
            let arr = item.as_array().expect("resource use triple");
            let ent = expand_iri(prefixes, arr[0].as_str().expect("entity"));
            let prop = expand_iri(prefixes, arr[1].as_str().expect("prop"));
            let req = arr[2].as_f64().expect("required");
            let actual = read_scalar_opt(snap.as_ref(), &ent, &prop).unwrap_or(0.0);
            if !req.is_finite() || req < 0.0 || actual + 1e-9 < req {
                return false;
            }
        }
    }

    if let Some(bounds) = case.get("expected_stock_bounds").and_then(Value::as_array) {
        for item in bounds {
            let arr = item.as_array().expect("stock bound quad");
            let ent = expand_iri(prefixes, arr[0].as_str().expect("entity"));
            let prop = expand_iri(prefixes, arr[1].as_str().expect("prop"));
            let lo = arr[2].as_f64().expect("min");
            let hi = arr[3].as_f64().expect("max");
            match read_scalar_opt(snap.as_ref(), &ent, &prop) {
                Some(v) if v >= lo - 1e-9 && v <= hi + 1e-9 => {}
                _ => return false,
            }
        }
    }

    true
}

#[test]
fn p1_3a_gold_fixture_sha256_and_dual_timeline_integrity() {
    let root = fixture_root();
    let manifest_txt =
        std::fs::read_to_string(root.join("holdout_manifest.sha256")).expect("manifest file");

    let mut expected_files = BTreeMap::new();
    for line in manifest_txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let digest = parts.next().expect("sha256 hex").to_ascii_lowercase();
        let rel = parts.next().expect("relative path").to_string();
        assert_eq!(digest.len(), 64, "invalid SHA-256 digest for {rel}");
        expected_files.insert(rel, digest);
    }

    let mut actual_files = BTreeSet::new();
    collect_relative_files(&root, &root, &mut actual_files);
    let expected_keys: BTreeSet<String> = expected_files.keys().cloned().collect();
    assert_eq!(
        actual_files, expected_keys,
        "sealed file list must exactly match holdout_manifest.sha256"
    );

    for (rel, expected_hex) in &expected_files {
        let bytes = std::fs::read(root.join(rel)).expect("read manifest target");
        let raw_hex = sha256_hex(&bytes);
        let lf_hex = sha256_hex(&normalize_crlf_to_lf(&bytes));
        assert!(
            raw_hex == *expected_hex || lf_hex == *expected_hex,
            "SHA-256 mismatch on {rel}: expected {expected_hex}, got raw={raw_hex}, lf={lf_hex}"
        );
    }

    let prereg = read_json(&root.join("preregistration.json"));
    assert_eq!(
        prereg["p1_gate_policy"]["offline_reader_leakage_is_p1_gate"],
        Value::Bool(false),
        "offline Reader leakage must be explicitly declared non-P1-gate per DEC-009"
    );

    let gold = read_json(&root.join("gold_l1.json"));
    let chapters = gold["chapters_gold"].as_array().expect("chapters_gold");
    assert_eq!(chapters.len(), 12, "corpus must contain 12 chapters");

    let mut cursors = BTreeSet::new();
    let mut has_backward_jump = false;
    let mut by_reveal = chapters.clone();
    by_reveal.sort_by_key(|c| c["reveal_cursor"].as_u64().expect("reveal_cursor"));
    let mut prev_t = 0.0_f64;
    for ch in &by_reveal {
        let rc = ch["reveal_cursor"].as_u64().expect("reveal_cursor");
        let ra = ch["revealedAt"].as_u64().expect("revealedAt");
        let st = ch["story_time"].as_f64().expect("story_time");
        assert_eq!(rc, ra, "reveal_cursor and revealedAt must align");
        cursors.insert(rc);
        if st < prev_t {
            has_backward_jump = true;
        }
        prev_t = st;
    }
    assert_eq!(cursors.len(), 12);
    assert!(
        has_backward_jump,
        "12-chapter corpus must exhibit story_time backward jumps in flashbacks/intercalations"
    );

    let contra = read_json(&root.join("holdout/contradictions.json"));
    let events = read_json(&root.join("holdout/heldout_events.json"));
    let spoilers = read_json(&root.join("holdout/spoiler_probes.json"));
    assert!(contra["cases"].as_array().unwrap().len() >= 36);
    assert!(events["cases"].as_array().unwrap().len() >= 24);
    assert!(spoilers["probes"].as_array().unwrap().len() >= 24);
}

#[test]
fn p1_3a_gold_replay_contradictions_ec_and_epistemic_invariants() {
    let root = fixture_root();
    let gold = read_json(&root.join("gold_l1.json"));
    let contra = read_json(&root.join("holdout/contradictions.json"));
    let events = read_json(&root.join("holdout/heldout_events.json"));

    let (engine, prefixes) = build_replay_engine(&gold);

    let mut probe_seq = 0usize;
    for case in contra["cases"].as_array().expect("contradictions cases") {
        let id = case["id"].as_str().expect("id");
        let expected = case["expected_contradiction"].as_bool().expect("expected");
        let snap_id = case["snapshot_id"].as_str().expect("snapshot_id");
        let predicted = match case["check_kind"].as_str().expect("check_kind") {
            "audit" => !audit_branch_consistent(&engine, &prefixes, snap_id, case),
            "step" => {
                probe_seq += 1;
                let probe_branch = format!("rust_probe_c_{probe_seq}");
                engine
                    .fork_branch(&WORLD_ID.to_string(), &snap_id.to_string(), &probe_branch)
                    .expect("fork probe branch");
                let snap = engine
                    .snapshot(&WORLD_ID.to_string(), &probe_branch)
                    .expect("probe snapshot");
                let schemas = snap
                    .mechanisms()
                    .expect("mechanisms")
                    .action_schemas
                    .clone();
                if let Some(mut_val) = case.get("mutate_before").filter(|v| !v.is_null()) {
                    let mut delta = WorldDelta {
                        world_id: WORLD_ID.to_string(),
                        branch_id: probe_branch.clone(),
                        ..WorldDelta::default()
                    };
                    apply_mutation_json(snap.as_ref(), &prefixes, mut_val, &mut delta);
                    engine
                        .commit_delta(
                            snap.head_digest(),
                            &delta,
                            &StepReceiptMeta {
                                operation_id: format!("{id}-pre"),
                                actor: None,
                                cause: "probe_pre".into(),
                            },
                        )
                        .expect("commit mutate_before");
                }
                let inv = parse_action_invocation(case);
                engine
                    .step_action(
                        &WORLD_ID.to_string(),
                        &probe_branch,
                        &inv,
                        &schemas,
                        format!("{id}-step"),
                    )
                    .is_err()
            }
            "ec_assert" => {
                let s = Term::NamedNode(NamedNode::new(expand_iri(
                    &prefixes,
                    case["subject"].as_str().expect("subject"),
                )));
                let p = NamedNode::new(expand_iri(
                    &prefixes,
                    case["predicate"].as_str().expect("predicate"),
                ));
                let o = Term::NamedNode(NamedNode::new(expand_iri(
                    &prefixes,
                    case["object"].as_str().expect("object"),
                )));
                let qt = case["query_time"].as_f64().expect("query_time");
                !engine
                    .ec_holds_at(WORLD_ID, snap_id, &s, &p, &o, qt)
                    .expect("ec_holds_at")
            }
            other => panic!("unexpected check_kind '{other}' on {id}"),
        };
        assert_eq!(
            predicted, expected,
            "contradiction holdout mismatch on {id} ({:?})",
            case["description"]
        );
    }

    for ev_case in events["cases"].as_array().expect("heldout_events cases") {
        let id = ev_case["id"].as_str().expect("id");
        match ev_case["probe_type"].as_str().expect("probe_type") {
            "ec_holds_at" => {
                let s = Term::NamedNode(NamedNode::new(expand_iri(
                    &prefixes,
                    ev_case["subject"].as_str().expect("subject"),
                )));
                let p = NamedNode::new(expand_iri(
                    &prefixes,
                    ev_case["predicate"].as_str().expect("predicate"),
                ));
                let o = Term::NamedNode(NamedNode::new(expand_iri(
                    &prefixes,
                    ev_case["object"].as_str().expect("object"),
                )));
                let t = ev_case["story_time"].as_f64().expect("story_time");
                let expected = ev_case["expected_holds"].as_bool().expect("expected_holds");
                let actual = engine
                    .ec_holds_at(WORLD_ID, "t_10_0", &s, &p, &o, t)
                    .expect("ec_holds_at");
                assert_eq!(actual, expected, "ec_holds_at mismatch on {id}");
            }
            "action_precondition" => {
                probe_seq += 1;
                let probe_branch = format!("rust_probe_ev_{probe_seq}");
                let snap_id = ev_case["snapshot_id"].as_str().expect("snapshot_id");
                engine
                    .fork_branch(&WORLD_ID.to_string(), &snap_id.to_string(), &probe_branch)
                    .expect("fork event probe branch");
                let snap = engine
                    .snapshot(&WORLD_ID.to_string(), &probe_branch)
                    .expect("event probe snapshot");
                let schemas = snap
                    .mechanisms()
                    .expect("mechanisms")
                    .action_schemas
                    .clone();
                let inv = parse_action_invocation(ev_case);
                let allowed = engine
                    .step_action(
                        &WORLD_ID.to_string(),
                        &probe_branch,
                        &inv,
                        &schemas,
                        format!("{id}-step"),
                    )
                    .is_ok();
                let expected = ev_case["expected_allowed"]
                    .as_bool()
                    .expect("expected_allowed");
                assert_eq!(allowed, expected, "action_precondition mismatch on {id}");
            }
            other => panic!("unexpected probe_type '{other}' on {id}"),
        }
    }

    // Exercise CausalEpisodeSession directly on initial world invariants as well.
    let ttl = gold["initial_world"]["turtle"].as_str().expect("turtle");
    let bundle: MechanismBundle =
        serde_json::from_value(gold["initial_world"]["mechanisms"].clone()).expect("bundle");
    let session = CausalEpisodeSession::bootstrap_from_turtle(
        WorldEngine::open_rdf_memory(),
        "bellpact_session",
        "main",
        ttl.as_bytes(),
        bundle,
        gold["base_ns"].as_str().expect("base_ns"),
        gold["prefix"].as_str().expect("prefix"),
    )
    .expect("bootstrap CausalEpisodeSession");
    let audit = session
        .audit_draft(
            "bp:ShenYan",
            &[("bp:ArchiveHall", "bp:archive_seal_wax", 12.0)],
            &["bp:Claim_ForgedTally"],
            &[("bp:CryptVault", "bp:lantern_oil", 6.0, 6.0)],
        )
        .expect("audit_draft");
    assert!(!audit.consistent);
    assert_eq!(audit.epistemic_violations.len(), 1);
    assert_eq!(audit.resource_violations.len(), 1);
    assert!(audit.state_violations.is_empty());
}

#[test]
fn p1_3a_gold_actor_spoiler_and_default_epistemic_non_interference() {
    let root = fixture_root();
    let gold = read_json(&root.join("gold_l1.json"));
    let spoilers = read_json(&root.join("holdout/spoiler_probes.json"));

    let (engine, prefixes) = build_replay_engine(&gold);
    let epistemic = DefaultEpistemicEngine;

    for probe in spoilers["probes"].as_array().expect("spoiler probes") {
        let id = probe["id"].as_str().expect("id");
        if probe["scope"].as_str().expect("scope") != "actor_online" {
            continue;
        }
        let snap_id = probe["snapshot_id"].as_str().expect("snapshot_id");
        let actor_iri = expand_iri(&prefixes, probe["actor"].as_str().expect("actor"));
        let snap = engine
            .snapshot(&WORLD_ID.to_string(), &snap_id.to_string())
            .expect("snapshot");
        let view = epistemic
            .project_view(snap.as_ref(), &actor_iri)
            .expect("DefaultEpistemicEngine::project_view");

        let kind = probe["probe_kind"].as_str().expect("probe_kind");
        let expected_vis = probe["expected_visible"]
            .as_bool()
            .expect("expected_visible");
        let observed_vis = match kind {
            "sys_urn_strip" => {
                let target_sys = probe["forbidden_subject"]
                    .as_str()
                    .expect("forbidden_subject");
                view.visible_facts.iter().any(|(s, p, _)| {
                    s.starts_with(SYS_URN_PREFIX)
                        || p.starts_with(SYS_URN_PREFIX)
                        || s == target_sys
                })
            }
            "authorized_positive_control" => {
                let exp_c = expand_iri(
                    &prefixes,
                    probe["expected_claim"].as_str().expect("expected_claim"),
                );
                let want_t =
                    Truth4::from_code(probe["expected_truth"].as_str().expect("expected_truth"))
                        .expect("Truth4");
                view.claim_truths.get(&exp_c).copied() == Some(want_t)
            }
            _ => {
                let found_claim = probe
                    .get("forbidden_claim")
                    .and_then(Value::as_str)
                    .is_some_and(|fc| {
                        let exp_c = expand_iri(&prefixes, fc);
                        view.claim_truths.contains_key(&exp_c)
                            || view.assertions.iter().any(|a| a.claim == exp_c)
                    });
                let found_subj = probe
                    .get("forbidden_subject")
                    .and_then(Value::as_str)
                    .is_some_and(|fs| {
                        let exp_s = expand_iri(&prefixes, fs);
                        let truth = view.claim_truths.get(&exp_s).copied();
                        let wt_leaked = view
                            .visible_facts
                            .iter()
                            .any(|(s, p, _)| s == &exp_s && p == COG_WORLD_TRUTH);
                        let unpermitted = truth.is_none()
                            && view.visible_facts.iter().any(|(s, _, _)| s == &exp_s);
                        matches!(truth, Some(Truth4::True | Truth4::Conflict))
                            || wt_leaked
                            || unpermitted
                    });
                found_claim || found_subj
            }
        };
        assert_eq!(
            observed_vis, expected_vis,
            "actor spoiler isolation mismatch on {id} ({kind})"
        );
    }

    // Truth4 non-interference: flipping worldTruth of unrevealed Claim_ForgedTally on a forked
    // branch must leave ShenYan's projected ActorView byte-identical at t=4.5.
    engine
        .fork_branch(
            &WORLD_ID.to_string(),
            &"t_4_5".to_string(),
            &"ni_flipped".to_string(),
        )
        .expect("fork non-interference branch");
    let snap_flipped = engine
        .snapshot(&WORLD_ID.to_string(), &"ni_flipped".to_string())
        .expect("ni_flipped snapshot");
    let claim_iri = expand_iri(&prefixes, "bp:Claim_ForgedTally");
    let mut flip_delta = WorldDelta {
        world_id: WORLD_ID.to_string(),
        branch_id: "ni_flipped".into(),
        ..WorldDelta::default()
    };
    let s_term = Term::NamedNode(NamedNode::new(&claim_iri));
    let p_wt = NamedNode::new(COG_WORLD_TRUTH);
    for old in snap_flipped.object_values(&claim_iri, COG_WORLD_TRUTH) {
        flip_delta
            .quad_deletes
            .push(Quad::triple(s_term.clone(), p_wt.clone(), old));
    }
    flip_delta.quad_inserts.push(Quad::triple(
        s_term,
        p_wt,
        Term::Literal(Literal {
            lexical: "F".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    ));
    engine
        .commit_delta(
            snap_flipped.head_digest(),
            &flip_delta,
            &StepReceiptMeta {
                operation_id: "wp-p1-3a-ni-flip".into(),
                actor: None,
                cause: "non_interference_check".into(),
            },
        )
        .expect("flip worldTruth on forked branch");

    let shen_iri = expand_iri(&prefixes, "bp:ShenYan");
    let view_a = engine
        .project_actor_view(&WORLD_ID.to_string(), &"t_4_5".to_string(), &shen_iri)
        .expect("view orig");
    let view_b = engine
        .project_actor_view(&WORLD_ID.to_string(), &"ni_flipped".to_string(), &shen_iri)
        .expect("view flipped");
    assert_eq!(view_a.visible_facts, view_b.visible_facts);
    assert_eq!(view_a.assertions, view_b.assertions);
    assert_eq!(view_a.claim_truths, view_b.claim_truths);
}
