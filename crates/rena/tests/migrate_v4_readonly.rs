//! CLI integration regression for #87: `rena migrate` readonly v4 optional companion files
//! and honest error propagation (not masked by `expected legacy v5 source`).

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, DiskDataset, Graph};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

fn directory_bytes(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().to_string(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn build_v4_default_graph_dir(dir: &Path) -> Quad {
    let q = Quad {
        g: None,
        s: Term::NamedNode(NamedNode::new("urn:item:1")),
        p: NamedNode::new("urn:prop:label"),
        o: Term::Literal(Literal {
            lexical: "hello-v4".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    };
    rena_storage::write_legacy_dir_for_tests(dir, 1, 4, 1, 0, std::slice::from_ref(&q), &[], false)
        .unwrap();
    q
}

#[test]
fn cli_migrate_v4_missing_zero_byte_companions_succeeds_without_mutating_source() {
    let src = tempfile::tempdir().unwrap();
    let q = build_v4_default_graph_dir(src.path());
    let mut removed = Vec::new();
    for entry in std::fs::read_dir(src.path()).unwrap() {
        let entry = entry.unwrap();
        if entry.metadata().unwrap().len() == 0 {
            removed.push(entry.file_name().to_string_lossy().to_string());
            std::fs::remove_file(entry.path()).unwrap();
        }
    }
    assert!(
        !removed.is_empty(),
        "expected empty companion files in v4 dir"
    );
    let before = directory_bytes(src.path());
    let dst_parent = tempfile::tempdir().unwrap();
    let dst = dst_parent.path().join("migrated-v6");

    let out = Command::new(env!("CARGO_BIN_EXE_rena"))
        .args([
            "migrate",
            "--from",
            src.path().to_str().unwrap(),
            "--to",
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "rena migrate failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout_str.lines().next().unwrap_or("");
    let summary: serde_json::Value = serde_json::from_str(first_line).unwrap();
    assert_eq!(summary["sourceFormat"], 4);
    assert_eq!(summary["targetFormat"], 8);
    assert_eq!(summary["quads"], 1);
    assert_eq!(directory_bytes(src.path()), before);

    let opened = DiskDataset::open(&dst, 1).unwrap();
    let quads: Vec<_> = opened
        .default_graph()
        .unwrap()
        .quads(None, None, None)
        .collect();
    assert_eq!(quads, vec![q]);
}

#[test]
fn cli_migrate_v4_missing_nonempty_index_preserves_v4_error() {
    let src = tempfile::tempdir().unwrap();
    let _ = build_v4_default_graph_dir(src.path());
    std::fs::remove_file(src.path().join("spo.dat")).unwrap();
    let dst_parent = tempfile::tempdir().unwrap();
    let dst = dst_parent.path().join("should-not-exist");

    let out = Command::new(env!("CARGO_BIN_EXE_rena"))
        .args([
            "migrate",
            "--from",
            src.path().to_str().unwrap(),
            "--to",
            dst.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "corrupt v4 source must fail");
    assert!(!dst.exists(), "failed migrate must not leave target");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("spo.dat") || stderr.contains("missing page store"),
        "expected real v4 failure detail in stderr, got: {stderr}"
    );
}
