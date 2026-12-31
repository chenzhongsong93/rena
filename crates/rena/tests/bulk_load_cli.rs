//! Issue `#195`（`RENA-STORAGE-I195-01`）`rena bulk-load` CLI 端到端集成测试。

use rena_rdf::NamedNode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, VerifyOnOpenMode};
use std::process::Command;

#[test]
fn cli_bulk_load_builds_v8_dir_with_default_tenant_1_and_verify_full() {
    let tmp = tempfile::tempdir().unwrap();
    let nt = tmp.path().join("data.nt");
    let nq = tmp.path().join("named.nq");
    std::fs::write(
        &nt,
        "<http://cli.example.org/s1> <http://cli.example.org/p> \"hello\" .\n\
         <http://cli.example.org/s2> <http://cli.example.org/p> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> .\n",
    )
    .unwrap();
    std::fs::write(
        &nq,
        "<http://cli.example.org/ns> <http://cli.example.org/np> \"nv\" <http://cli.example.org/g1> .\n",
    )
    .unwrap();
    let dir = tmp.path().join("db");
    let spill = tmp.path().join("spill");

    let exe = env!("CARGO_BIN_EXE_rena");
    let out = Command::new(exe)
        .args([
            "bulk-load",
            "--dir",
            dir.to_str().unwrap(),
            "--temp-dir",
            spill.to_str().unwrap(),
            "--input",
            nt.to_str().unwrap(),
            "--input",
            nq.to_str().unwrap(),
            "--memory-budget-mb",
            "128",
            "--threads",
            "2",
            "--verify",
            "full",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "bulk-load failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout_text = String::from_utf8_lossy(&out.stdout);
    let val: serde_json::Value = serde_json::from_str(stdout_text.trim()).unwrap();
    for key in [
        "dir",
        "tenant",
        "input_quads",
        "unique_default_triples",
        "unique_named_quads",
        "unique_dict_terms",
        "named_graphs",
        "triple_terms",
        "elapsed_ms",
        "dir_bytes",
    ] {
        assert!(val.get(key).is_some(), "missing top-level JSON key {key}");
    }
    let pt = val
        .get("phase_timings")
        .and_then(|v| v.as_object())
        .expect("missing phase_timings object");
    for key in [
        "ingest_ms",
        "dict_emit_ms",
        "dict_dedup_ms",
        "dict_str_ms",
        "dict_nodes_ms",
        "dict_rdic_ms",
        "dict_lookup_ms",
        "index_emit_ms",
        "index_reassemble_ms",
        "index_merge_sort_ms",
        "index_rcic_ms",
        "index_finalize_ms",
        "verify_ms",
    ] {
        assert!(
            pt.get(key).and_then(|v| v.as_u64()).is_some(),
            "missing u64 phase_timings.{key}"
        );
    }

    let ds = DiskDataset::open_with_options(
        &dir,
        1,
        DiskOptions {
            verify_on_open: VerifyOnOpenMode::Full,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let g = ds.default_graph().unwrap();
    assert_eq!(g.len(), 2);
    assert_eq!(
        g.quads_in_graph(
            &NamedNode::new("http://cli.example.org/g1"),
            None,
            None,
            None
        )
        .count(),
        1
    );
    for (label, root) in [("db", &dir), ("spill", &spill)] {
        if !root.exists() {
            continue;
        }
        let leftover: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .filter_map(|e| e.ok().map(|x| x.file_name().to_string_lossy().into_owned()))
            .filter(|n| {
                n.ends_with(".tmp") || n.ends_with(".dir.tmp") || n.starts_with(".bulk_load_tmp_")
            })
            .collect();
        assert!(leftover.is_empty(), "{label} has tmp residue: {leftover:?}");
    }
}

#[test]
fn cli_bulk_load_env_vars_budget_reject_and_nonempty_fail_closed() {
    let tmp = tempfile::tempdir().unwrap();
    let nt = tmp.path().join("env.nt");
    std::fs::write(
        &nt,
        "<http://env.example.org/s> <http://env.example.org/p> \"ok\" .\n",
    )
    .unwrap();
    let dir = tmp.path().join("db_env");
    let exe = env!("CARGO_BIN_EXE_rena");

    let ok = Command::new(exe)
        .args(["bulk-load", "--input", nt.to_str().unwrap()])
        .env("RENA_DATA_DIR", dir.to_str().unwrap())
        .env("RENA_TENANT", "1")
        .env("RENA_BULK_LOAD_MEMORY_MB", "128")
        .env("RENA_BULK_LOAD_THREADS", "2")
        .env("RENA_BULK_LOAD_VERIFY", "full")
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "env bulk-load failed: {}",
        String::from_utf8_lossy(&ok.stderr)
    );

    // 1. 重复落盘已有目录必须 fail-closed 拒载
    let fail_dup = Command::new(exe)
        .args([
            "bulk-load",
            "--dir",
            dir.to_str().unwrap(),
            "--input",
            nt.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!fail_dup.status.success(), "已有库目录必须拒载");

    // 2. 内存预算 < 64 MiB 必须 fail-fast 拒载
    let fail_budget = Command::new(exe)
        .args([
            "bulk-load",
            "--dir",
            tmp.path().join("db_bad_budget").to_str().unwrap(),
            "--input",
            nt.to_str().unwrap(),
            "--memory-budget-mb",
            "32",
        ])
        .output()
        .unwrap();
    assert!(!fail_budget.status.success(), "< 64 MiB 预算必须拒载");
}
