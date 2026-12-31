//! L2 跨 crate 链路集成测试（测试设计§3.2 INT-001~012，批 L2 第一批 + 批 E 段落）。
//!
//! 全部走库内直调链路，不起 HTTP、不依赖 fuseki：
//!   <X>Parser::parse() → Dataset::begin_write/insert/commit
//!   → rena_sparql::exec::execute_select::<D: Dataset>
//!   → rena_sparql::results::to_json
//!
//! 覆盖范围：解析→存储→查询三段链路在 Turtle/JSON-LD/RDF-XML/TriG/NTriples
//! 五种格式 + MemoryDataset/DiskDataset 两种引擎上的端到端正确性，以及
//! trait 契约静态断言、错误传播边界。
//!
//! 批 D T8：INT-005（ASK/CONSTRUCT）/INT-006（GRAPH 子句）已转实查通过。
//! 批 E T6：INT-009~012（SPARQL Update 链路）已转实查通过；INT-013~016
//! 推理物化链路移交批 G（ADR-E8，测试设计§3.2 双处登记）。
//! 批 G T5：INT-013~016（Update→推理物化→查询链路）已转实查通过
//! （Eager/Lazy PostWriteHook 接线，ADR-G3）。

use rena_owl::engine::MaterializeLimits;
use rena_owl::materialization::{MaterializeMode, ReasonerSession};
use rena_owl::rule::RlConfig;
use rena_rdf::parser::{
    jsonld::JsonLdParser, ntriples::NTriplesParser, rdfxml::RdfXmlParser, trig::TriGParser,
    turtle::TurtleParser, RdfParser,
};
use rena_rdf::serializer::{ntriples::NTriplesSerializer, RdfSerializer};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::engine::{CoreValidator, NamedGraphView, ShaclValidator};
use rena_shacl::shape::ShapesGraph;
use rena_sparql::algebra;
use rena_sparql::exec::{execute_query, execute_select, QueryResult};
use rena_sparql::parser::parse_query;
use rena_sparql::results::to_json;
use rena_sparql::update::{execute_update, execute_update_with_hook};
use rena_sparql::{parse_select, parse_update};
use rena_storage::{Dataset, DiskDataset, Graph, MemoryDataset, WriteTx};
use serde_json::Value;

/// 小说本体命名空间（与 E2E-001 夹具一致）
const NS: &str = "http://ex.org/";

/// 将解析出的 quad 流写入任意 Dataset 的默认图（commit 一次性落盘）。
/// 写入失败立即 panic——集成测试夹具非法时不应静默继续。
fn load_quads<D: Dataset>(ds: &D, bytes: &[u8], parser: &dyn RdfParser) {
    let mut tx = ds.begin_write().expect("begin_write");
    for res in parser.parse(bytes) {
        let q: Quad = res.expect("parse quad");
        // 集成测试夹具不区分图名场景时统一写默认图；命名图场景由具体用例覆盖
        let _ = tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
}

/// 提取 SPARQL Results JSON 中 (s_iri, name_literal) 二元组集合，用于跨格式等价比较。
/// 规范化策略：主语取 IRI、宾语取字面量 lexical；bnode 标签差异不影响比较
/// （本夹具主语均为具名 IRI，无 bnode 主语）。
fn collect_s_name(v: &Value) -> Vec<(String, String)> {
    let bindings = v
        .get("results")
        .and_then(|r| r.get("bindings"))
        .and_then(|b| b.as_array())
        .expect("bindings array");
    bindings
        .iter()
        .map(|row| {
            let s = row
                .get("s")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            let name = row
                .get("name")
                .and_then(|x| x.get("value"))
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string();
            (s, name)
        })
        .collect()
}

// 覆盖:测试设计§3.2 INT-001 解析→存储→查询（Turtle + MemoryDataset）
#[test]
fn int_001_turtle_memory_select() {
    let ttl = format!(
        "@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n:林溪 a :Character ; :name \"林溪\" .\n"
    );
    let ds = MemoryDataset::new(1);
    load_quads(&ds, ttl.as_bytes(), &TurtleParser);

    let q = parse_select(&format!(
        "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}"
    ))
    .expect("parse_select");
    let rows = execute_select(&ds, &q).expect("execute_select");
    let json = to_json(&q, &rows);

    let pairs = collect_s_name(&json);
    // 断言 bindings 含裴澈（核心链路：解析→存储→查询→序列化端到端打通）
    assert!(
        pairs
            .iter()
            .any(|(s, n)| s == &format!("{NS}裴澈") && n == "裴澈"),
        "裴澈缺失: {pairs:?}"
    );
    assert!(
        pairs
            .iter()
            .any(|(s, n)| s == &format!("{NS}林溪") && n == "林溪"),
        "林溪缺失: {pairs:?}"
    );
    assert_eq!(pairs.len(), 2, "应恰好两条 Character 绑定");
}

// 覆盖:测试设计§3.2 INT-002 解析→存储→查询（Turtle + DiskDataset 落盘链路）
#[test]
fn int_002_turtle_disk_select() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    let ttl = format!("@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n");
    load_quads(&ds, ttl.as_bytes(), &TurtleParser);

    let q = parse_select(&format!(
        "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}"
    ))
    .expect("parse_select");
    let rows = execute_select(&ds, &q).expect("execute_select");
    let json = to_json(&q, &rows);

    let pairs = collect_s_name(&json);
    assert!(
        pairs
            .iter()
            .any(|(s, n)| s == &format!("{NS}裴澈") && n == "裴澈"),
        "裴澈缺失: {pairs:?}"
    );
    assert_eq!(pairs.len(), 1, "DiskDataset 落盘后应查到 1 条");
}

// 覆盖:测试设计§3.2 INT-003 三格式加载同查询一致
//
// 三种格式对同一本体的 quad 产出主语均为具名 IRI（无 bnode 主语），
// 故采用 "主语 IRI + 字面量值" 规范化集合比较；bnode 标签差异不进入比较维度。
#[test]
fn int_003_three_formats_equivalent() {
    let ttl = format!("@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n");
    let jsonld = format!(r#"[{{"@id":"{NS}裴澈","@type":"{NS}Character","{NS}name":"裴澈"}}]"#);
    let rdfxml = format!(
        r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:ex="{NS}">
  <ex:Character rdf:about="{NS}裴澈">
    <ex:name>裴澈</ex:name>
  </ex:Character>
</rdf:RDF>"#
    );

    let sparql =
        format!("PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}");
    let q = parse_select(&sparql).expect("parse_select");

    // Turtle
    let ds_t = MemoryDataset::new(1);
    load_quads(&ds_t, ttl.as_bytes(), &TurtleParser);
    let rows_t = execute_select(&ds_t, &q).expect("execute_select turtle");
    let mut pairs_t = collect_s_name(&to_json(&q, &rows_t));
    pairs_t.sort();

    // JSON-LD
    let ds_j = MemoryDataset::new(1);
    load_quads(&ds_j, jsonld.as_bytes(), &JsonLdParser);
    let rows_j = execute_select(&ds_j, &q).expect("execute_select jsonld");
    let mut pairs_j = collect_s_name(&to_json(&q, &rows_j));
    pairs_j.sort();

    // RDF/XML
    let ds_x = MemoryDataset::new(1);
    load_quads(&ds_x, rdfxml.as_bytes(), &RdfXmlParser);
    let rows_x = execute_select(&ds_x, &q).expect("execute_select rdfxml");
    let mut pairs_x = collect_s_name(&to_json(&q, &rows_x));
    pairs_x.sort();

    // 三份结果集等价（bindings 集合相等，排序无关）
    assert_eq!(pairs_t, pairs_j, "Turtle vs JSON-LD 不一致");
    assert_eq!(pairs_t, pairs_x, "Turtle vs RDF/XML 不一致");
    assert_eq!(pairs_t.len(), 1, "应恰好 1 条绑定");
    assert_eq!(pairs_t[0].0, format!("{NS}裴澈"));
    assert_eq!(pairs_t[0].1, "裴澈");
}

// 覆盖:测试设计§3.2 INT-004 roundtrip 导出再导入
#[test]
fn int_004_roundtrip_export_reimport() {
    let ttl = format!(
        "@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n:林溪 a :Character ; :name \"林溪\" .\n"
    );
    let ds = MemoryDataset::new(1);
    load_quads(&ds, ttl.as_bytes(), &TurtleParser);

    // 导出为 N-Triples 字节流
    let g = ds.default_graph().expect("default_graph");
    let mut quads: Vec<Quad> = g
        .quads(None, None, None)
        .filter(|q| q.g.is_none()) // NTriplesSerializer 不支持图名
        .collect();
    let mut buf = Vec::new();
    NTriplesSerializer
        .serialize(&mut quads.drain(..), &mut buf)
        .expect("serialize NT");
    let nt_str = String::from_utf8(buf.clone()).expect("utf8");
    assert!(nt_str.contains("裴澈"), "NT 输出应含裴澈: {nt_str}");

    // 用 NTriplesParser 再解析 → 写入新 MemoryDataset
    let ds2 = MemoryDataset::new(1);
    load_quads(&ds2, &buf, &NTriplesParser);

    let q = parse_select(&format!(
        "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}"
    ))
    .expect("parse_select");
    let rows = execute_select(&ds2, &q).expect("execute_select");
    let json = to_json(&q, &rows);
    let mut pairs = collect_s_name(&json);
    pairs.sort();
    assert_eq!(pairs.len(), 2, "roundtrip 后应仍 2 条绑定");
    assert!(
        pairs
            .iter()
            .any(|(s, n)| s == &format!("{NS}裴澈") && n == "裴澈"),
        "裴澈 roundtrip 丢失: {pairs:?}"
    );
    assert!(
        pairs
            .iter()
            .any(|(s, n)| s == &format!("{NS}林溪") && n == "林溪"),
        "林溪 roundtrip 丢失: {pairs:?}"
    );
}

// 覆盖:测试设计§3.2 INT-005 ASK/CONSTRUCT 形态（批 D 实查，清退"待批 D"占位）
//
// 库内直调链路：parse_query → algebra::translate → execute_algebra（非 HTTP）。
// ASK 有数据应非空行（execute_query 折叠为布尔由上层做，此处断言底层行）；
// CONSTRUCT 模板实例化应产出 quad。
#[test]
fn int_005_ask_construct_executed() {
    let ds = MemoryDataset::new(1);
    let ttl = format!("@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n");
    load_quads(&ds, ttl.as_bytes(), &TurtleParser);

    // ASK 实查：有数据返回非空行
    let ask_q = parse_query(&format!("PREFIX : <{NS}>\nASK WHERE {{ ?s a :Character }}"))
        .expect("parse_query ASK");
    let ask_alg = rena_sparql::algebra::translate(&ask_q).expect("translate ASK");
    let ask_rows = rena_sparql::exec::execute_algebra(&ds, &ask_alg).expect("execute ASK");
    assert!(!ask_rows.is_empty(), "ASK 应有匹配");
    // 反向：不存在谓语的 ASK 应空行
    let ask_q2 = parse_query(&format!(
        "PREFIX : <{NS}>\nASK WHERE {{ ?s a :NonExistent }}"
    ))
    .unwrap();
    let ask_alg2 = rena_sparql::algebra::translate(&ask_q2).unwrap();
    let ask_rows2 = rena_sparql::exec::execute_algebra(&ds, &ask_alg2).unwrap();
    assert!(ask_rows2.is_empty(), "ASK 不存在类型应空行");

    // CONSTRUCT 实查：模板实例化产出 quad
    let construct_q = parse_query(&format!(
        "PREFIX : <{NS}>\nCONSTRUCT {{ ?s a :Character }} WHERE {{ ?s a :Character }}"
    ))
    .expect("parse_query CONSTRUCT");
    let construct_alg = rena_sparql::algebra::translate(&construct_q).expect("translate CONSTRUCT");
    let construct_rows =
        rena_sparql::exec::execute_algebra(&ds, &construct_alg).expect("execute CONSTRUCT");
    let quads = rena_sparql::results::construct_to_quads(&construct_alg, &construct_rows);
    assert!(!quads.is_empty(), "CONSTRUCT 应产出 quad");
    assert!(
        quads.iter().any(|q| q.s
            == rena_rdf::term::Term::NamedNode(rena_rdf::term::NamedNode::new(format!(
                "{NS}裴澈"
            )))),
        "CONSTRUCT 应含裴澈类型 quad: {quads:?}"
    );
}

// 覆盖:测试设计§3.2 INT-006 命名图多图场景（批 D 实查 GRAPH 子句）
//
// TriG 加载默认图裴澈 + 命名图 g1 林溪 → DiskDataset 写入 →
// GRAPH :g1 实查只应返回林溪（接口调和后 quads_in_graph 真查命名图），
// 不含默认图的裴澈；storage 层 named_graphs() 断言保留。
#[test]
fn int_006_graph_clause_query() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    let trig = format!(
        "@prefix : <{NS}> .\n:裴澈 a :Character ; :name \"裴澈\" .\n:g1 {{\n  :林溪 a :Character ; :name \"林溪\" .\n}}\n"
    );
    load_quads(&ds, trig.as_bytes(), &TriGParser);

    // GRAPH :g1 实查：只应返回林溪，不含默认图的裴澈
    let q = parse_query(&format!(
        "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ GRAPH :g1 {{ ?s a :Character . ?s :name ?name }} }}"
    ))
    .expect("parse_query GRAPH");
    let alg = rena_sparql::algebra::translate(&q).expect("translate GRAPH");
    let rows = rena_sparql::exec::execute_algebra(&ds, &alg).expect("execute GRAPH");
    assert_eq!(rows.len(), 1, "GRAPH :g1 应只命中林溪一行: {rows:?}");
    let row = &rows[0];
    assert_eq!(
        row.get("s"),
        Some(&rena_rdf::term::Term::NamedNode(
            rena_rdf::term::NamedNode::new(format!("{NS}林溪"))
        )),
        "GRAPH :g1 主语应为林溪: {row:?}"
    );
    match row.get("name") {
        Some(rena_rdf::term::Term::Literal(l)) => assert_eq!(l.lexical, "林溪"),
        other => panic!("name 应为字面量 林溪: {other:?}"),
    }
    // 显式反断言：默认图的裴澈不得出现在 GRAPH :g1 结果中
    assert!(
        !rows.iter().any(|r| format!("{:?}", r).contains("裴澈")),
        "GRAPH :g1 不得含默认图裴澈: {rows:?}"
    );

    // 默认图查询不受接口调和影响：仍只含裴澈（隔离性回归）
    let q2 = parse_select(&format!(
        "PREFIX : <{NS}>\nSELECT ?s ?name WHERE {{ ?s a :Character . ?s :name ?name }}"
    ))
    .expect("parse_select");
    let rows2 = execute_select(&ds, &q2).expect("execute_select");
    let pairs = collect_s_name(&to_json(&q2, &rows2));
    assert_eq!(pairs.len(), 1, "默认图应只含裴澈 1 条: {pairs:?}");

    // storage 层断言命名图 g1 存在（保留原 INT-006 断言）
    let g = ds.default_graph().expect("default_graph");
    let graphs: Vec<String> = g.named_graphs().map(|nn| nn.0).collect();
    assert!(
        graphs.iter().any(|x| x == &format!("{NS}g1")),
        "named_graphs 应含 g1: {graphs:?}"
    );
}

// 覆盖:测试设计§3.2 INT-007 跨 crate trait 可插拔静态断言
//
// 编译期断言 Dataset trait 契约不破：MemoryDataset / DiskDataset 均实现 Dataset。
fn assert_dataset<D: Dataset>() {}

#[test]
fn int_007_dataset_trait_static_assert() {
    assert_dataset::<MemoryDataset>();
    assert_dataset::<DiskDataset>();
    // 运行期再确认 tenant 贯穿（轻量 sanity）
    assert_eq!(MemoryDataset::new(7).tenant(), 7);
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 9).expect("open");
    assert_eq!(disk.tenant(), 9);
}

// 覆盖:测试设计§3.2 INT-008 错误传播
#[test]
fn int_008_error_propagation() {
    // 非法 SPARQL（语法残缺）→ parse_select 返回 Err（不 panic）
    let bad = parse_select("SELECTT ?s WHERE {}");
    assert!(bad.is_err(), "非法 SPARQL 应返回 Err 而非 panic: {bad:?}");

    // 查询不存在的谓语 → 空结果集（非 Err）
    let ds = MemoryDataset::new(1);
    let ttl = format!("@prefix : <{NS}> .\n:裴澈 a :Character .\n");
    load_quads(&ds, ttl.as_bytes(), &TurtleParser);
    let q = parse_select(&format!(
        "PREFIX : <{NS}>\nSELECT ?s WHERE {{ ?s :NonExistentProp ?o }}"
    ))
    .expect("parse_select");
    let rows = execute_select(&ds, &q).expect("execute_select");
    assert!(rows.is_empty(), "不存在谓语应空结果集: {rows:?}");
}

// ---------------------------------------------------------------------------
// INT-009~012（批 E：SPARQL Update 链路，测试设计§3.2 INT-009~016 的批 E 子集，ADR-E8；
// INT-013~016 推理物化链路移交批 G，双处登记不伪造通过）
// ---------------------------------------------------------------------------

/// Update + 查询断言辅助：ASK 判定
fn ask<D: rena_storage::Dataset>(ds: &D, sparql: &str) -> bool {
    let q = parse_query(sparql).expect("parse_query");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query(ds, &alg).expect("execute_query") {
        QueryResult::Ask(b) => b,
        other => panic!("应为 Ask: {other:?}"),
    }
}

// 覆盖:测试设计§3.2 INT-009（批 E 子项：Update→同事务查询可见，写后读一致性/读已提交）
#[test]
fn int_009_update_insert_then_query_visible() {
    let ds = MemoryDataset::new(1);
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
INSERT DATA {{ :裴澈 a :Character ; :name \"裴澈\" }}"
    ))
    .expect("parse_update");
    execute_update(&ds, &u).expect("execute_update");
    let q = parse_query(&format!(
        "PREFIX : <{NS}>
SELECT ?name WHERE {{ :裴澈 :name ?name }}"
    ))
    .expect("parse_query");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query(&ds, &alg).expect("execute_query") {
        QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 1, "Update 写入后查询应可见（写后读一致性）");
        }
        other => panic!("应为 Select: {other:?}"),
    }
}

// 覆盖:测试设计§3.2 INT-010（批 E 子项：多操作逐操作原子——中途失败前序已提交，ADR-E2）
#[test]
fn int_010_multi_op_per_operation_atomic() {
    let ds = MemoryDataset::new(1);
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
INSERT DATA {{ :committed :p 1 }} ; LOAD <http://remote.invalid/x.ttl>"
    ))
    .expect("parse_update");
    assert!(
        execute_update(&ds, &u).is_err(),
        "第二操作远程 LOAD 应 Unsupported（ADR-E5）"
    );
    assert!(
        ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
ASK {{ :committed :p 1 }}"
            )
        ),
        "失败操作之前的操作应保持已提交（逐操作原子）"
    );
}

// 覆盖:测试设计§3.2 INT-011（批 E 子项：回滚后查询不可见——WriteTx drop 不 commit，
// 批 A MVCC；失败操作无部分写入。DiskDataset 落盘链路）
#[test]
fn int_011_rollback_invisible_after_drop() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    // Update 落批 A 事务：WriteTx 无显式 rollback，错误路径 = drop 不 commit（ADR-E2）
    {
        let mut tx = ds.begin_write().expect("begin_write");
        tx.insert(&Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{NS}ghost"))),
            NamedNode::new(format!("{NS}p")),
            Term::NamedNode(NamedNode::new(format!("{NS}o"))),
        ))
        .expect("insert");
        // drop(tx)：不 commit = 回滚
    }
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
ASK {{ :ghost :p :o }}"
            )
        ),
        "回滚后查询不可见"
    );
    // 失败操作自身不留部分写入（LOAD 缺文件在写事务开启前报错）
    // 批 P T7 注记：SPARQL 文法 IRIREF 仅允许码点转义——Windows tempdir 反斜杠
    // 路径在 IRIREF 非法（批 P 转义收严后精确拒绝）；测试输入改用正斜杠形态
    let dir_fwd = dir.path().display().to_string().replace('\\', "/");
    let u = parse_update(&format!("LOAD <{dir_fwd}/nonexistent.ttl>")).expect("parse_update");
    assert!(execute_update(&ds, &u).is_err());
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
ASK {{ ?s ?p ?o }}"
            )
        ),
        "失败操作不应留下任何写入"
    );
}

// 覆盖:测试设计§3.2 INT-012（批 E 子项：CLEAR/COPY/MOVE/ADD 图管理链路，DiskDataset）
#[test]
fn int_012_graph_management_chain() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    let run = |text: &str| {
        let u = parse_update(text).expect("parse_update");
        execute_update(&ds, &u).expect("execute_update");
    };
    run(&format!(
        "PREFIX : <{NS}>
INSERT DATA {{ :a :p 1 . GRAPH :g1 {{ :b :p 2 }} }}"
    ));
    run(&format!(
        "PREFIX : <{NS}>
COPY DEFAULT TO :g2"
    ));
    run(&format!(
        "PREFIX : <{NS}>
MOVE :g2 TO :g3"
    ));
    run(&format!(
        "PREFIX : <{NS}>
ADD :g1 TO :g3"
    ));
    // g3 = COPY 的默认图快照(:a :p 1) + ADD 并入(:b :p 2)
    let q = parse_query(&format!(
        "PREFIX : <{NS}>
SELECT ?s WHERE {{ GRAPH :g3 {{ ?s :p ?o }} }}"
    ))
    .expect("parse_query");
    let alg = algebra::translate(&q).expect("translate");
    match execute_query(&ds, &alg).expect("execute_query") {
        QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 2, "COPY+MOVE+ADD 链后 g3 应含两条");
        }
        other => panic!("应为 Select: {other:?}"),
    }
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
ASK {{ GRAPH :g2 {{ ?s ?p ?o }} }}"
            )
        ),
        "MOVE 后源图 g2 应清空"
    );
    run(&format!(
        "PREFIX : <{NS}>
CLEAR GRAPH :g3"
    ));
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
ASK {{ GRAPH :g3 {{ ?s ?p ?o }} }}"
            )
        ),
        "CLEAR 后 g3 应清空"
    );
}

// ---------------------------------------------------------------------------
// 批 F 段：INT-017~020（SHACL 端点全链路库级子集，ADR-F7；INT-021~024 HTTP 端点移交批 H）
// ---------------------------------------------------------------------------

/// SHACL 夹具：shapes + data Turtle → MemoryDataset → CoreValidator::validate
fn shacl_validate(data: &str, shapes: &str) -> rena_shacl::report::ValidationReport {
    let ds = MemoryDataset::new(1);
    load_quads(&ds, data.as_bytes(), &TurtleParser);
    let sg = ShapesGraph::from_quads(
        &TurtleParser
            .parse(shapes.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("shapes 解析"),
    )
    .expect("ShapesGraph");
    let g = ds.default_graph().expect("default_graph");
    CoreValidator::new().validate(&g, &sg).expect("validate")
}

const SH_PRE: &str = "@prefix sh: <http://www.w3.org/ns/shacl#> .\n@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

// 覆盖:测试设计§3.2 INT-017（批 F 子项：shapes Turtle 加载 → 校验 → 报告字段断言；
// POST /shacl 端点属批 H INT-021）
#[test]
fn int_017_shacl_shapes_validate_chain() {
    let shapes = format!(
        "@prefix : <{NS}>.\n{SH_PRE}:CharacterShape a sh:NodeShape ; sh:targetClass :Character ;\n\
         \x20 sh:property [ sh:path :name ; sh:minCount 1 ; sh:datatype xsd:string ] .\n"
    );
    // 合规数据：conforms=true
    let ok = shacl_validate(
        &format!("@prefix : <{NS}>.\n:裴澈 a :Character ; :name \"裴澈\" .\n"),
        &shapes,
    );
    assert!(ok.conforms, "合规数据零违例");
    // 违例数据（缺 :name）：conforms=false + 报告字段断言
    let bad = shacl_validate(
        &format!("@prefix : <{NS}>.\n:林溪 a :Character .\n"),
        &shapes,
    );
    assert!(!bad.conforms);
    assert_eq!(bad.results.len(), 1);
    let v = &bad.results[0];
    assert_eq!(
        v.focus_node,
        Term::NamedNode(NamedNode::new(format!("{NS}林溪")))
    );
    assert_eq!(
        v.source_constraint_component.0,
        "http://www.w3.org/ns/shacl#MinCountConstraintComponent"
    );
}

// 覆盖:测试设计§3.2 INT-018（批 F 子项：违例报告结构与 L1 SHC-049~054 一致 +
// Turtle/json 双形态；422 + 报告体 HTTP 映射属批 H INT-022）
#[test]
fn int_018_shacl_violation_report_two_forms() {
    let bad = shacl_validate(
        &format!("@prefix : <{NS}>.\n:林溪 a :Character ; :name 42 .\n"),
        &format!(
            "@prefix : <{NS}>.\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :Character ;\n\
             \x20 sh:property [ sh:path :name ; sh:datatype xsd:string ] .\n"
        ),
    );
    assert!(!bad.conforms);
    // Turtle 形态：可解析回读且含 sh:conforms false
    let ttl = bad.to_turtle().expect("to_turtle");
    let back: Vec<Quad> = TurtleParser
        .parse(ttl.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .expect("回读");
    assert!(back
        .iter()
        .any(|q| q.p.0 == "http://www.w3.org/ns/shacl#conforms"
            && matches!(&q.o, Term::Literal(l) if l.lexical == "false")));
    // json 形态：head.conforms + bindings（ADR-F6）
    let j = bad.to_sparql_json();
    assert_eq!(j["head"]["conforms"], serde_json::json!(false));
    assert_eq!(j["results"]["bindings"].as_array().expect("b").len(), 1);
    assert_eq!(
        j["results"]["bindings"][0]["sourceConstraintComponent"]["value"],
        serde_json::json!("http://www.w3.org/ns/shacl#DatatypeConstraintComponent")
    );
}

// 覆盖:测试设计§3.2 INT-019（批 F 子项：graph 参数联合数据图——NamedGraphView + DiskDataset）
#[test]
fn int_019_shacl_named_graph_view() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    // 命名图 :g 写入违例数据；默认图保持空
    {
        let mut tx = ds.begin_write().expect("begin_write");
        tx.insert(&Quad {
            g: Some(NamedNode::new(format!("{NS}g"))),
            s: Term::NamedNode(NamedNode::new(format!("{NS}林溪"))),
            p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            o: Term::NamedNode(NamedNode::new(format!("{NS}Character"))),
        })
        .expect("insert");
        tx.commit().expect("commit");
    }
    let sg = ShapesGraph::from_quads(
        &TurtleParser
            .parse(
                format!(
                    "@prefix : <{NS}>.\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :Character ;\n\
                     \x20 sh:property [ sh:path :name ; sh:minCount 1 ] .\n"
                )
                .as_bytes(),
            )
            .collect::<Result<Vec<_>, _>>()
            .expect("shapes 解析"),
    )
    .expect("ShapesGraph");
    let g = ds.default_graph().expect("default_graph");
    // 默认图视图：无 :Character 实例 → conforms=true（图间隔离）
    let r_default = CoreValidator::new()
        .validate(&g, &sg)
        .expect("validate default");
    assert!(r_default.conforms);
    // 命名图视图（?graph= 库级等价）：命中违例
    let view = NamedGraphView::new(&g, NamedNode::new(format!("{NS}g")));
    let r_named = CoreValidator::new()
        .validate(&view, &sg)
        .expect("validate named");
    assert!(!r_named.conforms, "命名图内缺 :name 应违例");
    assert_eq!(
        r_named.results[0].focus_node,
        Term::NamedNode(NamedNode::new(format!("{NS}林溪")))
    );
}

// 覆盖:测试设计§3.2 INT-020（批 F 子项：大违例集防护——max_results 截断 + truncated 标注；
// 端点级超时/大小限制属批 H INT-024）
#[test]
fn int_020_shacl_report_truncation_guard() {
    let ds = MemoryDataset::new(1);
    load_quads(
        &ds,
        format!("@prefix : <{NS}>.\n:a a :C .\n:b a :C .\n:c a :C .\n").as_bytes(),
        &TurtleParser,
    );
    let sg = ShapesGraph::from_quads(
        &TurtleParser
            .parse(
                format!(
                    "@prefix : <{NS}>.\n{SH_PRE}:S a sh:NodeShape ; sh:targetClass :C ;\n\
                     \x20 sh:property [ sh:path :name ; sh:minCount 1 ] .\n"
                )
                .as_bytes(),
            )
            .collect::<Result<Vec<_>, _>>()
            .expect("shapes 解析"),
    )
    .expect("ShapesGraph");
    let g = ds.default_graph().expect("default_graph");
    let r = CoreValidator::with_max_results(2)
        .validate(&g, &sg)
        .expect("validate");
    assert_eq!(r.results.len(), 2, "三条违例截断为 2");
    assert!(r.truncated, "截断标注（详设 §3.3.3）");
    assert!(
        !r.conforms,
        "截断后报告仍有条目 → conforms=false（results.is_empty() 口径，C1；has_violation 仅为消费方 422 过滤辅助）"
    );
}

// 覆盖:红线 4 / ADR-F1——ReadOnlySnapshot blanket impl 编译期断言（dataset.rs 纯追加回归锁）
#[test]
fn int_shacl_readonly_snapshot_blanket() {
    fn as_snapshot<G: Graph>(g: &G) -> &dyn rena_storage::ReadOnlySnapshot {
        g
    }
    let ds = MemoryDataset::new(1);
    let g = ds.default_graph().expect("default_graph");
    let _ = as_snapshot(&g);
}

// ---------------------------------------------------------------------------
// 批 G 段：INT-013~016（Update→推理物化→查询链路，批 E 移交，测试设计§3.2 拆注；
// PostWriteHook 接线位 update.rs L33-60 批 E 就位，本批消费）
// ---------------------------------------------------------------------------

/// 批 G hook 组装辅助：ReasonerError → QueryError::Eval 映射（rena 组装层——
/// rena-owl 不得依赖 rena-sparql，QueryError 映射只能在这里写，架构 §5.1 分层）。
/// 返回类型用 `use<'s, 'd, D>` 精确捕获（评审修复轮 C1：写 `+ 's` 时隐藏类型经
/// `&'s mut ReasonerSession<'d, D>` 一并捕获 'd，RPIT 无法收缩必 E0700；
/// use<> 精确捕获语法 Rust 1.82+ / 2021 edition 可用）。
fn owl_hook<'s, 'd, D: Dataset>(
    session: &'s mut ReasonerSession<'d, D>,
) -> impl FnMut(&mut dyn WriteTx, &[Quad], &[Quad]) -> Result<(), rena_sparql::error::QueryError>
       + use<'s, 'd, D> {
    move |tx, del, ins| {
        session
            .on_write(tx, del, ins)
            .map_err(|e| rena_sparql::error::QueryError::Eval(e.to_string()))
    }
}

// 覆盖:测试设计§3.2 INT-013（批 G：Eager 派生立即可查——commit 后查，MVCC 读已提交对齐 ADR-G3）
#[test]
fn int_013_eager_derived_visible_after_commit() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_owl_rl(
        &ds,
        MaterializeMode::Eager,
        RlConfig::default(),
        MaterializeLimits::default(),
    )
    .expect("session");
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
INSERT DATA {{ :Human rdfs:subClassOf :Agent . :裴澈 a :Human }}"
    ))
    .expect("parse_update");
    {
        let mut hook = owl_hook(&mut session);
        execute_update_with_hook(&ds, &u, &mut hook).expect("execute_update_with_hook");
    }
    assert!(
        ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "Eager：commit 后派生立即可查（cax-sco 实例闭包）"
    );
    // 派生计数精确 = run-once 公理 44 + scm-cls 扩散 5 + cax-sco 1 = 50
    //（hook 内写入不递归触发 hook——ADR-G3 守则①；递归会放大计数，此处可观测）
    // 批 T ADR-T2（Debt #16）：run-once 公理 30→44——Table 8 dt-type1 头 19→33
    //（债务授权范围，owl045 35→49 同型翻转先例）
    let stats = session.last_stats().expect("last_stats");
    assert_eq!(stats.derived_new, 50, "派生计数精确（无递归放大）");
}

// 覆盖:测试设计§3.2 INT-014（批 G：Lazy 追平窗口——追平前查不到、追平后查到，拆注逐字）
#[test]
fn int_014_lazy_catch_up_window() {
    let ds = MemoryDataset::new(1);
    let mut session = ReasonerSession::new_owl_rl(
        &ds,
        MaterializeMode::Lazy,
        RlConfig::default(),
        MaterializeLimits::default(),
    )
    .expect("session");
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
INSERT DATA {{ :Human rdfs:subClassOf :Agent . :裴澈 a :Human }}"
    ))
    .expect("parse_update");
    {
        let mut hook = owl_hook(&mut session);
        execute_update_with_hook(&ds, &u, &mut hook).expect("execute_update_with_hook");
    }
    assert!(session.is_dirty(), "Lazy：hook 标脏");
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "Lazy：catch_up 前派生查不到（版本滞后窗口可观测）"
    );
    let stats = session.catch_up().expect("catch_up");
    assert!(!session.is_dirty(), "追平后脏标清除");
    assert_eq!(stats.derived_new, 50); // 批 T ADR-T2：run-once 公理 30→44（Debt #16 Table 8 全集）
    assert!(
        ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "Lazy：catch_up 后派生查到"
    );
}

// 覆盖:测试设计§3.2 INT-015（批 G：回滚同步——同图闭包下派生与 base 同 tx，
// drop 不 commit 则派生同不可见（ADR-G2 理由③）；DiskDataset 落盘链路）
#[test]
fn int_015_rollback_derived_invisible() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(dir.path(), 1).expect("DiskDataset::open");
    let mut session = ReasonerSession::new_owl_rl(
        &ds,
        MaterializeMode::Eager,
        RlConfig::default(),
        MaterializeLimits::default(),
    )
    .expect("session");
    let ins = vec![
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{NS}Human"))),
            NamedNode::new("http://www.w3.org/2000/01/rdf-schema#subClassOf"),
            Term::NamedNode(NamedNode::new(format!("{NS}Agent"))),
        ),
        Quad::triple(
            Term::NamedNode(NamedNode::new(format!("{NS}裴澈"))),
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
            Term::NamedNode(NamedNode::new(format!("{NS}Human"))),
        ),
    ];
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &ins {
            tx.insert(q).expect("insert");
        }
        session.on_write(&mut *tx, &[], &ins).expect("on_write");
        // drop(tx)：不 commit = 回滚（WriteTx 无显式 rollback，批 A/E 先例）
    }
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "回滚后派生不可见"
    );
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
ASK {{ :Human rdfs:subClassOf :Agent }}"
            )
        ),
        "回滚后 base 写入同不可见（同事务）"
    );
    // 对照：正常 commit 路径派生可见（证明 on_write 本身有效）
    {
        let mut tx = ds.begin_write().expect("begin_write");
        for q in &ins {
            tx.insert(q).expect("insert");
        }
        session.on_write(&mut *tx, &[], &ins).expect("on_write");
        tx.commit().expect("commit");
    }
    assert!(
        ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "对照：commit 后派生可见"
    );
}

// 覆盖:测试设计§3.2 INT-016（批 G：同事务原子性——hook 熔断 Err → write_quads ? 上抛
// → tx drop → base 写入与派生一并回滚，update.rs L175-176 逐字）
#[test]
fn int_016_breaker_rolls_back_whole_operation() {
    let ds = MemoryDataset::new(1);
    // run-once 公理 30 条即超限 ⇒ 任意写入必触发熔断（确定性构造）
    let limits = MaterializeLimits {
        max_derived_triples: 5,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    let mut session =
        ReasonerSession::new_owl_rl(&ds, MaterializeMode::Eager, RlConfig::default(), limits)
            .expect("session");
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
INSERT DATA {{ :Human rdfs:subClassOf :Agent . :裴澈 a :Human }}"
    ))
    .expect("parse_update");
    {
        let mut hook = owl_hook(&mut session);
        assert!(
            execute_update_with_hook(&ds, &u, &mut hook).is_err(),
            "hook 熔断 Err 须上抛（QuotaExceeded → QueryError::Eval）"
        );
    }
    assert!(
        !ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
ASK {{ :Human rdfs:subClassOf :Agent }}"
            )
        ),
        "base 写入同步回滚（同事务原子性）"
    );
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Human }}")),
        "base 写入同步回滚②"
    );
}

// 覆盖:批 G 终审 m-3 + ADR-E2 逐操作原子（多操作 update 中间操作 hook 熔断：
// 失败操作之前保持已提交，熔断操作与其后操作不生效——execute_update_with_hook
// 的逐操作 for 循环遇 Err 经 `?` 中断（符号锚，不钉行号），op3 根本不进入执行）
#[test]
fn int_update_multi_op_circuit_breaker_partial_commit() {
    let ds = MemoryDataset::new(1);
    // 配额构造：op1 派生恰好 50（INT-013 精确计数先例：run-once 公理 44〔批 T
    // ADR-T2，Debt #16 Table 8 全集 30→44〕+ scm-cls 扩散 5 + cax-sco 1），
    // max_derived_triples=50 恰不触发（判定为 >）；
    // op2 注入 60 个实例 → cax-sco 新派生 60 > 50 → 确定性熔断
    let limits = MaterializeLimits {
        max_derived_triples: 50,
        max_rounds: 10_000,
        max_derivation_records: 1_000_000,
    };
    let mut session =
        ReasonerSession::new_owl_rl(&ds, MaterializeMode::Eager, RlConfig::default(), limits)
            .expect("session");
    // op2：40 实例（:i1..:i60 a :Human——op1 已提交 :Human rdfs:subClassOf :Agent，
    // 每实例 cax-sco 派生 a :Agent 一条）
    let mut op2_body = String::new();
    for i in 1..=60 {
        op2_body.push_str(&format!(":i{i} a :Human . "));
    }
    let u = parse_update(&format!(
        "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
INSERT DATA {{ :Human rdfs:subClassOf :Agent . :裴澈 a :Human }};
INSERT DATA {{ {op2_body}}};
INSERT DATA {{ :王五 a :Person }}"
    ))
    .expect("parse_update");
    {
        let mut hook = owl_hook(&mut session);
        assert!(
            execute_update_with_hook(&ds, &u, &mut hook).is_err(),
            "op2 hook 熔断 Err 须上抛（QuotaExceeded → QueryError::Eval）"
        );
    }
    // 断言①：op1 已提交保留——base 与派生均可查（ADR-E2「失败操作之前保持已提交」）
    assert!(
        ask(
            &ds,
            &format!(
                "PREFIX : <{NS}>
PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
ASK {{ :Human rdfs:subClassOf :Agent }}"
            )
        ),
        "op1 base 已提交保留"
    );
    assert!(
        ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :裴澈 a :Agent }}")),
        "op1 派生已提交保留（Eager 同事务物化）"
    );
    // 断言②：op2 整操作回滚——base 实例与半物化派生均不可见
    //（hook Err → write_quads ? 上抛 → tx drop 不 commit，INT-016 同机制）
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :i1 a :Human }}")),
        "op2 base 不可见（整操作回滚）"
    );
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :i1 a :Agent }}")),
        "op2 派生不可见（无半物化泄漏）"
    );
    // 断言③：op3 未执行（逐操作循环在 op2 处中断）
    assert!(
        !ask(&ds, &format!("PREFIX : <{NS}>\nASK {{ :王五 a :Person }}")),
        "op3 不生效（执行在 op2 熔断处中断）"
    );
    // 断言④：已提交图 quad 总数精确 = op1 base 2 + op1 派生 50 = 52
    //（批 T ADR-T2：派生 36→50，Debt #16 Table 8 全集；op2 零残留总量钉扎不变）
    let g = ds.default_graph().expect("default_graph");
    let committed = g.quads(None, None, None).count();
    assert_eq!(
        committed, 52,
        "已提交图 = op1 base 2 + 派生 50〔批 T ADR-T2：36→50〕：op2/op3 零残留"
    );
    // 断言⑤：失败操作不污染 stats——last_stats 保持 op1 成功物化的统计（批 T ADR-T2：36→50）
    //（materialization.rs on_write：materialize_into ? 早返回，last_stats 不覆盖）
    let stats = session.last_stats().expect("last_stats 保持 op1");
    assert_eq!(
        stats.derived_new, 50,
        "last_stats 为 op1 统计，未被熔断操作覆盖"
    );
}
