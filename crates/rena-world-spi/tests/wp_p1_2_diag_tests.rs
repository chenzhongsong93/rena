use rena_world_spi::{
    sanitize_diagnostics_for_perspective, DiagnosticItem, PerspectiveSpec,
    MAX_READER_REVEALED_EVENTS, REDACTED_MARKER,
};
use std::collections::BTreeSet;

#[test]
fn reader_online_context_fails_closed_and_event_cap_enforced() {
    let reader = PerspectiveSpec::Reader {
        reveal_cursor: 3,
        revealed_events: ["ev1".to_string(), "ev2".to_string()].into_iter().collect(),
    };
    reader.validate().unwrap();
    assert!(reader.is_online_context_allowed());
    assert!(!reader.is_online_write_allowed());

    let mut oversized = BTreeSet::new();
    for i in 0..=MAX_READER_REVEALED_EVENTS {
        oversized.insert(format!("ev_{i}"));
    }
    let bad_reader = PerspectiveSpec::Reader {
        reveal_cursor: 0,
        revealed_events: oversized,
    };
    assert!(bad_reader.validate().is_err());

    assert!(PerspectiveSpec::Omniscient.is_online_context_allowed());
    let alice = PerspectiveSpec::Actor {
        actor: "world:alice".into(),
    };
    alice.validate().unwrap();
    assert!(alice.is_online_context_allowed());
}

#[test]
fn diagnostics_sanitization_blocks_secret_oracle_across_worlds() {
    let actor = PerspectiveSpec::Actor {
        actor: "ex:alice".into(),
    };
    let diags_a = vec![DiagnosticItem::new(
        "SHACL_VIOLATION",
        "/entities/vault_alpha/code_111",
        "DEC-012.SHACL",
        "实体 vault_alpha 违反规则，隐藏值 code_111 不合法",
        "请勿引用 vault_alpha 与 code_111",
    )];
    let diags_b = vec![DiagnosticItem::new(
        "SHACL_VIOLATION",
        "/entities/vault_omega/code_999",
        "DEC-012.SHACL",
        "实体 vault_omega 违反规则，隐藏值 code_999 不合法",
        "请勿引用 vault_omega 与 code_999",
    )];
    let hidden_a: BTreeSet<String> = ["vault_alpha", "code_111"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let hidden_b: BTreeSet<String> = ["vault_omega", "code_999"]
        .into_iter()
        .map(str::to_string)
        .collect();

    let out_a = sanitize_diagnostics_for_perspective(&actor, &diags_a, &hidden_a);
    let out_b = sanitize_diagnostics_for_perspective(&actor, &diags_b, &hidden_b);

    assert_eq!(
        serde_json::to_vec(&out_a).unwrap(),
        serde_json::to_vec(&out_b).unwrap()
    );
    assert!(out_a[0].human_message.contains(REDACTED_MARKER));
    assert!(!out_a[0].human_message.contains("vault_alpha"));

    // Omniscient callers keep full diagnostic details unredacted.
    let omni_out =
        sanitize_diagnostics_for_perspective(&PerspectiveSpec::Omniscient, &diags_a, &hidden_a);
    assert_eq!(omni_out, diags_a);
}
