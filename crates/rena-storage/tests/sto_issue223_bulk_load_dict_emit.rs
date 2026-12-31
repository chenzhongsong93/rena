//! Issue `#223`（`RENA-STORE-I223-01..05`）端到端离线极速装载 Stage 1/2 集成测试。

use rena_storage::{
    bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify, Dataset, DiskDataset,
    DiskOptions, Graph, VerifyOnOpenMode,
};
use std::path::Path;

fn assert_no_tmp_entries(dir: &Path, ctx: &str) {
    if !dir.exists() {
        return;
    }
    for ent in std::fs::read_dir(dir).unwrap() {
        let name = ent.unwrap().file_name().to_string_lossy().into_owned();
        assert!(
            !name.ends_with(".tmp") && !name.starts_with(".bulk_load_tmp_"),
            "{ctx}: unexpected leftover temp entry {name}"
        );
    }
}

#[test]
fn bulk_load_mixed_long_inline_utf8_tt_named_64mb_and_verify_full() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("mixed_223.nq");
    let mut body = String::with_capacity(512 * 1024);
    for i in 0..3_000u32 {
        body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/hot/pred> \"inline17to22-{i:06}\" .\n"
        ));
        body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/label> \"中文标签-{i}\"@zh .\n"
        ));
        if i % 5 == 0 {
            body.push_str(&format!(
                "<http://ex.org/s/{i}> <http://ex.org/long> \"{}\" .\n",
                format_args!("long-prefix-item-{i}-{}", "x".repeat(70))
            ));
        }
    }
    body.push_str(
        "<http://ex.org/ns> <http://ex.org/np> \"ng-long-1234567890\" <http://ex.org/g1> .\n",
    );
    body.push_str(
        "<http://ex.org/c1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
         <<( <http://ex.org/a> <http://ex.org/b> \"val-17to22-bytes!!\" )>> .\n",
    );
    std::fs::write(&src, body).unwrap();

    let out_tight = tmp.path().join("db_tight64");
    let spill = tmp.path().join("spill64");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out_tight.clone(),
        inputs: vec![src.clone()],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 64,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: Some(spill.clone()),
    })
    .unwrap();
    assert_eq!(rep.unique_default_triples, 6_601);
    assert_eq!(rep.unique_named_quads, 1);
    assert_no_tmp_entries(&out_tight, "out_tight");
    assert_no_tmp_entries(&spill, "spill");

    let ds = DiskDataset::open_with_options(
        &out_tight,
        1,
        DiskOptions {
            verify_on_open: VerifyOnOpenMode::Full,
            enable_ifa: true,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    assert_eq!(ds.default_graph().unwrap().len(), 6_601);
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 1);
    drop(ds);

    // 256 MiB 档位 + inline_scalars=off 对照
    let out_off = tmp.path().join("db_inline_off");
    let rep_off = bulk_load_v8(BulkLoadConfig {
        dir: out_off.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 256,
        threads: 4,
        inline_scalars: false,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(rep_off.unique_default_triples, 6_601);
    assert_eq!(rep_off.unique_named_quads, 1);
    assert_no_tmp_entries(&out_off, "out_off");
}

#[test]
fn bulk_load_exact_151_unique_terms_and_empty_db() {
    let tmp = tempfile::tempdir().unwrap();
    let empty_nt = tmp.path().join("empty.nt");
    std::fs::write(&empty_nt, "# empty\n").unwrap();
    let out_empty = tmp.path().join("db_empty");
    let rep_e = bulk_load_v8(BulkLoadConfig {
        dir: out_empty.clone(),
        inputs: vec![empty_nt],
        format: BulkLoadFormat::NTriples,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert_eq!(rep_e.unique_dict_terms, 0);
    assert_eq!(
        std::fs::metadata(out_empty.join("nodes.dat"))
            .unwrap()
            .len(),
        4096
    );

    // 149 个唯一主语 + 1 个谓语 + 1 个宾语 = 151 唯一词项（精确填满 1 个 NODE v2 页）
    let nt151 = tmp.path().join("exact151.nt");
    let mut s = String::new();
    for i in 0..149u32 {
        s.push_str(&format!(
            "<http://ex.org/node/{i}> <http://ex.org/p> <http://ex.org/o> .\n"
        ));
    }
    std::fs::write(&nt151, s).unwrap();
    let out_151 = tmp.path().join("db_151");
    let rep_151 = bulk_load_v8(BulkLoadConfig {
        dir: out_151.clone(),
        inputs: vec![nt151],
        format: BulkLoadFormat::NTriples,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert_eq!(rep_151.unique_dict_terms, 151);
    assert_eq!(
        std::fs::metadata(out_151.join("nodes.dat")).unwrap().len(),
        8192
    );
}

#[test]
fn bulk_load_trig_empty_named_graph_retained_with_verify_full() {
    let tmp = tempfile::tempdir().unwrap();
    let trig = tmp.path().join("empty_ng.trig");
    std::fs::write(
        &trig,
        "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n\
         <http://ex.org/empty_g> { }\n",
    )
    .unwrap();
    let out = tmp.path().join("db_empty_ng");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: out.clone(),
        inputs: vec![trig],
        format: BulkLoadFormat::TriG,
        verify: BulkLoadVerify::Full,
        ..BulkLoadConfig::default()
    })
    .unwrap();
    assert_eq!(rep.unique_default_triples, 1);
    assert_eq!(rep.named_graphs, 1);
    assert_eq!(rep.unique_named_quads, 0);
    assert_no_tmp_entries(&out, "out_empty_ng");

    let ds = DiskDataset::open_with_options(
        &out,
        1,
        DiskOptions {
            verify_on_open: VerifyOnOpenMode::Full,
            enable_ifa: true,
            ..DiskOptions::default()
        },
    )
    .unwrap();
    let names: Vec<String> = ds
        .default_graph()
        .unwrap()
        .named_graphs()
        .map(|n| n.0)
        .collect();
    assert_eq!(names, vec!["http://ex.org/empty_g".to_string()]);
}
