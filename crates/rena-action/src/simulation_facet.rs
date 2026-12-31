//! RDF `rena:simulationFacet` 仿真切面 AST 与无损双向编解码（`WP-P3-2` / `#135`）。
//!
//! 严守 L0-L4 依赖纯洁性：仅依赖 `rena-rdf`、`rena-shacl`，零 `rena-world-*` 反向依赖。

use crate::error::ActionError;
use crate::vocab;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_shacl::shape::{rdf_nn, sh, xsd_nn};
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SimNumericDomain {
    pub values: Vec<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimParamSpec {
    pub name: String,
    pub param_type: String,
    pub unit: Option<String>,
    pub domain: Option<SimNumericDomain>,
    pub is_actor: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SimEffect {
    SetProperty {
        target: String,
        predicate: String,
        value: String,
    },
    SetScalar {
        target: String,
        stock: String,
        value: f64,
    },
    SetRoutesFromStatus {
        from: String,
        value: String,
    },
    JumpStock {
        target: String,
        stock: String,
        delta: Option<f64>,
        delta_param: Option<String>,
        delta_factor: Option<f64>,
    },
    RecordReport {
        holder: String,
        claim: String,
        truth: String,
        source: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SimVisibility {
    #[default]
    PublicByExposure,
    Witnesses(BTreeSet<String>),
    Covert,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct SimulationFacet {
    pub action_id: String,
    pub params: Vec<SimParamSpec>,
    pub preconditions: Vec<String>,
    pub effects: Vec<SimEffect>,
    pub visibility: SimVisibility,
}

#[derive(Debug, Clone)]
pub enum DualExecPath<'a> {
    SimulationOnly,
    UpdateTemplate(&'a str),
    FunctionRule {
        iri: &'a NamedNode,
        version_pin: Option<u64>,
    },
}

fn norm_f64(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn check_finite(v: f64, ctx: &str) -> Result<f64, ActionError> {
    if !v.is_finite() {
        return Err(ActionError::InvalidDefinition(format!(
            "simulationFacet 含非有限浮点数（{ctx}）"
        )));
    }
    Ok(norm_f64(v))
}

/// Fail-Closed 校验 `SimulationFacet` 结构、参数名唯一性与数值有限性。
pub fn validate_simulation_facet(facet: &SimulationFacet) -> Result<(), ActionError> {
    if facet.action_id.trim().is_empty() {
        return Err(ActionError::InvalidDefinition(
            "simulationFacet.action_id 不能为空".into(),
        ));
    }
    let mut seen_params = HashSet::new();
    for p in &facet.params {
        if p.name.trim().is_empty()
            || p.name.contains('#')
            || p.name.contains('/')
            || p.name.chars().any(char::is_whitespace)
        {
            return Err(ActionError::InvalidDefinition(format!(
                "simulationFacet 参数名非法: '{}'",
                p.name
            )));
        }
        if !seen_params.insert(p.name.clone()) {
            return Err(ActionError::InvalidDefinition(format!(
                "simulationFacet 参数名重复: '{}'",
                p.name
            )));
        }
        if p.param_type.trim().is_empty() {
            return Err(ActionError::InvalidDefinition(format!(
                "simulationFacet 参数 '{}' 缺少 param_type",
                p.name
            )));
        }
        if let Some(d) = &p.domain {
            for &v in &d.values {
                check_finite(v, &format!("param {}.domain.values", p.name))?;
            }
            if d.min.is_some() || d.max.is_some() || d.step.is_some() {
                let (Some(lo), Some(hi)) = (d.min, d.max) else {
                    return Err(ActionError::InvalidDefinition(format!(
                        "param {}.domain 范围必须同时提供 min 与 max",
                        p.name
                    )));
                };
                let lo = check_finite(lo, &format!("param {}.domain.min", p.name))?;
                let hi = check_finite(hi, &format!("param {}.domain.max", p.name))?;
                if hi < lo {
                    return Err(ActionError::InvalidDefinition(format!(
                        "param {}.domain max ({hi}) < min ({lo})",
                        p.name
                    )));
                }
                if let Some(step) = d.step {
                    let s = check_finite(step, &format!("param {}.domain.step", p.name))?;
                    if s <= 0.0 {
                        return Err(ActionError::InvalidDefinition(format!(
                            "param {}.domain step 必须 > 0（实得 {s}）",
                            p.name
                        )));
                    }
                }
            } else if d.values.is_empty() {
                return Err(ActionError::InvalidDefinition(format!(
                    "param {}.domain 不能完全为空",
                    p.name
                )));
            }
        }
    }
    for (idx, eff) in facet.effects.iter().enumerate() {
        match eff {
            SimEffect::SetProperty {
                target, predicate, ..
            } => {
                if target.trim().is_empty() || predicate.trim().is_empty() {
                    return Err(ActionError::InvalidDefinition(format!(
                        "simEffect[{idx}] set_property 缺少 target 或 predicate"
                    )));
                }
            }
            SimEffect::SetScalar {
                target,
                stock,
                value,
            } => {
                if target.trim().is_empty() || stock.trim().is_empty() {
                    return Err(ActionError::InvalidDefinition(format!(
                        "simEffect[{idx}] set_scalar 缺少 target 或 stock"
                    )));
                }
                check_finite(*value, &format!("simEffect[{idx}].value"))?;
            }
            SimEffect::SetRoutesFromStatus { from, .. } => {
                if from.trim().is_empty() {
                    return Err(ActionError::InvalidDefinition(format!(
                        "simEffect[{idx}] set_routes_from_status 缺少 from"
                    )));
                }
            }
            SimEffect::JumpStock {
                target,
                stock,
                delta,
                delta_factor,
                ..
            } => {
                if target.trim().is_empty() || stock.trim().is_empty() {
                    return Err(ActionError::InvalidDefinition(format!(
                        "simEffect[{idx}] jump_stock 缺少 target 或 stock"
                    )));
                }
                if let Some(d) = delta {
                    check_finite(*d, &format!("simEffect[{idx}].delta"))?;
                }
                if let Some(df) = delta_factor {
                    check_finite(*df, &format!("simEffect[{idx}].delta_factor"))?;
                }
            }
            SimEffect::RecordReport {
                holder,
                claim,
                truth,
                source,
            } => {
                if holder.trim().is_empty()
                    || claim.trim().is_empty()
                    || truth.trim().is_empty()
                    || source.trim().is_empty()
                {
                    return Err(ActionError::InvalidDefinition(format!(
                        "simEffect[{idx}] record_report 缺少必填字段"
                    )));
                }
            }
        }
    }
    if let SimVisibility::Witnesses(ws) = &facet.visibility {
        if ws.iter().any(|w| w.trim().is_empty()) {
            return Err(ActionError::InvalidDefinition(
                "simulationFacet witness 不能为空串".into(),
            ));
        }
    }
    Ok(())
}

fn plain_lit(s: impl Into<String>) -> Term {
    Term::Literal(Literal {
        lexical: s.into(),
        datatype: None,
        lang: None,
        dir: None,
    })
}

fn typed_lit(lex: impl Into<String>, dt_local: &str) -> Term {
    Term::Literal(Literal {
        lexical: lex.into(),
        datatype: Some(xsd_nn(dt_local)),
        lang: None,
        dir: None,
    })
}

fn dbl_term(v: f64) -> Term {
    typed_lit(format!("{:?}", norm_f64(v)), "double")
}

fn int_term(v: usize) -> Term {
    typed_lit(v.to_string(), "integer")
}

fn bool_term(v: bool) -> Term {
    typed_lit(if v { "true" } else { "false" }, "boolean")
}

fn push_q(
    out: &mut Vec<Quad>,
    graph: Option<&NamedNode>,
    subj: &NamedNode,
    pred: NamedNode,
    obj: Term,
) {
    out.push(Quad {
        g: graph.cloned(),
        s: Term::NamedNode(subj.clone()),
        p: pred,
        o: obj,
    });
}

fn encode_rdf_list(
    out: &mut Vec<Quad>,
    graph: Option<&NamedNode>,
    owner: &NamedNode,
    pred: NamedNode,
    cell_prefix: &str,
    items: Vec<Term>,
) {
    if items.is_empty() {
        return;
    }
    let head = NamedNode::new(format!("{cell_prefix}:0"));
    push_q(out, graph, owner, pred, Term::NamedNode(head));
    let total = items.len();
    for (idx, item) in items.into_iter().enumerate() {
        let cell = NamedNode::new(format!("{cell_prefix}:{idx}"));
        push_q(out, graph, &cell, rdf_nn("first"), item);
        let rest = if idx + 1 < total {
            Term::NamedNode(NamedNode::new(format!("{cell_prefix}:{}", idx + 1)))
        } else {
            Term::NamedNode(rdf_nn("nil"))
        };
        push_q(out, graph, &cell, rdf_nn("rest"), rest);
    }
}

/// 将 `SimulationFacet` 编码为标准 RDF `rena:ActionType` + `rena:parameterShape` + `rena:simulationFacet` 三元组。
pub fn encode_action_type_with_simulation_facet(
    action_iri: &NamedNode,
    version: u64,
    target_class: Option<&NamedNode>,
    exec_path: DualExecPath<'_>,
    facet: &SimulationFacet,
    graph: Option<&NamedNode>,
) -> Result<Vec<Quad>, ActionError> {
    if version == 0 {
        return Err(ActionError::InvalidDefinition(
            "rena:version 必须正整数（0 非法）".into(),
        ));
    }
    validate_simulation_facet(facet)?;
    let mut out = Vec::new();
    push_q(
        &mut out,
        graph,
        action_iri,
        rdf_nn("type"),
        Term::NamedNode(vocab::rena(vocab::T_ACTION_TYPE)),
    );
    push_q(
        &mut out,
        graph,
        action_iri,
        vocab::rena(vocab::P_VERSION),
        typed_lit(version.to_string(), "integer"),
    );
    if let Some(tc) = target_class {
        push_q(
            &mut out,
            graph,
            action_iri,
            vocab::rena(vocab::P_TARGET_CLASS),
            Term::NamedNode(tc.clone()),
        );
    }
    match exec_path {
        DualExecPath::SimulationOnly => {}
        DualExecPath::UpdateTemplate(tmpl) => {
            push_q(
                &mut out,
                graph,
                action_iri,
                vocab::rena(vocab::P_UPDATE_TEMPLATE),
                plain_lit(tmpl),
            );
        }
        DualExecPath::FunctionRule { iri, version_pin } => {
            push_q(
                &mut out,
                graph,
                action_iri,
                vocab::rena(vocab::P_FUNCTION_RULE),
                Term::NamedNode(iri.clone()),
            );
            if let Some(pin) = version_pin {
                push_q(
                    &mut out,
                    graph,
                    action_iri,
                    vocab::rena(vocab::P_FUNCTION_VERSION),
                    typed_lit(pin.to_string(), "integer"),
                );
            }
        }
    }

    if !facet.params.is_empty() {
        let shape_root = NamedNode::new(format!("{}:paramShape", action_iri.0));
        push_q(
            &mut out,
            graph,
            action_iri,
            vocab::rena(vocab::P_PARAMETER_SHAPE),
            Term::NamedNode(shape_root.clone()),
        );
        push_q(
            &mut out,
            graph,
            &shape_root,
            rdf_nn("type"),
            Term::NamedNode(sh("NodeShape")),
        );
        let base_iri = action_iri.0.trim_end_matches(['#', '/']);
        for (idx, p) in facet.params.iter().enumerate() {
            let prop_iri = NamedNode::new(format!("{}:param:{idx}", action_iri.0));
            let path_iri = NamedNode::new(format!("{base_iri}#{}", p.name));
            push_q(
                &mut out,
                graph,
                &shape_root,
                sh("property"),
                Term::NamedNode(prop_iri.clone()),
            );
            push_q(
                &mut out,
                graph,
                &prop_iri,
                rdf_nn("type"),
                Term::NamedNode(sh("PropertyShape")),
            );
            push_q(
                &mut out,
                graph,
                &prop_iri,
                sh("path"),
                Term::NamedNode(path_iri),
            );
            push_q(&mut out, graph, &prop_iri, sh("minCount"), int_term(1));
            push_q(&mut out, graph, &prop_iri, sh("maxCount"), int_term(1));
            let ty = p.param_type.trim().to_ascii_lowercase();
            match ty.as_str() {
                "double" | "float" | "number" => {
                    push_q(
                        &mut out,
                        graph,
                        &prop_iri,
                        sh("datatype"),
                        Term::NamedNode(xsd_nn("double")),
                    );
                }
                "integer" | "int" => {
                    push_q(
                        &mut out,
                        graph,
                        &prop_iri,
                        sh("datatype"),
                        Term::NamedNode(xsd_nn("integer")),
                    );
                }
                "boolean" | "bool" => {
                    push_q(
                        &mut out,
                        graph,
                        &prop_iri,
                        sh("datatype"),
                        Term::NamedNode(xsd_nn("boolean")),
                    );
                }
                "string" => {
                    push_q(
                        &mut out,
                        graph,
                        &prop_iri,
                        sh("datatype"),
                        Term::NamedNode(xsd_nn("string")),
                    );
                }
                "iri" | "entity" => {
                    push_q(
                        &mut out,
                        graph,
                        &prop_iri,
                        sh("nodeKind"),
                        Term::NamedNode(sh("IRI")),
                    );
                }
                _ => {}
            }
        }
    }

    let facet_iri = NamedNode::new(format!("{}:simFacet", action_iri.0));
    push_q(
        &mut out,
        graph,
        action_iri,
        vocab::rena(vocab::P_SIMULATION_FACET),
        Term::NamedNode(facet_iri.clone()),
    );
    push_q(
        &mut out,
        graph,
        &facet_iri,
        rdf_nn("type"),
        Term::NamedNode(vocab::rena(vocab::T_SIMULATION_FACET)),
    );
    push_q(
        &mut out,
        graph,
        &facet_iri,
        vocab::rena(vocab::P_SIM_ACTION_ID),
        plain_lit(&facet.action_id),
    );
    match &facet.visibility {
        SimVisibility::PublicByExposure => {
            push_q(
                &mut out,
                graph,
                &facet_iri,
                vocab::rena(vocab::P_VISIBILITY),
                plain_lit("public_by_exposure"),
            );
        }
        SimVisibility::Covert => {
            push_q(
                &mut out,
                graph,
                &facet_iri,
                vocab::rena(vocab::P_VISIBILITY),
                plain_lit("covert"),
            );
        }
        SimVisibility::Witnesses(ws) => {
            push_q(
                &mut out,
                graph,
                &facet_iri,
                vocab::rena(vocab::P_VISIBILITY),
                plain_lit("witnesses"),
            );
            for w in ws {
                push_q(
                    &mut out,
                    graph,
                    &facet_iri,
                    vocab::rena(vocab::P_WITNESS),
                    plain_lit(w),
                );
            }
        }
    }
    encode_rdf_list(
        &mut out,
        graph,
        &facet_iri,
        vocab::rena(vocab::P_PRECONDITION),
        &format!("{}:pre", action_iri.0),
        facet.preconditions.iter().map(plain_lit).collect(),
    );
    for (idx, p) in facet.params.iter().enumerate() {
        let p_node = NamedNode::new(format!("{}:simParam:{idx}", action_iri.0));
        push_q(
            &mut out,
            graph,
            &facet_iri,
            vocab::rena(vocab::P_SIM_PARAM),
            Term::NamedNode(p_node.clone()),
        );
        push_q(
            &mut out,
            graph,
            &p_node,
            rdf_nn("type"),
            Term::NamedNode(vocab::rena(vocab::T_SIM_PARAM)),
        );
        push_q(
            &mut out,
            graph,
            &p_node,
            vocab::rena(vocab::P_ORDER),
            int_term(idx),
        );
        push_q(
            &mut out,
            graph,
            &p_node,
            vocab::rena(vocab::P_PARAM_NAME),
            plain_lit(&p.name),
        );
        push_q(
            &mut out,
            graph,
            &p_node,
            vocab::rena(vocab::P_PARAM_TYPE),
            plain_lit(&p.param_type),
        );
        if let Some(u) = &p.unit {
            push_q(
                &mut out,
                graph,
                &p_node,
                vocab::rena(vocab::P_PARAM_UNIT),
                plain_lit(u),
            );
        }
        if p.is_actor {
            push_q(
                &mut out,
                graph,
                &p_node,
                vocab::rena(vocab::P_PARAM_IS_ACTOR),
                bool_term(true),
            );
        }
        if let Some(dom) = &p.domain {
            encode_rdf_list(
                &mut out,
                graph,
                &p_node,
                vocab::rena(vocab::P_DOMAIN_VALUES),
                &format!("{}:simParam:{idx}:dv", action_iri.0),
                dom.values.iter().copied().map(dbl_term).collect(),
            );
            if let Some(v) = dom.min {
                push_q(
                    &mut out,
                    graph,
                    &p_node,
                    vocab::rena(vocab::P_DOMAIN_MIN),
                    dbl_term(v),
                );
            }
            if let Some(v) = dom.max {
                push_q(
                    &mut out,
                    graph,
                    &p_node,
                    vocab::rena(vocab::P_DOMAIN_MAX),
                    dbl_term(v),
                );
            }
            if let Some(v) = dom.step {
                push_q(
                    &mut out,
                    graph,
                    &p_node,
                    vocab::rena(vocab::P_DOMAIN_STEP),
                    dbl_term(v),
                );
            }
        }
    }
    for (idx, eff) in facet.effects.iter().enumerate() {
        let e_node = NamedNode::new(format!("{}:simEffect:{idx}", action_iri.0));
        push_q(
            &mut out,
            graph,
            &facet_iri,
            vocab::rena(vocab::P_SIM_EFFECT),
            Term::NamedNode(e_node.clone()),
        );
        push_q(
            &mut out,
            graph,
            &e_node,
            rdf_nn("type"),
            Term::NamedNode(vocab::rena(vocab::T_SIM_EFFECT)),
        );
        push_q(
            &mut out,
            graph,
            &e_node,
            vocab::rena(vocab::P_ORDER),
            int_term(idx),
        );
        match eff {
            SimEffect::SetProperty {
                target,
                predicate,
                value,
            } => {
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_OP),
                    plain_lit("set_property"),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_TARGET),
                    plain_lit(target),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_PREDICATE),
                    plain_lit(predicate),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_VALUE),
                    plain_lit(value),
                );
            }
            SimEffect::SetScalar {
                target,
                stock,
                value,
            } => {
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_OP),
                    plain_lit("set_scalar"),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_TARGET),
                    plain_lit(target),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_STOCK),
                    plain_lit(stock),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_SCALAR),
                    dbl_term(*value),
                );
            }
            SimEffect::SetRoutesFromStatus { from, value } => {
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_OP),
                    plain_lit("set_routes_from_status"),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_FROM),
                    plain_lit(from),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_VALUE),
                    plain_lit(value),
                );
            }
            SimEffect::JumpStock {
                target,
                stock,
                delta,
                delta_param,
                delta_factor,
            } => {
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_OP),
                    plain_lit("jump_stock"),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_TARGET),
                    plain_lit(target),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_STOCK),
                    plain_lit(stock),
                );
                if let Some(d) = delta {
                    push_q(
                        &mut out,
                        graph,
                        &e_node,
                        vocab::rena(vocab::P_EFFECT_DELTA),
                        dbl_term(*d),
                    );
                }
                if let Some(dp) = delta_param {
                    push_q(
                        &mut out,
                        graph,
                        &e_node,
                        vocab::rena(vocab::P_EFFECT_DELTA_PARAM),
                        plain_lit(dp),
                    );
                }
                if let Some(df) = delta_factor {
                    push_q(
                        &mut out,
                        graph,
                        &e_node,
                        vocab::rena(vocab::P_EFFECT_DELTA_FACTOR),
                        dbl_term(*df),
                    );
                }
            }
            SimEffect::RecordReport {
                holder,
                claim,
                truth,
                source,
            } => {
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_OP),
                    plain_lit("record_report"),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_HOLDER),
                    plain_lit(holder),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_CLAIM),
                    plain_lit(claim),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_TRUTH),
                    plain_lit(truth),
                );
                push_q(
                    &mut out,
                    graph,
                    &e_node,
                    vocab::rena(vocab::P_EFFECT_SOURCE),
                    plain_lit(source),
                );
            }
        }
    }
    Ok(out)
}

fn objs<'a>(quads: &'a [Quad], s: &Term, p: &NamedNode) -> Vec<&'a Term> {
    quads
        .iter()
        .filter(|q| q.s == *s && q.p == *p)
        .map(|q| &q.o)
        .collect()
}

fn opt_str(quads: &[Quad], s: &Term, pred: &str) -> Result<Option<String>, ActionError> {
    let p = vocab::rena(pred);
    let found = objs(quads, s, &p);
    if found.len() > 1 {
        return Err(ActionError::InvalidDefinition(format!(
            "rena:{pred} 至多一条"
        )));
    }
    match found.first() {
        None => Ok(None),
        Some(Term::Literal(l)) => Ok(Some(l.lexical.clone())),
        Some(other) => Err(ActionError::InvalidDefinition(format!(
            "rena:{pred} 必须字面量: {other:?}"
        ))),
    }
}

fn req_str(quads: &[Quad], s: &Term, pred: &str) -> Result<String, ActionError> {
    opt_str(quads, s, pred)?
        .ok_or_else(|| ActionError::InvalidDefinition(format!("缺少必填字段 rena:{pred}")))
}

fn parse_double_term(t: &Term, field: &str) -> Result<f64, ActionError> {
    let Term::Literal(l) = t else {
        return Err(ActionError::InvalidDefinition(format!(
            "{field} 必须数值字面量: {t:?}"
        )));
    };
    let v = l
        .lexical
        .parse::<f64>()
        .map_err(|e| ActionError::InvalidDefinition(format!("{field} 浮点解析失败: {e}")))?;
    check_finite(v, field)
}

fn opt_f64(quads: &[Quad], s: &Term, pred: &str) -> Result<Option<f64>, ActionError> {
    let p = vocab::rena(pred);
    let found = objs(quads, s, &p);
    if found.len() > 1 {
        return Err(ActionError::InvalidDefinition(format!(
            "rena:{pred} 至多一条"
        )));
    }
    found
        .first()
        .map(|t| parse_double_term(t, pred))
        .transpose()
}

fn opt_order(quads: &[Quad], s: &Term) -> Result<Option<u64>, ActionError> {
    let p = vocab::rena(vocab::P_ORDER);
    let found = objs(quads, s, &p);
    if found.len() > 1 {
        return Err(ActionError::InvalidDefinition("rena:order 至多一条".into()));
    }
    match found.first() {
        None => Ok(None),
        Some(Term::Literal(l)) => l.lexical.parse::<u64>().map(Some).map_err(|_| {
            ActionError::InvalidDefinition(format!("rena:order 非法整数: {}", l.lexical))
        }),
        Some(other) => Err(ActionError::InvalidDefinition(format!(
            "rena:order 必须整数字面量: {other:?}"
        ))),
    }
}

fn opt_bool(quads: &[Quad], s: &Term, pred: &str) -> Result<bool, ActionError> {
    let p = vocab::rena(pred);
    let found = objs(quads, s, &p);
    if found.len() > 1 {
        return Err(ActionError::InvalidDefinition(format!(
            "rena:{pred} 至多一条"
        )));
    }
    match found.first() {
        None => Ok(false),
        Some(Term::Literal(l)) => match l.lexical.as_str() {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            other => Err(ActionError::InvalidDefinition(format!(
                "rena:{pred} 非法布尔值: {other}"
            ))),
        },
        Some(other) => Err(ActionError::InvalidDefinition(format!(
            "rena:{pred} 必须布尔字面量: {other:?}"
        ))),
    }
}

fn read_list_or_literals(quads: &[Quad], s: &Term, pred: &str) -> Result<Vec<Term>, ActionError> {
    let p = vocab::rena(pred);
    let found = objs(quads, s, &p);
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let nil = Term::NamedNode(rdf_nn("nil"));
    if found.len() == 1 && matches!(found[0], Term::NamedNode(_) | Term::BlankNode(_)) {
        if *found[0] == nil {
            return Ok(Vec::new());
        }
        let first_p = rdf_nn("first");
        let rest_p = rdf_nn("rest");
        if !objs(quads, found[0], &first_p).is_empty() {
            let mut items = Vec::new();
            let mut visited = HashSet::new();
            let mut cur = found[0].clone();
            while cur != nil {
                if !visited.insert(cur.clone()) {
                    return Err(ActionError::InvalidDefinition(format!(
                        "rena:{pred} RDF 列表含环"
                    )));
                }
                let f = objs(quads, &cur, &first_p);
                let r = objs(quads, &cur, &rest_p);
                if f.len() != 1 || r.len() != 1 {
                    return Err(ActionError::InvalidDefinition(format!(
                        "rena:{pred} RDF 列表格式残缺"
                    )));
                }
                items.push(f[0].clone());
                cur = r[0].clone();
            }
            return Ok(items);
        }
    }
    Ok(found.into_iter().cloned().collect())
}

/// 解析 ActionType 上的可选 `rena:simulationFacet`（存在 > 1 个或任何字段非法均 Fail-Closed）。
pub fn parse_simulation_facet(
    quads: &[Quad],
    action_iri: &NamedNode,
) -> Result<Option<SimulationFacet>, ActionError> {
    let subj = Term::NamedNode(action_iri.clone());
    let facets = objs(quads, &subj, &vocab::rena(vocab::P_SIMULATION_FACET));
    if facets.is_empty() {
        return Ok(None);
    }
    if facets.len() > 1 {
        return Err(ActionError::InvalidDefinition(
            "rena:simulationFacet 至多一条".into(),
        ));
    }
    let facet_node = facets[0];
    if !matches!(facet_node, Term::NamedNode(_) | Term::BlankNode(_)) {
        return Err(ActionError::InvalidDefinition(format!(
            "rena:simulationFacet 必须节点: {facet_node:?}"
        )));
    }
    let fallback_id = match action_iri.0.rfind([':', '#', '/']) {
        Some(i) => &action_iri.0[i + 1..],
        None => action_iri.0.as_str(),
    };
    let action_id = opt_str(quads, facet_node, vocab::P_SIM_ACTION_ID)?
        .unwrap_or_else(|| fallback_id.to_string());

    let vis_raw = opt_str(quads, facet_node, vocab::P_VISIBILITY)?;
    let witnesses_raw = objs(quads, facet_node, &vocab::rena(vocab::P_WITNESS));
    let visibility = match vis_raw.as_deref() {
        None | Some("public_by_exposure") | Some("public_at_location") => {
            if !witnesses_raw.is_empty() {
                return Err(ActionError::InvalidDefinition(
                    "public_by_exposure 不允许携带 rena:witness".into(),
                ));
            }
            SimVisibility::PublicByExposure
        }
        Some("covert") => {
            if !witnesses_raw.is_empty() {
                return Err(ActionError::InvalidDefinition(
                    "covert 不允许携带 rena:witness".into(),
                ));
            }
            SimVisibility::Covert
        }
        Some("witnesses") => {
            let mut ws = BTreeSet::new();
            for t in witnesses_raw {
                let Term::Literal(l) = t else {
                    return Err(ActionError::InvalidDefinition(format!(
                        "rena:witness 必须字面量: {t:?}"
                    )));
                };
                ws.insert(l.lexical.clone());
            }
            SimVisibility::Witnesses(ws)
        }
        Some(other) => {
            return Err(ActionError::InvalidDefinition(format!(
                "未知 rena:visibility 值: '{other}'"
            )));
        }
    };

    let mut preconditions = Vec::new();
    for term in read_list_or_literals(quads, facet_node, vocab::P_PRECONDITION)? {
        let Term::Literal(l) = term else {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:precondition 必须字符串字面量: {term:?}"
            )));
        };
        preconditions.push(l.lexical);
    }

    let mut raw_params = Vec::new();
    for (fallback_idx, p_node) in objs(quads, facet_node, &vocab::rena(vocab::P_SIM_PARAM))
        .into_iter()
        .enumerate()
    {
        if !matches!(p_node, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:simParam 必须节点: {p_node:?}"
            )));
        }
        let ord = opt_order(quads, p_node)?.unwrap_or(fallback_idx as u64);
        let name = req_str(quads, p_node, vocab::P_PARAM_NAME)?;
        let param_type = req_str(quads, p_node, vocab::P_PARAM_TYPE)?;
        let unit = opt_str(quads, p_node, vocab::P_PARAM_UNIT)?;
        let is_actor = opt_bool(quads, p_node, vocab::P_PARAM_IS_ACTOR)?;
        let dv_terms = read_list_or_literals(quads, p_node, vocab::P_DOMAIN_VALUES)?;
        let mut values = Vec::with_capacity(dv_terms.len());
        for t in &dv_terms {
            values.push(parse_double_term(t, "domainValues")?);
        }
        let min = opt_f64(quads, p_node, vocab::P_DOMAIN_MIN)?;
        let max = opt_f64(quads, p_node, vocab::P_DOMAIN_MAX)?;
        let step = opt_f64(quads, p_node, vocab::P_DOMAIN_STEP)?;
        let domain = if !values.is_empty() || min.is_some() || max.is_some() || step.is_some() {
            Some(SimNumericDomain {
                values,
                min,
                max,
                step,
            })
        } else {
            None
        };
        raw_params.push((
            ord,
            fallback_idx,
            SimParamSpec {
                name,
                param_type,
                unit,
                domain,
                is_actor,
            },
        ));
    }
    raw_params.sort_by_key(|(o, idx, _)| (*o, *idx));
    let params = raw_params.into_iter().map(|(_, _, p)| p).collect();

    let mut raw_effects = Vec::new();
    for (fallback_idx, e_node) in objs(quads, facet_node, &vocab::rena(vocab::P_SIM_EFFECT))
        .into_iter()
        .enumerate()
    {
        if !matches!(e_node, Term::NamedNode(_) | Term::BlankNode(_)) {
            return Err(ActionError::InvalidDefinition(format!(
                "rena:simEffect 必须节点: {e_node:?}"
            )));
        }
        let ord = opt_order(quads, e_node)?.unwrap_or(fallback_idx as u64);
        let op = req_str(quads, e_node, vocab::P_EFFECT_OP)?;
        let eff = match op.as_str() {
            "set_property" => SimEffect::SetProperty {
                target: req_str(quads, e_node, vocab::P_EFFECT_TARGET)?,
                predicate: req_str(quads, e_node, vocab::P_EFFECT_PREDICATE)?,
                value: req_str(quads, e_node, vocab::P_EFFECT_VALUE)?,
            },
            "set_scalar" => SimEffect::SetScalar {
                target: req_str(quads, e_node, vocab::P_EFFECT_TARGET)?,
                stock: req_str(quads, e_node, vocab::P_EFFECT_STOCK)?,
                value: parse_double_term(
                    objs(quads, e_node, &vocab::rena(vocab::P_EFFECT_SCALAR))
                        .first()
                        .ok_or_else(|| {
                            ActionError::InvalidDefinition("缺少 rena:effectScalar".into())
                        })?,
                    vocab::P_EFFECT_SCALAR,
                )?,
            },
            "set_routes_from_status" => SimEffect::SetRoutesFromStatus {
                from: req_str(quads, e_node, vocab::P_EFFECT_FROM)?,
                value: req_str(quads, e_node, vocab::P_EFFECT_VALUE)?,
            },
            "jump_stock" => SimEffect::JumpStock {
                target: req_str(quads, e_node, vocab::P_EFFECT_TARGET)?,
                stock: req_str(quads, e_node, vocab::P_EFFECT_STOCK)?,
                delta: opt_f64(quads, e_node, vocab::P_EFFECT_DELTA)?,
                delta_param: opt_str(quads, e_node, vocab::P_EFFECT_DELTA_PARAM)?,
                delta_factor: opt_f64(quads, e_node, vocab::P_EFFECT_DELTA_FACTOR)?,
            },
            "record_report" => SimEffect::RecordReport {
                holder: req_str(quads, e_node, vocab::P_EFFECT_HOLDER)?,
                claim: req_str(quads, e_node, vocab::P_EFFECT_CLAIM)?,
                truth: req_str(quads, e_node, vocab::P_EFFECT_TRUTH)?,
                source: req_str(quads, e_node, vocab::P_EFFECT_SOURCE)?,
            },
            other => {
                return Err(ActionError::InvalidDefinition(format!(
                    "未知 rena:effectOp: '{other}'"
                )));
            }
        };
        raw_effects.push((ord, fallback_idx, eff));
    }
    raw_effects.sort_by_key(|(o, idx, _)| (*o, *idx));
    let effects = raw_effects.into_iter().map(|(_, _, e)| e).collect();

    let facet = SimulationFacet {
        action_id,
        params,
        preconditions,
        effects,
        visibility,
    };
    validate_simulation_facet(&facet)?;
    Ok(Some(facet))
}
