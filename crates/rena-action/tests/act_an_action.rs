//! 覆盖:测试设计批 AN 段 ACT-001 起（rena-action 行为层 v2 骨架，ADR-AN1~4）
//!
//! 批 AN（2026-08-26）：EditSet 统一 IR（ADR-AN1）/ ActionType RDF 解析+编译+注册表
//! （ADR-AN2）/ 同步七阶段执行管线（ADR-AN3）/ 审计 quoted triple before-after
//! （ADR-AN4）。锁段 ACT-001~011：
//! - 001 ActionType RDF 解析全字段（Turtle 装载→解析→编译缓存）
//! - 002 解析期拒绝（坏模板/互斥冲突/缺 version 等八形态）
//! - 003 参数 SHACL 校验通过 + 失败拒绝（结构化 violations 传播）
//! - 004 提交准则拒绝（对象不存在 → 准则失败不写数据）+ 存在时放行
//! - 005 函数路径 EditSet 事务提交（insert+delete 混合，数据可见）
//! - 006 模板路径参数化编辑提交（默认图 + GRAPH 参数变量 + 谓语变量）
//! - 007 审计 quoted triple before/after 逐字（含 NoOp 分支）
//! - 008 非法 quad 拒绝（literal 主语）
//! - 009 编辑集上限 413 语义（ActionError::EditSetTooLarge）
//! - 010 失败原子性（准则失败/函数 Err → 数据零残留 + 无审计残留）
//! - 011 注册覆盖 warn 行为锁（函数 + ActionType 双面）
//! - 012 批 AP（ADR-AP1）枚举面：action_types()/function_iris() 字典序稳定
//!   收集 + 覆盖注册后枚举反映新版本（批 AO 降级裁决 #1 归口清偿锚）

use rena_action::action_type::{parse_action_type, ActionRegistry, ActionTypeKind};
use rena_action::edit::{EditProvenance, EditSet, EditSource, QuadEdit, MAX_EDIT_SET};
use rena_action::error::ActionError;
use rena_action::executor::{ActionContext, ActionExecutor, ExecStatus};
use rena_action::function::{ActionFunction, FunctionCx, Params};
use rena_action::vocab;
use rena_rdf::parser::turtle_star::TurtleStarParser;
use rena_rdf::parser::RdfParser;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Dataset, Graph, MemoryDataset, WriteTx};
use std::sync::Arc;

const NOVEL: &str = "https://novelos.dev/ns/";
const EX: &str = "https://ex.dev/ns/";
const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const AT_UPSERT: &str = "https://ex.dev/action/UpdateWordCount";
const AT_CRITERIA: &str = "https://ex.dev/action/WithCriteria";
const AT_FN: &str = "https://ex.dev/action/FnUpdate";
const AT_TPL_INSERT: &str = "https://ex.dev/action/TplInsert";
const AT_NOOP: &str = "https://ex.dev/action/Noop";
const AT_ILLEGAL: &str = "https://ex.dev/action/Illegal";
const AT_HUGE: &str = "https://ex.dev/action/Huge";
const AT_ERR: &str = "https://ex.dev/action/Err";
const AT_WRITE: &str = "https://ex.dev/action/CriteriaWrite";
const CH12: &str = "https://ex.dev/ch/12";
const USER: &str = "https://ex.dev/user/alice";

// ---------------------------------------------------------------------------
// 装置：便捷构造 + 装载 + 读视图
// ---------------------------------------------------------------------------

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

fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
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

fn audit_quads(ds: &MemoryDataset) -> Vec<Quad> {
    graph_quads(ds, &nn(vocab::AUDIT_GRAPH))
}

fn wc_quad(ch: &str, value: i64) -> Quad {
    Quad::triple(iri_t(ch), nn(&format!("{NOVEL}wordCount")), int_lit(value))
}

fn cx_with_user() -> ActionContext {
    ActionContext {
        tenant: 1,
        submitted_by: Some(iri_t(USER)),
    }
}

// ---------------------------------------------------------------------------
// 装置：ActionType 定义文档（Turtle 原文——谓词表照深查 §4.1）
// ---------------------------------------------------------------------------

/// 全字段模板路径 upsert Action（ACT-001/003/007 锚：version/targetClass/
/// parameterShape 三参数/submissionCriteria/updateTemplate）
const DOC_UPSERT: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX ex: <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/UpdateWordCount>
    a rena:ActionType ;
    rena:version 3 ;
    rena:targetClass novel:Chapter ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapter ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path novel:oldValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path novel:newValue ; sh:datatype xsd:integer ; sh:minInclusive 0 ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:submissionCriteria [
        sh:select "SELECT $this WHERE { FILTER NOT EXISTS { ?ch <https://novelos.dev/ns/wordCount> ?oldValue } }" ;
        sh:message "旧值不存在"
    ] ;
    rena:updateTemplate "DELETE { ?chapter <https://novelos.dev/ns/wordCount> ?oldValue } INSERT { ?chapter <https://novelos.dev/ns/wordCount> ?newValue } WHERE {}" .
"#;

/// 提交准则 Action（函数路径 + chapterId 参数 + 存在性准则，ACT-004/010 锚）
const DOC_CRITERIA_NOOP: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/WithCriteria>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path novel:chapterId ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:submissionCriteria [
        sh:select "SELECT $this WHERE { FILTER NOT EXISTS { ?c <https://novelos.dev/ns/chapterId> $chapterId } }" ;
        sh:message "章节不存在，无法更新字数"
    ] ;
    rena:functionRule <https://ex.dev/fn/noop> .
"#;

/// 同准则 + 固定写函数（ACT-010a 原子性锚：准则失败 → 写函数产出零落库）
const DOC_CRITERIA_WRITE: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/CriteriaWrite>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path novel:chapterId ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:submissionCriteria [
        sh:select "SELECT $this WHERE { FILTER NOT EXISTS { ?c <https://novelos.dev/ns/chapterId> $chapterId } }" ;
        sh:message "章节不存在，无法更新字数"
    ] ;
    rena:functionRule <https://ex.dev/fn/writeFixed> .
"#;

/// 函数路径 upsert Action（ACT-005 锚）
const DOC_FN: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX novel: <https://novelos.dev/ns/>
PREFIX ex: <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/FnUpdate>
    a rena:ActionType ;
    rena:version 2 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:chapter ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path novel:oldValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path novel:newValue ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ]
    ] ;
    rena:functionRule <https://ex.dev/fn/update> .
"#;

/// 模板路径参数化编辑（ACT-006 锚：默认图三元组 + GRAPH 参数变量 + 谓语变量）
const DOC_TPL_INSERT: &str = r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh:   <http://www.w3.org/ns/shacl#>
PREFIX ex: <https://ex.dev/ns/>
PREFIX xsd:  <http://www.w3.org/2001/XMLSchema#>

<https://ex.dev/action/TplInsert>
    a rena:ActionType ;
    rena:version 1 ;
    rena:parameterShape [
        a sh:NodeShape ;
        sh:property [ sh:path ex:s ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:v ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:g ; sh:nodeKind sh:IRI ; sh:minCount 1 ; sh:maxCount 1 ] ;
        sh:property [ sh:path ex:p ; sh:nodeKind sh:IRI ]
    ] ;
    rena:updateTemplate "INSERT { ?s <https://ex.dev/ns/q> ?v . GRAPH ?g { ?s ?p ?v } } WHERE {}" .
"#;

/// 无参数 shape 的空参数 Action（ACT-007 NoOp 分支锚——深查 §6.1 空参数集合法）
const DOC_NOOP: &str = r#"PREFIX rena: <https://rena.dev/ns/>

<https://ex.dev/action/Noop>
    a rena:ActionType ;
    rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/noop> .
"#;

/// 各失败面函数路径 Action（ACT-008/009/010b 锚）
const DOC_FN_ILLEGAL: &str = r#"PREFIX rena: <https://rena.dev/ns/>

<https://ex.dev/action/Illegal>
    a rena:ActionType ;
    rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/illegal> .
"#;

const DOC_FN_HUGE: &str = r#"PREFIX rena: <https://rena.dev/ns/>

<https://ex.dev/action/Huge>
    a rena:ActionType ;
    rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/huge> .
"#;

const DOC_FN_ERR: &str = r#"PREFIX rena: <https://rena.dev/ns/>

<https://ex.dev/action/Err>
    a rena:ActionType ;
    rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/err> .
"#;

// ---------------------------------------------------------------------------
// 装置：mock 函数（Rust trait object——编程式路径）
// ---------------------------------------------------------------------------

fn fn_prov(iri: &str) -> EditProvenance {
    EditProvenance {
        source: EditSource::Function(iri.to_string()),
        params: vec![],
    }
}

/// 空编辑集函数（NoOp 面）
struct NoopFn(&'static str);

impl ActionFunction for NoopFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Ok(EditSet::new())
    }
}

/// 字数更新函数：Delete(chapter,wordCount,oldValue) + Insert(chapter,wordCount,newValue)
struct UpdateFn(&'static str);

impl ActionFunction for UpdateFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let ch = params.get("chapter").expect("chapter 参数").clone();
        let old = params.get("oldValue").expect("oldValue 参数").clone();
        let new = params.get("newValue").expect("newValue 参数").clone();
        let mut es = EditSet::new();
        let prov = fn_prov(self.0);
        es.push(
            QuadEdit::Delete(wc_quad_term(ch.clone(), old)),
            prov.clone(),
        );
        es.push(QuadEdit::Insert(wc_quad_term(ch, new)), prov);
        Ok(es)
    }
}

fn wc_quad_term(ch: Term, value: Term) -> Quad {
    Quad::triple(ch, nn(&format!("{NOVEL}wordCount")), value)
}

/// 固定写函数（ACT-010a：两条固定 insert——准则失败应零落库）
struct WriteFixedFn(&'static str);

impl ActionFunction for WriteFixedFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let mut es = EditSet::new();
        let prov = fn_prov(self.0);
        for i in 1..=2 {
            es.push(
                QuadEdit::Insert(Quad::triple(
                    iri_t(&format!("{EX}n{i}")),
                    nn(&format!("{EX}p")),
                    int_lit(i),
                )),
                prov.clone(),
            );
        }
        Ok(es)
    }
}

/// 非法编辑函数（literal 主语——ACT-008 锚：不静默丢弃）
struct IllegalFn(&'static str);

impl ActionFunction for IllegalFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let mut es = EditSet::new();
        es.push(
            QuadEdit::Insert(Quad {
                g: None,
                s: str_lit("字面量主语非法"),
                p: nn(&format!("{EX}p")),
                o: int_lit(1),
            }),
            fn_prov(self.0),
        );
        Ok(es)
    }
}

/// 超限函数（ACT-009 锚：MAX_EDIT_SET + 1 条 → EditSetTooLarge）
struct HugeFn(&'static str);

impl ActionFunction for HugeFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        let mut es = EditSet::new();
        let prov = fn_prov(self.0);
        for i in 0..=MAX_EDIT_SET {
            es.push(
                QuadEdit::Insert(Quad::triple(
                    iri_t(&format!("{EX}n{i}")),
                    nn(&format!("{EX}p")),
                    int_lit(0),
                )),
                prov.clone(),
            );
        }
        Ok(es)
    }
}

/// 恒错函数（ACT-010b 锚：函数 Err → 整体回滚）
struct ErrFn(&'static str);

impl ActionFunction for ErrFn {
    fn iri(&self) -> &str {
        self.0
    }
    fn version(&self) -> u64 {
        1
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Err(ActionError::Sparql("函数内故意失败".into()))
    }
}

/// 版本化函数（ACT-011 注册覆盖锁：同 IRI 两版本）
struct VersionedFn {
    iri: &'static str,
    version: u64,
}

impl ActionFunction for VersionedFn {
    fn iri(&self) -> &str {
        self.iri
    }
    fn version(&self) -> u64 {
        self.version
    }
    fn generate(&self, _params: &Params, _cx: &FunctionCx<'_>) -> Result<EditSet, ActionError> {
        Ok(EditSet::new())
    }
}

/// 标准注册表装配（全部 mock 函数 + 常用 Action type）
fn full_registry() -> Arc<ActionRegistry> {
    let reg = Arc::new(ActionRegistry::new());
    reg.register_function(Arc::new(NoopFn("https://ex.dev/fn/noop")));
    reg.register_function(Arc::new(UpdateFn("https://ex.dev/fn/update")));
    reg.register_function(Arc::new(WriteFixedFn("https://ex.dev/fn/writeFixed")));
    reg.register_function(Arc::new(IllegalFn("https://ex.dev/fn/illegal")));
    reg.register_function(Arc::new(HugeFn("https://ex.dev/fn/huge")));
    reg.register_function(Arc::new(ErrFn("https://ex.dev/fn/err")));
    for (iri, doc) in [
        (AT_UPSERT, DOC_UPSERT),
        (AT_CRITERIA, DOC_CRITERIA_NOOP),
        (AT_WRITE, DOC_CRITERIA_WRITE),
        (AT_FN, DOC_FN),
        (AT_TPL_INSERT, DOC_TPL_INSERT),
        (AT_NOOP, DOC_NOOP),
        (AT_ILLEGAL, DOC_FN_ILLEGAL),
        (AT_HUGE, DOC_FN_HUGE),
        (AT_ERR, DOC_FN_ERR),
    ] {
        let quads = parse_turtle(doc);
        reg.register_action_type_from_quads(&quads, &nn(iri))
            .unwrap_or_else(|e| panic!("注册 {iri} 应成功: {e:?}"));
    }
    reg
}

// ---------------------------------------------------------------------------
// ACT-001 ActionType RDF 解析全字段（Turtle 装载→解析→编译缓存）
// ---------------------------------------------------------------------------

// 覆盖:ACT-001——全字段解析：version/targetClass/parameterShape 三参数映射/
// submissionCriteria(select+message)/updateTemplate 预解析模板 + 注册表缓存
// Arc 共享（同 IRI 多次查询同一编译产物）
#[test]
fn act001_action_type_full_field_parse() {
    let quads = parse_turtle(DOC_UPSERT);
    let compiled = parse_action_type(&quads, &nn(AT_UPSERT)).expect("解析应成功");

    assert_eq!(compiled.iri, nn(AT_UPSERT));
    assert_eq!(compiled.version, 3);
    assert_eq!(compiled.target_class, Some(nn(&format!("{NOVEL}Chapter"))));
    assert!(compiled.shape_root.is_some(), "parameterShape 根节点应解析");
    // 参数名 → path IRI 映射（本地名约定，ADR-AN2）
    assert_eq!(
        compiled.param_paths.get("chapter"),
        Some(&nn(&format!("{EX}chapter")))
    );
    assert_eq!(
        compiled.param_paths.get("oldValue"),
        Some(&nn(&format!("{NOVEL}oldValue")))
    );
    assert_eq!(
        compiled.param_paths.get("newValue"),
        Some(&nn(&format!("{NOVEL}newValue")))
    );
    assert_eq!(compiled.param_paths.len(), 3);
    // 准则：select 预解析通过 + message 传播
    assert_eq!(compiled.criteria.len(), 1);
    assert!(compiled.criteria[0].select.contains("FILTER NOT EXISTS"));
    assert_eq!(compiled.criteria[0].message.as_deref(), Some("旧值不存在"));
    // 模板：DELETE/INSERT 各一条 QuadPat（预解析产物；WHERE 空 → 参数驱动路径，
    // where_spec = None——批 AT 双路径分派的既有面）
    match &compiled.kind {
        ActionTypeKind::Template {
            delete,
            insert,
            where_spec,
        } => {
            assert_eq!(delete.len(), 1);
            assert_eq!(insert.len(), 1);
            assert!(where_spec.is_none(), "WHERE 空 → 参数驱动路径");
        }
        other => panic!("应为模板路径: {other:?}"),
    }

    // 编译缓存：注册后同 IRI 两次查询返回同一 Arc
    let reg = ActionRegistry::new();
    reg.register_action_type_from_quads(&quads, &nn(AT_UPSERT))
        .expect("注册应成功");
    let a = reg.action_type(AT_UPSERT).expect("缓存命中");
    let b = reg.action_type(AT_UPSERT).expect("缓存命中");
    assert!(Arc::ptr_eq(&a, &b), "编译缓存应 Arc 共享");
    assert!(reg.action_type("https://ex.dev/action/不存在").is_none());
}

// ---------------------------------------------------------------------------
// ACT-002 解析期拒绝
// ---------------------------------------------------------------------------

// 覆盖:ACT-002——解析期拒绝九形态：坏模板语法/互斥冲突/缺 version/version 0/
// version 非整数字面量/sh:rule Unsupported（fail-closed）/DROP 操作面 v2 限化/
// 缺执行路径/准则非 SELECT 形态
#[test]
fn act002_parse_rejections() {
    let cases: Vec<(&str, &str, &str)> = vec![
        // (a) 坏模板：SPARQL 语法错误 → InvalidDefinition
        (
            "坏模板",
            "https://ex.dev/action/B1",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B1> a rena:ActionType ; rena:version 1 ;
    rena:updateTemplate "INSERT { ?s <https://ex.dev/ns/p" ."#,
        ),
        // (b) 互斥冲突：functionRule + updateTemplate 同时存在（Palantir 独占语义）
        (
            "互斥冲突",
            "https://ex.dev/action/B2",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B2> a rena:ActionType ; rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/x> ;
    rena:updateTemplate "INSERT DATA { <https://ex.dev/s> <https://ex.dev/p> 1 }" ."#,
        ),
        // (c) 缺 version
        (
            "缺 version",
            "https://ex.dev/action/B3",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B3> a rena:ActionType ;
    rena:functionRule <https://ex.dev/fn/x> ."#,
        ),
        // (d) version 0（非正整数）
        (
            "version 0",
            "https://ex.dev/action/B4",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B4> a rena:ActionType ; rena:version 0 ;
    rena:functionRule <https://ex.dev/fn/x> ."#,
        ),
        // (e) version 字符串字面量（非 xsd:integer）
        (
            "version 非整数",
            "https://ex.dev/action/B5",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B5> a rena:ActionType ; rena:version "three" ;
    rena:functionRule <https://ex.dev/fn/x> ."#,
        ),
        // (f) sh:rule 声明式路径 → 本批 Unsupported（fail-closed，ADR-AN2）
        (
            "sh:rule",
            "https://ex.dev/action/B6",
            r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh: <http://www.w3.org/ns/shacl#>
<https://ex.dev/action/B6> a rena:ActionType ; rena:version 1 ;
    sh:rule [] ."#,
        ),
        // (g) DROP 操作面 → v2 模板路径限化 Unsupported
        (
            "DROP 模板",
            "https://ex.dev/action/B7",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B7> a rena:ActionType ; rena:version 1 ;
    rena:updateTemplate "DROP GRAPH <https://ex.dev/ns/g>" ."#,
        ),
        // (h) 缺执行路径（无 functionRule/updateTemplate）
        (
            "缺执行路径",
            "https://ex.dev/action/B8",
            r#"PREFIX rena: <https://rena.dev/ns/>
<https://ex.dev/action/B8> a rena:ActionType ; rena:version 1 ."#,
        ),
        // (i) 准则 sh:select 非 SELECT 形态（ASK 不静默按 WHERE 执行）
        (
            "准则非 SELECT",
            "https://ex.dev/action/B9",
            r#"PREFIX rena: <https://rena.dev/ns/>
PREFIX sh: <http://www.w3.org/ns/shacl#>
<https://ex.dev/action/B9> a rena:ActionType ; rena:version 1 ;
    rena:functionRule <https://ex.dev/fn/x> ;
    rena:submissionCriteria [ sh:select "ASK { ?s ?p ?o }" ] ."#,
        ),
    ];
    for (name, iri, doc) in cases {
        let quads = parse_turtle(doc);
        let err = parse_action_type(&quads, &nn(iri))
            .err()
            .unwrap_or_else(|| panic!("{name} 应解析失败"));
        match (name, &err) {
            ("sh:rule", ActionError::Unsupported(_))
            | ("DROP 模板", ActionError::Unsupported(_)) => {}
            (_, ActionError::InvalidDefinition(_)) => {}
            (name, other) => panic!("{name} 错误变体不符: {other:?}"),
        }
    }
}

// ---------------------------------------------------------------------------
// ACT-003 参数 SHACL 校验通过 + 失败拒绝（结构化 violations 传播）
// ---------------------------------------------------------------------------

// 覆盖:ACT-003——通过面（合法参数提交成功落库）+ 拒绝面（错误 datatype →
// ParamValidation 携带结构化 report：focusNode=焦点节点/value=违规值）+
// 缺必填参数面（minCount 违例）+ 拒绝时零数据写入
#[test]
fn act003_param_shacl_validation() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[wc_quad(CH12, 4800)]);
    let reg = full_registry();
    let executor = ActionExecutor::new(reg);

    // 通过面：合法参数 → 提交成功 + 数据可见（4800 → 5012）
    let mut params = Params::new();
    params.insert("chapter", iri_t(CH12));
    params.insert("oldValue", int_lit(4800));
    params.insert("newValue", int_lit(5012));
    let receipt = executor
        .submit(&ds, &nn(AT_UPSERT), &params, &cx_with_user())
        .expect("合法参数应提交成功");
    assert_eq!(receipt.status, ExecStatus::Committed);
    let quads = default_quads(&ds);
    assert!(quads.contains(&wc_quad(CH12, 5012)), "新值应落库");
    assert!(!quads.contains(&wc_quad(CH12, 4800)), "旧值应移除");

    // 拒绝面：newValue 传字符串字面量（sh:datatype xsd:integer 违例）
    let ds2 = MemoryDataset::new(1);
    seed(&ds2, &[wc_quad(CH12, 4800)]);
    let executor2 = ActionExecutor::new(full_registry());
    let mut bad = Params::new();
    bad.insert("chapter", iri_t(CH12));
    bad.insert("oldValue", int_lit(4800));
    bad.insert("newValue", str_lit("abc"));
    let err = executor2
        .submit(&ds2, &nn(AT_UPSERT), &bad, &cx_with_user())
        .expect_err("非法参数应拒绝");
    let ActionError::ParamValidation { report } = err else {
        panic!("应为 ParamValidation: {err:?}")
    };
    assert!(!report.conforms);
    assert!(!report.results.is_empty(), "violations 应结构化传播");
    assert_eq!(
        report.results[0].focus_node,
        Term::NamedNode(nn(vocab::ACTION_FOCUS)),
        "focusNode 应为参数焦点节点"
    );
    assert!(
        report
            .results
            .iter()
            .any(|r| r.value.clone() == Some(str_lit("abc"))),
        "违规值应出现在 sh:value 语义位: {:?}",
        report.results
    );
    assert!(
        !report
            .results
            .iter()
            .any(|r| r.value.clone() == Some(int_lit(5012))),
        "合法旧值不应误报"
    );
    // 拒绝时零数据写入（4800 保持原值，无 5012）
    assert_eq!(default_quads(&ds2), vec![wc_quad(CH12, 4800)]);
    assert!(audit_quads(&ds2).is_empty(), "拒绝不应留审计");

    // 缺必填参数面：chapter 缺席（sh:minCount 1 违例）
    let ds3 = MemoryDataset::new(1);
    let executor3 = ActionExecutor::new(full_registry());
    let mut missing = Params::new();
    missing.insert("oldValue", int_lit(4800));
    missing.insert("newValue", int_lit(5012));
    let err = executor3
        .submit(&ds3, &nn(AT_UPSERT), &missing, &cx_with_user())
        .expect_err("缺必填参数应拒绝");
    assert!(
        matches!(err, ActionError::ParamValidation { .. }),
        "{err:?}"
    );
    assert!(default_quads(&ds3).is_empty());
}

// ---------------------------------------------------------------------------
// ACT-004 提交准则拒绝（对象不存在 → 准则失败不写数据）
// ---------------------------------------------------------------------------

// 覆盖:ACT-004——章节不存在 → CriteriaFailed（sh:message 传播）+ 零数据 + 零审计；
// 章节存在 → 准则放行提交成功（SHACL-SPARQL 标准极性：SELECT 返回行 = 违反）
#[test]
fn act004_submission_criteria_reject() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(full_registry());

    // 对象不存在：章节 12 无 chapterId 三元组 → NOT EXISTS 为真 → 返回行 → 准则失败
    let mut params = Params::new();
    params.insert("chapterId", int_lit(12));
    let err = executor
        .submit(&ds, &nn(AT_CRITERIA), &params, &cx_with_user())
        .expect_err("章节不存在应准则拒绝");
    let ActionError::CriteriaFailed { message } = err else {
        panic!("应为 CriteriaFailed: {err:?}")
    };
    assert_eq!(message, "章节不存在，无法更新字数");
    assert!(default_quads(&ds).is_empty(), "准则失败零数据写入");
    assert!(audit_quads(&ds).is_empty(), "准则失败零审计残留");

    // 对象存在：播种章节 → 准则放行（Noop 函数 → NoOp 合法提交）
    seed(
        &ds,
        &[Quad::triple(
            iri_t(CH12),
            nn(&format!("{NOVEL}chapterId")),
            int_lit(12),
        )],
    );
    let receipt = executor
        .submit(&ds, &nn(AT_CRITERIA), &params, &cx_with_user())
        .expect("章节存在应放行");
    assert_eq!(receipt.status, ExecStatus::NoOp);
    // 数据原样（Noop 函数零编辑）
    assert_eq!(default_quads(&ds).len(), 1);
}

// ---------------------------------------------------------------------------
// ACT-005 函数路径 EditSet 事务提交（insert+delete 混合，数据可见）
// ---------------------------------------------------------------------------

// 覆盖:ACT-005——函数产出 Delete+Insert 混合编辑集 → 单事务提交 → 旧值移除/
// 新值可见/receipt.edits_applied==2/Committed；编辑集生成于提交前（先删后插）
#[test]
fn act005_function_path_commit() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[wc_quad(CH12, 4800)]);
    let executor = ActionExecutor::new(full_registry());

    let mut params = Params::new();
    params.insert("chapter", iri_t(CH12));
    params.insert("oldValue", int_lit(4800));
    params.insert("newValue", int_lit(5012));
    let receipt = executor
        .submit(&ds, &nn(AT_FN), &params, &cx_with_user())
        .expect("函数路径应提交成功");

    assert_eq!(receipt.status, ExecStatus::Committed);
    assert_eq!(receipt.edits_applied, 2, "一删一插共 2 条编辑");
    let quads = default_quads(&ds);
    assert!(quads.contains(&wc_quad(CH12, 5012)), "新值应可见");
    assert!(!quads.contains(&wc_quad(CH12, 4800)), "旧值应移除");
    assert_eq!(quads.len(), 1, "默认图应恰一条（审计在命名图）");
    // 审计同事务落库
    assert_eq!(
        audit_quads(&ds).len(),
        13,
        "7 头部 + 3 参数 + 1 before + 1 edit + 1 functionVersion（批 CE：函数路径审计记版本）"
    );
}

// ---------------------------------------------------------------------------
// ACT-006 模板路径参数化编辑提交
// ---------------------------------------------------------------------------

// 覆盖:ACT-006——参数驱动模板实例化：默认图三元组（IRI 谓语）+ GRAPH ?g 参数
// 变量（命名图目标）+ ?p 谓语变量（参数绑定 IRI）全形态落库
#[test]
fn act006_template_path_commit() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(full_registry());

    let mut params = Params::new();
    params.insert("s", iri_t(&format!("{EX}n1")));
    params.insert("v", int_lit(42));
    params.insert("g", iri_t(&format!("{EX}g1")));
    params.insert("p", iri_t(&format!("{EX}p1")));
    let receipt = executor
        .submit(&ds, &nn(AT_TPL_INSERT), &params, &cx_with_user())
        .expect("模板路径应提交成功");

    assert_eq!(receipt.status, ExecStatus::Committed);
    assert_eq!(receipt.edits_applied, 2, "默认图 1 + 命名图 1");
    // 默认图：(n1, ex:q, 42)
    assert!(default_quads(&ds).contains(&Quad::triple(
        iri_t(&format!("{EX}n1")),
        nn(&format!("{EX}q")),
        int_lit(42)
    )));
    // 命名图 g1：(n1, ex:p1, 42)——GRAPH ?g 参数变量实例化
    assert!(graph_quads(&ds, &nn(&format!("{EX}g1"))).contains(&Quad {
        g: Some(nn(&format!("{EX}g1"))),
        s: iri_t(&format!("{EX}n1")),
        p: nn(&format!("{EX}p1")),
        o: int_lit(42)
    }));

    // 模板变量未绑定参数 → fail-closed（TemplateUnbound，不静默跳过）：
    // p 为可选参数（shape 无 minCount）——缺席过参数校验后在模板实例化处拒绝
    let ds2 = MemoryDataset::new(1);
    let executor2 = ActionExecutor::new(full_registry());
    let mut unbound = Params::new();
    unbound.insert("s", iri_t(&format!("{EX}n1")));
    unbound.insert("v", int_lit(42));
    unbound.insert("g", iri_t(&format!("{EX}g1")));
    // 缺 p 参数 → 模板谓语变量 ?p 未绑定
    let err = executor2
        .submit(&ds2, &nn(AT_TPL_INSERT), &unbound, &cx_with_user())
        .expect_err("缺参数应 fail-closed");
    match err {
        ActionError::TemplateUnbound { var } => assert_eq!(var, "p"),
        other => panic!("应为 TemplateUnbound: {other:?}"),
    }
    assert!(default_quads(&ds2).is_empty(), "未绑定零数据写入");
    assert!(graph_quads(&ds2, &nn(&format!("{EX}g1"))).is_empty());
    assert!(audit_quads(&ds2).is_empty(), "未绑定零审计残留");
}

// ---------------------------------------------------------------------------
// ACT-007 审计 quoted triple before/after 逐字（含 NoOp 分支）
// ---------------------------------------------------------------------------

// 覆盖:ACT-007——审计字段逐字锁：头部七元组（type/actionType/actionTypeVersion/
// tenant/submittedBy/submittedAt/status）+ param quoted triple（谓语=path IRI）+
// before/after quoted triple（Term::Triple 逐字）+ NoOp 分支（status=NoOp、零
// edit/before 条目、参数照记）
#[test]
fn act007_audit_quoted_triples_verbatim() {
    let ds = MemoryDataset::new(1);
    seed(&ds, &[wc_quad(CH12, 4800)]);
    let executor = ActionExecutor::new(full_registry());

    let mut params = Params::new();
    params.insert("chapter", iri_t(CH12));
    params.insert("oldValue", int_lit(4800));
    params.insert("newValue", int_lit(5012));
    let receipt = executor
        .submit(&ds, &nn(AT_UPSERT), &params, &cx_with_user())
        .expect("提交成功");

    let exec = Term::NamedNode(receipt.exec_id.clone());
    let g = Some(nn(vocab::AUDIT_GRAPH));
    let aq = audit_quads(&ds);
    assert_eq!(aq.len(), 12, "7 头部 + 3 参数 + 1 before + 1 edit");

    // 头部逐字
    let p = |local: &str| vocab::rena(local);
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: nn(RDF_TYPE),
        o: Term::NamedNode(p(vocab::T_ACTION_EXECUTION))
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_ACTION_TYPE),
        o: iri_t(AT_UPSERT)
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_ACTION_TYPE_VERSION),
        o: int_lit(3)
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_TENANT),
        o: int_lit(1)
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_SUBMITTED_BY),
        o: iri_t(USER)
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_STATUS),
        o: Term::NamedNode(vocab::rena(vocab::STATUS_COMMITTED))
    }));
    // submittedAt：xsd:dateTime 字面量（词法 Z 结尾——now_utc 规范形）
    let submitted_at = aq
        .iter()
        .find(|q| q.p == p(vocab::P_SUBMITTED_AT))
        .expect("submittedAt 应存在");
    match &submitted_at.o {
        Term::Literal(l) => {
            assert_eq!(
                l.datatype.as_ref().map(|d| d.0.as_str()),
                Some(&*format!("{XSD}dateTime"))
            );
            assert!(l.lexical.ends_with('Z'), "UTC 规范形: {}", l.lexical);
        }
        other => panic!("submittedAt 应为字面量: {other:?}"),
    }

    // 参数 quoted triple 逐字：<< exec path value >>（谓语 = 参数声明的 sh:path IRI）
    let param_qt =
        |path: &str, v: Term| Term::Triple(Arc::new(TripleTerm::new(exec.clone(), nn(path), v)));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_PARAM),
        o: param_qt(&format!("{EX}chapter"), iri_t(CH12))
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_PARAM),
        o: param_qt(&format!("{NOVEL}oldValue"), int_lit(4800))
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_PARAM),
        o: param_qt(&format!("{NOVEL}newValue"), int_lit(5012))
    }));

    // before/after quoted triple 逐字（Delete 捕获的 before 值 + Insert 的 after 值）
    let edit_qt = |ch: &str, v: i64| {
        Term::Triple(Arc::new(TripleTerm::new(
            iri_t(ch),
            nn(&format!("{NOVEL}wordCount")),
            int_lit(v),
        )))
    };
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_BEFORE),
        o: edit_qt(CH12, 4800)
    }));
    assert!(aq.contains(&Quad {
        g: g.clone(),
        s: exec.clone(),
        p: p(vocab::P_EDIT),
        o: edit_qt(CH12, 5012)
    }));
    // 审计全量落命名图（g 恒 audit）
    assert!(aq.iter().all(|q| q.g == g));

    // NoOp 分支：空编辑集 → status=NoOp 合法提交；参数照记、零 edit/before
    let receipt2 = executor
        .submit(&ds, &nn(AT_NOOP), &Params::new(), &cx_with_user())
        .expect("NoOp 应合法提交");
    assert_eq!(receipt2.status, ExecStatus::NoOp);
    assert_eq!(receipt2.edits_applied, 0);
    let exec2 = Term::NamedNode(receipt2.exec_id.clone());
    let aq2: Vec<Quad> = audit_quads(&ds)
        .into_iter()
        .filter(|q| q.s == exec2)
        .collect();
    assert_eq!(
        aq2.len(),
        8,
        "无参数无编辑：头部 7 条 + 1 functionVersion（批 CE：AT_NOOP 为函数路径）"
    );
    assert!(aq2.contains(&Quad {
        g: g.clone(),
        s: exec2.clone(),
        p: p(vocab::P_STATUS),
        o: Term::NamedNode(vocab::rena(vocab::STATUS_NO_OP))
    }));
    assert!(
        !aq2.iter()
            .any(|q| q.p == p(vocab::P_EDIT) || q.p == p(vocab::P_BEFORE)),
        "NoOp 零 edit/before 条目"
    );
}

// ---------------------------------------------------------------------------
// ACT-008 非法 quad 拒绝（literal 主语）
// ---------------------------------------------------------------------------

// 覆盖:ACT-008——literal 主语编辑 → ActionError::IllegalEdit（不静默丢弃——
// 对齐深查 §6.1/Jena 静默 drop 对比）+ 零数据 + 零审计
#[test]
fn act008_illegal_quad_rejected() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(full_registry());

    let err = executor
        .submit(&ds, &nn(AT_ILLEGAL), &Params::new(), &cx_with_user())
        .expect_err("literal 主语应拒绝");
    assert!(matches!(err, ActionError::IllegalEdit(_)), "{err:?}");
    assert!(default_quads(&ds).is_empty(), "零数据残留");
    assert!(audit_quads(&ds).is_empty(), "零审计残留");
}

// ---------------------------------------------------------------------------
// ACT-009 编辑集上限（413 语义）
// ---------------------------------------------------------------------------

// 覆盖:ACT-009——MAX_EDIT_SET+1 条编辑 → ActionError::EditSetTooLarge{size,cap}
// （HTTP 层 413 语义钉版）+ 应用前拒绝（零数据零审计）
#[test]
fn act009_edit_set_cap() {
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(full_registry());

    let err = executor
        .submit(&ds, &nn(AT_HUGE), &Params::new(), &cx_with_user())
        .expect_err("超限应拒绝");
    match err {
        ActionError::EditSetTooLarge { size, cap } => {
            assert_eq!(size, MAX_EDIT_SET + 1);
            assert_eq!(cap, MAX_EDIT_SET);
        }
        other => panic!("应为 EditSetTooLarge: {other:?}"),
    }
    assert!(default_quads(&ds).is_empty(), "超限零数据写入");
    assert!(audit_quads(&ds).is_empty(), "超限零审计残留");
}

// ---------------------------------------------------------------------------
// ACT-010 失败原子性（准则失败/函数 Err → 数据零残留 + 无审计残留）
// ---------------------------------------------------------------------------

// 覆盖:ACT-010——(a) 准则失败：写函数产出零落库；(b) 函数 Err：整体回滚。
// 双面断言默认图与审计图均零残留（WriteTx drop 不 commit = 回滚，批 A MVCC 先例）
#[test]
fn act010_failure_atomicity() {
    // (a) 准则失败：章节不存在 → 写函数的 2 条 insert 零落库 + 零审计
    let ds = MemoryDataset::new(1);
    let executor = ActionExecutor::new(full_registry());
    let mut params = Params::new();
    params.insert("chapterId", int_lit(12));
    let err = executor
        .submit(&ds, &nn(AT_WRITE), &params, &cx_with_user())
        .expect_err("准则失败应回滚");
    assert!(matches!(err, ActionError::CriteriaFailed { .. }), "{err:?}");
    assert!(default_quads(&ds).is_empty(), "准则失败数据零残留");
    assert!(audit_quads(&ds).is_empty(), "准则失败审计零残留");

    // (b) 函数 Err：任何已生成编辑不落库 + 零审计
    let ds2 = MemoryDataset::new(1);
    let executor2 = ActionExecutor::new(full_registry());
    let err = executor2
        .submit(&ds2, &nn(AT_ERR), &Params::new(), &cx_with_user())
        .expect_err("函数 Err 应回滚");
    assert!(matches!(err, ActionError::Sparql(_)), "{err:?}");
    assert!(default_quads(&ds2).is_empty(), "函数 Err 数据零残留");
    assert!(audit_quads(&ds2).is_empty(), "函数 Err 审计零残留");
}

// ---------------------------------------------------------------------------
// ACT-011 注册覆盖 warn 行为锁
// ---------------------------------------------------------------------------

// 覆盖:ACT-011——同 IRI 后注册覆盖先注册 + warn（对齐 Jena FunctionRegistry put
// 覆盖语义）：函数面（查询返回新版本 + override_warnings 登记）+ ActionType 面
// （重定义 v1→v2 同语义）
#[test]
fn act011_register_override_warn() {
    let reg = ActionRegistry::new();

    // 函数面
    reg.register_function(Arc::new(VersionedFn {
        iri: "https://ex.dev/fn/dual",
        version: 1,
    }));
    assert_eq!(
        reg.function("https://ex.dev/fn/dual").unwrap().version(),
        1,
        "首注册应可查"
    );
    assert!(reg.override_warnings().is_empty(), "首注册无告警");
    reg.register_function(Arc::new(VersionedFn {
        iri: "https://ex.dev/fn/dual",
        version: 2,
    }));
    let f = reg.function("https://ex.dev/fn/dual").expect("覆盖后可查");
    assert_eq!(f.version(), 2, "后注册覆盖先注册");
    let warns = reg.override_warnings();
    assert_eq!(warns.len(), 1, "覆盖应登记 warn");
    assert!(
        warns[0].contains("https://ex.dev/fn/dual") && warns[0].contains("v1 → v2"),
        "warn 应含 IRI 与版本变迁: {}",
        warns[0]
    );

    // ActionType 面（同语义：重定义 v1 → v2）
    let quads = parse_turtle(DOC_NOOP);
    reg.register_action_type_from_quads(&quads, &nn(AT_NOOP))
        .expect("v1 注册");
    assert_eq!(reg.action_type(AT_NOOP).unwrap().version, 1);
    let quads_v2 = parse_turtle(&DOC_NOOP.replace("rena:version 1 ;", "rena:version 2 ;"));
    reg.register_action_type_from_quads(&quads_v2, &nn(AT_NOOP))
        .expect("v2 注册");
    assert_eq!(reg.action_type(AT_NOOP).unwrap().version, 2, "后注册覆盖");
    let warns = reg.override_warnings();
    assert_eq!(warns.len(), 2, "函数 + ActionType 各一条");
    assert!(warns[1].contains(AT_NOOP), "ActionType 覆盖告警含 IRI");
}

// ---------------------------------------------------------------------------
// ACT-012 批 AP（ADR-AP1）枚举面行为锁
// ---------------------------------------------------------------------------

// 覆盖:ACT-012——枚举面（批 AO 降级裁决 #1 归口清偿）：注册三个 ActionType
// 后 action_types() 按 IRI 字典序稳定返回（与注册序无关）+ 覆盖注册后枚举
// 反映新版本（Arc 同源缓存）+ function_iris() 同型字典序。
#[test]
fn act012_registry_enumeration() {
    let reg = ActionRegistry::new();

    // 乱序注册三个类型（DOC_NOOP 换 IRI 复用——Noop 形态最小）
    let quads = parse_turtle(DOC_NOOP);
    for iri in [
        "https://ex.dev/action/Zeta",
        "https://ex.dev/action/Alpha",
        "https://ex.dev/action/Mid",
    ] {
        let q: Vec<Quad> = quads
            .iter()
            .map(|q| {
                let mut q = q.clone();
                if q.s == iri_t(AT_NOOP) {
                    q.s = iri_t(iri);
                }
                q
            })
            .collect();
        reg.register_action_type_from_quads(&q, &nn(iri))
            .unwrap_or_else(|e| panic!("注册 {iri} 应成功: {e:?}"));
    }
    // 函数面乱序注册两个
    reg.register_function(Arc::new(VersionedFn {
        iri: "https://ex.dev/fn/zeta",
        version: 1,
    }));
    reg.register_function(Arc::new(VersionedFn {
        iri: "https://ex.dev/fn/alpha",
        version: 1,
    }));

    // 枚举：字典序稳定（与注册序 Zeta→Alpha→Mid 相反）
    let types = reg.action_types();
    let iris: Vec<&str> = types.iter().map(|t| t.iri.0.as_str()).collect();
    assert_eq!(
        iris,
        vec![
            "https://ex.dev/action/Alpha",
            "https://ex.dev/action/Mid",
            "https://ex.dev/action/Zeta",
        ],
        "action_types() 按 IRI 字典序"
    );
    let fns = reg.function_iris();
    assert_eq!(
        fns,
        vec!["https://ex.dev/fn/alpha", "https://ex.dev/fn/zeta"],
        "function_iris() 按字典序"
    );

    // 覆盖注册（Zeta v1 → v2）后枚举反映新版本——运行期注册面自此对
    // 列表/短路径解析可见（批 AO 快照缺口语义消解，ADR-AP1）
    let quads_v2: Vec<Quad> = quads
        .iter()
        .map(|q| {
            let mut q = q.clone();
            if q.s == iri_t(AT_NOOP) {
                q.s = iri_t("https://ex.dev/action/Zeta");
            }
            if q.p == vocab::rena(vocab::P_VERSION) {
                q.o = int_lit(2);
            }
            q
        })
        .collect();
    reg.register_action_type_from_quads(&quads_v2, &nn("https://ex.dev/action/Zeta"))
        .expect("覆盖注册");
    let types = reg.action_types();
    assert_eq!(types.len(), 3, "覆盖不扩容（同 IRI）");
    let zeta = types
        .iter()
        .find(|t| t.iri.0 == "https://ex.dev/action/Zeta")
        .expect("Zeta 在枚举中");
    assert_eq!(zeta.version, 2, "枚举反映覆盖后的新版本");
}
