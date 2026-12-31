//! 批 AP（ADR-AP2/AP3：OAG tools 注册表 + 审计 calls 档）行为锁。
//!
//! OAG-AP-1~7：三层解析全字段 / DataTool 坏 SELECT + 未声明占位符拒绝 /
//! auditLevel 非法 + full 档注册期拒绝 / to_quads roundtrip / 类型互斥 +
//! 同名冲突 / 参数安全词法化（注入面）+ 模板渲染 / 审计 quad 布局 + 独立
//! 小事务写入。

use rena_oag::audit::{tool_call_audit_quads, write_tool_call_audit, AuditLevel, ToolCallAudit};
use rena_oag::tools::{
    render_data_tool_query, resolve_data_tool_params, term_to_sparql_lexical, OagToolKind,
    OagToolRegistry,
};
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset};

const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const OAG: &str = "https://rena.dev/oag#";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn parse_turtle(text: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(text.as_bytes())
        .map(|r| r.expect("Turtle 解析失败"))
        .collect()
}

/// 三层工具定义文档（OAG-AP-1 全字段锚：DataTool 双参数〔required/默认值〕
/// + LogicTool + ActionTool；auditLevel 显式/缺省两形态）
const TOOLS_DOC: &str = r#"PREFIX oag: <https://rena.dev/oag#>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/tool/SearchGraph>
    a oag:DataTool ;
    oag:name "search_graph" ;
    oag:description "自然语言检索图谱" ;
    oag:sparql "SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $query }" ;
    oag:param [ oag:pname "query" ; oag:ptype xsd:string ; oag:required true ] ;
    oag:param [ oag:pname "limit" ; oag:ptype xsd:integer ; oag:default 50 ] ;
    oag:auditLevel oag:calls .

<https://ex.dev/tool/Score>
    a oag:LogicTool ;
    oag:name "score" ;
    oag:functionIri <https://ex.dev/fn/score> .

<https://ex.dev/tool/ApplyFix>
    a oag:ActionTool ;
    oag:name "apply_fix" ;
    oag:actionTypeIri <https://ex.dev/action/SetFlag> ;
    oag:auditLevel oag:off .
"#;

fn registry(doc: &str) -> OagToolRegistry {
    let reg = OagToolRegistry::new();
    reg.register_from_quads(&parse_turtle(doc))
        .unwrap_or_else(|e| panic!("注册应成功: {e}"));
    reg
}

// OAG-AP-1（ADR-AP2）：三层解析全字段——DataTool（name/description/sparql
// 模板/双参数 pname+ptype+required+default/auditLevel）+ LogicTool
// （functionIri + auditLevel 缺省 Calls）+ ActionTool（actionTypeIri + off）；
// 枚举按 name 字典序。
#[test]
fn oag_ap1_three_layer_parse_full_fields() {
    let reg = registry(TOOLS_DOC);
    let tools = reg.tools();
    assert_eq!(tools.len(), 3, "三层各一");
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        names,
        vec!["apply_fix", "score", "search_graph"],
        "name 字典序"
    );

    let search = reg.tool("search_graph").expect("name 主键可查");
    assert_eq!(search.type_name(), "data");
    assert_eq!(search.iri, nn("https://ex.dev/tool/SearchGraph"));
    assert_eq!(search.description.as_deref(), Some("自然语言检索图谱"));
    assert_eq!(search.audit_level, AuditLevel::Calls);
    let OagToolKind::Data { sparql, params } = &search.kind else {
        panic!("Data 形态");
    };
    assert!(
        sparql.contains("$query") && sparql.starts_with("SELECT"),
        "模板原样保存：{sparql}"
    );
    assert_eq!(params.len(), 2, "双参数");
    assert_eq!(params[0].pname, "query");
    assert_eq!(
        params[0].ptype.as_ref().map(|t| t.0.as_str()),
        Some("http://www.w3.org/2001/XMLSchema#string")
    );
    assert!(params[0].required);
    assert_eq!(params[0].default, None);
    assert_eq!(params[1].pname, "limit");
    assert!(!params[1].required);
    let default = params[1].default.as_ref().expect("default 存在");
    assert_eq!(default.lexical, "50", "默认值词法");
    assert_eq!(
        default.datatype.as_ref().map(|d| d.0.as_str()),
        Some("http://www.w3.org/2001/XMLSchema#integer")
    );

    let score = reg.tool("score").expect("LogicTool");
    assert_eq!(score.type_name(), "logic");
    assert_eq!(
        score.audit_level,
        AuditLevel::Calls,
        "auditLevel 缺省 = calls（论证 4）"
    );
    let OagToolKind::Logic {
        function_iri,
        sparql,
        ..
    } = &score.kind
    else {
        panic!("Logic 形态");
    };
    // 批 BX（ADR-BX3）：functionIri 既有形态 Option 化——Some 且相等 + sparql None
    assert_eq!(function_iri, &Some(nn("https://ex.dev/fn/score")));
    assert_eq!(sparql, &None);

    let apply = reg.tool("apply_fix").expect("ActionTool");
    assert_eq!(apply.type_name(), "action");
    assert_eq!(apply.audit_level, AuditLevel::Off);
    let OagToolKind::Action { action_type_iri } = &apply.kind else {
        panic!("Action 形态");
    };
    assert_eq!(action_type_iri, &nn("https://ex.dev/action/SetFlag"));
}

// OAG-AP-2（ADR-AP2）：DataTool 编译期校验——坏 SELECT（CONSTRUCT 形态）/ 非
// SELECT 关键字模板拒绝 + 模板占位符未声明为 oag:param 拒绝（拼写错位
// 装载期暴露）。
#[test]
fn oag_ap2_data_tool_bad_select_and_placeholder_rejected() {
    let bad_select = TOOLS_DOC.replace(
        "\"SELECT ?node WHERE { ?node <https://ex.dev/ns/label> $query }\"",
        "\"CONSTRUCT { ?node <https://ex.dev/ns/hit> 1 } WHERE { ?node <https://ex.dev/ns/label> $query }\"",
    );
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&bad_select))
        .expect_err("CONSTRUCT 形态应拒绝");
    assert!(err.contains("SELECT"), "指认 SELECT 形态：{err}");

    let bad_syntax = TOOLS_DOC.replace("SELECT ?node WHERE", "SELEC ?node WHERE");
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&bad_syntax))
        .expect_err("坏语法应拒绝");
    assert!(err.contains("解析失败"), "指认解析失败：{err}");

    // 占位符 $queryVector 未声明（参数表只声明 query）→ 拒
    let undeclared = TOOLS_DOC.replace("$query }", "$queryVector }");
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&undeclared))
        .expect_err("未声明占位符应拒绝");
    assert!(
        err.contains("queryVector") && err.contains("未声明"),
        "指认占位符：{err}"
    );

    // 整体拒原子性：混合文档任一坏 → 全部零注册
    let mixed = format!(
        "{TOOLS_DOC}\n<https://ex.dev/tool/Bad> a oag:DataTool ; oag:name \"bad\" ; \
         oag:sparql \"ASK {{ ?s ?p ?o }}\" ."
    );
    let reg = OagToolRegistry::new();
    assert!(reg.register_from_quads(&parse_turtle(&mixed)).is_err());
    assert!(reg.tools().is_empty(), "任一失败整体拒（零注册）");
}

// OAG-AP-3（ADR-AP2/AP3）：auditLevel 校验——非法值（未知 IRI/字面量）拒绝
// + oag:full 注册期拒绝（v3 预留防静默错档）+ 缺 name 拒绝。
#[test]
fn oag_ap3_audit_level_validation() {
    // 非法：未知个体
    let bad_level = TOOLS_DOC.replace("oag:auditLevel oag:calls", "oag:auditLevel oag:verbose");
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&bad_level))
        .expect_err("未知档位应拒绝");
    assert!(err.contains("auditLevel"), "指认档位：{err}");

    // 非法：字面量形态
    let lit_level = TOOLS_DOC.replace("oag:auditLevel oag:calls", "oag:auditLevel \"calls\"");
    assert!(
        OagToolRegistry::new()
            .register_from_quads(&parse_turtle(&lit_level))
            .is_err(),
        "字面量档位应拒绝"
    );

    // full 档：v3 预留注册期拒绝
    let full_level = TOOLS_DOC.replace("oag:auditLevel oag:calls", "oag:auditLevel oag:full");
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&full_level))
        .expect_err("full 档应注册期拒绝");
    assert!(
        err.contains("full") && err.contains("v3"),
        "指认 v3 预留：{err}"
    );

    // 缺 name
    let no_name = TOOLS_DOC.replace("    oag:name \"search_graph\" ;\n", "");
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&no_name))
        .expect_err("缺 name 应拒绝");
    assert!(err.contains("oag:name"), "指认 name：{err}");
}

// OAG-AP-4（ADR-AP2）：to_quads roundtrip——解析 → to_quads → 再解析 =
// 工具集逐字段相等（序列化面与装载面同源互逆；发现端点/导出面消费）。
#[test]
fn oag_ap4_to_quads_roundtrip() {
    let reg1 = registry(TOOLS_DOC);
    let quads = reg1.to_quads();
    assert!(!quads.is_empty(), "序列化非空");

    let reg2 = OagToolRegistry::new();
    reg2.register_from_quads(&quads)
        .unwrap_or_else(|e| panic!("roundtrip 重解析应成功: {e}"));
    let t1 = reg1.tools();
    let t2 = reg2.tools();
    assert_eq!(t1.len(), t2.len(), "数量一致");
    for (a, b) in t1.iter().zip(t2.iter()) {
        assert_eq!(a.name, b.name);
        assert_eq!(a.iri, b.iri);
        assert_eq!(a.description, b.description);
        assert_eq!(a.audit_level, b.audit_level);
        assert_eq!(a.kind, b.kind, "形态逐字段相等：{}", a.name);
    }
}

// OAG-AP-5（ADR-AP2）：类型互斥（同主语双类声明拒绝）+ 跨工具同名冲突拒绝
// （调用端点歧义面 fail-closed）+ bnode 主语拒绝。
#[test]
fn oag_ap5_type_exclusive_and_name_conflict() {
    // 双类声明：DataTool + ActionTool 同主语 → 拒
    let dual = format!(
        "{TOOLS_DOC}\n<https://ex.dev/tool/SearchGraph> a oag:ActionTool ; \
         oag:name \"another\" ; oag:actionTypeIri <https://ex.dev/action/X> ."
    );
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&dual))
        .expect_err("双类声明应拒绝");
    assert!(err.contains("互斥"), "指认互斥：{err}");

    // 同名冲突：不同 IRI 复用 name "score" → 拒
    let dup_name = format!(
        "{TOOLS_DOC}\n<https://ex.dev/tool/Score2> a oag:LogicTool ; \
         oag:name \"score\" ; oag:functionIri <https://ex.dev/fn/score2> ."
    );
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&dup_name))
        .expect_err("同名冲突应拒绝");
    assert!(
        err.contains("冲突") || err.contains("占用"),
        "指认冲突：{err}"
    );

    // bnode 主语：不可被调用端点寻址 → 拒
    let bnode_subj = format!(
        "{TOOLS_DOC}\n[] a oag:LogicTool ; oag:name \"anon\" ; \
         oag:functionIri <https://ex.dev/fn/anon> ."
    );
    let err = OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&bnode_subj))
        .expect_err("bnode 主语应拒绝");
    assert!(err.contains("IRI"), "指认主语形态：{err}");
}

/// 简单字符串字面量 Term 装置
fn str_term(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

// OAG-AP-6（ADR-AP2 安全裁决）：参数词法化防注入——含引号/分号/花括号的
// 字面量值全转义为单一字面量；IRI 含 IRIREF 禁字符 fail-closed 拒绝；
// 模板渲染贪量匹配（$queryVector 不被 $query 截断）+ 未绑定占位符拒绝 +
/// 参数解析 required/default 合并。
#[test]
fn oag_ap6_lexical_injection_safety_and_render() {
    // 字面量全转义：结构上不可能逃逸引号
    let evil = "evil\" } ?s ?p ?o . FILTER(true) #";
    let lex = term_to_sparql_lexical(&str_term(evil)).expect("词法化成功");
    assert_eq!(
        lex, "\"evil\\\" } ?s ?p ?o . FILTER(true) #\"",
        "引号转义后整体一个字面量"
    );
    // 渲染进模板 = 合法 SPARQL（parse 面验证）
    let rendered = render_data_tool_query(
        "SELECT ?x WHERE { ?x <p> $q }",
        &[("q".to_string(), str_term(evil))],
    )
    .expect("渲染成功");
    assert!(rendered.contains("\\\""), "转义进入查询文本：{rendered}");
    rena_sparql::parser::parse_query(&rendered).expect("渲染后查询合法");

    // 换行/控制字符转义
    let lex = term_to_sparql_lexical(&str_term("a\nb\tc\u{0008}")).expect("词法化");
    assert!(
        lex.contains("\\n") && lex.contains("\\t") && lex.contains("\\u0008"),
        "{lex}"
    );

    // IRI：禁字符 fail-closed（`>` 早闭合注入向量被拒）
    assert!(
        term_to_sparql_lexical(&Term::NamedNode(nn("https://x/>inject"))).is_err(),
        "IRI 含 > 应拒绝"
    );
    assert!(
        term_to_sparql_lexical(&Term::NamedNode(nn("https://x/{inject"))).is_err(),
        "IRI 含 {{ 应拒绝"
    );
    let ok_iri = term_to_sparql_lexical(&Term::NamedNode(nn("https://x/a?b=1"))).expect("合法 IRI");
    assert_eq!(ok_iri, "<https://x/a?b=1>");

    // 带类型字面量：datatype 后缀
    let typed = Term::Literal(Literal {
        lexical: "7".into(),
        datatype: Some(nn(&format!("{XSD}integer"))),
        lang: None,
        dir: None,
    });
    assert_eq!(
        term_to_sparql_lexical(&typed).unwrap(),
        format!("\"7\"^^<{XSD}integer>")
    );

    // 贪量匹配：$queryVector 不被 $query 截断
    let rendered = render_data_tool_query(
        "SELECT ?x WHERE { ?x <p> $queryVector . ?x <q> $query }",
        &[
            ("query".to_string(), str_term("Q")),
            ("queryVector".to_string(), str_term("V")),
        ],
    )
    .expect("渲染成功");
    assert!(
        rendered.contains("\"V\"") && rendered.contains("\"Q\""),
        "贪量标识符匹配：{rendered}"
    );

    // 未绑定占位符 → 拒
    let err =
        render_data_tool_query("SELECT ?x WHERE { ?x <p> $q }", &[]).expect_err("未绑定应拒绝");
    assert!(err.contains("$q"), "指认占位符：{err}");

    // 参数解析：required 缺失拒 / default 补位 / 未声明参数拒
    let reg = registry(TOOLS_DOC);
    let search = reg.tool("search_graph").unwrap();
    let err = resolve_data_tool_params(&search, &[]).expect_err("缺 required 应拒");
    assert!(err.contains("query"), "指认缺参：{err}");
    let bound = resolve_data_tool_params(&search, &[("query".to_string(), str_term("hi"))])
        .expect("解析成功");
    assert_eq!(
        bound,
        vec![
            ("query".to_string(), str_term("hi")),
            (
                "limit".to_string(),
                Term::Literal(Literal {
                    lexical: "50".into(),
                    datatype: Some(nn(&format!("{XSD}integer"))),
                    lang: None,
                    dir: None,
                })
            )
        ],
        "default 补位（limit=50）"
    );
    let err = resolve_data_tool_params(&search, &[("nope".to_string(), str_term("x"))])
        .expect_err("未声明参数应拒");
    assert!(err.contains("nope"), "指认未声明参数：{err}");
}

// OAG-AP-7（ADR-AP3）：ToolCall 审计 quad 布局（平铺：头部字段 + params
// 每参数一条 name=value 摘要 + 独立命名图）+ 独立小事务写入
// （write_tool_call_audit 落 urn:rena:oag:audit 图）。
#[test]
fn oag_ap7_tool_call_audit_layout_and_write() {
    let call_id = nn("urn:rena:oag:call/1-1");
    let audit = ToolCallAudit {
        tool: "search_graph".into(),
        tool_type: "data",
        params: vec![("query".to_string(), str_term("北镇抚司"))],
        tenant: 1,
        agent: Some(Term::NamedNode(nn("urn:rena:user:1:alice"))),
        status: "ok".into(),
        duration_ms: 12,
        receipt: None,
    };
    let quads = tool_call_audit_quads(&call_id, &audit);
    let graph = nn("urn:rena:oag:audit");
    assert!(
        quads.iter().all(|q| q.g == Some(graph.clone())),
        "全部落审计图"
    );

    let find = |p: &str| -> Vec<&Term> {
        quads
            .iter()
            .filter(|q| q.s == Term::NamedNode(call_id.clone()) && q.p.0 == format!("{OAG}{p}"))
            .map(|q| &q.o)
            .collect()
    };
    assert_eq!(find("tool"), vec![&str_term("search_graph")]);
    assert_eq!(find("toolType"), vec![&str_term("data")]);
    assert_eq!(find("callStatus"), vec![&str_term("ok")]);
    assert_eq!(
        find("agent"),
        vec![&Term::NamedNode(nn("urn:rena:user:1:alice"))]
    );
    assert_eq!(
        find("param"),
        vec![&str_term("query=北镇抚司")],
        "params 每参数一条 name=value 摘要"
    );
    // at/durationMs/tenant = 类型化字面量；无 receipt（查询型）
    assert_eq!(find("receipt").len(), 0);
    assert_eq!(find("durationMs").len(), 1);
    assert_eq!(find("at").len(), 1);
    // rdf:type ToolCall
    assert!(
        quads
            .iter()
            .any(|q| q.p.0.ends_with("22-rdf-syntax-ns#type")
                && q.o == Term::NamedNode(nn(&format!("{OAG}ToolCall")))),
        "类型声明"
    );

    // 独立小事务写入（ADR-AP3：与批 AN 同事务审计的语义差异——查询无业务
    // 写事务，审计独立事务）
    let ds = MemoryDataset::new(1);
    let written = write_tool_call_audit(&ds, &audit).expect("审计写入成功");
    assert!(
        written.0.starts_with("urn:rena:oag:call/"),
        "调用 IRI 形态：{}",
        written.0
    );
    let g = ds.default_graph().expect("default_graph");
    let in_audit: Vec<Quad> = g
        .quads_in_graph(&graph, Some(&Term::NamedNode(written.clone())), None, None)
        .collect();
    assert_eq!(in_audit.len(), 9, "头部 8 + 参数 1（{in_audit:?}）");
    // 审计图独立于业务数据（默认图零污染）
    let default_all: Vec<Quad> = g.quads(None, None, None).collect();
    assert!(
        default_all.iter().all(|q| q.g.is_some()),
        "默认图零业务污染（审计全在命名图）"
    );
}

#[test]
fn oag_perspective_safe_defaults_false_validates_boolean_and_roundtrips() {
    let reg_default = registry(TOOLS_DOC);
    assert!(
        reg_default.tools().iter().all(|t| !t.perspective_safe),
        "perspectiveSafe defaults fail-closed to false"
    );

    let safe_doc =
        format!("{TOOLS_DOC}\n<https://ex.dev/tool/SearchGraph> oag:perspectiveSafe true .");
    let reg_safe = registry(&safe_doc);
    assert!(reg_safe.tool("search_graph").unwrap().perspective_safe);
    assert!(!reg_safe.tool("score").unwrap().perspective_safe);

    let reg_rt = OagToolRegistry::new();
    reg_rt.register_from_quads(&reg_safe.to_quads()).unwrap();
    assert!(reg_rt.tool("search_graph").unwrap().perspective_safe);
    assert!(!reg_rt.tool("score").unwrap().perspective_safe);

    let bad_lit =
        format!("{TOOLS_DOC}\n<https://ex.dev/tool/SearchGraph> oag:perspectiveSafe \"yes\" .");
    assert!(OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&bad_lit))
        .is_err());

    let dup_lit = format!(
        "{TOOLS_DOC}\n<https://ex.dev/tool/SearchGraph> oag:perspectiveSafe true , false ."
    );
    assert!(OagToolRegistry::new()
        .register_from_quads(&parse_turtle(&dup_lit))
        .is_err());
}
