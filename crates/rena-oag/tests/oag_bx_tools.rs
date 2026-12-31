//! 批 BX（ADR-BX3/ADR-BX2）oag 库层单测（测试设计 SSOT 批 BX 补充段钉版）。
//!
//! spec：`specs/2026-09-03-batchbx-mcp-streaming-design/spec.md`。
//! 覆盖面：LogicTool 恰一声明校验（双声明拒/零声明拒/functionIri 单独 OK/
//! sparql 单独 OK）+ oag:sparql 形态校验（SELECT/CONSTRUCT/ASK 过、
//! DESCRIBE 拒、INSERT DATA 拒、未声明占位符拒）+ to_quads roundtrip 新字段
//! （sparql 形态含参数）+ neighborhood_bfs ≡ SessionTable::context 全等锁
//! （批 BX 单源重构——fuseki WS 端点与 context 端点同一 BFS 函数的行为面）。

use rena_oag::memory::AgentSessionTable;
use rena_oag::tools::{validate_query_form, OagToolKind, OagToolRegistry};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, MemoryDataset, WriteTx};

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn parse_turtle(text: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(text.as_bytes())
        .map(|r| r.expect("Turtle 解析失败"))
        .collect()
}

/// LogicTool oag:sparql 查询面形态（ADR-BX3 钉版——三形态过 / DESCRIBE·UPDATE 拒）
const LOGIC_SPARQL_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Expand>
    a oag:LogicTool ;
    oag:name "expand" ;
    oag:sparql "CONSTRUCT { ?a <https://ex.dev/ns/linked> ?b } WHERE { ?a <https://ex.dev/ns/next> $src . ?a <https://ex.dev/ns/next> ?b }" ;
    oag:param [ oag:pname "src" ; oag:required true ] .

<https://ex.dev/tool/AskAny>
    a oag:LogicTool ;
    oag:name "ask_any" ;
    oag:sparql "ASK { ?s <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ] .

<https://ex.dev/tool/SelectNodes>
    a oag:LogicTool ;
    oag:name "select_nodes" ;
    oag:sparql "SELECT ?s WHERE { ?s <https://ex.dev/ns/label> $label }" ;
    oag:param [ oag:pname "label" ; oag:required true ; oag:default "fallback" ] .
"#;

/// LogicTool functionIri 既有形态（零行为变化——Some + sparql None）
const LOGIC_FN_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>

<https://ex.dev/tool/Score>
    a oag:LogicTool ;
    oag:name "score" ;
    oag:functionIri <https://ex.dev/fn/score> .
"#;

fn registry(doc: &str) -> Result<OagToolRegistry, String> {
    let reg = OagToolRegistry::new();
    reg.register_from_quads(&parse_turtle(doc))?;
    Ok(reg)
}

// ---------------------------------------------------------------------------
// LogicTool 恰一声明（ADR-BX3 编译期 fail-closed）
// ---------------------------------------------------------------------------

// 双声明（functionIri + sparql 同现）→ 注册拒绝
#[test]
fn bx_logic_dual_declaration_rejected() {
    let dual = format!(
        "{LOGIC_FN_DOC}\n<https://ex.dev/tool/Score> oag:sparql \"SELECT ?s WHERE {{ ?s ?p ?o }}\" ."
    );
    let err = registry(&dual).expect_err("双声明应拒绝");
    assert!(
        err.contains("恰一声明") && err.contains("双声明"),
        "指认恰一/双声明：{err}"
    );
}

// 零声明（无 functionIri 无 sparql）→ 注册拒绝
#[test]
fn bx_logic_zero_declaration_rejected() {
    let zero = r#"PREFIX oag: <https://rena.dev/oag#>
<https://ex.dev/tool/Bare> a oag:LogicTool ; oag:name "bare" .
"#;
    let err = registry(zero).expect_err("零声明应拒绝");
    assert!(
        err.contains("恰一声明") && err.contains("零声明"),
        "指认零声明：{err}"
    );
}

// functionIri 单独声明 → OK（既有形态兼容——Option 语义）
#[test]
fn bx_logic_function_iri_alone_ok() {
    let reg = registry(LOGIC_FN_DOC).expect("functionIri 单独声明合法");
    let tool = reg.tool("score").expect("注册成功");
    match &tool.kind {
        OagToolKind::Logic {
            function_iri,
            sparql,
            params,
        } => {
            assert_eq!(function_iri, &Some(nn("https://ex.dev/fn/score")));
            assert_eq!(sparql, &None);
            assert!(params.is_empty(), "functionIri 形态无参数面");
        }
        other => panic!("Logic 形态（实得 {other:?}）"),
    }
}

// sparql 单独声明（三形态）→ OK + params 装载
#[test]
fn bx_logic_sparql_alone_ok_three_forms() {
    let reg = registry(LOGIC_SPARQL_DOC).expect("sparql 单独声明合法");
    let expand = reg.tool("expand").expect("CONSTRUCT 形态");
    match &expand.kind {
        OagToolKind::Logic {
            function_iri,
            sparql,
            params,
        } => {
            assert_eq!(function_iri, &None);
            let sp = sparql.as_deref().expect("sparql Some");
            assert!(sp.starts_with("CONSTRUCT"), "CONSTRUCT 模板原样保存");
            assert_eq!(params.len(), 1);
            assert_eq!(params[0].pname, "src");
            assert!(params[0].required);
        }
        other => panic!("Logic 形态（实得 {other:?}）"),
    }
    assert!(reg.tool("ask_any").is_some(), "ASK 形态注册成功");
    let select = reg.tool("select_nodes").expect("SELECT 形态");
    match &select.kind {
        OagToolKind::Logic { params, .. } => {
            // default 补位参数装载（运行期 required/default 合并单源消费）
            assert_eq!(
                params[0].default.as_ref().map(|d| d.lexical.as_str()),
                Some("fallback")
            );
        }
        other => panic!("Logic 形态（实得 {other:?}）"),
    }
}

// ---------------------------------------------------------------------------
// oag:sparql 形态校验（validate_query_form——DataTool SELECT-only 之外的
// LogicTool 三形态面）
// ---------------------------------------------------------------------------

#[test]
fn bx_validate_query_form_matrix() {
    // 三形态过（返回形态判别）
    let sel = validate_query_form("SELECT ?s WHERE { ?s ?p ?o }").expect("SELECT 过");
    assert!(matches!(sel, rena_sparql::ast::QueryForm::Select { .. }));
    let con =
        validate_query_form("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }").expect("CONSTRUCT 过");
    assert!(matches!(con, rena_sparql::ast::QueryForm::Construct { .. }));
    let ask = validate_query_form("ASK { ?s ?p ?o }").expect("ASK 过");
    assert!(matches!(ask, rena_sparql::ast::QueryForm::Ask));
    // DESCRIBE 拒
    let err = validate_query_form("DESCRIBE <https://ex.dev/ns/x>").expect_err("DESCRIBE 拒");
    assert!(err.contains("SELECT|CONSTRUCT|ASK"), "指认形态面：{err}");
    // UPDATE 拒（INSERT DATA——parse_query 面拒绝，不静默按查询执行）
    let err = validate_query_form(
        "INSERT DATA { <https://ex.dev/ns/a> <https://ex.dev/ns/b> <https://ex.dev/ns/c> }",
    )
    .expect_err("INSERT DATA 拒");
    assert!(!err.is_empty(), "UPDATE 文本拒绝（错误：{err}）");
    // 坏语法拒
    assert!(validate_query_form("SELEC ?s WHERE { ?s ?p ?o }").is_err());
}

// LogicTool sparql 模板占位符 ⊆ 声明参数（未声明 → 注册拒绝——DataTool 同款）
#[test]
fn bx_logic_undeclared_placeholder_rejected() {
    let undeclared = LOGIC_SPARQL_DOC.replace(
        "WHERE { ?a <https://ex.dev/ns/next> $src .",
        "WHERE { ?a <https://ex.dev/ns/next> $sourceNode .",
    );
    let err = registry(&undeclared).expect_err("未声明占位符应拒绝");
    assert!(
        err.contains("sourceNode") && err.contains("未声明"),
        "指认占位符：{err}"
    );
}

// ---------------------------------------------------------------------------
// to_quads roundtrip 新字段（sparql 形态含参数——序列化面与装载面互逆）
// ---------------------------------------------------------------------------

#[test]
fn bx_to_quads_roundtrip_logic_sparql() {
    let reg1 = registry(LOGIC_SPARQL_DOC).expect("装载");
    let reg2 = OagToolRegistry::new();
    reg2.register_from_quads(&reg1.to_quads())
        .unwrap_or_else(|e| panic!("roundtrip 重解析应成功: {e}"));
    let t1 = reg1.tools();
    let t2 = reg2.tools();
    assert_eq!(t1.len(), t2.len());
    for (a, b) in t1.iter().zip(t2.iter()) {
        assert_eq!(a.name, b.name);
        assert_eq!(
            a.kind, b.kind,
            "形态逐字段相等（含 params/default）：{}",
            a.name
        );
    }
    // functionIri 形态 roundtrip（既有面零退化）
    let regf = registry(LOGIC_FN_DOC).expect("装载");
    let regf2 = OagToolRegistry::new();
    regf2
        .register_from_quads(&regf.to_quads())
        .expect("functionIri roundtrip");
    assert_eq!(regf.tools()[0].kind, regf2.tools()[0].kind);
}

// 参数解析（resolve_data_tool_params）对查询面 LogicTool 生效（required 缺失
// 拒 + default 补位——DataTool 单源合并语义）
#[test]
fn bx_resolve_params_for_logic_sparql() {
    use rena_oag::tools::resolve_data_tool_params;
    let reg = registry(LOGIC_SPARQL_DOC).expect("装载");
    let select = reg.tool("select_nodes").unwrap();
    // default 补位
    let bound = resolve_data_tool_params(&select, &[]).expect("default 补位成功");
    assert_eq!(bound.len(), 1);
    assert_eq!(bound[0].0, "label");
    assert_eq!(
        bound[0].1,
        Term::Literal(Literal {
            lexical: "fallback".into(),
            datatype: None,
            lang: None,
            dir: None,
        })
    );
    // required 缺失拒
    let expand = reg.tool("expand").unwrap();
    let err = resolve_data_tool_params(&expand, &[]).expect_err("缺 required 应拒");
    assert!(err.contains("src"), "指认缺参：{err}");
}

// ---------------------------------------------------------------------------
// neighborhood_bfs ≡ SessionTable::context 全等锁（批 BX 单源重构行为面）
// ---------------------------------------------------------------------------

#[test]
fn bx_neighborhood_bfs_equals_context() {
    let ds = MemoryDataset::new(1);
    // 播种小图（seed 两跳星型 + 字面量叶）
    {
        let mut tx = ds.begin_write().expect("写事务");
        for (s, p, o) in [
            ("urn:bx:a", "urn:bx:knows", "urn:bx:b"),
            ("urn:bx:a", "urn:bx:knows", "urn:bx:c"),
            ("urn:bx:b", "urn:bx:knows", "urn:bx:d"),
            ("urn:bx:a", "urn:bx:name", "iron-city"),
            ("urn:bx:c", "urn:bx:linked", "urn:bx:a"),
        ] {
            let obj = if o.contains(':') {
                Term::NamedNode(nn(o))
            } else {
                Term::Literal(Literal {
                    lexical: o.to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                })
            };
            tx.insert(&Quad::triple(Term::NamedNode(nn(s)), nn(p), obj))
                .expect("写入");
        }
        tx.commit().expect("提交");
    }
    let table = AgentSessionTable::new();
    let meta = table.open(&ds, "bx", "agent-1").expect("会话开启");
    let seed = nn("urn:bx:a");
    let g = ds.default_graph().expect("default_graph");
    // 同参全等（深度×上限矩阵——含截断形态）
    for (depth, limit) in [(1u8, 100usize), (2, 100), (3, 100), (2, 2), (1, 1)] {
        let via_ctx = table
            .context(&meta.session_id, &seed, depth, limit)
            .unwrap_or_else(|e| panic!("context({depth},{limit}) 失败: {e}"));
        let via_bfs = rena_oag::memory::neighborhood_bfs(&g, &seed, depth, limit)
            .unwrap_or_else(|e| panic!("neighborhood_bfs({depth},{limit}) 失败: {e}"));
        assert_eq!(
            via_ctx, via_bfs,
            "context 与 neighborhood_bfs 同参全等（depth={depth} limit={limit}）"
        );
    }
    // 边界同源：depth>3 / limit 超界 / limit=0 两入口同 Err
    assert!(table.context(&meta.session_id, &seed, 4, 100).is_err());
    assert!(rena_oag::memory::neighborhood_bfs(&g, &seed, 4, 100).is_err());
    assert!(rena_oag::memory::neighborhood_bfs(&g, &seed, 1, 0).is_err());
    assert!(rena_oag::memory::neighborhood_bfs(&g, &seed, 1, 10_001).is_err());
}
