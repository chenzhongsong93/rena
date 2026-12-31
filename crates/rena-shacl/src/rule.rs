//! SHACL 1.2 Rules 解析面（全面对齐 W3C shacl12-inference-rules）：
//! - 规则类型：`sh:SPARQLRule`、`sh:TripleRule`、`sh:SPARQLRuleTemplate` 实例（含必选/可选/默认值参数）
//! - 规则属性：`sh:construct`、`sh:subject`/`sh:predicate`/`sh:object`、`sh:layer`（支持负值与小数）、
//!   `sh:order`（支持小数）、`sh:runOnce`、`sh:deactivated`、`sh:condition`、`sh:expectedPredicate`、
//!   `sh:ruleProcessor`（未知处理器在规则/RuleSet/被包含 RuleSet 均 fail-closed）
//! - 规则集与蕴含：`sh:RuleSet` / `sh:hasRule` / `sh:includesRuleSet` / `sh:entailment`（`sh:RulesEntailment` | `sh:Rules` | RuleSet）

use crate::error::ShaclError;
use crate::shape::{objects, rdf_nn, sh, term_key, StmtAnnIndex};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};

/// 规则执行体分派（SPARQL CONSTRUCT / SPARQLRuleTemplate 实例 / TripleRule）
#[derive(Debug, Clone, PartialEq)]
pub enum RuleKind {
    /// SPARQL CONSTRUCT 规则（含模板实例预绑参数 `($varName, Term)`）
    Sparql {
        construct: String,
        prebound_params: Vec<(String, Term)>,
    },
    /// TripleRule 三元组模板规则（sh:subject/sh:predicate/sh:object node expressions）
    Triple {
        subjects: Vec<Term>,
        predicates: Vec<Term>,
        objects: Vec<Term>,
    },
}

/// SHACL 规则（解析期良构+排序完成）
#[derive(Debug, Clone, PartialEq)]
pub struct ShaclRule {
    /// 规则节点（IRI 或 bnode）
    pub id: Term,
    /// 链接形状（空 = 全局规则）
    pub shapes: Vec<Term>,
    /// 规则类型载荷
    pub kind: RuleKind,
    /// SPARQL CONSTRUCT 文本（sh:prefixes 已展开为 PREFIX 头；TripleRule 时为空串）
    pub construct: String,
    /// sh:condition 形状引用（focus 须全 conforms 才执行）
    pub conditions: Vec<Term>,
    /// sh:expectedPredicate 谓语集（层前 expected derived triples 计算消费）
    pub expected_predicates: Vec<NamedNode>,
    /// sh:layer（默认 0.0；支持负数与小数）
    pub layer: f64,
    /// sh:order（层内序，默认 0.0）
    pub order: f64,
    /// sh:runOnce true
    pub run_once: bool,
    /// sh:deactivated true（执行面跳过；解析保留供报告）
    pub deactivated: bool,
    /// 语句级注解索引键集（sh:rule 语句自身 deactivated 注解由 StmtAnnIndex 消费）
    pub doc_order: usize,
}

/// 规则集（分层分组完成：外层 = layer 升序；内层 = once 前置 + order 升序 + 文档序）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RuleSet {
    /// 分层规则（每层内 once 规则前置——执行面「run-once 先迭代」）
    pub layers: Vec<Vec<ShaclRule>>,
}

#[derive(Debug, Clone)]
struct TemplateParam {
    pred: NamedNode,
    var_name: String,
    optional: bool,
    default_value: Option<Term>,
}

#[derive(Debug, Clone)]
struct RuleTemplate {
    node: Term,
    construct_body: String,
    prefix_header: String,
    params: Vec<TemplateParam>,
}

fn is_ruleset_node(by_subject: &HashMap<String, Vec<Quad>>, term: &Term) -> bool {
    let Some(sq) = by_subject.get(&term_key(term)) else {
        return false;
    };
    let ty = rdf_nn("type");
    let rs_ty = Term::NamedNode(sh("RuleSet"));
    let has_rule = sh("hasRule");
    let inc1 = sh("includesRuleSet");
    let inc2 = sh("includes");
    sq.iter()
        .any(|q| (q.p == ty && q.o == rs_ty) || q.p == has_rule || q.p == inc1 || q.p == inc2)
}

/// 探测 shapes 图是否声明规则蕴含（`sh:RulesEntailment` / `sh:Rules` 或任意 `sh:RuleSet`）
pub fn entails_rules(quads: &[Quad]) -> bool {
    let p = sh("entailment");
    let rules_ent = sh("RulesEntailment");
    let rules_legacy = sh("Rules");
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    quads.iter().any(|q| {
        if q.p != p {
            return false;
        }
        matches!(&q.o, Term::NamedNode(n) if *n == rules_ent || *n == rules_legacy)
            || is_ruleset_node(&by_subject, &q.o)
    })
}

/// 解析 `sh:entailment` 对应的规则白名单：`Ok(None)` 表示执行全图所有规则（`sh:RulesEntailment` / `sh:Rules`），
/// `Ok(Some(keys))` 表示仅执行被蕴含 RuleSet（含 `sh:includesRuleSet` 传递闭包）的规则集。
pub fn entailed_rule_filter(quads: &[Quad]) -> Result<Option<HashSet<String>>, ShaclError> {
    let p = sh("entailment");
    let rules_ent = sh("RulesEntailment");
    let rules_legacy = sh("Rules");
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }

    let mut roots: Vec<Term> = Vec::new();
    for q in quads {
        if q.p != p {
            continue;
        }
        if matches!(&q.o, Term::NamedNode(n) if *n == rules_ent || *n == rules_legacy) {
            return Ok(None);
        }
        if is_ruleset_node(&by_subject, &q.o) {
            roots.push(q.o.clone());
        }
    }

    let has_rule = sh("hasRule");
    let inc1 = sh("includesRuleSet");
    let inc2 = sh("includes");
    let mut allowed: HashSet<String> = HashSet::new();
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack = roots;
    while let Some(rs) = stack.pop() {
        let rk = term_key(&rs);
        if !visited.insert(rk.clone()) {
            continue;
        }
        if let Some(sq) = by_subject.get(&rk) {
            validate_rule_processors(sq, &rs)?;
            for r in objects(sq, &has_rule) {
                allowed.insert(term_key(&r));
            }
            for inc in objects(sq, &inc1).into_iter().chain(objects(sq, &inc2)) {
                stack.push(inc);
            }
        }
    }
    Ok(Some(allowed))
}

fn validate_rule_processors(sq: &[Quad], subject: &Term) -> Result<(), ShaclError> {
    for val in objects(sq, &sh("ruleProcessor")) {
        let known = matches!(
            &val,
            Term::NamedNode(n)
                if *n == sh("SPARQL")
                    || *n == sh("SPARQLRule")
                    || *n == sh("TripleRule")
                    || *n == sh("Core")
                    || *n == sh("InferenceRules")
        );
        if !known {
            return Err(ShaclError::MalformedShape(format!(
                "未知或不受支持的 sh:ruleProcessor（{}）: {}",
                term_key(subject),
                term_key(&val)
            )));
        }
    }
    Ok(())
}

fn collect_templates(
    by_subject: &HashMap<String, Vec<Quad>>,
) -> Result<HashMap<String, RuleTemplate>, ShaclError> {
    let ty = rdf_nn("type");
    let tpl_ty = Term::NamedNode(sh("SPARQLRuleTemplate"));
    let mut keys: Vec<&String> = by_subject.keys().collect();
    keys.sort();
    let mut out = HashMap::new();
    for key in keys {
        let sq = &by_subject[key];
        if !objects(sq, &ty).contains(&tpl_ty) {
            continue;
        }
        let tpl_node = sq[0].s.clone();
        let Term::NamedNode(tpl_iri) = &tpl_node else {
            return Err(ShaclError::MalformedShape(format!(
                "sh:SPARQLRuleTemplate 须为具名 IRI: {key}"
            )));
        };
        let construct_body = parse_construct_literal(sq, &tpl_node)?;
        let prefix_header = crate::shape::sparql::resolve_prefix_header(by_subject, &tpl_node);
        let mut pnodes = objects(sq, &sh("parameter"));
        pnodes.sort_by_key(term_key);
        let mut params = Vec::with_capacity(pnodes.len());
        for pnode in pnodes {
            let pk = term_key(&pnode);
            let Some(psq) = by_subject.get(&pk) else {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {key} 参数节点未定义: {pk}"
                )));
            };
            let paths = objects(psq, &sh("path"));
            if paths.len() != 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {key} 参数 {pk} 须恰一条 sh:path"
                )));
            }
            let Term::NamedNode(pred) = &paths[0] else {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {key} 参数 {pk} 的 sh:path 须为 IRI"
                )));
            };
            let var_name = crate::shape::sparql::extract_parameter_local_name(&pred.0)?;
            let optional = match single_literal(psq, "optional", &pnode)? {
                None => false,
                Some(l) => parse_bool(&l, "optional", &pnode)?,
            };
            let defaults = objects(psq, &sh("defaultValue"));
            if defaults.len() > 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {key} 参数 {pk} sh:defaultValue 至多一值"
                )));
            }
            params.push(TemplateParam {
                pred: pred.clone(),
                var_name,
                optional,
                default_value: defaults.into_iter().next(),
            });
        }
        out.insert(
            tpl_iri.0.clone(),
            RuleTemplate {
                node: tpl_node,
                construct_body,
                prefix_header,
                params,
            },
        );
    }
    Ok(out)
}

/// 规则收集主入口（ShapesGraph::from_quads / execute_rules 集成点）。
/// 返回 Err = MalformedShape（良构违例 fail-closed）。
pub fn collect_rules(quads: &[Quad]) -> Result<RuleSet, ShaclError> {
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let ann_index = StmtAnnIndex::build(&by_subject);

    // 校验全图所有 sh:ruleProcessor 声明（涵盖 Rule / RuleSet / 被包含 RuleSet）
    let mut all_keys: Vec<&String> = by_subject.keys().collect();
    all_keys.sort();
    for key in &all_keys {
        let sq = &by_subject[*key];
        validate_rule_processors(sq, &sq[0].s)?;
    }

    let templates = collect_templates(&by_subject)?;

    // sh:rule 语句索引：subject（形状）→ rule 节点集（语句级 deactivated 注解剔除）
    let rule_pred = sh("rule");
    let mut shape_to_rules: HashMap<String, Vec<Term>> = HashMap::new();
    for q in quads {
        if q.p != rule_pred {
            continue;
        }
        if ann_index.is_deactivated(&q.s, &q.p, &q.o) {
            continue;
        }
        shape_to_rules
            .entry(term_key(&q.s))
            .or_default()
            .push(q.o.clone());
    }

    // RuleSet sh:hasRule 链接节点集合（确保放入 RuleSet 的未定义/未知类型规则也受校验）
    let has_rule_pred = sh("hasRule");
    let mut ruleset_linked_keys: HashSet<String> = HashSet::new();
    let mut rule_nodes: Vec<Term> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for rules in shape_to_rules.values() {
        for r in rules {
            if seen.insert(term_key(r)) {
                rule_nodes.push(r.clone());
            }
        }
    }
    for key in &all_keys {
        let sq = &by_subject[*key];
        for r in objects(sq, &has_rule_pred) {
            let rk = term_key(&r);
            ruleset_linked_keys.insert(rk.clone());
            if seen.insert(rk) {
                rule_nodes.push(r);
            }
        }
    }

    let ty = rdf_nn("type");
    for key in &all_keys {
        let sq = &by_subject[*key];
        let is_tpl_decl = objects(sq, &ty).contains(&Term::NamedNode(sh("SPARQLRuleTemplate")));
        if is_tpl_decl {
            continue;
        }
        let is_rule_typed = sq.iter().any(|q| {
            q.p == ty
                && matches!(&q.o, Term::NamedNode(n)
                    if n.0 == sh("SPARQLRule").0
                        || n.0 == sh("TripleRule").0
                        || n.0 == sh("Rule").0
                        || templates.contains_key(&n.0))
        });
        if is_rule_typed && seen.insert((*key).clone()) {
            rule_nodes.push(sq[0].s.clone());
        }
    }

    let mut rules: Vec<ShaclRule> = Vec::new();
    for (doc_order, node) in rule_nodes.iter().enumerate() {
        let nk = term_key(node);
        let mut shape_keys: HashSet<String> = shape_to_rules
            .iter()
            .filter(|(_, rs)| rs.iter().any(|r| term_key(r) == nk))
            .map(|(s, _)| s.clone())
            .collect();
        let linked_by_ruleset = ruleset_linked_keys.contains(&nk);
        if let Some(rule) = parse_rule(
            &by_subject,
            &templates,
            node,
            doc_order,
            &mut shape_keys,
            linked_by_ruleset,
        )? {
            rules.push(rule);
        }
    }

    // 分层：layer 升序 → order 升序 → 文档序稳定；层内 run-once 前置
    rules.sort_by(|a, b| {
        a.layer
            .total_cmp(&b.layer)
            .then(a.order.total_cmp(&b.order))
            .then(a.doc_order.cmp(&b.doc_order))
    });
    let mut layers: Vec<Vec<ShaclRule>> = Vec::new();
    for r in rules {
        if let Some(last) = layers.last_mut() {
            if last[0].layer.total_cmp(&r.layer) == std::cmp::Ordering::Equal {
                last.push(r);
                continue;
            }
        }
        layers.push(vec![r]);
    }
    for layer in &mut layers {
        layer.sort_by_key(|r| !r.run_once); // once 前置（稳定：保 order 序）
    }
    Ok(RuleSet { layers })
}

fn parse_construct_literal(sq: &[Quad], node: &Term) -> Result<String, ShaclError> {
    let key = term_key(node);
    let constructs = objects(sq, &sh("construct"));
    if constructs.len() != 1 {
        return Err(ShaclError::MalformedShape(format!(
            "sh:SPARQLRule {key} 须恰一 sh:construct（实得 {}）",
            constructs.len()
        )));
    }
    let Term::Literal(l) = &constructs[0] else {
        return Err(ShaclError::MalformedShape(format!(
            "sh:construct 值须为 xsd:string 字面量: {key}"
        )));
    };
    if l.datatype.is_some() || l.lang.is_some() {
        return Err(ShaclError::MalformedShape(format!(
            "sh:construct 值须为 xsd:string（simple）字面量: {key}"
        )));
    }
    Ok(l.lexical.clone())
}

fn parse_rule(
    by_subject: &HashMap<String, Vec<Quad>>,
    templates: &HashMap<String, RuleTemplate>,
    node: &Term,
    doc_order: usize,
    shape_keys: &mut HashSet<String>,
    linked_by_ruleset: bool,
) -> Result<Option<ShaclRule>, ShaclError> {
    let key = term_key(node);
    let Some(sq) = by_subject.get(&key) else {
        return Ok(None);
    };
    let mut shape_terms: Vec<Term> = by_subject
        .keys()
        .filter(|k| shape_keys.contains(*k))
        .filter_map(|k| by_subject.get(k).map(|qs| qs[0].s.clone()))
        .collect();
    shape_terms.sort_by_key(term_key);

    let ty = rdf_nn("type");
    let mut types: Vec<String> = sq
        .iter()
        .filter(|q| q.p == ty)
        .filter_map(|q| match &q.o {
            Term::NamedNode(n) => Some(n.0.clone()),
            _ => None,
        })
        .collect();
    types.sort();

    let is_sparql_rule = types.iter().any(|t| t == &sh("SPARQLRule").0);
    let is_triple_rule = types.iter().any(|t| t == &sh("TripleRule").0);
    let matching_tpl = types.iter().find_map(|t| templates.get(t));
    let has_bare_rule_ty = types.iter().any(|t| t == &sh("Rule").0);
    let linked = !shape_terms.is_empty() || linked_by_ruleset;

    // 多规则类型按支持的能力择优执行（multiple-rule-types）；完全无支持类型且被链接或显式声明 Rule → fail
    if !is_sparql_rule && matching_tpl.is_none() && !is_triple_rule {
        if !linked && !has_bare_rule_ty {
            return Ok(None);
        }
        return Err(ShaclError::MalformedShape(format!(
            "规则节点 {key} 无支持的规则类型（须 sh:SPARQLRule / sh:TripleRule / sh:SPARQLRuleTemplate 实例）"
        )));
    }

    let (kind, construct) = if is_sparql_rule {
        let body = parse_construct_literal(sq, node)?;
        let header = crate::shape::sparql::resolve_prefix_header(by_subject, node);
        let full = format!("{header}{body}");
        (
            RuleKind::Sparql {
                construct: full.clone(),
                prebound_params: Vec::new(),
            },
            full,
        )
    } else if let Some(tpl) = matching_tpl {
        let mut prebound_params: Vec<(String, Term)> = Vec::new();
        for param in &tpl.params {
            let vals = objects(sq, &param.pred);
            if vals.len() > 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {} 实例 {key} 参数 {} 至多一值",
                    term_key(&tpl.node),
                    param.pred.0
                )));
            }
            if let Some(v) = vals.into_iter().next() {
                prebound_params.push((param.var_name.clone(), v));
            } else if let Some(dv) = &param.default_value {
                prebound_params.push((param.var_name.clone(), dv.clone()));
            } else if !param.optional {
                return Err(ShaclError::MalformedShape(format!(
                    "SPARQLRuleTemplate {} 实例 {key} 缺少必选参数 {}",
                    term_key(&tpl.node),
                    param.pred.0
                )));
            }
        }
        let header = if !objects(sq, &sh("prefixes")).is_empty() {
            crate::shape::sparql::resolve_prefix_header(by_subject, node)
        } else {
            tpl.prefix_header.clone()
        };
        let full = format!("{header}{}", tpl.construct_body);
        (
            RuleKind::Sparql {
                construct: full.clone(),
                prebound_params,
            },
            full,
        )
    } else {
        // sh:TripleRule
        let mut subjects = objects(sq, &sh("subject"));
        if subjects.is_empty() {
            if shape_terms.is_empty() {
                return Err(ShaclError::MalformedShape(format!(
                    "全局 sh:TripleRule {key} 缺少 sh:subject"
                )));
            }
            subjects.push(Term::NamedNode(sh("this")));
        }
        let predicates = objects(sq, &sh("predicate"));
        let objects_list = objects(sq, &sh("object"));
        if predicates.is_empty() || objects_list.is_empty() {
            return Err(ShaclError::MalformedShape(format!(
                "sh:TripleRule {key} 须同时提供 sh:predicate 与 sh:object"
            )));
        }
        subjects.sort_by_key(term_key);
        let mut predicates = predicates;
        let mut objects_list = objects_list;
        predicates.sort_by_key(term_key);
        objects_list.sort_by_key(term_key);
        (
            RuleKind::Triple {
                subjects,
                predicates,
                objects: objects_list,
            },
            String::new(),
        )
    };

    let conditions = objects(sq, &sh("condition"));

    let mut expected_predicates = Vec::new();
    for t in objects(sq, &sh("expectedPredicate")) {
        match t {
            Term::NamedNode(n) => expected_predicates.push(n),
            other => {
                return Err(ShaclError::MalformedShape(format!(
                    "sh:expectedPredicate 值须为 IRI: {key} → {}",
                    term_key(&other)
                )))
            }
        }
    }

    let layer = match single_literal(sq, "layer", node)? {
        None => 0.0,
        Some(l)
            if l.datatype
                .as_ref()
                .is_some_and(|d| d.0 == xsd("integer") || d.0 == xsd("decimal")) =>
        {
            let v = l
                .lexical
                .parse::<f64>()
                .map_err(|_| ShaclError::MalformedShape(format!("sh:layer 词法非数值: {key}")))?;
            if !v.is_finite() {
                return Err(ShaclError::MalformedShape(format!(
                    "sh:layer 须为有限数值: {key}"
                )));
            }
            v
        }
        Some(_) => {
            return Err(ShaclError::MalformedShape(format!(
                "sh:layer 值须为 xsd:decimal/xsd:integer 字面量: {key}"
            )))
        }
    };

    let order = match single_literal(sq, "order", node)? {
        None => 0.0,
        Some(l)
            if l.datatype
                .as_ref()
                .is_some_and(|d| d.0 == xsd("integer") || d.0 == xsd("decimal")) =>
        {
            let v = l
                .lexical
                .parse::<f64>()
                .map_err(|_| ShaclError::MalformedShape(format!("sh:order 词法非数值: {key}")))?;
            if !v.is_finite() {
                return Err(ShaclError::MalformedShape(format!(
                    "sh:order 须为有限数值: {key}"
                )));
            }
            v
        }
        Some(_) => {
            return Err(ShaclError::MalformedShape(format!(
                "sh:order 值须为 xsd:decimal/xsd:integer 字面量: {key}"
            )))
        }
    };

    let run_once = match single_literal(sq, "runOnce", node)? {
        None => false,
        Some(l) => parse_bool(&l, "runOnce", node)?,
    };
    let deactivated = match single_literal(sq, "deactivated", node)? {
        None => false,
        Some(l) => parse_bool(&l, "deactivated", node)?,
    };

    Ok(Some(ShaclRule {
        id: node.clone(),
        shapes: shape_terms,
        kind,
        construct,
        conditions,
        expected_predicates,
        layer,
        order,
        run_once,
        deactivated,
        doc_order,
    }))
}

/// 至多一值校验（语法规则：deactivated/layer/order/runOnce 各至多一）+ 字面量提取
fn single_literal(sq: &[Quad], local: &str, node: &Term) -> Result<Option<Literal>, ShaclError> {
    let vals = objects(sq, &sh(local));
    if vals.len() > 1 {
        return Err(ShaclError::MalformedShape(format!(
            "sh:{local} 至多一值（实得 {}）: {}",
            vals.len(),
            term_key(node)
        )));
    }
    match vals.into_iter().next() {
        None => Ok(None),
        Some(Term::Literal(l)) => Ok(Some(l)),
        Some(other) => Err(ShaclError::MalformedShape(format!(
            "sh:{local} 值须为字面量: {} → {}",
            term_key(node),
            term_key(&other)
        ))),
    }
}

fn parse_bool(l: &Literal, local: &str, node: &Term) -> Result<bool, ShaclError> {
    let is_bool_dt = l.datatype.as_ref().is_some_and(|d| d.0 == xsd("boolean"));
    match (is_bool_dt, l.lexical.as_str()) {
        (true, "true") | (true, "1") => Ok(true),
        (true, "false") | (true, "0") => Ok(false),
        _ if l.datatype.is_none() && (l.lexical == "true" || l.lexical == "false") => {
            Ok(l.lexical == "true")
        }
        _ => Err(ShaclError::MalformedShape(format!(
            "sh:{local} 值须为 xsd:boolean 字面量 true/false: {}",
            term_key(node)
        ))),
    }
}

fn xsd(local: &str) -> String {
    format!("http://www.w3.org/2001/XMLSchema#{local}")
}

/// 期望派生三元组（sh:expectedPredicate 消费面，层前计算）：
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedValueSource {
    /// 所属 property shape 节点
    pub shape: Term,
    /// 谓语（sh:path 单 IRI 形态）
    pub predicate: NamedNode,
    /// sh:defaultValue 值
    pub default_value: Option<Term>,
    /// sh:values 节点集
    pub values: Vec<Term>,
}

/// 收集派生值源（shapes graph 静态面）
pub fn collect_derived_sources(
    by_subject: &HashMap<String, Vec<Quad>>,
    predicates: &HashSet<String>,
) -> Vec<DerivedValueSource> {
    let mut out = Vec::new();
    let ann_index = StmtAnnIndex::build(by_subject);
    for (key, sq) in by_subject {
        let paths = objects(sq, &sh("path"));
        if paths.len() != 1 {
            continue;
        }
        let Term::NamedNode(p) = &paths[0] else {
            continue;
        };
        if !predicates.contains(&p.0) {
            continue;
        }
        let deactivated_stmt = objects(sq, &sh("path"))
            .iter()
            .any(|o| ann_index.is_deactivated(&sq[0].s, &sh("path"), o));
        let deactivated_shape = objects(sq, &sh("deactivated"))
            .iter()
            .any(|t| matches!(t, Term::Literal(l) if l.lexical == "true"));
        if deactivated_stmt || deactivated_shape {
            continue;
        }
        let defaults = objects(sq, &sh("defaultValue"));
        let values = objects(sq, &sh("values"));
        if defaults.is_empty() && values.is_empty() {
            continue;
        }
        out.push(DerivedValueSource {
            shape: sq[0].s.clone(),
            predicate: p.clone(),
            default_value: defaults.first().cloned(),
            values,
        });
        let _ = key;
    }
    out.sort_by_key(|d| term_key(&d.shape));
    out
}
