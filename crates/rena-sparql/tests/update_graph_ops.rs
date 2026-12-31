//! Update 图管理操作执行（批 E T3；ADR-E4 quad 级组合 / DROP≈CLEAR 偏差 / SILENT 语义）
use rena_rdf::term::NamedNode;
use rena_sparql::parse_update;
use rena_sparql::update::execute_update;
use rena_storage::{Dataset, Graph, MemoryDataset};

const EX: &str = "PREFIX : <http://example.org/>\n";

fn default_count(ds: &MemoryDataset) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .count()
}

fn graph_count(ds: &MemoryDataset, iri: &str) -> usize {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(&NamedNode::new(iri.to_string()), None, None, None)
        .count()
}

fn run(ds: &MemoryDataset, text: &str) {
    let u = parse_update(text).expect("parse_update");
    execute_update(ds, &u).expect("execute_update");
}

#[test]
fn migrated_v6_registry_supports_updates_without_claiming_historical_completeness() {
    use rena_storage::{DiskDataset, StorageError};
    let source_dir = tempfile::tempdir().unwrap();
    rena_storage::write_legacy_dir_for_tests(source_dir.path(), 0, 5, 1, 0, &[], &[], false)
        .unwrap();
    let legacy = DiskDataset::open_legacy_v5_readonly(source_dir.path(), 0).unwrap();
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("migrated");
    legacy.copy_legacy_to(&target).unwrap();
    let ds = DiskDataset::open(&target, 0).unwrap();
    let apply = |text: &str| execute_update(&ds, &parse_update(text).unwrap()).unwrap();
    apply("CREATE GRAPH <urn:a>");
    apply("INSERT DATA { GRAPH <urn:a> { <urn:s> <urn:p> <urn:o> } }");
    apply("COPY GRAPH <urn:a> TO GRAPH <urn:b>");
    apply("CLEAR GRAPH <urn:a>");
    apply("ADD GRAPH <urn:b> TO GRAPH <urn:a>");
    apply("MOVE GRAPH <urn:a> TO GRAPH <urn:c>");
    apply("DROP GRAPH <urn:b>");
    let view = ds.default_graph().unwrap();
    assert!(!view.inventory_complete());
    assert_eq!(
        view.named_graph_exists(&NamedNode::new("urn:c")),
        Some(true)
    );
    assert_eq!(
        view.quads_in_graph(&NamedNode::new("urn:c"), None, None, None)
            .count(),
        1
    );
    assert!(matches!(
        view.physical_quads(10),
        Err(StorageError::Unsupported)
    ));
    apply("CLEAR NAMED");
    apply("DROP ALL");
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 0);
    assert!(!ds.default_graph().unwrap().inventory_complete());
}

// 覆盖:SPQ-026 执行侧（CLEAR GRAPH/NAMED/ALL 三目标递进）
#[test]
fn clear_graph_named_all() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :p 1 . GRAPH :g1 {{ :b :p 2 }} GRAPH :g2 {{ :c :p 3 }} }}"),
    );
    run(&ds, "CLEAR GRAPH <http://example.org/g1>");
    assert_eq!(graph_count(&ds, "http://example.org/g1"), 0);
    assert_eq!(default_count(&ds), 1, "CLEAR GRAPH 不应触碰默认图");
    assert_eq!(graph_count(&ds, "http://example.org/g2"), 1);
    run(&ds, "CLEAR NAMED");
    assert_eq!(graph_count(&ds, "http://example.org/g2"), 0);
    assert_eq!(default_count(&ds), 1, "CLEAR NAMED 不应触碰默认图");
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g3 {{ :d :p 4 }} }}"),
    );
    run(&ds, "CLEAR ALL");
    assert_eq!(default_count(&ds), 0);
    assert_eq!(graph_count(&ds, "http://example.org/g3"), 0);
}

// 覆盖:SPQ-026 执行侧（CLEAR DEFAULT 仅清默认图）
#[test]
fn clear_default_only() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :p 1 . GRAPH :g1 {{ :b :p 2 }} }}"),
    );
    run(&ds, "CLEAR DEFAULT");
    assert_eq!(default_count(&ds), 0);
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        1,
        "CLEAR DEFAULT 不应触碰命名图"
    );
}

// 覆盖:SPQ-027 执行侧（DROP ≈ CLEAR 偏差如实断言，ADR-E4；债务台账同步登记）
#[test]
fn drop_removes_identity() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :b :p 2 }} }}"),
    );
    run(&ds, "DROP GRAPH <http://example.org/g1>");
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        0,
        "v1 DROP ≈ CLEAR（图隐式存在，无「不存在」状态；偏差登记 ADR-E4）"
    );
    run(&ds, "DROP DEFAULT");
    assert_eq!(default_count(&ds), 0, "DROP DEFAULT ≈ CLEAR DEFAULT");
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g2 {{ :c :p 3 }} }}"),
    );
    run(&ds, "DROP NAMED");
    assert_eq!(
        graph_count(&ds, "http://example.org/g2"),
        0,
        "DROP NAMED ≈ CLEAR NAMED"
    );
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :d :p 4 . GRAPH :g3 {{ :e :p 5 }} }}"),
    );
    run(&ds, "DROP ALL");
    assert_eq!(default_count(&ds), 0, "DROP ALL ≈ CLEAR ALL：默认图清空");
    assert_eq!(
        graph_count(&ds, "http://example.org/g3"),
        0,
        "DROP ALL ≈ CLEAR ALL：命名图清空"
    );
}

// 覆盖:SPQ-027 执行侧（CREATE 幂等 no-op；v1 图隐式存在）
#[test]
fn create_identity_and_duplicate_silent_semantics() {
    let ds = MemoryDataset::new(1);
    run(&ds, "CREATE GRAPH <http://example.org/g1>");
    assert!(execute_update(
        &ds,
        &parse_update("CREATE GRAPH <http://example.org/g1>").unwrap()
    )
    .is_err());
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 1);
    run(&ds, "CREATE SILENT GRAPH <http://example.org/g1>");
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        0,
        "CREATE 不产生任何 quad"
    );
}

// Cover dataset-fixes design §5/§7: empty source is distinct from absent source.
#[test]
fn empty_source_copy_add_move_and_missing_errors() {
    let ds = MemoryDataset::new(1);
    run(&ds, "CREATE GRAPH <urn:empty>");
    run(
        &ds,
        "INSERT DATA { GRAPH <urn:dest> { <urn:s> <urn:p> <urn:o> } }",
    );
    run(&ds, "ADD GRAPH <urn:empty> TO GRAPH <urn:dest>");
    assert_eq!(graph_count(&ds, "urn:dest"), 1);
    run(&ds, "COPY GRAPH <urn:empty> TO GRAPH <urn:dest>");
    assert_eq!(graph_count(&ds, "urn:dest"), 0);
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 2);
    run(&ds, "MOVE GRAPH <urn:empty> TO GRAPH <urn:new>");
    let names: Vec<_> = ds.default_graph().unwrap().named_graphs().collect();
    assert!(!names.contains(&NamedNode::new("urn:empty")));
    assert!(names.contains(&NamedNode::new("urn:new")));
    for text in [
        "CLEAR GRAPH <urn:absent>",
        "DROP GRAPH <urn:absent>",
        "COPY GRAPH <urn:absent> TO DEFAULT",
        "ADD GRAPH <urn:absent> TO DEFAULT",
        "MOVE GRAPH <urn:absent> TO DEFAULT",
    ] {
        assert!(
            execute_update(&ds, &parse_update(text).unwrap()).is_err(),
            "{text}"
        );
    }
    run(&ds, "CLEAR NAMED");
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 2);
    run(&ds, "DROP NAMED");
    assert_eq!(ds.default_graph().unwrap().named_graphs().count(), 0);
}

#[test]
fn empty_load_creates_target_after_successful_parse() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("empty.nt");
    std::fs::write(&file, "").unwrap();
    let ds = MemoryDataset::new(0);
    run(
        &ds,
        &format!(
            "LOAD <file://{}> INTO GRAPH <urn:loaded>",
            file.display().to_string().replace('\\', "/")
        ),
    );
    assert!(ds
        .default_graph()
        .unwrap()
        .named_graphs()
        .any(|g| g.0 == "urn:loaded"));
    assert_eq!(graph_count(&ds, "urn:loaded"), 0);
}

// 覆盖:SPQ-027 执行侧（COPY 替换目标图——重复 COPY 不翻倍，先清后并）
#[test]
fn copy_replaces_dest() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a :p 1 . :a :q 2 }}"));
    run(&ds, "COPY DEFAULT TO <http://example.org/g1>");
    assert_eq!(graph_count(&ds, "http://example.org/g1"), 2);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :old :p 0 }} }}"),
    );
    run(&ds, "COPY DEFAULT TO <http://example.org/g1>");
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        2,
        "COPY 替换语义：目标旧内容被清除"
    );
    assert_eq!(default_count(&ds), 2, "COPY 不动源图");
}

// 覆盖:SPQ-027 执行侧（ADD 并入并保留目标既有内容）
#[test]
fn add_keeps_existing() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ :a :p 1 . GRAPH :g1 {{ :old :p 0 }} }}"),
    );
    run(&ds, "ADD DEFAULT TO <http://example.org/g1>");
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        2,
        "ADD 并入保留既有 quad"
    );
}

// 覆盖:SPQ-027 执行侧（MOVE 替换目标 + 清源图，同事务）
#[test]
fn move_replaces_dest_and_clears_source() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :p 1 }} GRAPH :g2 {{ :b :p 2 }} }}"),
    );
    run(
        &ds,
        "MOVE GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g2>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        0,
        "MOVE 后源图清空"
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g2"),
        1,
        "MOVE 替换目标图内容"
    );
}

// 覆盖:SPQ-026/027 执行侧（SILENT 语义：v1 图隐式存在，对不存在图的图操作恒成功，
// update-silent 套件语义对齐——空图 ≡ 不存在图）
#[test]
fn silent_ops_on_absent_graph_succeed() {
    let ds = MemoryDataset::new(1);
    run(&ds, &format!("{EX}INSERT DATA {{ :a :p 1 }}"));
    run(&ds, "DROP SILENT GRAPH <http://example.org/absent>");
    run(&ds, "CLEAR SILENT GRAPH <http://example.org/absent>");
    run(
        &ds,
        "ADD SILENT GRAPH <http://example.org/absent> TO DEFAULT",
    );
    run(
        &ds,
        "COPY SILENT GRAPH <http://example.org/absent> TO DEFAULT",
    );
    run(
        &ds,
        "MOVE SILENT GRAPH <http://example.org/absent> TO DEFAULT",
    );
    assert_eq!(default_count(&ds), 1, "SILENT 操作不应误伤既有数据");
}

// 覆盖:质量评审 Important1（同图 COPY/ADD/MOVE 短路：净效果不变 + 无全图空转）
#[test]
fn same_graph_copy_add_move_noop() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g1 {{ :a :p 1 . :b :p 2 }} }}"),
    );
    run(
        &ds,
        "COPY GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g1>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        2,
        "同图 COPY 短路净效果不变"
    );
    run(
        &ds,
        "ADD GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g1>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        2,
        "同图 ADD 短路净效果不变"
    );
    run(
        &ds,
        "MOVE GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g1>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g1"),
        2,
        "同图 MOVE 短路净效果不变"
    );
}

// 覆盖:C3（SILENT COPY/MOVE/ADD 源图不存在：整体 no-op，目标图不变——
// update-silent#copy-silent/move-silent 期望语义；v1 无图注册表，
// 「源图不存在」与「空源图」不可区分，统一 no-op 含非 SILENT，偏差登记 ADR-E4/Debt #11）
#[test]
fn copy_move_silent_absent_source_keeps_dest() {
    let ds = MemoryDataset::new(1);
    run(
        &ds,
        &format!("{EX}INSERT DATA {{ GRAPH :g2 {{ :a :p 1 }} }}"),
    );
    run(
        &ds,
        "COPY SILENT GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g2>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g2"),
        1,
        "COPY 源图读空应 no-op：目标图不被误清"
    );
    run(
        &ds,
        "MOVE SILENT GRAPH <http://example.org/g1> TO GRAPH <http://example.org/g2>",
    );
    assert_eq!(
        graph_count(&ds, "http://example.org/g2"),
        1,
        "MOVE 源图读空应 no-op：目标图不被误清"
    );
    run(&ds, &format!("{EX}INSERT DATA {{ :d :p 9 }}"));
    assert!(execute_update(
        &ds,
        &parse_update("ADD GRAPH <http://example.org/g1> TO DEFAULT").unwrap()
    )
    .is_err());
    assert_eq!(
        default_count(&ds),
        1,
        "missing source error preserves destination"
    );
}
