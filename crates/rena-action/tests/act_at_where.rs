//! 批 AT（模板路径 WHERE 完整物化，ADR-AT1~AT3；批 AN 过渡裁决一归口清偿）
//! 行为锁：双路径分派 + WHERE 物化编辑集 + 参数预绑定 + 未绑定两道关。
//!
//! ACT-013~021；第一目标场景 = 典型生产场景：字数更新 upsert
//!（WHERE 含 OPTIONAL { ?c novel:wordCount ?oldW }——无旧值时 DELETE 侧
//! 跳过 = 纯插入，Jena/SPARQL §3.1.3 语义）。
//!
//! 既有 act_an_action.rs（WHERE 为空参数驱动路径）零退化——ACT-018 锚。

use rena_action::action_type::parse_action_type;
use rena_action::error::ActionError;
use rena_action::executor::{ActionContext, ActionExecutor, ExecStatus};
use rena_action::function::Params;
use rena_action::vocab;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::sync::Arc;

const NOVEL: &str = "https://novelos.dev/ns/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const AT_WHERE_UPSERT: &str = "https://ex.dev/action/WhereUpsert";
const AT_WHERE_MULTI: &str = "https://ex.dev/action/WhereMulti";
const AT_WHERE_PARAM: &str = "https://ex.dev/action/WhereParam";
const AT_WHERE_BADVAR: &str = "https://ex.dev/action/WhereBadVar";
const AT_WHERE_GRAPH: &str = "https://ex.dev/action/WhereGraph";
const AT_EMPTY_WHERE: &str = "https://ex.dev/action/EmptyWhere";
const CH12: &str = "https://ex.dev/ch/12";
const CH13: &str = "https://ex.dev/ch/13";
const CH14: &str = "https://ex.dev/ch/14";
const USER: &str = "https://ex.dev/user/alice";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri.to_string())
}

fn iri_t(iri: &str) -> Term {
    Term::NamedNode(nn(iri))
}

fn int_lit(n: i64) -> Term {
    Term::Literal(Literal {
        lexical: n.to_string(),
        datatype: Some(nn(&format!("{XSD}integer"))),
        lang: None,
        dir: None,
    })
}

fn parse_turtle(text: &str) -> Vec<Quad> {
    TurtleStarParser
        .parse(text.as_bytes())
        .map(|r| r.expect("Turtle 解析失败"))
        .collect()
}

fn seed(ds: &MemoryDataset, quads: &[Quad]) {
    let mut tx = ds.begin_write().expect("begin_write");
    for q in quads {
        tx.insert(q).expect("seed insert");
    }
    tx.commit().expect("seed commit");
}

fn default_quads(ds: &MemoryDataset) -> Vec<Quad> {
    ds.default_graph()
        .expect("default_graph")
        .quads(None, None, None)
        .collect()
}

fn graph_quads(ds: &MemoryDataset, g: &NamedNode) -> Vec<Quad> {
    ds.default_graph()
        .expect("default_graph")
        .quads_in_graph(g, None, None, None)
        .collect()
}

fn wc(ch: &str, v: i64) -> Quad {
    Quad::triple(iri_t(ch), nn(&format!("{NOVEL}wordCount")), int_lit(v))
}

fn cid(ch: &str, v: i64) -> Quad {
    Quad::triple(iri_t(ch), nn(&format!("{NOVEL}chapterId")), int_lit(v))
}

fn cx() -> ActionContext {
    ActionContext {
        tenant: 1,
        submitted_by: Some(iri_t(USER)),
    }
}

/// WHERE 物化 upsert（深查 §9.2 逐字形态：?oldW OPTIONAL 物化 + 参数 ?newValue）
const DOC_WHERE_UPSERT: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/WhereUpsert>
    a rena:ActionType ;
    rena:version 1 ;
    rena:targetClass novel:Chapter ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path novel:newValue ; sh:datatype xsd:integer ; sh:minInclusive 0 ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE { ?chapter novel:wordCount ?oldW } INSERT { ?chapter novel:wordCount ?newValue } WHERE { ?chapter novel:chapterId ?chapterId . OPTIONAL { ?chapter novel:wordCount ?oldW } }" .
"#;

/// WHERE 多行物化（全章节字数 ×2——逐行 DELETE+INSERT 对）
const DOC_WHERE_MULTI: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX novel: <https://novelos.dev/ns/>

<https://ex.dev/action/WhereMulti>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE { ?c novel:wordCount ?w } INSERT { ?c novel:wordCount ?w2 } WHERE { ?c novel:wordCount ?w . BIND(?w * 2 AS ?w2) }" .
"#;

/// WHERE 参数预绑定（?chapterId 由参数绑定过滤 WHERE）
const DOC_WHERE_PARAM: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/WhereParam>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path novel:chapterId ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE { ?c novel:tag ?old } INSERT { ?c novel:tag \"done\" } WHERE { ?c novel:chapterId ?chapterId . ?c novel:tag ?old }" .
"#;

/// 编译期校验反例（模板 ?nope ∉ 参数 ∪ WHERE 输出——解析期拒绝）
const DOC_WHERE_BADVAR: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX novel: <https://novelos.dev/ns/>

<https://ex.dev/action/WhereBadVar>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE { ?c novel:wordCount ?nope } INSERT { ?c novel:wordCount 42 } WHERE { ?c novel:wordCount ?w }" .
"#;

/// WITH 图位（模板与 WHERE 求值落指定图）
const DOC_WHERE_GRAPH: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX novel: <https://novelos.dev/ns/>

<https://ex.dev/action/WhereGraph>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> WITH <https://ex.dev/g/tags> DELETE { ?c novel:tag ?old } INSERT { ?c novel:tag \"g-done\" } WHERE { ?c novel:tag ?old }" .
"#;

/// WHERE 为空（空 Bgp）——参数驱动路径零退化锚
const DOC_EMPTY_WHERE: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/EmptyWhere>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path novel:newValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE {} INSERT { <https://ex.dev/ch/99> novel:wordCount ?newValue } WHERE {}" .
"#;

fn registry_with(doc: &str, iri: &str) -> Arc<rena_action::action_type::ActionRegistry> {
    let reg = Arc::new(rena_action::action_type::ActionRegistry::new());
    let quads = parse_turtle(doc);
    reg.register_action_type_from_quads(&quads, &nn(iri))
        .unwrap_or_else(|e| panic!("注册 {iri} 应成功: {e:?}"));
    reg
}

// ---------------------------------------------------------------------------
// ACT-013：字数 upsert 端到端（典型业务形态）
// ---------------------------------------------------------------------------
// 覆盖：WHERE 物化路径全链——有旧值（DELETE 旧 + INSERT 新）与无旧值
//（OPTIONAL 缺席 ?oldW → DELETE 跳过 = 纯 INSERT）双态；单事务原子。
#[test]
fn act013_where_upsert_wordcount() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[cid(CH12, 12), wc(CH12, 4800), cid(CH13, 13)]);
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_UPSERT, AT_WHERE_UPSERT));

    // 有旧值：4800 → 5012（DELETE 旧 + INSERT 新）
    let mut params = Params::new();
    params.insert("newValue", int_lit(5012));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_UPSERT), &params, &cx())
        .expect("有旧值 upsert 应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let quads = default_quads(&ds);
    assert!(quads.contains(&wc(CH12, 5012)), "新值应落库");
    assert!(!quads.contains(&wc(CH12, 4800)), "旧值应移除");

    // 无旧值章节（CH13 无 wordCount）：OPTIONAL 缺席 → DELETE 侧跳过 = 纯插入。
    // WHERE 全章节无过滤（chapterId 自由变量）——CH12 也被第二次物化更新（语义正确）
    let mut params2 = Params::new();
    params2.insert("newValue", int_lit(300));
    let receipt2 = executor
        .submit(&ds, &nn(AT_WHERE_UPSERT), &params2, &cx())
        .expect("无旧值 upsert 应成功");
    assert_eq!(receipt2.status, ExecStatus::Committed);
    let quads2 = default_quads(&ds);
    assert!(quads2.contains(&wc(CH13, 300)), "CH13 应获新值（纯插入）");
    assert!(
        quads2.contains(&wc(CH12, 300)),
        "CH12 同批更新（WHERE 全章节）"
    );
    assert!(!quads2.contains(&wc(CH12, 5012)));
}

// ---------------------------------------------------------------------------
// ACT-014：多行 WHERE 物化（全章节字数翻倍——逐行 DELETE+INSERT 对）
// ---------------------------------------------------------------------------
#[test]
fn act014_where_multi_row() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[wc(CH12, 100), wc(CH13, 200), wc(CH14, 300)]);
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_MULTI, AT_WHERE_MULTI));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_MULTI), &Params::new(), &cx())
        .expect("多行物化应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let quads = default_quads(&ds);
    assert!(quads.contains(&wc(CH12, 200)), "CH12 ×2");
    assert!(quads.contains(&wc(CH13, 400)), "CH13 ×2");
    assert!(quads.contains(&wc(CH14, 600)), "CH14 ×2");
    assert!(!quads.contains(&wc(CH12, 100)));
    assert!(!quads.contains(&wc(CH13, 200)));
    assert!(!quads.contains(&wc(CH14, 300)));
}

// ---------------------------------------------------------------------------
// ACT-015：参数预绑定注入 WHERE（?chapterId 参数过滤——只动指定章节）
// ---------------------------------------------------------------------------
#[test]
fn act015_where_prebound_param() {
    let ds = MemoryDataset::new(1);
    seed(
        &ds,
        &[
            cid(CH12, 12),
            cid(CH13, 13),
            Quad::triple(
                iri_t(CH12),
                nn(&format!("{NOVEL}tag")),
                rena_rdf::term::Term::Literal(Literal {
                    lexical: "draft".to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
            Quad::triple(
                iri_t(CH13),
                nn(&format!("{NOVEL}tag")),
                rena_rdf::term::Term::Literal(Literal {
                    lexical: "draft".to_string(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            ),
        ],
    );
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_PARAM, AT_WHERE_PARAM));
    let mut params = Params::new();
    params.insert("chapterId", int_lit(12));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_PARAM), &params, &cx())
        .expect("参数预绑定 WHERE 应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let quads = default_quads(&ds);
    let done = |ch: &str| {
        quads.iter().any(|q| {
            q.s == iri_t(ch)
                && q.p == nn(&format!("{NOVEL}tag"))
                && matches!(&q.o, Term::Literal(l) if l.lexical == "done")
        })
    };
    let draft = |ch: &str| {
        quads.iter().any(|q| {
            q.s == iri_t(ch)
                && q.p == nn(&format!("{NOVEL}tag"))
                && matches!(&q.o, Term::Literal(l) if l.lexical == "draft")
        })
    };
    assert!(done(CH12), "CH12 标签应更新为 done");
    assert!(!draft(CH12), "CH12 旧标签应删除");
    assert!(draft(CH13), "CH13 不受影响（参数过滤）");
}

// ---------------------------------------------------------------------------
// ACT-016：OPTIONAL 缺席运行期语义（编译期合法 + 行内未绑定 → Jena 跳过）
// ---------------------------------------------------------------------------
#[test]
fn act016_optional_absent_skip() {
    // DOC_WHERE_UPSERT 的无旧值面已在 ACT-013 覆盖（纯插入）——本锁聚焦
    // 「编译期合法 + 该行未绑定 → 跳过该 quad 不报错」与其他行的完整性
    let ds = MemoryDataset::new(1);
    seed(&ds, &[cid(CH12, 12), wc(CH12, 10), cid(CH13, 13)]);
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_UPSERT, AT_WHERE_UPSERT));
    let mut params = Params::new();
    params.insert("newValue", int_lit(20));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_UPSERT), &params, &cx())
        .expect("混合 OPTIONAL 场景应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let quads = default_quads(&ds);
    // CH12（有旧值）：更新；CH13（无旧值）：纯插入——两行各自完整
    assert!(quads.contains(&wc(CH12, 20)));
    assert!(!quads.contains(&wc(CH12, 10)));
    assert!(quads.contains(&wc(CH13, 20)));
}

// ---------------------------------------------------------------------------
// ACT-017：编译期校验（模板变量 ∉ 参数 ∪ WHERE 输出 → 解析期拒绝）
// ---------------------------------------------------------------------------
#[test]
fn act017_compile_time_unknown_var() {
    let quads = parse_turtle(DOC_WHERE_BADVAR);
    match parse_action_type(&quads, &nn(AT_WHERE_BADVAR)) {
        Err(ActionError::InvalidDefinition(msg)) => {
            assert!(msg.contains("?nope"), "错误信息指明变量：{msg}")
        }
        other => panic!("未知模板变量须解析期 InvalidDefinition 拒绝，实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// ACT-018：WHERE 为空零退化（参数驱动路径逐字保留 + TemplateUnbound 语义）
// ---------------------------------------------------------------------------
#[test]
fn act018_empty_where_param_path_regression() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(registry_with(DOC_EMPTY_WHERE, AT_EMPTY_WHERE));
    // 合法：参数齐 → 落库
    let mut params = Params::new();
    params.insert("newValue", int_lit(777));
    let receipt = executor
        .submit(&ds, &nn(AT_EMPTY_WHERE), &params, &cx())
        .expect("WHERE 空参数路径应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    assert!(default_quads(&ds).contains(&wc("https://ex.dev/ch/99", 777)));
    // 缺参数 → TemplateUnbound fail-closed（批 AN 语义逐字保留）
    let ds2 = MemoryDataset::new(1);
    let executor2 = ActionExecutor::new(registry_with(DOC_EMPTY_WHERE, AT_EMPTY_WHERE));
    // 缺参数：SHACL 参数契约先拦（minCount——防护链第一关先于编辑集生成；
    // TemplateUnbound 语义〔参数合法但模板变量无绑定〕由批 AN act006 既有锁覆盖）
    match executor2.submit(&ds2, &nn(AT_EMPTY_WHERE), &Params::new(), &cx()) {
        Err(ActionError::ParamValidation { .. }) => {}
        other => panic!("WHERE 空缺参数须 ParamValidation（SHACL 前置拦截），实 {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// ACT-019：INSERT 模板 bnode 行级 fresh（同标签跨行不同、同行共享）
// ---------------------------------------------------------------------------
const DOC_WHERE_BNODE: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX novel: <https://novelos.dev/ns/>

<https://ex.dev/action/WhereBnode>
    a rena:ActionType ;
    rena:version 1 ;
    rena:updateTemplate "PREFIX novel: <https://novelos.dev/ns/> DELETE { } INSERT { ?c novel:note _:n } WHERE { ?c novel:chapterId ?cid }" .
"#;

#[test]
fn act019_insert_bnode_fresh_per_row() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[cid(CH12, 12), cid(CH13, 13)]);
    let executor = ActionExecutor::new(registry_with(
        DOC_WHERE_BNODE,
        "https://ex.dev/action/WhereBnode",
    ));
    let receipt = executor
        .submit(
            &ds,
            &nn("https://ex.dev/action/WhereBnode"),
            &Params::new(),
            &cx(),
        )
        .expect("bnode 模板应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let all = default_quads(&ds);
    let notes: Vec<&Term> = all
        .iter()
        .filter(|q| q.p == nn(&format!("{NOVEL}note")))
        .map(|q| &q.o)
        .collect();
    assert_eq!(notes.len(), 2, "两行各产一条 note");
    assert!(notes.iter().all(|t| matches!(t, Term::BlankNode(_))));
    assert_ne!(notes[0], notes[1], "跨行 bnode 须 fresh 不同");
}

// ---------------------------------------------------------------------------
// ACT-020：WITH 图位（模板与 WHERE 求值落指定命名图）
// ---------------------------------------------------------------------------
#[test]
fn act020_with_graph_target() {
    let g = nn("https://ex.dev/g/tags");
    let ds = MemoryDataset::new(1);
    let old_tag = Quad {
        g: Some(g.clone()),
        s: iri_t(CH12),
        p: nn(&format!("{NOVEL}tag")),
        o: Term::Literal(Literal {
            lexical: "draft".to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    };
    seed(&ds, std::slice::from_ref(&old_tag));
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_GRAPH, AT_WHERE_GRAPH));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_GRAPH), &Params::new(), &cx())
        .expect("WITH 图位应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let gq = graph_quads(&ds, &g);
    assert!(!gq.contains(&old_tag), "图内旧标签应删除");
    assert!(
        gq.iter().any(
            |q| q.s == iri_t(CH12) && matches!(&q.o, Term::Literal(l) if l.lexical == "g-done")
        ),
        "图内应有新标签"
    );
    // 默认图零污染
    assert!(default_quads(&ds).is_empty(), "默认图不受 WITH 模板影响");
}

// ---------------------------------------------------------------------------
// ACT-021：编辑集纪律（WHERE 物化路径审计 before/after 正确性）
// ---------------------------------------------------------------------------
#[test]
fn act021_where_audit_before_after() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[cid(CH12, 12), wc(CH12, 4800)]);
    let executor = ActionExecutor::new(registry_with(DOC_WHERE_UPSERT, AT_WHERE_UPSERT));
    let mut params = Params::new();
    params.insert("newValue", int_lit(5000));
    let receipt = executor
        .submit(&ds, &nn(AT_WHERE_UPSERT), &params, &cx())
        .expect("审计锚提交应成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    // 审计图：before = 旧值 quad、after = 新值 quad（quoted triple 形态）
    let audit = graph_quads(&ds, &nn(vocab::AUDIT_GRAPH));
    let before_quads: Vec<&rena_rdf::triple_term::TripleTerm> = audit
        .iter()
        .filter(|q| q.p == vocab::rena(vocab::P_BEFORE))
        .filter_map(|q| match &q.o {
            Term::Triple(tt) => Some(tt.as_ref()),
            _ => None,
        })
        .collect();
    let after_quads: Vec<&rena_rdf::triple_term::TripleTerm> = audit
        .iter()
        .filter(|q| q.p == vocab::rena(vocab::P_EDIT))
        .filter_map(|q| match &q.o {
            Term::Triple(tt) => Some(tt.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(before_quads.len(), 1, "WHERE 物化 DELETE 侧 1 条 before");
    assert_eq!(after_quads.len(), 1, "WHERE 物化 INSERT 侧 1 条 after");
    let tt_matches = |tt: &rena_rdf::triple_term::TripleTerm, q: &Quad| {
        *tt.s() == q.s && tt.p == q.p && *tt.o() == q.o
    };
    assert!(before_quads
        .iter()
        .any(|tt| tt_matches(tt, &wc(CH12, 4800))));
    assert!(after_quads.iter().any(|tt| tt_matches(tt, &wc(CH12, 5000))));
}
