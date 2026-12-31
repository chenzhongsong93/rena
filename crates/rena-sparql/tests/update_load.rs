//! Update LOAD 执行（批 E T4；ADR-E5：本地文件 + file:// + SILENT 降级 / 远程 Unsupported）
use rena_rdf::term::NamedNode;
use rena_sparql::parse_update;
use rena_sparql::update::execute_update;
use rena_storage::{Dataset, Graph, MemoryDataset};

/// 批 P T7：IRIREF 词法收严后（仅码点转义），Windows tempdir 反斜杠路径在
/// LOAD IRI 非法——测试输入统一转正斜杠形态
fn iri_text(path: &std::path::Path) -> String {
    path.display().to_string().replace('\\', "/")
}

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

fn run_ok(ds: &MemoryDataset, text: &str) {
    let u = parse_update(text).expect("parse_update");
    execute_update(ds, &u).expect("execute_update");
}

// 覆盖:SPQ-025 执行侧（LOAD 本地 Turtle → 默认图）
#[test]
fn load_local_turtle_into_default() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.ttl");
    std::fs::write(
        &path,
        "@prefix : <http://example.org/> .\n:a :p 1 .\n:a :q 2 .\n",
    )
    .unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(&ds, &format!("LOAD <{}>", iri_text(&path)));
    assert_eq!(default_count(&ds), 2);
}

// 覆盖:SPQ-025 执行侧（LOAD INTO GRAPH：全部 quad 落入目标图）
#[test]
fn load_into_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.ttl");
    std::fs::write(
        &path,
        "@prefix : <http://example.org/> .\n:a :p 1 .\n:a :q 2 .\n",
    )
    .unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(
        &ds,
        &format!(
            "LOAD <{}> INTO GRAPH <http://example.org/g>",
            iri_text(&path)
        ),
    );
    assert_eq!(graph_count(&ds, "http://example.org/g"), 2);
    assert_eq!(default_count(&ds), 0);
}

// 覆盖:SPQ-025 执行侧（LOAD quad 格式未指定 INTO：文档图名保留）
#[test]
fn load_trig_preserves_document_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.trig");
    std::fs::write(
        &path,
        "@prefix : <http://example.org/> .\n:a :p 0 .\nGRAPH :g1 { :a :p 1 }\n",
    )
    .unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(&ds, &format!("LOAD <{}>", iri_text(&path)));
    assert_eq!(default_count(&ds), 1);
    assert_eq!(graph_count(&ds, "http://example.org/g1"), 1);
}

// 覆盖:SPQ-025 执行侧（LOAD quad 格式指定 INTO GRAPH：文档图名被目标覆盖）
#[test]
fn load_into_graph_overrides_document_graphs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.trig");
    std::fs::write(
        &path,
        "@prefix : <http://example.org/> .\n:a :p 0 .\nGRAPH :g1 { :a :p 1 }\n",
    )
    .unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(
        &ds,
        &format!(
            "LOAD <{}> INTO GRAPH <http://example.org/g2>",
            iri_text(&path)
        ),
    );
    assert_eq!(graph_count(&ds, "http://example.org/g2"), 2);
    assert_eq!(graph_count(&ds, "http://example.org/g1"), 0);
    assert_eq!(default_count(&ds), 0);
}

// 覆盖:SPQ-025 执行侧（file:// 前缀剥离按本地路径）
#[test]
fn load_file_uri() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.ttl");
    std::fs::write(&path, "@prefix : <http://example.org/> .\n:a :p 1 .\n").unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(&ds, &format!("LOAD <file://{}>", iri_text(&path)));
    assert_eq!(default_count(&ds), 1);
}

// 覆盖:SPQ-025 执行侧（SILENT：缺文件/未知 scheme 降级为成功 no-op，update-silent 套件语义）
#[test]
fn load_silent_missing_and_unknown_scheme_ok() {
    let dir = tempfile::tempdir().unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(
        &ds,
        &format!("LOAD SILENT <{}/nonexistent.ttl>", iri_text(dir.path())),
    );
    run_ok(
        &ds,
        "LOAD SILENT <somescheme://www.example.com/THIS-GRAPH-DOES-NOT-EXIST/>",
    );
    run_ok(
        &ds,
        "LOAD SILENT <somescheme://www.example.com/NOPE/> INTO GRAPH <http://example.org/g>",
    );
    assert_eq!(default_count(&ds), 0);
    assert_eq!(graph_count(&ds, "http://example.org/g"), 0);
}

// 覆盖:SPQ-025 执行侧（非 SILENT：缺文件 → Eval 错误；远程 http → Unsupported，ADR-E5）
#[test]
fn load_non_silent_errors() {
    let dir = tempfile::tempdir().unwrap();
    let ds = MemoryDataset::new(1);
    let u = parse_update(&format!("LOAD <{}/nonexistent.ttl>", iri_text(dir.path()))).unwrap();
    assert!(
        execute_update(&ds, &u).is_err(),
        "非 SILENT 缺文件应 Eval 错误"
    );
    let u2 = parse_update("LOAD <http://example.org/remote.ttl>").unwrap();
    let err = execute_update(&ds, &u2).expect_err("非 SILENT 远程 LOAD 应 Unsupported");
    assert!(
        matches!(err, rena_sparql::QueryError::Unsupported(_)),
        "远程 LOAD 应 Unsupported（不静默错义）: {err}"
    );
    assert_eq!(default_count(&ds), 0, "失败操作不应留下任何写入");
}

// 覆盖:SPQ-025 执行侧（未知扩展名：非 SILENT → Unsupported；SILENT → no-op）
#[test]
fn load_unknown_extension() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.xyz");
    std::fs::write(&path, "not rdf").unwrap();
    let ds = MemoryDataset::new(1);
    let u = parse_update(&format!("LOAD <{}>", iri_text(&path))).unwrap();
    assert!(execute_update(&ds, &u).is_err(), "未知格式应 Unsupported");
    run_ok(&ds, &format!("LOAD SILENT <{}>", iri_text(&path)));
    assert_eq!(default_count(&ds), 0);
}

#[test]
fn load_rdf12_turtle_star_into_default_and_named_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("star12.ttl");
    std::fs::write(
        &path,
        "@prefix : <http://example.org/> .\n\
         :a :quote <<( :s :p :o )>> .\n\
         << :s :p :o ~ :r >> :certainty \"high\"@en--ltr .\n",
    )
    .unwrap();
    let ds = MemoryDataset::new(1);
    run_ok(&ds, &format!("LOAD <{}>", iri_text(&path)));
    run_ok(
        &ds,
        &format!(
            "LOAD <{}> INTO GRAPH <http://example.org/g12>",
            iri_text(&path)
        ),
    );
    let g = ds.default_graph().expect("default_graph");
    assert_eq!(default_count(&ds), 3);
    assert_eq!(graph_count(&ds, "http://example.org/g12"), 3);
    let reifies = NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");
    assert_eq!(g.quads(None, Some(&reifies), None).count(), 1);
    assert_eq!(
        g.quads_in_graph(
            &NamedNode::new("http://example.org/g12"),
            None,
            Some(&reifies),
            None
        )
        .count(),
        1
    );
}
