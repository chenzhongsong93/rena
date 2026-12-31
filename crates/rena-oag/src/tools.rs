//! 批 AP（ADR-AP2）：OAG tools 注册表——三层工具的 RDF 定义解析 + 注册表。
//!
//! 设计圣经：深查 03 §4.6（工具注册表的字节形态——RDF 谓词族）+ 论证 3
//! （三层机制：data = SPARQL 模板 / logic = rena-action ActionFunction /
//! action = rena-action ActionType）。
//!
//! ## 注册表形态（ADR-AP2 钉版）
//!
//! 注册表 = **普通 RDF quads**（装载即注册：Turtle 文件 → quads → 编译校验 →
//! 内存注册表；v2 与深查 §4.6「注册表是普通 RDF dataset、变更走业务事务 +
//! SHACL 校验」的差距——运行期事务化变更/SHACL 契约校验归 v3，台账在册）。
//! 一个三层工具的字节账（谓词族照 §4.6 逐字）：
//!
//! ```turtle
//! :SearchGraphTool a oag:DataTool ;
//!     oag:name "search_graph" ;
//!     oag:description "自然语言检索图谱" ;
//!     oag:sparql "SELECT ?node WHERE { ?n <p> $query }" ;
//!     oag:param [ oag:pname "query" ; oag:ptype xsd:string ; oag:required true ] ;
//!     oag:param [ oag:pname "limit" ; oag:ptype xsd:integer ; oag:default 50 ] ;
//!     oag:auditLevel oag:calls .
//! :ApplyFixTool a oag:ActionTool ;
//!     oag:name "apply_fix" ; oag:actionTypeIri <...ActionType IRI> .
//! :ScoreTool a oag:LogicTool ;
//!     oag:name "score" ; oag:functionIri <...ActionFunction IRI> .
//! ```
//!
//! ## 编译期校验（fail-closed——任一失败整体拒，装载即拒）
//!
//! 1. 类型声明三选一互斥（DataTool/LogicTool/ActionTool 双声明 → 拒）；
//! 2. `oag:name` 恰一条字符串字面量（注册表主键 = 工具名；跨工具重名且
//!    IRI 不同 → 拒——调用端点歧义面 fail-closed）；
//! 3. `oag:auditLevel` ∈ {oag:off, oag:calls, oag:full}（缺省 = calls，
//!    论证 4；**full 档 v3 预留注册期拒绝**——防静默错档，ADR-AP3）；
//! 4. DataTool：`oag:sparql` 恰一条 + **预解析为合法 SELECT**（CONSTRUCT/
//!    ASK 等不静默按 WHERE 执行——批 J 深审 M-2 同口径）+ 模板 `$占位符`
//!    全部须为已声明参数名（`$未声明` = 拼写错位装载期暴露）；参数节点
//!    `oag:pname` 恰一条 + 参数名查重；
//! 5. LogicTool：`oag:functionIri | oag:sparql` **恰一声明**（批 BX
//!    ADR-BX3——双声明/零声明均拒绝 fail-closed）：`oag:sparql` 声明 =
//!    查询面 logic tool（SELECT/CONSTRUCT/ASK 三形态预校验 + `$占位符`
//!    ⊆ 声明参数——DataTool 同款）；`oag:functionIri` 声明 = rena-action
//!    ActionFunction 引用（写面委托 v3，调用期 400 指认）；ActionTool：
//!    `oag:actionTypeIri` 恰一条 IRI（注册表侧只记引用——与进程内
//!    ActionRegistry 的对账在调用期二次检查，深查 §6.3-7 口径）。
//!
//! ## 参数替换安全裁决（ADR-AP2 台账落档）
//!
//! DataTool 调用 = `$paramName` **文本占位替换**：值先经 JSON→Term（与批 AO
//! action 端点同源映射），再经 `term_to_sparql_lexical` 词法化拼接——
//! - 字面量：ECHAR/UCHAR 全转义（`"`/`\`/换行/控制字符）——**结构上不可能
//!   逃逸引号**，含引号/分号/花括号的参数值只能构成一个完整字面量；
//! - IRI：SPARQL IRIREF 无转义机制（语法面 `[^\x00-\x20<>"{}|^\`\\]`）——
//!   含禁字符值 **fail-closed 400 拒绝**（不转义不静默截断）；
//! - 替换后整体再过 parse（占位符落非 term 位〔谓语位/关键字位〕→ 解析失败
//!   400 fail-closed）——「模板变量仅限 term 位」由语法闭合性保证，不做
//!   AST 级位校验（v2 简化）。
//!
//! 已知限：占位符出现在模板字符串字面量内部 → 替换后解析失败 400（fail-
//! closed 非注入面，台账登记）；逐参数 SHACL 级类型校验（oag:ptype）v2 不做
//! ——ptype 为发现端点元数据面，归 v3。

use crate::audit::AuditLevel;
use crate::vocab;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::parser::parse_query;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// rdf:type 谓词（rena-shacl rdf_nn 同串裸钉——不引 rena-shacl 直接依赖）
const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
/// xsd:boolean IRI（oag:required 值判定）
const XSD_BOOLEAN: &str = "http://www.w3.org/2001/XMLSchema#boolean";

/// DataTool 参数描述（深查 §4.6 oag:param 列表项）
#[derive(Debug, Clone, PartialEq)]
pub struct OagToolParam {
    /// 参数名（`$pname` 占位符对应名）
    pub pname: String,
    /// 参数类型（xsd datatype IRI；v2 元数据面——值校验不做，ADR-AP2）
    pub ptype: Option<NamedNode>,
    /// 必填（缺省 false）
    pub required: bool,
    /// 缺省值（调用方缺参兜底）
    pub default: Option<Literal>,
}

/// 三层工具形态（论证 3：data/logic/action 各用各的标准机制）
#[derive(Debug, Clone, PartialEq)]
pub enum OagToolKind {
    /// SPARQL SELECT 模板（$占位替换——见模块注释安全裁决）
    Data {
        /// 模板文本（预解析为合法 SELECT——编译期已验）
        sparql: String,
        /// 参数声明列表（文档序）
        params: Vec<OagToolParam>,
    },
    /// rena-action ActionFunction 引用（IRI——写面委托 v3，调用期 400 指认）
    /// 或查询面 SPARQL 模板——批 BX（ADR-BX3）**恰一声明**（编译期校验）：
    /// - `function_iri = Some`：rena-action Function 注册表主键（既有形态，
    ///   行为不变——仍 400，文案更新指认 oag:sparql 替代面）；
    /// - `sparql = Some`：SELECT/CONSTRUCT/ASK 三形态模板（$占位替换——
    ///   DataTool 同款安全裁决，参数注入三道防线单源复用）。
    ///
    /// `params`：oag:param 声明列表（sparql 形态消费；functionIri 形态
    /// 恒空——运行期 required/default 合并与 DataTool 单源复用所需）
    Logic {
        function_iri: Option<NamedNode>,
        sparql: Option<String>,
        params: Vec<OagToolParam>,
    },
    /// rena-action ActionType 引用（IRI——fuseki 调用端点委托 action 管线）
    Action { action_type_iri: NamedNode },
}

/// 编译后 OAG 工具定义
#[derive(Debug, Clone, PartialEq)]
pub struct OagTool {
    /// 工具定义节点 IRI
    pub iri: NamedNode,
    /// 工具名（oag:name——注册表主键 + 调用端点路径段）
    pub name: String,
    /// 描述（oag:description——发现端点呈现）
    pub description: Option<String>,
    /// 审计档位（缺省 Calls）
    pub audit_level: AuditLevel,
    /// 是否显式声明为视角安全（oag:perspectiveSafe true；缺省 false fail-closed）
    pub perspective_safe: bool,
    /// 三层形态
    pub kind: OagToolKind,
}

impl OagTool {
    /// 工具层名（发现端点 JSON "type" 字段 / 审计 oag:toolType 同值）
    pub fn type_name(&self) -> &'static str {
        match &self.kind {
            OagToolKind::Data { .. } => "data",
            OagToolKind::Logic { .. } => "logic",
            OagToolKind::Action { .. } => "action",
        }
    }
}

/// OAG 工具注册表（name → 编译产物；RwLock + Arc 共享——ActionRegistry 同型）
pub struct OagToolRegistry {
    tools: RwLock<HashMap<String, Arc<OagTool>>>,
}

/// 节点在 quads 中的全部宾语（谓语过滤——rena-action action_type.rs 同型）
fn objects<'a>(quads: &'a [Quad], s: &Term, p: &NamedNode) -> Vec<&'a Term> {
    quads
        .iter()
        .filter(|q| q.s == *s && q.p == *p)
        .map(|q| &q.o)
        .collect()
}

/// 字符串字面量词法提取（simple/xsd:string 两形态——RDF 1.1 同一 term）
fn string_literal(t: &Term) -> Option<&str> {
    let Term::Literal(l) = t else {
        return None;
    };
    match &l.datatype {
        None => Some(&l.lexical),
        Some(dt) if dt.0 == rena_rdf::term::XSD_STRING => Some(&l.lexical),
        _ => None,
    }
}

/// xsd:boolean 字面量解析（true/false 词法）
fn boolean_literal(t: &Term) -> Option<bool> {
    let Term::Literal(l) = t else {
        return None;
    };
    let is_bool_dt = l.datatype.as_ref().is_some_and(|d| d.0 == XSD_BOOLEAN);
    if !is_bool_dt || l.lang.is_some() {
        return None;
    }
    match l.lexical.as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// SELECT 模板预解析校验（批 N 深审 M-2 同口径：形态不静默按 WHERE 执行）。
/// **DataTool 专用——批 BX 零退化红线：本函数逐字不动**（LogicTool 三形态
/// 走 validate_query_form）。
fn validate_select(text: &str) -> Result<(), String> {
    let q = parse_query(text).map_err(|e| format!("oag:sparql 解析失败: {e}"))?;
    let alg = algebra::translate(&q).map_err(|e| format!("oag:sparql 翻译失败: {e}"))?;
    if !matches!(alg.form, QueryForm::Select { .. }) {
        return Err("oag:sparql 必须 SELECT 形态（DataTool = 查询模板）".into());
    }
    Ok(())
}

/// 查询模板形态预校验 + 判别（批 BX ADR-BX3：LogicTool oag:sparql 消费）：
/// parse 后判别查询形态——SELECT/CONSTRUCT/ASK 过（返回形态供调用方分派），
/// DESCRIBE / UPDATE / 其他拒（fail-closed 不静默按 WHERE 执行——批 N 深审
/// M-2 同口径；UPDATE 文本在 parse_query 面 `Unsupported` 拒）。
pub fn validate_query_form(text: &str) -> Result<rena_sparql::ast::QueryForm, String> {
    let q = parse_query(text).map_err(|e| format!("oag:sparql 解析失败: {e}"))?;
    match &q.form {
        rena_sparql::ast::QueryForm::Select { .. }
        | rena_sparql::ast::QueryForm::Construct { .. }
        | rena_sparql::ast::QueryForm::Ask => Ok(q.form),
        rena_sparql::ast::QueryForm::Describe { .. } => Err(
            "LogicTool oag:sparql 须 SELECT|CONSTRUCT|ASK 形态（DESCRIBE 拒——模板形态面收窄）"
                .into(),
        ),
    }
}

/// oag:param 参数节点列表解析（DataTool 与查询面 LogicTool 单源——批 BX
/// ADR-BX3 复用既有校验：节点形态/pname 恰一条/查重/ptype·required·default
/// 至多一条）
fn parse_tool_params(quads: &[Quad], subject: &Term) -> Result<Vec<OagToolParam>, String> {
    let p_param = vocab::oag(vocab::P_PARAM);
    let p_pname = vocab::oag(vocab::P_PNAME);
    let p_ptype = vocab::oag(vocab::P_PTYPE);
    let p_required = vocab::oag(vocab::P_REQUIRED);
    let p_default = vocab::oag(vocab::P_DEFAULT);
    let mut params: Vec<OagToolParam> = Vec::new();
    let mut seen_pnames: HashSet<String> = HashSet::new();
    for pn in objects(quads, subject, &p_param) {
        if !matches!(pn, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(format!("oag:param 必须节点: {pn:?}"));
        }
        let pnames = objects(quads, pn, &p_pname);
        if pnames.len() != 1 {
            return Err(format!(
                "oag:param 节点必须恰一条 oag:pname（实得 {} 条）",
                pnames.len()
            ));
        }
        let pname = string_literal(pnames[0])
            .ok_or_else(|| format!("oag:pname 必须字符串字面量: {:?}", pnames[0]))?
            .to_string();
        if !seen_pnames.insert(pname.clone()) {
            return Err(format!("参数名重复: {pname}"));
        }
        let ptypes = objects(quads, pn, &p_ptype);
        if ptypes.len() > 1 {
            return Err(format!("参数 {pname} 的 oag:ptype 至多一条"));
        }
        let ptype = match ptypes.first() {
            Some(Term::NamedNode(n)) => Some(n.clone()),
            Some(other) => return Err(format!("参数 {pname} 的 oag:ptype 必须 IRI: {other:?}")),
            None => None,
        };
        let requireds = objects(quads, pn, &p_required);
        if requireds.len() > 1 {
            return Err(format!("参数 {pname} 的 oag:required 至多一条"));
        }
        let required = match requireds.first() {
            Some(t) => boolean_literal(t).ok_or_else(|| {
                format!("参数 {pname} 的 oag:required 必须 xsd:boolean 字面量: {t:?}")
            })?,
            None => false,
        };
        let defaults = objects(quads, pn, &p_default);
        if defaults.len() > 1 {
            return Err(format!("参数 {pname} 的 oag:default 至多一条"));
        }
        let default = match defaults.first() {
            Some(Term::Literal(l)) => Some(l.clone()),
            Some(other) => {
                return Err(format!("参数 {pname} 的 oag:default 必须字面量: {other:?}"))
            }
            None => None,
        };
        params.push(OagToolParam {
            pname,
            ptype,
            required,
            default,
        });
    }
    Ok(params)
}

/// 模板占位符 ⊆ 已声明参数名（拼写错位装载期暴露——DataTool/LogicTool 单源）
fn check_placeholders(sparql: &str, params: &[OagToolParam]) -> Result<(), String> {
    let declared: HashSet<&str> = params.iter().map(|p| p.pname.as_str()).collect();
    for ph in scan_placeholders(sparql) {
        if !declared.contains(ph.as_str()) {
            return Err(format!(
                "模板占位符 ${ph} 未声明为 oag:param（ pname 拼写错位？）"
            ));
        }
    }
    Ok(())
}

/// 模板 `$name` 占位符扫描（贪量标识符——`$queryVector` 不被 `$query`
/// 前缀截断；`$` 后非标识符首字符 = 字面 `$` 不动）
fn scan_placeholders(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            out.push(text[start..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

/// 单个工具定义解析 + 编译（任一校验失败 → Err 拒绝注册）
fn parse_tool(quads: &[Quad], iri: &NamedNode) -> Result<OagTool, String> {
    let subject = Term::NamedNode(iri.clone());
    let ctx = |msg: String| format!("工具 {} 定义非法: {msg}", iri.0);

    // 1. 类型声明三选一互斥
    let t_data = Term::NamedNode(vocab::oag(vocab::T_DATA_TOOL));
    let t_logic = Term::NamedNode(vocab::oag(vocab::T_LOGIC_TOOL));
    let t_action = Term::NamedNode(vocab::oag(vocab::T_ACTION_TOOL));
    let types: Vec<&Term> = objects(quads, &subject, &NamedNode::new(RDF_TYPE))
        .into_iter()
        .filter(|t| **t == t_data || **t == t_logic || **t == t_action)
        .collect();
    if types.len() != 1 {
        return Err(ctx(format!(
            "类型声明须三选一互斥（oag:DataTool/oag:LogicTool/oag:ActionTool）——实得 {} 条",
            types.len()
        )));
    }

    // 2. name：恰一条字符串字面量
    let names = objects(quads, &subject, &vocab::oag(vocab::P_NAME));
    if names.len() != 1 {
        return Err(ctx(format!(
            "oag:name 必须恰一条（实得 {} 条）",
            names.len()
        )));
    }
    let name = string_literal(names[0])
        .ok_or_else(|| ctx(format!("oag:name 必须字符串字面量: {:?}", names[0])))?
        .to_string();
    if name.is_empty() {
        return Err(ctx("oag:name 不可为空串".into()));
    }

    // description：可缺省；至多一条字符串字面量
    let descs = objects(quads, &subject, &vocab::oag(vocab::P_DESCRIPTION));
    if descs.len() > 1 {
        return Err(ctx("oag:description 至多一条".into()));
    }
    let description = match descs.first() {
        Some(t) => Some(
            string_literal(t)
                .ok_or_else(|| ctx(format!("oag:description 必须字符串字面量: {t:?}")))?
                .to_string(),
        ),
        None => None,
    };

    // 3. auditLevel：缺省 Calls；oag:off/oag:calls/oag:full 之外拒绝；
    //    full = v3 预留注册期拒绝（防静默错档，ADR-AP3）
    let levels = objects(quads, &subject, &vocab::oag(vocab::P_AUDIT_LEVEL));
    if levels.len() > 1 {
        return Err(ctx("oag:auditLevel 至多一条".into()));
    }
    let audit_level = match levels.first() {
        None => AuditLevel::Calls,
        Some(Term::NamedNode(n)) => {
            let level = AuditLevel::from_oag_iri(n).ok_or_else(|| {
                ctx(format!(
                    "oag:auditLevel 非法（仅 oag:off|oag:calls|oag:full）: {}",
                    n.0
                ))
            })?;
            if level == AuditLevel::Full {
                return Err(ctx(
                    "oag:auditLevel oag:full 归 v3（保真参数/返回值档）——注册期拒绝防静默错档"
                        .into(),
                ));
            }
            level
        }
        Some(other) => {
            return Err(ctx(format!(
                "oag:auditLevel 必须 IRI（oag:off|oag:calls|oag:full）: {other:?}"
            )))
        }
    };

    let p_perspective_safe = vocab::oag(vocab::P_PERSPECTIVE_SAFE);
    let perspective_safes = objects(quads, &subject, &p_perspective_safe);
    if perspective_safes.len() > 1 {
        return Err(ctx("oag:perspectiveSafe 至多一条".into()));
    }
    let perspective_safe = match perspective_safes.first() {
        Some(t) => boolean_literal(t).ok_or_else(|| {
            ctx(format!(
                "oag:perspectiveSafe 必须 xsd:boolean 字面量: {t:?}"
            ))
        })?,
        None => false,
    };

    // 4/5. 三层形态分支
    let p_sparql = vocab::oag(vocab::P_SPARQL);
    let p_function = vocab::oag(vocab::P_FUNCTION_IRI);
    let p_action_type = vocab::oag(vocab::P_ACTION_TYPE_IRI);
    let kind = if *types[0] == t_data {
        // DataTool：sparql 模板 + param 列表
        let sparqls = objects(quads, &subject, &p_sparql);
        if sparqls.len() != 1 {
            return Err(ctx(format!(
                "DataTool oag:sparql 必须恰一条（实得 {} 条）",
                sparqls.len()
            )));
        }
        let sparql = string_literal(sparqls[0])
            .ok_or_else(|| ctx(format!("oag:sparql 必须字符串字面量: {:?}", sparqls[0])))?
            .to_string();
        validate_select(&sparql).map_err(ctx)?;

        let params = parse_tool_params(quads, &subject).map_err(ctx)?;

        // 模板占位符 ⊆ 已声明参数名（拼写错位装载期暴露）
        check_placeholders(&sparql, &params).map_err(ctx)?;
        OagToolKind::Data { sparql, params }
    } else if *types[0] == t_logic {
        // 批 BX（ADR-BX3）：functionIri / sparql 恰一声明（双/零 → 拒）
        let fns = objects(quads, &subject, &p_function);
        if fns.len() > 1 {
            return Err(ctx(format!(
                "LogicTool oag:functionIri 至多一条（实得 {} 条）",
                fns.len()
            )));
        }
        let function_iri = match fns.first() {
            Some(Term::NamedNode(n)) => Some(n.clone()),
            Some(other) => return Err(ctx(format!("oag:functionIri 必须 IRI: {other:?}"))),
            None => None,
        };
        let sparqls = objects(quads, &subject, &p_sparql);
        if sparqls.len() > 1 {
            return Err(ctx(format!(
                "LogicTool oag:sparql 至多一条（实得 {} 条）",
                sparqls.len()
            )));
        }
        let sparql = match sparqls.first() {
            Some(t) => Some(
                string_literal(t)
                    .ok_or_else(|| ctx(format!("oag:sparql 必须字符串字面量: {t:?}")))?
                    .to_string(),
            ),
            None => None,
        };
        match (&function_iri, &sparql) {
            (Some(_), Some(_)) => {
                return Err(ctx(
                    "LogicTool 须恰一声明 oag:functionIri 或 oag:sparql（双声明拒绝——查询面与写面委托不可混）"
                        .into(),
                ))
            }
            (None, None) => {
                return Err(ctx(
                    "LogicTool 须恰一声明 oag:functionIri 或 oag:sparql（零声明拒绝）".into(),
                ))
            }
            _ => {}
        }
        // 查询面（oag:sparql）：三形态预校验 + 占位符 ⊆ 声明参数（DataTool 同款）
        let params = if sparql.is_some() {
            let params = parse_tool_params(quads, &subject).map_err(ctx)?;
            check_placeholders(sparql.as_deref().unwrap(), &params).map_err(ctx)?;
            validate_query_form(sparql.as_deref().unwrap()).map_err(ctx)?;
            params
        } else {
            Vec::new()
        };
        OagToolKind::Logic {
            function_iri,
            sparql,
            params,
        }
    } else {
        let ats = objects(quads, &subject, &p_action_type);
        if ats.len() != 1 {
            return Err(ctx(format!(
                "ActionTool oag:actionTypeIri 必须恰一条（实得 {} 条）",
                ats.len()
            )));
        }
        let Term::NamedNode(action_type_iri) = ats[0] else {
            return Err(ctx(format!("oag:actionTypeIri 必须 IRI: {:?}", ats[0])));
        };
        OagToolKind::Action {
            action_type_iri: action_type_iri.clone(),
        }
    };

    Ok(OagTool {
        iri: iri.clone(),
        name,
        description,
        audit_level,
        perspective_safe,
        kind,
    })
}

impl OagToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: RwLock::new(HashMap::new()),
        }
    }

    /// 从 RDF quads 解析注册全部工具定义（`?t a oag:DataTool|LogicTool|
    /// ActionTool` 主语逐一编译；任一失败 → **整体拒**——装载即拒，CLI
    /// 启动期 fail-fast）。
    pub fn register_from_quads(&self, quads: &[Quad]) -> Result<(), String> {
        // 先全量编译（任一失败零注册——fail-closed 原子性）
        let mut parsed: Vec<OagTool> = Vec::new();
        let classes = [
            Term::NamedNode(vocab::oag(vocab::T_DATA_TOOL)),
            Term::NamedNode(vocab::oag(vocab::T_LOGIC_TOOL)),
            Term::NamedNode(vocab::oag(vocab::T_ACTION_TOOL)),
        ];
        let rdf_type = NamedNode::new(RDF_TYPE);
        let mut seen: HashSet<String> = HashSet::new();
        for q in quads {
            if q.p != rdf_type || !classes.contains(&q.o) {
                continue;
            }
            match &q.s {
                Term::NamedNode(n) => {
                    if seen.insert(n.0.clone()) {
                        parsed.push(parse_tool(quads, n)?);
                    }
                }
                _ => {
                    return Err(format!(
                        "工具定义主语必须 IRI（bnode 工具不可被调用端点寻址）: {:?}",
                        q.s
                    ))
                }
            }
        }
        // 注册（name 主键；同 IRI 重注册覆盖 = 幂等重装载；异 IRI 同名 = 拒）
        let mut tools = self.tools.write().unwrap_or_else(|e| e.into_inner());
        for tool in parsed {
            if let Some(old) = tools.get(&tool.name) {
                if old.iri != tool.iri {
                    return Err(format!(
                        "工具名冲突: \"{}\" 已被 {} 占用（{} 不可复用同名）",
                        tool.name, old.iri.0, tool.iri.0
                    ));
                }
            }
            tools.insert(tool.name.clone(), Arc::new(tool));
        }
        Ok(())
    }

    /// 工具查询（name 主键——调用端点寻址）
    pub fn tool(&self, name: &str) -> Option<Arc<OagTool>> {
        self.tools
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .cloned()
    }

    /// 全量枚举（name 字典序稳定——发现端点消费）
    pub fn tools(&self) -> Vec<Arc<OagTool>> {
        let tools = self.tools.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Arc<OagTool>> = tools.values().cloned().collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// 注册表序列化回 RDF（谓词族与装载面同源互逆——发现端点/导出面消费；
    /// bnode 参数节点确定性标签 `__oagp{tool序}_{param序}`，roundtrip 可重解析）
    pub fn to_quads(&self) -> Vec<Quad> {
        let tools = self.tools();
        let mut out: Vec<Quad> = Vec::new();
        for (ti, tool) in tools.iter().enumerate() {
            let s = Term::NamedNode(tool.iri.clone());
            let t = |p: &str, o: Term| Quad::triple(s.clone(), vocab::oag(p), o);
            let class = match &tool.kind {
                OagToolKind::Data { .. } => vocab::T_DATA_TOOL,
                OagToolKind::Logic { .. } => vocab::T_LOGIC_TOOL,
                OagToolKind::Action { .. } => vocab::T_ACTION_TOOL,
            };
            out.push(Quad::triple(
                s.clone(),
                NamedNode::new(RDF_TYPE),
                Term::NamedNode(vocab::oag(class)),
            ));
            out.push(t(vocab::P_NAME, str_lit(&tool.name)));
            if let Some(d) = &tool.description {
                out.push(t(vocab::P_DESCRIPTION, str_lit(d)));
            }
            out.push(t(
                vocab::P_AUDIT_LEVEL,
                Term::NamedNode(vocab::oag(tool.audit_level.as_str())),
            ));
            if tool.perspective_safe {
                out.push(t(vocab::P_PERSPECTIVE_SAFE, bool_lit(true)));
            }
            match &tool.kind {
                OagToolKind::Data { sparql, params } => {
                    out.push(t(vocab::P_SPARQL, str_lit(sparql)));
                    push_param_quads(&mut out, &t, ti, params);
                }
                OagToolKind::Logic {
                    function_iri,
                    sparql,
                    params,
                } => {
                    // 批 BX（ADR-BX3）：恰一声明——写出对应谓词（roundtrip 互逆）
                    if let Some(f) = function_iri {
                        out.push(t(vocab::P_FUNCTION_IRI, Term::NamedNode(f.clone())));
                    }
                    if let Some(sp) = sparql {
                        out.push(t(vocab::P_SPARQL, str_lit(sp)));
                        push_param_quads(&mut out, &t, ti, params);
                    }
                }
                OagToolKind::Action { action_type_iri } => {
                    out.push(t(
                        vocab::P_ACTION_TYPE_IRI,
                        Term::NamedNode(action_type_iri.clone()),
                    ));
                }
            }
        }
        out
    }
}

impl Default for OagToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Debug（工具计数摘要——RwLock<HashMap> 无 derive 面；测试/日志观测用）
impl std::fmt::Debug for OagToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OagToolRegistry")
            .field("tools", &self.tools().len())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// DataTool 调用期：参数解析 + 安全词法化 + 占位替换
// ---------------------------------------------------------------------------

/// 查询型工具（DataTool / 查询面 LogicTool——批 BX ADR-BX3 同一参数合并
/// 语义单源）参数解析：provided（JSON→Term 已完成）与声明合并——未声明
/// 参数拒（fail-closed 同 action 端点 UnknownParam 口径）、required 缺参且
/// 无 default 拒、缺省可补 default；返回绑定序（provided 序 + default 补位）。
pub fn resolve_data_tool_params(
    tool: &OagTool,
    provided: &[(String, Term)],
) -> Result<Vec<(String, Term)>, String> {
    let params = match &tool.kind {
        OagToolKind::Data { params, .. } => params,
        OagToolKind::Logic { sparql, params, .. } => {
            if sparql.is_none() {
                return Err(format!("工具 {} 非 DataTool（无参数绑定面）", tool.name));
            }
            params
        }
        OagToolKind::Action { .. } => {
            return Err(format!("工具 {} 非 DataTool（无参数绑定面）", tool.name))
        }
    };
    let declared: HashMap<&str, &OagToolParam> =
        params.iter().map(|p| (p.pname.as_str(), p)).collect();
    for (name, _) in provided {
        if !declared.contains_key(name.as_str()) {
            return Err(format!(
                "参数 {name} 未在工具 {} 声明（oag:param）",
                tool.name
            ));
        }
    }
    let mut bound: Vec<(String, Term)> = Vec::new();
    for (name, value) in provided {
        bound.push((name.clone(), value.clone()));
    }
    for p in params {
        if provided.iter().any(|(n, _)| n == &p.pname) {
            continue;
        }
        if let Some(d) = &p.default {
            bound.push((p.pname.clone(), Term::Literal(d.clone())));
        } else if p.required {
            return Err(format!(
                "必填参数 {} 缺失（oag:required true 且无 oag:default）",
                p.pname
            ));
        }
        // 可选无 default 且未提供 → 不绑定（模板若引用 → 替换期 fail-closed）
    }
    Ok(bound)
}

/// Term → SPARQL 词法形态（ADR-AP2 安全裁决——见模块注释）：
/// - 字面量：ECHAR（`\\`/`\"`/`\n`/`\r`/`\t`）+ UCHAR（其余控制字符
///   `\uXXXX`）全转义 + `@lang[--dir]`/`^^<dt>` 后缀；
/// - IRI：`<...>` 包裹，含 IRIREF 禁字符（`<>"{}|^\`\\` 或 ≤ U+0020）→ Err
///   （SPARQL IRIREF 无转义机制，fail-closed 拒绝不静默截断）；
/// - bnode/triple term → Err（JSON 参数面不可达，防御性拒绝）。
pub fn term_to_sparql_lexical(t: &Term) -> Result<String, String> {
    match t {
        Term::NamedNode(n) => {
            check_iri_safe(&n.0)?;
            Ok(format!("<{}>", n.0))
        }
        Term::BlankNode(_) => Err("bnode 参数形态不支持（词法化拒绝）".into()),
        Term::Triple(_) => Err("triple term 参数形态 v2 不支持（词法化拒绝）".into()),
        Term::Literal(l) => {
            let mut out = String::with_capacity(l.lexical.len() + 2);
            out.push('"');
            for c in l.lexical.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '"' => out.push_str("\\\""),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => {
                        out.push_str(&format!("\\u{:04X}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push('"');
            if let Some(lang) = &l.lang {
                if lang.is_empty() || !lang.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return Err(format!("语言标签词法非法（防注入拒绝）: @{lang}"));
                }
                out.push('@');
                out.push_str(lang);
                // RDF 1.2 base direction（批 P @lang--dir 词法——rena-sparql
                // parse_literal 同形态可解析）
                if let Some(dir) = &l.dir {
                    out.push_str("--");
                    out.push_str(dir.as_str());
                }
            } else if let Some(dt) = &l.datatype {
                check_iri_safe(&dt.0)?;
                out.push_str("^^<");
                out.push_str(&dt.0);
                out.push('>');
            }
            Ok(out)
        }
    }
}

/// IRIREF 禁字符检查（SPARQL 1.1 Grammar IRIREF：`[^\x00-\x20<>"{}|^\`\\]`）
fn check_iri_safe(iri: &str) -> Result<(), String> {
    if iri.chars().any(|c| {
        (c as u32) <= 0x20 || matches!(c, '<' | '>' | '"' | '{' | '}' | '|' | '^' | '`' | '\\')
    }) {
        return Err(format!(
            "IRI 含 SPARQL IRIREF 禁字符（防注入 fail-closed 拒绝）: {iri:?}"
        ));
    }
    Ok(())
}

/// DataTool 模板渲染：`$name` 占位替换为绑定值的词法形态（贪量标识符匹配；
/// 占位符无绑定值 → Err——可选参数未提供且无 default 但被模板引用）。
pub fn render_data_tool_query(sparql: &str, bound: &[(String, Term)]) -> Result<String, String> {
    let lookup = |name: &str| bound.iter().find(|(n, _)| n == name).map(|(_, t)| t);
    let b = sparql.as_bytes();
    let mut out = String::with_capacity(sparql.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'$' && i + 1 < b.len() && (b[i + 1].is_ascii_alphabetic() || b[i + 1] == b'_') {
            let start = i + 1;
            let mut j = start;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            let name = &sparql[start..j];
            let term = lookup(name).ok_or_else(|| {
                format!("模板占位符 ${name} 未绑定（参数未提供且无 oag:default）")
            })?;
            out.push_str(&term_to_sparql_lexical(term)?);
            i = j;
        } else {
            out.push(b[i] as char);
            i += 1;
        }
    }
    Ok(out)
}

/// 参数节点序列化（to_quads——DataTool 与查询面 LogicTool 单源；bnode 确定性
/// 标签 `__oagp{tool序}_{param序}`，roundtrip 可重解析）
fn push_param_quads(
    out: &mut Vec<Quad>,
    t: &impl Fn(&str, Term) -> Quad,
    ti: usize,
    params: &[OagToolParam],
) {
    for (pi, p) in params.iter().enumerate() {
        let pn = Term::BlankNode(format!("__oagp{ti}_{pi}"));
        out.push(t(vocab::P_PARAM, pn.clone()));
        out.push(Quad::triple(
            pn.clone(),
            vocab::oag(vocab::P_PNAME),
            str_lit(&p.pname),
        ));
        if let Some(pt) = &p.ptype {
            out.push(Quad::triple(
                pn.clone(),
                vocab::oag(vocab::P_PTYPE),
                Term::NamedNode(pt.clone()),
            ));
        }
        if p.required {
            out.push(Quad::triple(
                pn.clone(),
                vocab::oag(vocab::P_REQUIRED),
                bool_lit(true),
            ));
        }
        if let Some(d) = &p.default {
            out.push(Quad::triple(
                pn.clone(),
                vocab::oag(vocab::P_DEFAULT),
                Term::Literal(d.clone()),
            ));
        }
    }
}

/// 简单字面量构造（to_quads 序列化面）
fn str_lit(s: &str) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

/// xsd:boolean 字面量构造（to_quads 序列化面）
fn bool_lit(v: bool) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_BOOLEAN)),
        lang: None,
        dir: None,
    })
}
