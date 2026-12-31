//! ActionType RDF 解析 + 编译 + 注册表（批 AN，ADR-AN2；深查 01 §4.1 谓词表 / §10.2 编译清单）。
//!
//! Action type **完全用 RDF 表达**（深查核心结论 6：行为建模是数据不是代码——
//! 定义可存库、可审计、LLM 可生成）。谓词表照深查 §4.1：
//!
//! | 组成 | 谓词 | 标准性 |
//! |---|---|---|
//! | 类型声明 | `?at a rena:ActionType` | rena 词表（本 crate vocab 单源） |
//! | 版本 | `?at rena:version "N"^^xsd:integer`（正整数） | rena 词表 |
//! | 目标类 | `?at rena:targetClass ex:C` | rena 词表 |
//! | 参数契约 | `?at rena:parameterShape ?shape`（SHACL NodeShape **直接引用，不内嵌解析**——传给 rena-shacl） | SHACL Core 标准 |
//! | 提交准则 | `?at rena:submissionCriteria ?c . ?c sh:select "..." ; sh:message "..."` | SHACL-SPARQL 标准 |
//! | 写模板 | `?at rena:updateTemplate "SPARQL Update 文本"` | SPARQL 1.1 标准 |
//! | 编程式规则 | `?at rena:functionRule <iri>`（与 updateTemplate 互斥） | rena 词表 |
//!
//! 编译期校验（加载即拒，深查 §10.2 六步裁剪——v2 无 SHACL Rules 分层检查，sh:rule
//! 直接 Unsupported）：
//! 1. `version` 必须正整数字面量；
//! 2. `functionRule` 与 `updateTemplate` 互斥（Palantir Function rule 独占语义，
//!    深查 §2.4.1）；必须恰好一条执行路径；
//! 3. `sh:rule` 声明式规则路径 → **Unsupported fail-closed**（归 rena-owl 统一引擎
//!    后续批；v2 声明式子集用 Update 模板直通——深查 §6.3-3 过渡裁决，ADR-AN2）；
//! 4. `updateTemplate` 预解析（`parse_update_strict`——严格 PName：模板是 RDF
//!    数据承载非冒烟查询面，未声明前缀直接 Parse 拒绝）+ 操作面限化
//!    （InsertData/DeleteData/Modify）；**批 AT**：恰一个 WHERE 非空 Modify →
//!    WHERE 物化路径（`ModifyWhereSpec` + materialize_modify_edits，ADR-AT2），
//!    且模板全部变量 ⊆ 参数集 ∪ WHERE 输出变量集（拼写错误防静默，ADR-AT3）；
//!    其余形态走参数驱动路径（批 AN 限化语义保留）；
//! 5. `submissionCriteria` 的 `sh:select` 预解析 + 形态必须 SELECT；
//! 6. `parameterShape` 子图闭包可解析为 `ShapesGraph`（良构 fail-fast）。

use crate::error::ActionError;
use crate::function::ActionFunction;
use crate::simulation_facet::{parse_simulation_facet, SimulationFacet};
use crate::vocab;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_shacl::shape::{rdf_nn, sh, ShapesGraph};
use rena_sparql::algebra::{self, QueryForm};
use rena_sparql::ast::{pattern_in_scope_vars, QuadPat, TermPat, Update, UpdateOperation};
use rena_sparql::parser::{parse_query, parse_update_strict};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};

/// xsd:integer IRI（rena-shacl `shape::xsd_nn` 同串——vocab 单源纪律：
/// sh:/xsd: 词汇复用 rena-shacl 构造器，此处仅版本字面量判定用裸串）
const XSD_INTEGER: &str = "http://www.w3.org/2001/XMLSchema#integer";

/// 提交准则（深查 §4.1：sh:SPARQLConstraint 的 sh:select + sh:message）。
///
/// 语义钉版（SHACL-SPARQL 标准极性，ADR-AN2 台账落档）：**SELECT 返回行 = 违反 =
/// 准则失败**（每行一个 validation result 语义，深查 §3.2）；`$this` 预绑参数焦点
/// 节点、各参数按名预绑参数值。深查 §9.2 示例的「存在性正向 SELECT」极性与标准
/// 相反，按标准语义需 `FILTER NOT EXISTS` 反转改写。
#[derive(Debug, Clone, PartialEq)]
pub struct SubmissionCriterion {
    /// SELECT 查询文本（执行期在事务读视图上重估，深查 §5.4 TOCTOU 口径）
    pub select: String,
    /// 失败消息（sh:message，对齐 Palantir failure message UX，深查 §2.4.2）
    pub message: Option<String>,
}

/// Modify WHERE 物化规格（批 AT，ADR-AT2）——updateTemplate 为恰一个
/// DELETE/INSERT ... WHERE（WHERE 非空）操作时的编译期保留面：
/// WHERE 不再被忽略（批 AN 限化解除），执行期经 rena-sparql
/// `materialize_modify_edits` 物化为编辑集。
#[derive(Debug, Clone, PartialEq)]
pub struct ModifyWhereSpec {
    /// WITH 活动图：WHERE 默认图读面重定向（USING/USING NAMED 存在时无效——
    /// SPARQL 1.1 §3.1.3）+ 无 GRAPH 模板落图（模板 QuadPat 编译期已套用，
    /// 此字段供 WHERE 求值面）
    pub with: Option<String>,
    /// USING（WHERE 求值默认图 override）
    pub using: Vec<String>,
    /// USING NAMED（WHERE 求值命名图集 override）
    pub using_named: Vec<String>,
    /// WHERE 组模式（编译期保证非空——空 WHERE 不构成本规格，走参数驱动路径）
    pub pattern: rena_sparql::ast::GroupGraphPattern,
}

/// 执行路径（v2 两路，编译期归一；深查 §7 论证 1 边界判据：
/// 编辑集能否静态写成模板？能 → 模板路径；否 → 函数路径）
#[derive(Debug, Clone, PartialEq)]
pub enum ActionTypeKind {
    /// 模板路径：updateTemplate 预解析出的 delete/insert QuadPat 模板集。
    ///
    /// 双路径分派（批 AT，ADR-AT2）：
    /// - `where_spec = None`（WHERE 空 / INSERT DATA / DELETE DATA / 多操作
    ///   合并）→ **参数驱动路径**（批 AN 过渡裁决一原语义逐字保留）：模板变量
    ///   全部须有参数绑定（未绑定 → `ActionError::TemplateUnbound`
    ///   fail-closed，不静默跳过）；
    /// - `where_spec = Some`（恰一个 WHERE 非空的 Modify 操作）→ **WHERE 物化
    ///   路径**（批 AT 归口清偿）：materialize_modify_edits + 参数预绑定；
    ///   模板变量 ⊆ 参数集 ∪ WHERE 输出变量集（编译期校验）；行内变量未绑定
    ///   → Jena/SPARQL §3.1.3 语义**跳过该 quad**（有 WHERE 物化语义支撑，
    ///   与批 AN「静默跳过不可接受」的裁决差异见 executor 模块文档）。
    Template {
        delete: Vec<QuadPat>,
        insert: Vec<QuadPat>,
        /// 批 AT：Modify WHERE 物化规格（None = 参数驱动路径；Box 消 enum
        /// 变体大小差——GroupGraphPattern 递归大体）
        where_spec: Option<Box<ModifyWhereSpec>>,
    },
    /// 函数路径：rena:functionRule IRI（注册表按 IRI 查 `ActionFunction`）
    Function { iri: NamedNode },
    /// WP-P3-2（#135）：仅声明仿真切面而不含事务更新规则——ActionExecutor 拒绝执行
    SimulationOnly,
}

/// 编译后 Action type（全量常驻内存缓存——深查 §4.1：百级定义元数据 < 2MB）
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledActionType {
    /// Action type IRI
    pub iri: NamedNode,
    /// 版本（rena:version，正整数；审计记 actionTypeVersion 使旧审计可按旧契约解读）
    pub version: u64,
    /// 目标类（rena:targetClass；v2 元数据面——执行不消费，深查 §4.1）
    pub target_class: Option<NamedNode>,
    /// 参数 shape 子图闭包（含根节点自身语句；执行期附加 sh:targetNode 焦点后
    /// 经 rena-shacl CoreValidator 校验——「直接引用，不内嵌解析」）
    pub shape_closure: Vec<Quad>,
    /// 参数 shape 根节点（rena:parameterShape 宾语；None = 无参数 Action，
    /// 深查 §6.1 空参数集合法）
    pub shape_root: Option<Term>,
    /// 参数名（sh:path IRI 本地名）→ path IRI（焦点节点装配映射；编译期查重拒绝）
    pub param_paths: HashMap<String, NamedNode>,
    /// 提交准则集（多条并列全须通过）
    pub criteria: Vec<SubmissionCriterion>,
    /// 执行路径
    pub kind: ActionTypeKind,
    /// 批 CE（P3 #11 回拉①）：webhook 声明集（`rena:webhook`，0..n，编译期
    /// 归一为 IRI 串——字面量/IRI 双形态接受）；commit 成功后逐声明投递
    /// （SideEffectSink 注入面；投递失败不回滚已提交事务，结果回写审计图）
    pub webhooks: Vec<NamedNode>,
    /// 批 CE（P3 #11 回拉④）：函数版本钉版声明（`rena:functionVersion`，
    /// 0..1，仅与 functionRule 同现合法）——Some = 定义面钉版（提交时钉版
    /// 参数优先；钉版非最新 → 409 FunctionVersionConflict）
    pub function_version_pin: Option<u64>,
    /// WP-P3-2（#135）：可选仿真切面（可与 Template/Function 共存实现单源双路）
    pub simulation_facet: Option<SimulationFacet>,
}

/// IRI 本地名（最后一个 `#` 或 `/` 后段；无分隔符 → 全串）——参数名约定：
/// **参数名 = 参数 shape 中 sh:path IRI 的本地名**（ADR-AN2 钉版，台账落档）
fn local_name(iri: &str) -> &str {
    match iri.rfind(['#', '/']) {
        Some(i) => &iri[i + 1..],
        None => iri,
    }
}

/// 节点在 quads 中的全部宾语（谓语过滤）
fn objects<'a>(quads: &'a [Quad], s: &Term, p: &NamedNode) -> Vec<&'a Term> {
    quads
        .iter()
        .filter(|q| q.s == *s && q.p == *p)
        .map(|q| &q.o)
        .collect()
}

/// 正整数字面量解析（xsd:integer + u64 词法）
fn literal_u64(t: &Term) -> Option<u64> {
    let Term::Literal(l) = t else {
        return None;
    };
    let is_integer_dt = l.datatype.as_ref().is_some_and(|d| d.0 == XSD_INTEGER);
    if !is_integer_dt || l.lang.is_some() {
        return None;
    }
    l.lexical.parse::<u64>().ok()
}

/// 参数 shape 子图闭包提取：从 shape 根节点出发沿主语→宾语 BFS 收集全部可达
/// 语句（bnode 属性形状/sh:and 列表/嵌套 shape 均可达；宾语不在图中作主语则止）。
/// submissionCriteria 挂在 ActionType 节点（非 shape 可达）——天然不入闭包。
fn extract_closure(quads: &[Quad], root: &Term) -> Vec<Quad> {
    let mut out: Vec<Quad> = Vec::new();
    let mut visited: HashSet<Term> = HashSet::new();
    let mut frontier: Vec<Term> = vec![root.clone()];
    while let Some(node) = frontier.pop() {
        if !visited.insert(node.clone()) {
            continue;
        }
        for q in quads.iter().filter(|q| q.s == node) {
            out.push(q.clone());
            // 宾语为图中某主语（bnode/IRI 均可）→ 继续下钻
            if matches!(q.o, Term::NamedNode(_) | Term::BlankNode(_))
                && quads.iter().any(|q2| q2.s == q.o)
            {
                frontier.push(q.o.clone());
            }
        }
    }
    out
}

/// Update 操作名（错误信息用——不打印整个 QuadPat 载荷）
fn op_name(op: &UpdateOperation) -> &'static str {
    match op {
        UpdateOperation::InsertData { .. } => "INSERT DATA",
        UpdateOperation::DeleteData { .. } => "DELETE DATA",
        UpdateOperation::DeleteWhere { .. } => "DELETE WHERE",
        UpdateOperation::Modify { .. } => "DELETE/INSERT ... WHERE",
        UpdateOperation::Load { .. } => "LOAD",
        UpdateOperation::Clear { .. } => "CLEAR",
        UpdateOperation::Drop { .. } => "DROP",
        UpdateOperation::Create { .. } => "CREATE",
        UpdateOperation::Copy { .. } => "COPY",
        UpdateOperation::Move { .. } => "MOVE",
        UpdateOperation::Add { .. } => "ADD",
    }
}

/// updateTemplate 文本 → 已解析 Update（错误信息包装）
fn parse_template(text: &str) -> Result<Update, ActionError> {
    // 批 AT：严格 PName 模式——模板是 RDF 数据承载（非人写查询冒烟面）：文档级
    // PREFIX 声明随 Turtle 解析丢失，模板内 PName 若无自含 PREFIX 声明，宽松
    // 策略会原样残留（WHERE 参与求值后匹配零行假成功 NoOp）——严格入口直接
    // Parse 报错指明前缀（fail-closed）。
    let upd = parse_update_strict(text)
        .map_err(|e| ActionError::InvalidDefinition(format!("updateTemplate 解析失败: {e}")))?;
    if upd.operations.is_empty() {
        return Err(ActionError::InvalidDefinition(
            "updateTemplate 空操作序列".into(),
        ));
    }
    Ok(upd)
}

/// 模板操作面限化 + delete/insert QuadPat 双收集（v2 限化面，ADR-AN2/AN3）。
///
/// - InsertData/Modify.insert → insert 模板；DeleteData/Modify.delete → delete 模板；
/// - DeleteWhere/LOAD/CLEAR/DROP/CREATE/COPY/MOVE/ADD → Unsupported fail-closed
///   （非「参数驱动的目标图编辑」形态：DELETE WHERE 通配删除的编辑集不可先全量
///   收集检查，图管理操作产物无界——归后续批）；
/// - Modify 的 WITH 活动图套用（无 GRAPH 限定的模板落入 WITH 图——SPARQL §3.1.3，
///   update.rs apply_active_graph 同语义）。
///
/// 模板收集产物（批 AT）：delete/insert 模板 + WHERE 物化规格（None = 参数驱动路径）
type Templates = (Vec<QuadPat>, Vec<QuadPat>, Option<ModifyWhereSpec>);

fn collect_templates(text: &str) -> Result<Templates, ActionError> {
    let upd = parse_template(text)?;
    // WHERE 物化路径入口判据（批 AT，ADR-AT2）：恰一个 Modify 操作 + WHERE 非空
    if let [UpdateOperation::Modify {
        with,
        delete: d,
        insert: i,
        using,
        using_named,
        where_pattern,
    }] = &upd.operations[..]
    {
        if !is_empty_where(where_pattern) {
            let apply_with = |qp: &QuadPat| -> QuadPat {
                let mut qp = qp.clone();
                if qp.g.is_none() {
                    if let Some(w) = with {
                        qp.g = Some(TermPat::Iri(w.clone()));
                    }
                }
                qp
            };
            let spec = ModifyWhereSpec {
                with: with.clone(),
                using: using.clone(),
                using_named: using_named.clone(),
                pattern: where_pattern.clone(),
            };
            return Ok((
                d.iter().map(apply_with).collect(),
                i.iter().map(apply_with).collect(),
                Some(spec),
            ));
        }
    }
    let mut delete: Vec<QuadPat> = Vec::new();
    let mut insert: Vec<QuadPat> = Vec::new();
    for op in &upd.operations {
        match op {
            UpdateOperation::InsertData { quads } => insert.extend(quads.iter().cloned()),
            UpdateOperation::DeleteData { quads } => delete.extend(quads.iter().cloned()),
            UpdateOperation::Modify {
                with,
                delete: d,
                insert: i,
                ..
            } => {
                let apply_with = |qp: &QuadPat| -> QuadPat {
                    let mut qp = qp.clone();
                    if qp.g.is_none() {
                        if let Some(w) = with {
                            qp.g = Some(TermPat::Iri(w.clone()));
                        }
                    }
                    qp
                };
                delete.extend(d.iter().map(apply_with));
                insert.extend(i.iter().map(apply_with));
            }
            other => {
                return Err(ActionError::Unsupported(format!(
                    "updateTemplate 操作面 v2 限化（仅 INSERT DATA/DELETE DATA/DELETE-INSERT 模板）：{} 归后续批",
                    op_name(other)
                )))
            }
        }
    }
    Ok((delete, insert, None))
}

/// WHERE 组模式空判据（批 AT）：`WHERE {}` 解析形态 = 空 Bgp（parser
/// collapse_parts 空列表折叠的钉版形态）——结构精确匹配；FILTER-only/嵌套
/// 组/任何含元素的形态均判非空走 WHERE 物化路径（WHERE 内容从此不再被
/// 忽略——有意行为变化，ADR-AT2 文档化：批 AN 期间非空 WHERE 被静默忽略，
/// 本批起参与求值）。
fn is_empty_where(p: &rena_sparql::ast::GroupGraphPattern) -> bool {
    matches!(p, rena_sparql::ast::GroupGraphPattern::Bgp(pats) if pats.is_empty())
}

/// 模板 QuadPat 变量全量收集（批 AT 编译期校验用）：含图名变量/谓语变量占位
///（`Path(Iri("?v"))` 形态——update.rs 批 E T5 同识别）。排序去重确定性。
fn template_vars(quads: &[QuadPat]) -> Vec<String> {
    fn push(vars: &mut Vec<String>, v: &str) {
        if !vars.iter().any(|x| x == v) {
            vars.push(v.to_string());
        }
    }
    fn term_vars(t: &TermPat, vars: &mut Vec<String>) {
        if let TermPat::Var(v) = t {
            push(vars, v);
        }
    }
    fn pred_vars(p: &rena_sparql::ast::PredicatePat, vars: &mut Vec<String>) {
        if let rena_sparql::ast::PredicatePat::Path(rena_sparql::ast::PathExpr::Iri(v)) = p {
            if let Some(var) = v.strip_prefix('?') {
                push(vars, var);
            }
        }
    }
    let mut vars: Vec<String> = Vec::new();
    for qp in quads {
        if let Some(g) = &qp.g {
            term_vars(g, &mut vars);
        }
        term_vars(&qp.triple.s, &mut vars);
        pred_vars(&qp.triple.p, &mut vars);
        term_vars(&qp.triple.o, &mut vars);
    }
    vars.sort();
    vars.dedup();
    vars
}

/// 从 ActionType 定义 quads 解析 + 编译（加载期入口；任何失败 → 拒绝注册）
pub fn parse_action_type(
    quads: &[Quad],
    iri: &NamedNode,
) -> Result<CompiledActionType, ActionError> {
    let subject = Term::NamedNode(iri.clone());
    let p_version = vocab::rena(vocab::P_VERSION);
    let p_target = vocab::rena(vocab::P_TARGET_CLASS);
    let p_param_shape = vocab::rena(vocab::P_PARAMETER_SHAPE);
    let p_criteria = vocab::rena(vocab::P_SUBMISSION_CRITERIA);
    let p_template = vocab::rena(vocab::P_UPDATE_TEMPLATE);
    let p_function = vocab::rena(vocab::P_FUNCTION_RULE);
    let p_webhook = vocab::rena(vocab::P_WEBHOOK);
    let p_fn_version = vocab::rena(vocab::P_FUNCTION_VERSION);
    let p_rule = sh("rule");

    // 0. 类型声明必须存在（fail-closed：非 rena:ActionType 节点不解析）
    let action_type_class = Term::NamedNode(vocab::rena(vocab::T_ACTION_TYPE));
    if !objects(quads, &subject, &rdf_nn("type"))
        .iter()
        .any(|t| **t == action_type_class)
    {
        return Err(ActionError::InvalidDefinition(format!(
            "缺少类型声明: {} a rena:ActionType",
            iri.0
        )));
    }

    // 1. version：恰一条、xsd:integer 字面量、正整数
    let versions = objects(quads, &subject, &p_version);
    if versions.len() != 1 {
        return Err(ActionError::InvalidDefinition(format!(
            "rena:version 必须恰一条（实得 {} 条）",
            versions.len()
        )));
    }
    let version = match literal_u64(versions[0]) {
        Some(0) => {
            return Err(ActionError::InvalidDefinition(
                "rena:version 必须正整数（0 非法）".into(),
            ))
        }
        Some(v) => v,
        None => {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:version 必须正整数字面量（xsd:integer）: {:?}",
                versions[0]
            )))
        }
    };

    // 2. targetClass：可缺省；存在则必须 IRI
    let targets = objects(quads, &subject, &p_target);
    if targets.len() > 1 {
        return Err(ActionError::InvalidDefinition(
            "rena:targetClass 至多一条".into(),
        ));
    }
    let target_class = match targets.first() {
        Some(Term::NamedNode(n)) => Some(n.clone()),
        Some(other) => {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:targetClass 必须 IRI: {other:?}"
            )))
        }
        None => None,
    };

    // 3. sh:rule 声明式规则路径 → 本批 Unsupported（fail-closed，ADR-AN2）
    if !objects(quads, &subject, &p_rule).is_empty() {
        return Err(ActionError::Unsupported(
            "sh:rule 声明式规则路径本批未实现（归 rena-owl 统一引擎后续批）；\
             v2 声明式子集用 rena:updateTemplate 直通（深查 §6.3-3 过渡裁决）"
                .into(),
        ));
    }

    // 3b. 可选 simulationFacet（WP-P3-2 / #135）
    let simulation_facet = parse_simulation_facet(quads, iri)?;

    // 4. 执行路径互斥：functionRule XOR updateTemplate（Palantir 独占语义）
    let fn_objs = objects(quads, &subject, &p_function);
    let tmpl_objs = objects(quads, &subject, &p_template);
    if !fn_objs.is_empty() && !tmpl_objs.is_empty() {
        return Err(ActionError::InvalidDefinition(
            "rena:functionRule 与 rena:updateTemplate 互斥（Function rule 独占语义，深查 §2.4.1）"
                .into(),
        ));
    }
    let kind = if let Some(f) = fn_objs.first() {
        if fn_objs.len() > 1 {
            return Err(ActionError::InvalidDefinition(
                "rena:functionRule 至多一条".into(),
            ));
        }
        let Term::NamedNode(firi) = f else {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:functionRule 必须 IRI: {f:?}"
            )));
        };
        ActionTypeKind::Function { iri: firi.clone() }
    } else if let Some(t) = tmpl_objs.first() {
        if tmpl_objs.len() > 1 {
            return Err(ActionError::InvalidDefinition(
                "rena:updateTemplate 至多一条".into(),
            ));
        }
        let Term::Literal(l) = t else {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:updateTemplate 必须字符串字面量: {t:?}"
            )));
        };
        let (delete, insert, where_spec) = collect_templates(&l.lexical)?;
        ActionTypeKind::Template {
            delete,
            insert,
            where_spec: where_spec.map(Box::new),
        }
    } else if simulation_facet.is_some() {
        ActionTypeKind::SimulationOnly
    } else {
        return Err(ActionError::InvalidDefinition(
            "缺执行路径：rena:functionRule、rena:updateTemplate 或 rena:simulationFacet 至少需一条"
                .into(),
        ));
    };

    // 4b. 批 CE（P3 #11 回拉①）：rena:webhook 声明集——0..n；每条必须 IRI 或
    //     字符串字面量（归一为 IRI 串承载——URL 本质即 IRI）；其他形态拒绝
    let mut webhooks: Vec<NamedNode> = Vec::new();
    for w in objects(quads, &subject, &p_webhook) {
        let url = match w {
            Term::NamedNode(n) => n.clone(),
            Term::Literal(l) if l.lang.is_none() && l.datatype.is_none() => {
                NamedNode::new(l.lexical.clone())
            }
            other => {
                return Err(ActionError::InvalidDefinition(format!(
                    "rena:webhook 必须 IRI 或字符串字面量: {other:?}"
                )))
            }
        };
        webhooks.push(url);
    }

    // 4c. 批 CE（P3 #11 回拉④）：rena:functionVersion 钉版声明——0..1、
    //     xsd:integer 正整数、仅与 functionRule 同现合法（模板路径无函数面）
    let fv_objs = objects(quads, &subject, &p_fn_version);
    if fv_objs.len() > 1 {
        return Err(ActionError::InvalidDefinition(
            "rena:functionVersion 至多一条".into(),
        ));
    }
    let function_version_pin = match fv_objs.first() {
        None => None,
        Some(t) => {
            if !matches!(kind, ActionTypeKind::Function { .. }) {
                return Err(ActionError::InvalidDefinition(
                    "rena:functionVersion 仅与 rena:functionRule 同现合法（模板路径无函数版本面）"
                        .into(),
                ));
            }
            match literal_u64(t) {
                Some(v) if v > 0 => Some(v),
                _ => {
                    return Err(ActionError::InvalidDefinition(format!(
                        "rena:functionVersion 必须正整数字面量（xsd:integer）: {t:?}"
                    )))
                }
            }
        }
    };

    // 5. parameterShape：可缺省（空参数 Action 合法，深查 §6.1）；存在则提取闭包 +
    //    ShapesGraph 良构校验 + 参数名查重
    let shape_objs = objects(quads, &subject, &p_param_shape);
    if shape_objs.len() > 1 {
        return Err(ActionError::InvalidDefinition(
            "rena:parameterShape 至多一条".into(),
        ));
    }
    let mut shape_closure = Vec::new();
    let mut shape_root = None;
    let mut param_paths: HashMap<String, NamedNode> = HashMap::new();
    if let Some(root) = shape_objs.first() {
        if !matches!(root, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:parameterShape 必须节点（IRI/bnode）: {root:?}"
            )));
        }
        shape_root = Some((*root).clone());
        shape_closure = extract_closure(quads, root);
        // 良构校验（MalformedShape → 定义非法，加载期拒绝）
        ShapesGraph::from_quads(&shape_closure).map_err(|e| {
            ActionError::InvalidDefinition(format!("parameterShape 良构检查失败: {e}"))
        })?;
        // 参数名映射：闭包内全部 sh:path IRI 语句（本地名查重 fail-fast）
        for q in &shape_closure {
            if q.p == sh("path") {
                if let Term::NamedNode(n) = &q.o {
                    let name = local_name(&n.0).to_string();
                    if param_paths.insert(name.clone(), n.clone()).is_some() {
                        return Err(ActionError::InvalidDefinition(format!(
                            "参数名重复（sh:path 本地名碰撞）: {name}"
                        )));
                    }
                }
                // 非 IRI path（sh:alternative 等复合路径）不构成参数位——v2 该属性
                // 无参数名映射、参数无法绑定；shape 侧仍可解析（warnings 通道）
            }
        }
    }

    // 6. submissionCriteria：0..n；每条 = sh:select（恰一条字符串字面量）+
    //    可选 sh:message；sh:select 预解析 + SELECT 形态校验
    let mut criteria = Vec::new();
    for c in objects(quads, &subject, &p_criteria) {
        if !matches!(c, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:submissionCriteria 必须节点: {c:?}"
            )));
        }
        let selects = objects(quads, c, &sh("select"));
        if selects.len() != 1 {
            return Err(ActionError::InvalidDefinition(format!(
                "submissionCriteria 节点必须恰一条 sh:select（实得 {} 条）",
                selects.len()
            )));
        }
        let Term::Literal(sel) = selects[0] else {
            return Err(ActionError::InvalidDefinition(
                "sh:select 必须字符串字面量".into(),
            ));
        };
        // 预解析 + 形态校验（CONSTRUCT/ASK 等不静默按 WHERE 执行——批 N 深审 M-2 同口径）
        let q = parse_query(&sel.lexical)
            .map_err(|e| ActionError::InvalidDefinition(format!("sh:select 解析失败: {e}")))?;
        let alg = algebra::translate(&q)
            .map_err(|e| ActionError::InvalidDefinition(format!("sh:select 翻译失败: {e}")))?;
        if !matches!(alg.form, QueryForm::Select { .. }) {
            return Err(ActionError::InvalidDefinition(
                "sh:select 必须 SELECT 形态（sh:SPARQLConstraint 语义）".into(),
            ));
        }
        let messages = objects(quads, c, &sh("message"));
        if messages.len() > 1 {
            return Err(ActionError::InvalidDefinition("sh:message 至多一条".into()));
        }
        let message = match messages.first() {
            Some(Term::Literal(m)) => Some(m.lexical.clone()),
            Some(other) => {
                return Err(ActionError::InvalidDefinition(format!(
                    "sh:message 必须字面量: {other:?}"
                )))
            }
            None => None,
        };
        criteria.push(SubmissionCriterion {
            select: sel.lexical.clone(),
            message,
        });
    }

    // 5b. 批 AT 编译期校验（ADR-AT3 第一关）：WHERE 物化路径的模板全部变量
    //     ⊆ 参数集 ∪ WHERE 输出变量集——违例拒绝（拼写错误防静默；参数驱动
    //     路径不校验——TemplateUnbound 运行期关即其语义）
    if let ActionTypeKind::Template {
        delete,
        insert,
        where_spec: Some(spec),
    } = &kind
    {
        let mut allowed: std::collections::HashSet<String> = param_paths.keys().cloned().collect();
        for v in pattern_in_scope_vars(&spec.pattern) {
            allowed.insert(v);
        }
        for v in template_vars(delete)
            .into_iter()
            .chain(template_vars(insert))
        {
            if !allowed.contains(&v) {
                return Err(ActionError::InvalidDefinition(format!(
                    "updateTemplate 模板变量 ?{v} 不在参数集 ∪ WHERE 输出变量集内（拼写错误或未声明参数——fail-closed 拒绝）"
                )));
            }
        }
    }

    // 5c. WP-P3-2（#135）：同时存在 parameterShape 与 simulationFacet 时强制参数名集合闭合一致
    if shape_root.is_some() {
        if let Some(ref facet) = simulation_facet {
            let shape_names: BTreeSet<&str> = param_paths.keys().map(String::as_str).collect();
            let facet_names: BTreeSet<&str> =
                facet.params.iter().map(|p| p.name.as_str()).collect();
            if shape_names != facet_names {
                return Err(ActionError::InvalidDefinition(format!(
                    "parameterShape 参数集 {shape_names:?} 与 simulationFacet 参数集 {facet_names:?} 不一致（fail-closed 拒绝）"
                )));
            }
        }
    }

    Ok(CompiledActionType {
        iri: iri.clone(),
        version,
        target_class,
        shape_closure,
        shape_root,
        param_paths,
        criteria,
        kind,
        webhooks,
        function_version_pin,
        simulation_facet,
    })
}

/// 覆盖告警登记容量上限（防无界增长；超出丢弃新告警——tracing 通道仍全量外发）
const MAX_OVERRIDE_WARNINGS: usize = 256;

/// Action 注册表（ADR-AN2：CompiledActionType 内存缓存 + 函数注册表）。
///
/// - **ActionType：同 IRI 后注册覆盖先注册 + warn**（对齐 Jena
///   FunctionRegistry put 同 URI 覆盖语义，深查 §2.1.1）；
/// - **批 CE（P3 #11 回拉④）：Function 升 (IRI, version) 双键**——同 IRI
///   多版本**并存**（`function(iri)` = 最新版、`function_at(iri, v)` = 精确
///   版、`function_versions(iri)` = 版本枚举）；同 (IRI, version) 键重注册 =
///   覆盖 + warn；同 IRI 新版本注册（旧版仍在）亦登记 warn（版本变迁可观测
///   ——ACT-011 行为锁口径：warn 消息含 IRI 与版本变迁）；
/// - 覆盖告警双通道：`tracing::warn!`（生产可观测）+ `override_warnings` 登记
///   （测试/运维可观测面，容量 256 防无界增长）；
/// - 锁中毒恢复：注册表数据结构恒自洽，`into_inner` 恢复不加毒传播。
pub struct ActionRegistry {
    types: RwLock<HashMap<String, Arc<CompiledActionType>>>,
    /// 批 CE（P3 #11 回拉④）：(IRI, version) 双键——同 IRI 多版本并存
    functions: RwLock<HashMap<(String, u64), Arc<dyn ActionFunction>>>,
    override_warnings: RwLock<Vec<String>>,
}

impl ActionRegistry {
    pub fn new() -> Self {
        Self {
            types: RwLock::new(HashMap::new()),
            functions: RwLock::new(HashMap::new()),
            override_warnings: RwLock::new(Vec::new()),
        }
    }

    /// WP-P3-2（#135）：从 Quad 流批量发现、校验并注册全部 `rena:ActionType`（确定性 IRI 序，任一失败即拒）。
    pub fn from_quads(quads: &[Quad]) -> Result<Self, ActionError> {
        let rdf_type = rdf_nn("type");
        let action_type_class = Term::NamedNode(vocab::rena(vocab::T_ACTION_TYPE));
        let mut iris = BTreeSet::new();
        for q in quads {
            if q.p == rdf_type && q.o == action_type_class {
                match &q.s {
                    Term::NamedNode(n) => {
                        iris.insert(n.0.clone());
                    }
                    other => {
                        return Err(ActionError::InvalidDefinition(format!(
                            "rena:ActionType 主语必须为 IRI: {other:?}"
                        )));
                    }
                }
            }
        }
        let reg = Self::new();
        for iri in iris {
            reg.register_action_type_from_quads(quads, &NamedNode::new(iri))?;
        }
        Ok(reg)
    }

    /// 解析 + 编译 + 注册（任一失败 → 不入缓存）
    pub fn register_action_type_from_quads(
        &self,
        quads: &[Quad],
        iri: &NamedNode,
    ) -> Result<(), ActionError> {
        let compiled = parse_action_type(quads, iri)?;
        self.register_action_type(compiled);
        Ok(())
    }

    /// 注册编译产物（同 IRI 后注册覆盖 + warn）
    pub fn register_action_type(&self, compiled: CompiledActionType) {
        let iri = compiled.iri.0.clone();
        let ver = compiled.version;
        let mut types = self.types.write().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = types.insert(iri.clone(), Arc::new(compiled)) {
            let msg = format!("ActionType 注册覆盖: {iri} v{} → v{ver}", old.version);
            tracing::warn!("{msg}");
            self.record_override_warning(msg);
        }
    }

    /// 编译缓存查询（Arc 共享——同 IRI 多次查询返回同一编译产物，ACT-001 锚）
    pub fn action_type(&self, iri: &str) -> Option<Arc<CompiledActionType>> {
        self.types
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(iri)
            .cloned()
    }

    /// 批 AP（ADR-AP1）：类型枚举面——读锁收集全部已注册 ActionType，按 IRI
    /// 字典序排序稳定返回（覆盖注册后枚举即反映新版本——Arc 同源缓存）。
    ///
    /// 批 AO 降级裁决 #1 归口清偿：fuseki 列表端点/短路径后缀解析自此经枚举
    /// 实现（运行期注册者列表可见——快照缺口语义消解，ACT-012 锚）。
    pub fn action_types(&self) -> Vec<Arc<CompiledActionType>> {
        let types = self.types.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<Arc<CompiledActionType>> = types.values().cloned().collect();
        out.sort_by(|a, b| a.iri.0.cmp(&b.iri.0));
        out
    }

    /// 批 AP（ADR-AP1）：函数 IRI 枚举面（同型——读锁收集 + 字典序排序稳定）。
    /// 批 CE（P3 #11 回拉④）：双键注册表下 IRI 去重（多版本并存只列一次）
    pub fn function_iris(&self) -> Vec<String> {
        let functions = self.functions.read().unwrap_or_else(|e| e.into_inner());
        let mut seen: HashSet<&String> = HashSet::new();
        let mut out: Vec<String> = Vec::new();
        for (iri, _) in functions.keys() {
            if seen.insert(iri) {
                out.push(iri.clone());
            }
        }
        out.sort();
        out
    }

    /// 函数注册（批 CE P3 #11 回拉④：(IRI, version) 双键）。
    ///
    /// - 同 (IRI, version) 键重注册 = 覆盖 + warn（对齐 Jena 覆盖语义）；
    /// - 同 IRI 异版本 = **并存**（版本管理基本面）——注册时若已有其他版本，
    ///   登记版本变迁 warn（含 IRI 与版本变迁串，ACT-011 口径保持）。
    pub fn register_function(&self, f: Arc<dyn ActionFunction>) {
        let iri = f.iri().to_string();
        let ver = f.version();
        let mut functions = self.functions.write().unwrap_or_else(|e| e.into_inner());
        let key = (iri.clone(), ver);
        // 先取既有版本集（排除本键——首注册零告警面）
        let mut existing: Vec<u64> = functions
            .keys()
            .filter(|(i, _)| *i == iri)
            .map(|(_, v)| *v)
            .collect();
        existing.sort_unstable();
        if let Some(old) = functions.insert(key, f) {
            let msg = format!("函数注册覆盖: {iri} v{} → v{ver}", old.version());
            tracing::warn!("{msg}");
            self.record_override_warning(msg);
        } else if !existing.is_empty() {
            // 异版本并存面：已有他版本 → 版本变迁 warn（含全版本集与最新版）
            let latest = existing.iter().max().copied().unwrap_or(ver).max(ver);
            let msg = format!(
                "函数版本并存注册: {iri} v{} → v{latest}（双键并存，现存版本 {existing:?} + v{ver}）",
                existing.first().copied().unwrap_or(ver)
            );
            tracing::warn!("{msg}");
            self.record_override_warning(msg);
        }
    }

    /// 函数注册表查询（批 CE：双键下返回**最新版**——缺省语义钉版：不钉版
    /// 的提交恒解析最新版）
    pub fn function(&self, iri: &str) -> Option<Arc<dyn ActionFunction>> {
        let functions = self.functions.read().unwrap_or_else(|e| e.into_inner());
        functions
            .iter()
            .filter(|((i, _), _)| i == iri)
            .max_by_key(|((_, v), _)| *v)
            .map(|(_, f)| Arc::clone(f))
    }

    /// 批 CE（P3 #11 回拉④）：精确版本查询（钉版提交解析面）
    pub fn function_at(&self, iri: &str, version: u64) -> Option<Arc<dyn ActionFunction>> {
        self.functions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(iri.to_string(), version))
            .cloned()
    }

    /// 批 CE（P3 #11 回拉④）：版本枚举（升序稳定；HTTP 管理面/冲突响应
    /// latest 报告同源）
    pub fn function_versions(&self, iri: &str) -> Vec<u64> {
        let functions = self.functions.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<u64> = functions
            .keys()
            .filter(|(i, _)| i == iri)
            .map(|(_, v)| *v)
            .collect();
        out.sort_unstable();
        out
    }

    /// 覆盖告警快照（ACT-011 行为锁消费面）
    pub fn override_warnings(&self) -> Vec<String> {
        self.override_warnings
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn record_override_warning(&self, msg: String) {
        let mut w = self
            .override_warnings
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if w.len() < MAX_OVERRIDE_WARNINGS {
            w.push(msg);
        }
    }
}

impl Default for ActionRegistry {
    fn default() -> Self {
        Self::new()
    }
}
