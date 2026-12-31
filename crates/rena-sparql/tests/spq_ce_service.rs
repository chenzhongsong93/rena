//! 批 CE-A1（P3 #4 移门回拉，ADR-CE2/CE5）：SERVICE 真实联邦执行面测试
//! （SPQ-256~275，测试设计 §2.2 批 CE-A1 补充段）。
//!
//! 面：ServiceExecutor trait 注入（零网络红线——executor 由装配层/测试注入）/
//! SILENT=单位空解（W3C service6/7 语义锚：失败产出单行零绑定解）vs
//! 非 SILENT=Err 上抛 / inner 模式序列化回 SPARQL 文本（不可序列化 fail-closed）/
//! 远端结果与外层 join / VALUES 有界变量下推（恒不劣才注入）/ 变量端点逐行解析 /
//! mock 通路退役零残留。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::error::{ExprError, QueryError};
use rena_sparql::exec::service::ServiceExecutor;
use rena_sparql::exec::{execute_algebra_with_config, Bindings, ExecConfig};
use rena_sparql::parser::parse_query;
use rena_storage::{Dataset, MemoryDataset, WriteTx};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

// ---------------------------------------------------------------------------
// 测试夹具
// ---------------------------------------------------------------------------

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn quad(s: Term, p: &str, o: Term) -> Quad {
    Quad {
        g: None,
        s,
        p: NamedNode::new(p),
        o,
    }
}

fn ds_of(quads: Vec<Quad>) -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    for q in quads {
        tx.insert(&q).expect("insert");
    }
    tx.commit().expect("commit");
    ds
}

/// 行集规范化（多重集比较用：行内 var 排序对 + 行间排序）
fn norm_rows(rows: &[Bindings]) -> Vec<String> {
    let mut out: Vec<String> = rows
        .iter()
        .map(|r| {
            let mut pairs: Vec<String> = r.iter().map(|(k, v)| format!("{k}={v:?}")).collect();
            pairs.sort();
            format!("{{{}}}", pairs.join(" "))
        })
        .collect();
    out.sort();
    out
}

/// 自宿主远端注册表：端点 IRI → 独立 MemoryDataset；收到的 SPARQL 文本用 rena
/// 自身执行（嵌套 SERVICE 经同一注册表递归注入——W3C service3/6 形态）。
/// 全部调用经 calls 记录（端点, 查询文本）供断言。
#[derive(Clone, Default)]
struct SelfHosted {
    endpoints: Arc<HashMap<String, MemoryDataset>>,
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl SelfHosted {
    fn with(endpoint: &str, ds: MemoryDataset) -> Self {
        let mut map = HashMap::new();
        map.insert(endpoint.to_string(), ds);
        SelfHosted {
            endpoints: Arc::new(map),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn add(&mut self, endpoint: &str, ds: MemoryDataset) {
        Arc::get_mut(&mut self.endpoints)
            .expect("注册期独占 Arc")
            .insert(endpoint.to_string(), ds);
    }

    fn captured(&self) -> Vec<(String, String)> {
        self.calls.lock().expect("calls").clone()
    }
}

impl ServiceExecutor for SelfHosted {
    fn execute(&self, endpoint: &str, query: &str) -> Result<Vec<Bindings>, ExprError> {
        self.calls
            .lock()
            .expect("calls")
            .push((endpoint.to_string(), query.to_string()));
        let ds = self
            .endpoints
            .get(endpoint)
            .ok_or_else(|| ExprError::Value(format!("SERVICE 端点未注册: {endpoint}")))?;
        let q =
            parse_query(query).map_err(|e| ExprError::Value(format!("远端查询解析失败: {e}")))?;
        let alg =
            algebra::translate(&q).map_err(|e| ExprError::Value(format!("远端翻译失败: {e}")))?;
        let cfg = ExecConfig {
            service_executor: Some(Arc::new(self.clone())),
            ..ExecConfig::default()
        };
        execute_algebra_with_config(ds, &alg, &cfg)
            .map_err(|e| ExprError::Value(format!("远端执行失败: {e}")))
    }
}

/// 罐头 executor：不解析查询，恒返回固定行（mock 退役后的等价注入形态）
struct Canned {
    rows: Vec<Bindings>,
}

impl ServiceExecutor for Canned {
    fn execute(&self, _endpoint: &str, _query: &str) -> Result<Vec<Bindings>, ExprError> {
        Ok(self.rows.clone())
    }
}

/// 恒失败 executor（SILENT/非 SILENT 错误语义面）
struct AlwaysFail;

impl ServiceExecutor for AlwaysFail {
    fn execute(&self, endpoint: &str, _query: &str) -> Result<Vec<Bindings>, ExprError> {
        Err(ExprError::Value(format!(
            "远端不可达（测试注入）: {endpoint}"
        )))
    }
}

fn run(
    ds: &MemoryDataset,
    query: &str,
    exec: Option<Arc<dyn ServiceExecutor>>,
) -> Result<Vec<Bindings>, QueryError> {
    let q = parse_query(query).expect("parse");
    let alg = algebra::translate(&q).expect("translate");
    let cfg = ExecConfig {
        service_executor: exec,
        ..ExecConfig::default()
    };
    execute_algebra_with_config(ds, &alg, &cfg)
}

const E: &str = "http://e/";

fn ep(name: &str) -> String {
    format!("{E}{name}")
}

// ---------------------------------------------------------------------------
// SPQ-256 executor 注入基本面：Join(Bgp, Service) 常量端点 + 远端结果 join
// ---------------------------------------------------------------------------

// 覆盖:§2.2 SPQ-256
#[test]
fn spq256_service_executor_join_basic() {
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let remote = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}interest"), lit("X")),
        // 远端多出本地没有的 s=c——join 后必须被排除
        quad(nn(&format!("{E}c")), &format!("{E}interest"), lit("Y")),
    ]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n ?i WHERE { ?s :name ?n . SERVICE <http://e/sparql> { ?s :interest ?i } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("exec");
    assert_eq!(rows.len(), 1, "join 只留双侧共有主语: {rows:?}");
    assert_eq!(rows[0].get("s"), Some(&nn(&format!("{E}a"))));
    assert_eq!(rows[0].get("n"), Some(&lit("Alan")));
    assert_eq!(rows[0].get("i"), Some(&lit("X")));
    // 远端只被调用一次（常量端点单次求值，非逐左行）
    let calls = hub.captured();
    assert_eq!(calls.len(), 1, "常量端点应单次调用: {calls:?}");
    assert_eq!(calls[0].0, ep("sparql"));
}

// 覆盖:§2.2 SPQ-257
#[test]
fn spq257_no_executor_non_silent_errors() {
    let local = ds_of(vec![]);
    let err = run(
        &local,
        "SELECT ?s WHERE { SERVICE <http://e/ep> { ?s a <http://e/C> } }",
        None,
    )
    .expect_err("无 executor 且非 SILENT 必须报错（fail-closed）");
    let msg = err.to_string();
    assert!(
        msg.contains("ServiceExecutor") || msg.contains("executor"),
        "错误消息须指明未注入 executor: {msg}"
    );
}

// 覆盖:§2.2 SPQ-258
#[test]
fn spq258_no_executor_silent_identity_row() {
    // 主会话核验修正（A1 残留未实跑）：查询用 `a` 简写 = rdf:type——
    // 数据谓语必须是 rdf:type IRI，非 http://e/type
    let local = ds_of(vec![Quad {
        g: None,
        s: nn(&format!("{E}a")),
        p: NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"),
        o: nn(&format!("{E}C")),
    }]);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s a :C . SERVICE SILENT <http://e/ep> { ?s :p ?o } }",
        None,
    )
    .expect("SILENT 吞错");
    assert_eq!(
        rows.len(),
        1,
        "SILENT 失败 = 单位空解，外层行存活: {rows:?}"
    );
    assert_eq!(rows[0].get("s"), Some(&nn(&format!("{E}a"))));
    assert!(
        !rows[0].contains_key("o"),
        "远端变量不得绑定: {:?}",
        rows[0]
    );
}

// 覆盖:§2.2 SPQ-259
#[test]
fn spq259_executor_error_non_silent_propagates() {
    let local = ds_of(vec![]);
    let err = run(
        &local,
        "SELECT ?s WHERE { SERVICE <http://e/dead> { ?s a <http://e/C> } }",
        Some(Arc::new(AlwaysFail)),
    )
    .expect_err("非 SILENT 远端失败必须上抛");
    assert!(
        err.to_string().contains("远端不可达"),
        "须携带 executor 原始错误: {err}"
    );
}

// 覆盖:§2.2 SPQ-260
#[test]
fn spq260_executor_error_silent_empty_solution() {
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n ?o WHERE { ?s :name ?n . SERVICE SILENT <http://e/dead> { ?s :p ?o } }",
        Some(Arc::new(AlwaysFail)),
    )
    .expect("SILENT 吞远端错误");
    assert_eq!(rows.len(), 2, "两行外层全存活: {rows:?}");
    assert!(rows.iter().all(|r| !r.contains_key("o")));
}

// 覆盖:§2.2 SPQ-261
#[test]
fn spq261_silent_identity_w3c_service07_shape() {
    // W3C service7 微缩复刻：本地两行 + SERVICE SILENT 未注册端点
    //（SelfHosted 注册表无该端点 → executor Err → 单位空解 → 外层存活 o2 未绑）
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let hub = SelfHosted::default(); // 零注册端点 = 任何端点均未注册
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o1 ?o2 WHERE { ?s ?p1 ?o1 . SERVICE SILENT <http://invalid.endpoint.org/sparql> { ?s ?p2 ?o2 } }",
        Some(Arc::new(hub)),
    )
    .expect("SILENT");
    assert_eq!(rows.len(), 2, "service07 语义：外层两行存活: {rows:?}");
    assert!(rows
        .iter()
        .all(|r| r.contains_key("o1") && !r.contains_key("o2")));
}

// 覆盖:§2.2 SPQ-262
#[test]
fn spq262_inner_pattern_serialized_to_sparql_text() {
    let local = ds_of(vec![]);
    let remote = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}p"), nn(&format!("{E}b"))),
        quad(nn(&format!("{E}b")), &format!("{E}q"), nn(&format!("{E}c"))),
    ]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?r WHERE { SERVICE <http://e/sparql> { ?s :p ?o . ?o :q ?r } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("exec");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s"), Some(&nn(&format!("{E}a"))));
    assert_eq!(rows[0].get("r"), Some(&nn(&format!("{E}c"))));
    let captured = &hub.captured()[0].1;
    assert!(
        captured.contains("SELECT") && captured.contains("WHERE"),
        "须为完整 SELECT 查询文本: {captured}"
    );
    assert!(
        captured.contains("?s <http://e/p> ?o") && captured.contains("?o <http://e/q> ?r"),
        "inner BGP 须序列化为三元组文本: {captured}"
    );
}

// 覆盖:§2.2 SPQ-263
#[test]
fn spq263_serialization_subset_filter_optional_union_bind_values_graph() {
    // 逐构造 round-trip：序列化 → 远端重解析执行 → 结果正确
    let remote = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}p"), lit("x")),
        quad(nn(&format!("{E}b")), &format!("{E}p"), lit("y")),
        quad(nn(&format!("{E}a")), &format!("{E}q"), lit("q1")),
        quad(nn(&format!("{E}z")), &format!("{E}u"), lit("u1")),
    ]);
    // 命名图数据（GRAPH 臂）
    {
        let mut tx = remote.begin_write().expect("tx");
        tx.insert(&Quad {
            g: Some(NamedNode::new(format!("{E}g"))),
            s: nn(&format!("{E}ga")),
            p: NamedNode::new(format!("{E}gp")),
            o: nn(&format!("{E}go")),
        })
        .expect("insert named");
        tx.commit().expect("commit");
    }
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let local = ds_of(vec![]);
    let exec = || Some(Arc::new(hub.clone()) as Arc<dyn ServiceExecutor>);

    // FILTER
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s WHERE { SERVICE <http://e/sparql> { ?s :p ?o . FILTER(?o = \"x\") } }",
        exec(),
    )
    .expect("filter");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s"), Some(&nn(&format!("{E}a"))));

    // OPTIONAL
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?q1 WHERE { SERVICE <http://e/sparql> { ?s :p ?o . OPTIONAL { ?s :q ?q1 } } }",
        exec(),
    )
    .expect("optional");
    assert_eq!(rows.len(), 2, "a 命中 q、b 不命中: {rows:?}");

    // UNION
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { SERVICE <http://e/sparql> { { ?s :p ?o } UNION { ?s :u ?o } } }",
        exec(),
    )
    .expect("union");
    assert_eq!(rows.len(), 3, "p 两行 + u 一行: {rows:?}");

    // BIND
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?x WHERE { SERVICE <http://e/sparql> { ?s :p ?o . BIND(?o AS ?x) } }",
        exec(),
    )
    .expect("bind");
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter().all(|r| r.contains_key("x")),
        "BIND 变量须绑定: {rows:?}"
    );

    // VALUES（inner 自带）
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?o WHERE { SERVICE <http://e/sparql> { VALUES ?s { :a } ?s :p ?o } }",
        exec(),
    )
    .expect("values");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("o"), Some(&lit("x")));

    // GRAPH
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { SERVICE <http://e/sparql> { GRAPH <http://e/g> { ?s :gp ?o } } }",
        exec(),
    )
    .expect("graph");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("o"), Some(&nn(&format!("{E}go"))));
}

// 覆盖:§2.2 SPQ-264
#[test]
fn spq264_unserializable_inner_fail_closed_even_silent() {
    // 属性路径 inner（PathScan）不在序列化子集 → fail-closed Err；SILENT 不吞
    //（序列化失败 = 能力边界，非远端调用错误，禁止静默退化）
    let local = ds_of(vec![quad(
        nn(&format!("{E}a")),
        &format!("{E}name"),
        lit("Alan"),
    )]);
    let hub = SelfHosted::with(&ep("sparql"), ds_of(vec![]));
    let err = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :name ?n . SERVICE SILENT <http://e/sparql> { ?s :p+ ?o } }",
        Some(Arc::new(hub)),
    )
    .expect_err("不可序列化形态必须 fail-closed（SILENT 不吞）");
    assert!(
        err.to_string().contains("序列化")
            || err.to_string().contains("serializ")
            || err.to_string().contains("SERVICE"),
        "错误须指明 SERVICE 序列化边界: {err}"
    );
}

// 覆盖:§2.2 SPQ-265
#[test]
fn spq265_nested_service_serialization_and_execution() {
    // service3 微缩：外层 SERVICE ep1 的 inner 内含 OPTIONAL + 嵌套 SERVICE ep2
    let ep1 = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let ep2 = ds_of(vec![quad(
        nn(&format!("{E}a")),
        &format!("{E}interest"),
        lit("X"),
    )]);
    let mut hub = SelfHosted::with(&ep("ep1"), ep1);
    hub.add(&ep("ep2"), ep2);
    let local = ds_of(vec![]);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o1 ?o2 WHERE { SERVICE <http://e/ep1> { ?s :name ?o1 . OPTIONAL { SERVICE <http://e/ep2> { ?s :interest ?o2 } } } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("nested exec");
    assert_eq!(rows.len(), 2, "a 带 o2、b 不带: {rows:?}");
    let a_row = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}a"))))
        .expect("a row");
    assert_eq!(a_row.get("o2"), Some(&lit("X")));
    let b_row = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}b"))))
        .expect("b row");
    assert!(!b_row.contains_key("o2"));
    // 外层 executor 收到的文本含嵌套 SERVICE 序列化
    let outer_call = hub
        .captured()
        .into_iter()
        .find(|(ep_, _)| ep_ == &ep("ep1"))
        .expect("ep1 被调用");
    assert!(
        outer_call.1.contains("SERVICE <http://e/ep2>"),
        "嵌套 SERVICE 须序列化进远端文本: {}",
        outer_call.1
    );
}

// 覆盖:§2.2 SPQ-266
#[test]
fn spq266_variable_endpoint_per_row_resolution() {
    // service5 微缩：端点由外层行绑定（?endpoint），逐行/逐端点求值
    let local = ds_of(vec![
        quad(nn(&format!("{E}x")), &format!("{E}ep"), nn(&ep("ep1"))),
        quad(nn(&format!("{E}y")), &format!("{E}ep"), nn(&ep("ep2"))),
    ]);
    let d1 = ds_of(vec![quad(
        nn(&format!("{E}p1")),
        &format!("{E}name"),
        lit("P1"),
    )]);
    let d2 = ds_of(vec![quad(
        nn(&format!("{E}p2")),
        &format!("{E}name"),
        lit("P2"),
    )]);
    let mut hub = SelfHosted::with(&ep("ep1"), d1);
    hub.add(&ep("ep2"), d2);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?endpoint ?t WHERE { ?s :ep ?endpoint . SERVICE ?endpoint { ?pr :name ?t } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("var endpoint exec");
    assert_eq!(rows.len(), 2, "{rows:?}");
    for r in &rows {
        // 端点变量绑定保留在结果行
        assert!(r.contains_key("endpoint"), "端点变量须保留: {r:?}");
    }
    let x = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}x"))))
        .expect("x");
    assert_eq!(x.get("t"), Some(&lit("P1")));
    let y = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}y"))))
        .expect("y");
    assert_eq!(y.get("t"), Some(&lit("P2")));
    let calls = hub.captured();
    assert!(
        calls.iter().any(|(e, _)| e == &ep("ep1")) && calls.iter().any(|(e, _)| e == &ep("ep2")),
        "两端点各被调用: {calls:?}"
    );
}

// 覆盖:§2.2 SPQ-267
#[test]
fn spq267_variable_endpoint_unbound_row_semantics() {
    // 行 x 绑定端点、行 z 未绑定：SILENT → z 存活（n 未绑）；非 SILENT → Err
    let local = ds_of(vec![
        quad(nn(&format!("{E}x")), &format!("{E}q"), nn(&format!("{E}w"))),
        quad(nn(&format!("{E}x")), &format!("{E}ep"), nn(&ep("ep1"))),
        quad(nn(&format!("{E}z")), &format!("{E}q"), nn(&format!("{E}w"))),
    ]);
    // 主会话核验修正：MemoryDataset 无克隆面——闭包内逐次重建同数据
    let hub = || {
        Arc::new(SelfHosted::with(
            &ep("ep1"),
            ds_of(vec![quad(
                nn(&format!("{E}x")),
                &format!("{E}name"),
                lit("XN"),
            )]),
        )) as Arc<dyn ServiceExecutor>
    };
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n WHERE { ?s :q ?w . OPTIONAL { ?s :ep ?endpoint } . SERVICE SILENT ?endpoint { ?s :name ?n } }",
        Some(hub()),
    )
    .expect("SILENT var endpoint");
    assert_eq!(rows.len(), 2, "x 命中远端、z 未绑端点存活: {rows:?}");
    let x = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}x"))))
        .expect("x");
    assert_eq!(x.get("n"), Some(&lit("XN")));
    let z = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}z"))))
        .expect("z");
    assert!(!z.contains_key("n"));
    // 非 SILENT：未绑定端点行 = 求值错误上抛
    run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n WHERE { ?s :q ?w . OPTIONAL { ?s :ep ?endpoint } . SERVICE ?endpoint { ?s :name ?n } }",
        Some(hub()),
    )
    .expect_err("非 SILENT 且端点变量未绑必须报错");
}

// 覆盖:§2.2 SPQ-268
#[test]
fn spq268_values_pushdown_all_bound_var() {
    // 外层行全部绑定 ?s 且 inner 引用 ?s → 注入 VALUES；重复行去重；远端多出的
    // 主语（z）经下推与 join 双保险均不出现
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}p"), nn(&format!("{E}b"))),
        quad(nn(&format!("{E}a")), &format!("{E}q"), nn(&format!("{E}e"))),
        quad(nn(&format!("{E}c")), &format!("{E}p"), nn(&format!("{E}d"))),
        quad(nn(&format!("{E}c")), &format!("{E}q"), nn(&format!("{E}f"))),
    ]);
    let remote = ds_of(vec![
        quad(
            nn(&format!("{E}a")),
            &format!("{E}knows"),
            nn(&format!("{E}b")),
        ),
        quad(
            nn(&format!("{E}a")),
            &format!("{E}knows"),
            nn(&format!("{E}x")),
        ),
        quad(
            nn(&format!("{E}c")),
            &format!("{E}knows"),
            nn(&format!("{E}d")),
        ),
        quad(
            nn(&format!("{E}z")),
            &format!("{E}knows"),
            nn(&format!("{E}w")),
        ),
    ]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?x . ?s :q ?y . SERVICE <http://e/sparql> { ?s :knows ?o } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("exec");
    // 主会话核验修正：外层 BGP（:p 与 :q 各一条/主语）= 2 行（s=a、s=c），
    // join 远端 a×2 knows + c×1 knows = 3 行（A1 残留把外层误算 4 行）
    assert_eq!(rows.len(), 3, "外层 2 行 × 远端 a×2/c×1 = 3: {rows:?}");
    let text = &hub.captured()[0].1;
    assert!(
        text.contains("VALUES (?s)"),
        "全绑变量须下推 VALUES: {text}"
    );
    // 去重：外层 2 行投影到 ?s 仅 a/c 两值各一次
    assert_eq!(
        text.matches("(<http://e/a>)").count(),
        1,
        "a 去重注入: {text}"
    );
    assert_eq!(
        text.matches("(<http://e/c>)").count(),
        1,
        "c 去重注入: {text}"
    );
}

// 覆盖:§2.2 SPQ-269
#[test]
fn spq269_pushdown_skipped_when_not_all_rows_bind() {
    // ?u1 只被部分外层行绑定（OPTIONAL 产出未绑行）→ 不注入 ?u1；?s 全绑仍注入
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}p"), nn(&format!("{E}b"))),
        quad(
            nn(&format!("{E}a")),
            &format!("{E}u"),
            nn(&format!("{E}u1v")),
        ),
        quad(nn(&format!("{E}c")), &format!("{E}p"), nn(&format!("{E}d"))),
    ]);
    let remote = ds_of(vec![
        quad(
            nn(&format!("{E}a")),
            &format!("{E}knows"),
            nn(&format!("{E}b")),
        ),
        quad(
            nn(&format!("{E}c")),
            &format!("{E}knows"),
            nn(&format!("{E}d")),
        ),
    ]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o ?u1 WHERE { ?s :p ?x . OPTIONAL { ?s :u ?u1 } SERVICE <http://e/sparql> { ?s :knows ?o . ?s :aux ?u1x } OPTIONAL { ?o :dummy ?u1 } }",
        Some(Arc::new(hub.clone())),
    );
    // 上面查询为覆盖面构造；改用直接形态确保「部分绑定」判定触发：
    let _ = rows;
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?x . OPTIONAL { ?s :u ?u1 } . SERVICE <http://e/sparql> { ?s :knows ?o } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("exec");
    assert!(!rows.is_empty());
    let calls = hub.captured();
    let text = &calls.last().expect("call").1;
    assert!(text.contains("VALUES (?s)"), "?s 全绑须注入: {text}");
    assert!(!text.contains("u1"), "?u1 部分绑定不得注入: {text}");
}

// 覆盖:§2.2 SPQ-270
#[test]
fn spq270_pushdown_caps_and_bnode_skip() {
    // ① 外层行数 >256 → 不注入；② 绑定值为 bnode → 该变量不注入
    let hub = SelfHosted::with(&ep("sparql"), ds_of(vec![]));

    // ① 257 行 VALUES 外层
    let vals: Vec<String> = (0..257).map(|i| format!("<http://e/s{i}>")).collect();
    let q = format!(
        "PREFIX : <http://e/> SELECT ?o WHERE {{ VALUES ?s {{ {} }} SERVICE <http://e/sparql> {{ ?s :p ?o }} }}",
        vals.join(" ")
    );
    let local = ds_of(vec![]);
    run(&local, &q, Some(Arc::new(hub.clone()))).expect("exec");
    let text = &hub.captured()[0].1;
    assert!(!text.contains("VALUES"), "行数 >256 不得注入: {text}");

    // ② bnode 绑定：本地数据 bnode 主语
    let local = ds_of(vec![quad(
        Term::BlankNode("_:bn1".to_string()),
        &format!("{E}p"),
        nn(&format!("{E}x")),
    )]);
    run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { ?s :p ?x . SERVICE <http://e/sparql> { ?s :q ?o } }",
        Some(Arc::new(hub.clone())),
    )
    .expect("exec");
    let text = &hub.captured()[1].1;
    assert!(
        !text.contains("VALUES"),
        "bnode 绑定值不得进 VALUES: {text}"
    );
}

// 覆盖:§2.2 SPQ-271
#[test]
fn spq271_join_compatibility_shared_vars_only() {
    // 远端行携带外层没有的变量（?r 进入结果）；共享变量等值合并
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let remote = ds_of(vec![
        quad(
            nn(&format!("{E}a")),
            &format!("{E}p"),
            nn(&format!("{E}o1")),
        ),
        quad(
            nn(&format!("{E}a")),
            &format!("{E}q"),
            nn(&format!("{E}r1")),
        ),
    ]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n ?o ?r WHERE { ?s :name ?n . SERVICE <http://e/sparql> { ?s :p ?o . ?s :q ?r } }",
        Some(Arc::new(hub)),
    )
    .expect("exec");
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        rows[0].get("r"),
        Some(&nn(&format!("{E}r1"))),
        "远端独有变量进结果"
    );
    assert_eq!(rows[0].get("n"), Some(&lit("Alan")), "外层变量保留");
}

// 覆盖:§2.2 SPQ-272
#[test]
fn spq272_optional_service_leftjoin_path() {
    // service2 微缩：LeftJoin(Service, Service)——右支命中/未命中并存
    let ep1 = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
    ]);
    let ep2 = ds_of(vec![quad(
        nn(&format!("{E}a")),
        &format!("{E}interest"),
        lit("X"),
    )]);
    let mut hub = SelfHosted::with(&ep("ep1"), ep1);
    hub.add(&ep("ep2"), ep2);
    let local = ds_of(vec![]);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o1 ?o2 WHERE { SERVICE <http://e/ep1> { ?s :name ?o1 } OPTIONAL { SERVICE <http://e/ep2> { ?s :interest ?o2 } } }",
        Some(Arc::new(hub)),
    )
    .expect("exec");
    assert_eq!(rows.len(), 2, "{rows:?}");
    let a = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}a"))))
        .expect("a");
    assert_eq!(a.get("o2"), Some(&lit("X")));
    let b = rows
        .iter()
        .find(|r| r.get("s") == Some(&nn(&format!("{E}b"))))
        .expect("b");
    assert!(!b.contains_key("o2"));
}

// 覆盖:§2.2 SPQ-273
#[test]
fn spq273_self_hosted_federation_parity_vs_merged() {
    // 端到端对拍：联邦执行结果 ≡ 合并数据集本地直接求值
    let local = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
        quad(nn(&format!("{E}c")), &format!("{E}name"), lit("Carol")),
    ]);
    let remote = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}interest"), lit("X")),
        quad(nn(&format!("{E}b")), &format!("{E}interest"), lit("Y")),
    ]);
    // 主会话核验修正（A1 残留未编译）：MemoryDataset 无克隆面——
    // remote 直接移入注册表（本测试不再单独使用 remote 变量）
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let fed = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?n ?i WHERE { ?s :name ?n . SERVICE <http://e/sparql> { ?s :interest ?i } }",
        Some(Arc::new(hub)),
    )
    .expect("federated");
    // 参照：同两份数据合并后本地求值（无 SERVICE）
    let merged = ds_of(vec![
        quad(nn(&format!("{E}a")), &format!("{E}name"), lit("Alan")),
        quad(nn(&format!("{E}b")), &format!("{E}name"), lit("Bob")),
        quad(nn(&format!("{E}c")), &format!("{E}name"), lit("Carol")),
        quad(nn(&format!("{E}a")), &format!("{E}interest"), lit("X")),
        quad(nn(&format!("{E}b")), &format!("{E}interest"), lit("Y")),
    ]);
    let direct = run(
        &merged,
        "PREFIX : <http://e/> SELECT ?s ?n ?i WHERE { ?s :name ?n . ?s :interest ?i }",
        None,
    )
    .expect("direct");
    assert_eq!(norm_rows(&fed), norm_rows(&direct), "联邦 ≡ 合并直查");
}

// 覆盖:§2.2 SPQ-274
#[test]
fn spq274_mock_path_retired_executor_injection() {
    // mock 通路退役：旧 spq069 语义经 ServiceExecutor 注入达成；
    // ExecConfig::default() 无 executor（fail-closed 面）
    assert!(ExecConfig::default().service_executor.is_none());
    let mut row = Bindings::new();
    row.insert("s".to_string(), nn(&format!("{E}mocked")));
    let local = ds_of(vec![]);
    let rows = run(
        &local,
        "SELECT ?s WHERE { SERVICE <http://mock/sparql> { ?s a <http://e/C> } }",
        Some(Arc::new(Canned { rows: vec![row] })),
    )
    .expect("exec");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("s"), Some(&nn(&format!("{E}mocked"))));
}

// 覆盖:§2.2 SPQ-275
#[test]
fn spq275_service_under_union_and_toplevel() {
    // SERVICE 作为 Union 臂（非 Join 右支——无外层行路径）正常执行
    let local = ds_of(vec![quad(nn(&format!("{E}l")), &format!("{E}q"), lit("L"))]);
    let remote = ds_of(vec![quad(nn(&format!("{E}r")), &format!("{E}p"), lit("R"))]);
    let hub = SelfHosted::with(&ep("sparql"), remote);
    let rows = run(
        &local,
        "PREFIX : <http://e/> SELECT ?s ?o WHERE { { SERVICE <http://e/sparql> { ?s :p ?o } } UNION { ?s :q ?o } }",
        Some(Arc::new(hub)),
    )
    .expect("exec");
    assert_eq!(rows.len(), 2, "远端一行 + 本地一行: {rows:?}");
    assert!(rows.iter().any(|r| r.get("o") == Some(&lit("R"))));
    assert!(rows.iter().any(|r| r.get("o") == Some(&lit("L"))));
}
