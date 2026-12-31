//! `#226` 多分片复用 `WorkerState` 池集成测试：
//! 验证跨文件 `bnode_session` 隔离、逐文件 `VERSION "1.2-basic"` 守卫隔离与共享 IRI 去重等价性。

use rena_storage::bulk_load::{bulk_load_v8, BulkLoadConfig, BulkLoadFormat, BulkLoadVerify};
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError};
use tempfile::tempdir;

#[test]
fn multi_shard_reuses_pool_while_isolating_bnodes_and_deduping_shared_iris() {
    let dir = tempdir().unwrap();
    let shard1 = dir.path().join("s1.nq");
    let shard2 = dir.path().join("s2.nq");
    let mut b1 = String::new();
    let mut b2 = String::new();
    // 两个分片均含同名空节点 _:b0，且共享大量 IRI 与长字面量
    b1.push_str("_:b0 <http://ex.org/p/kind> <http://ex.org/t/Alpha> .\n");
    b2.push_str("_:b0 <http://ex.org/p/kind> <http://ex.org/t/Beta> .\n");
    for i in 0..200u32 {
        let shared = format!(
            "<http://ex.org/shared/{}> <http://ex.org/p/desc> \"shared-long-literal-value-{}-xxxxxxxxxxxxxxxxxxxxxxxx\" .\n",
            i % 50,
            i % 25
        );
        b1.push_str(&shared);
        b2.push_str(&shared);
    }
    b1.push_str("<http://ex.org/g1/s> <http://ex.org/p/only> \"one\" <http://ex.org/g/1> .\n");
    b2.push_str("<http://ex.org/g2/s> <http://ex.org/p/only> \"two\" <http://ex.org/g/2> .\n");
    std::fs::write(&shard1, &b1).unwrap();
    std::fs::write(&shard2, &b2).unwrap();

    let db_multi = dir.path().join("db_multi");
    let rep_multi = bulk_load_v8(BulkLoadConfig {
        dir: db_multi.clone(),
        inputs: vec![shard1, shard2],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 128,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    // 2 个互异空节点三元组 + 50 个去重共享三元组 = 52 条默认图三元组；2 条具名图四元组
    assert_eq!(rep_multi.unique_default_triples, 52);
    assert_eq!(rep_multi.unique_named_quads, 2);
    assert_eq!(rep_multi.named_graphs, 2);

    let ds = DiskDataset::open_with_options(&db_multi, 1, DiskOptions::default()).unwrap();
    let g = ds.default_graph().unwrap();
    let mut bnode_subjs = std::collections::HashSet::new();
    for q in g.quads(None, None, None) {
        if let rena_rdf::term::Term::BlankNode(bn) = q.s {
            bnode_subjs.insert(bn);
        }
    }
    assert_eq!(
        bnode_subjs.len(),
        2,
        "cross-file _:b0 must NOT merge across shard inputs"
    );
}

#[test]
fn multi_shard_isolates_rdf12_basic_version_directive_per_file() {
    let dir = tempdir().unwrap();
    // 场景 A：文件 1 声明 1.2-basic 且不含 tripleTerm；文件 2 含 tripleTerm -> 允许通过！
    let f_basic_ok = dir.path().join("basic_ok.nt");
    let f_tt_ok = dir.path().join("tt_ok.nt");
    std::fs::write(
        &f_basic_ok,
        "VERSION \"1.2-basic\"\n<http://ex.org/s1> <http://ex.org/p> <http://ex.org/o1> .\n",
    )
    .unwrap();
    std::fs::write(
        &f_tt_ok,
        "<http://ex.org/c1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <http://ex.org/a> <http://ex.org/b> \"42\"^^<http://www.w3.org/2001/XMLSchema#integer> )>> .\n",
    )
    .unwrap();
    let db_ok = dir.path().join("db_ok");
    let rep = bulk_load_v8(BulkLoadConfig {
        dir: db_ok,
        inputs: vec![f_basic_ok.clone(), f_tt_ok.clone()],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 128,
        threads: 2,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap();
    assert_eq!(rep.unique_default_triples, 2);
    assert_eq!(rep.triple_terms, 1);

    // 场景 B：文件 1 声明 1.2-basic 且自身含 tripleTerm -> 必须 Fail-Closed Corruption 并指明该文件！
    let f_basic_bad = dir.path().join("basic_bad.nt");
    std::fs::write(
        &f_basic_bad,
        "VERSION \"1.2-basic\"\n<http://ex.org/c2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> <<( <http://ex.org/x> <http://ex.org/y> <http://ex.org/z> )>> .\n",
    )
    .unwrap();
    let db_bad = dir.path().join("db_bad");
    let err = bulk_load_v8(BulkLoadConfig {
        dir: db_bad,
        inputs: vec![f_basic_ok, f_basic_bad],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 128,
        threads: 2,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: None,
    })
    .unwrap_err();
    match err {
        StorageError::Corruption(msg) => {
            assert!(
                msg.contains("basic_bad.nt"),
                "error should pinpoint offending file: {msg}"
            );
        }
        other => panic!("expected Corruption, got {other:?}"),
    }
}
