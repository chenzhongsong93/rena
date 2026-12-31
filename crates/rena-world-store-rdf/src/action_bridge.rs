//! RDF `rena:ActionType` + `rena:simulationFacet` <-> ON-HDS `ActionSchema` bidirectional bridge (`WP-P3-2` / `#135`).

use crate::codec::plain_literal;
use rena_action::{
    encode_action_type_with_simulation_facet, vocab, ActionRegistry, DualExecPath, SimEffect,
    SimNumericDomain, SimParamSpec, SimVisibility, SimulationFacet,
};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    ActionParamSpec, ActionSchema, EventVisibility, GraphEffect, NumericDomainSpec, SpiError,
    SpiResult, MECH_ACTION_SCHEMA, MECH_HAS_ACTION, MECH_ID, RDF_TYPE, XSD_INTEGER,
};
use std::collections::{BTreeSet, HashMap, HashSet};

fn sanitize_action_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
            out.push(c);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "_empty".into()
    } else {
        out
    }
}

pub(crate) fn branch_action_type_iri(world: &str, branch: &str, id: &str) -> NamedNode {
    NamedNode::new(format!(
        "urn:rena:world:{world}:branch:{branch}:action:{}",
        sanitize_action_id(id)
    ))
}

pub fn action_schema_to_simulation_facet(act: &ActionSchema) -> SpiResult<SimulationFacet> {
    let mut params = Vec::with_capacity(act.parameters.len());
    for p in &act.parameters {
        let domain = p.domain.as_ref().map(|d| SimNumericDomain {
            values: d.values.clone(),
            min: d.min,
            max: d.max,
            step: d.step,
        });
        params.push(SimParamSpec {
            name: p.name.clone(),
            param_type: p.param_type.clone(),
            unit: p.unit.clone(),
            domain,
            is_actor: p.is_actor,
        });
    }
    let effects = act
        .effects
        .iter()
        .map(|eff| match eff {
            GraphEffect::SetProperty {
                target,
                predicate,
                value,
            } => SimEffect::SetProperty {
                target: target.clone(),
                predicate: predicate.clone(),
                value: value.clone(),
            },
            GraphEffect::SetScalar {
                target,
                stock,
                value,
            } => SimEffect::SetScalar {
                target: target.clone(),
                stock: stock.clone(),
                value: *value,
            },
            GraphEffect::SetRoutesFromStatus { from, value } => SimEffect::SetRoutesFromStatus {
                from: from.clone(),
                value: value.clone(),
            },
            GraphEffect::JumpStock {
                target,
                stock,
                delta,
                delta_param,
                delta_factor,
            } => SimEffect::JumpStock {
                target: target.clone(),
                stock: stock.clone(),
                delta: *delta,
                delta_param: delta_param.clone(),
                delta_factor: *delta_factor,
            },
            GraphEffect::RecordReport {
                holder,
                claim,
                truth,
                source,
            } => SimEffect::RecordReport {
                holder: holder.clone(),
                claim: claim.clone(),
                truth: truth.clone(),
                source: source.clone(),
            },
        })
        .collect();
    let visibility = match &act.visibility {
        EventVisibility::PublicByExposure => SimVisibility::PublicByExposure,
        EventVisibility::Witnesses(ws) => SimVisibility::Witnesses(ws.clone()),
        EventVisibility::Covert => SimVisibility::Covert,
    };
    let facet = SimulationFacet {
        action_id: act.id.clone(),
        params,
        preconditions: act.preconditions.clone(),
        effects,
        visibility,
    };
    rena_action::validate_simulation_facet(&facet)
        .map_err(|e| SpiError::AdmissionDenied(e.to_string()))?;
    Ok(facet)
}

pub fn simulation_facet_to_action_schema(facet: &SimulationFacet) -> SpiResult<ActionSchema> {
    rena_action::validate_simulation_facet(facet)
        .map_err(|e| SpiError::ParseError(e.to_string()))?;
    let parameters = facet
        .params
        .iter()
        .map(|p| ActionParamSpec {
            name: p.name.clone(),
            param_type: p.param_type.clone(),
            unit: p.unit.clone(),
            domain: p.domain.as_ref().map(|d| NumericDomainSpec {
                values: d.values.clone(),
                min: d.min,
                max: d.max,
                step: d.step,
            }),
            is_actor: p.is_actor,
        })
        .collect();
    let effects = facet
        .effects
        .iter()
        .map(|eff| match eff {
            SimEffect::SetProperty {
                target,
                predicate,
                value,
            } => GraphEffect::SetProperty {
                target: target.clone(),
                predicate: predicate.clone(),
                value: value.clone(),
            },
            SimEffect::SetScalar {
                target,
                stock,
                value,
            } => GraphEffect::SetScalar {
                target: target.clone(),
                stock: stock.clone(),
                value: *value,
            },
            SimEffect::SetRoutesFromStatus { from, value } => GraphEffect::SetRoutesFromStatus {
                from: from.clone(),
                value: value.clone(),
            },
            SimEffect::JumpStock {
                target,
                stock,
                delta,
                delta_param,
                delta_factor,
            } => GraphEffect::JumpStock {
                target: target.clone(),
                stock: stock.clone(),
                delta: *delta,
                delta_param: delta_param.clone(),
                delta_factor: *delta_factor,
            },
            SimEffect::RecordReport {
                holder,
                claim,
                truth,
                source,
            } => GraphEffect::RecordReport {
                holder: holder.clone(),
                claim: claim.clone(),
                truth: truth.clone(),
                source: source.clone(),
            },
        })
        .collect();
    let visibility = match &facet.visibility {
        SimVisibility::PublicByExposure => EventVisibility::PublicByExposure,
        SimVisibility::Witnesses(ws) => EventVisibility::Witnesses(ws.clone()),
        SimVisibility::Covert => EventVisibility::Covert,
    };
    Ok(ActionSchema {
        id: facet.action_id.clone(),
        parameters,
        preconditions: facet.preconditions.clone(),
        effects,
        visibility,
    })
}

pub fn project_action_schemas_as_rdf_action_types(
    world: &str,
    branch: &str,
    schemas: &[ActionSchema],
    graph: Option<&NamedNode>,
    mech_root: Option<&str>,
) -> SpiResult<Vec<Quad>> {
    let mut out = Vec::new();
    let mut used_iris = HashSet::new();
    let mut seen_ids = BTreeSet::new();
    for (idx, act) in schemas.iter().enumerate() {
        if !seen_ids.insert(act.id.as_str()) {
            return Err(SpiError::AdmissionDenied(format!(
                "duplicate action_schema id '{}'",
                act.id
            )));
        }
        let mut node = branch_action_type_iri(world, branch, &act.id);
        if !used_iris.insert(node.0.clone()) {
            node = NamedNode::new(format!("{}:{idx}", node.0));
            used_iris.insert(node.0.clone());
        }
        let facet = action_schema_to_simulation_facet(act)?;
        let quads = encode_action_type_with_simulation_facet(
            &node,
            1,
            None,
            DualExecPath::SimulationOnly,
            &facet,
            graph,
        )
        .map_err(|e| SpiError::AdmissionDenied(e.to_string()))?;
        if let Some(root) = mech_root {
            out.push(Quad {
                g: graph.cloned(),
                s: Term::NamedNode(NamedNode::new(root)),
                p: NamedNode::new(MECH_HAS_ACTION),
                o: Term::NamedNode(node.clone()),
            });
            out.push(Quad {
                g: graph.cloned(),
                s: Term::NamedNode(node.clone()),
                p: NamedNode::new(RDF_TYPE),
                o: Term::NamedNode(NamedNode::new(MECH_ACTION_SCHEMA)),
            });
            out.push(Quad {
                g: graph.cloned(),
                s: Term::NamedNode(node.clone()),
                p: NamedNode::new(MECH_ID),
                o: Term::Literal(plain_literal(&act.id)),
            });
        }
        let facet_node = Term::NamedNode(NamedNode::new(format!("{}:simFacet", node.0)));
        out.push(Quad {
            g: graph.cloned(),
            s: facet_node,
            p: vocab::rena(vocab::P_ORDER),
            o: Term::Literal(Literal {
                lexical: idx.to_string(),
                datatype: Some(NamedNode::new(XSD_INTEGER)),
                lang: None,
                dir: None,
            }),
        });
        out.extend(quads);
    }
    Ok(out)
}

pub(crate) fn project_action_schemas_best_effort(
    world: &str,
    branch: &str,
    schemas: &[ActionSchema],
    graph: Option<&NamedNode>,
    mech_root: &str,
) -> Vec<Quad> {
    if let Ok(quads) =
        project_action_schemas_as_rdf_action_types(world, branch, schemas, graph, Some(mech_root))
    {
        return quads;
    }
    let mut fallback = Vec::new();
    for (idx, act) in schemas.iter().enumerate() {
        let mut node = branch_action_type_iri(world, branch, &act.id);
        if node.0.is_empty() {
            node = NamedNode::new(format!(
                "urn:rena:world:{world}:branch:{branch}:action:{idx}"
            ));
        }
        fallback.push(Quad {
            g: graph.cloned(),
            s: Term::NamedNode(NamedNode::new(mech_root)),
            p: NamedNode::new(MECH_HAS_ACTION),
            o: Term::NamedNode(node.clone()),
        });
        fallback.push(Quad {
            g: graph.cloned(),
            s: Term::NamedNode(node.clone()),
            p: NamedNode::new(RDF_TYPE),
            o: Term::NamedNode(NamedNode::new(MECH_ACTION_SCHEMA)),
        });
        fallback.push(Quad {
            g: graph.cloned(),
            s: Term::NamedNode(node),
            p: NamedNode::new(MECH_ID),
            o: Term::Literal(plain_literal(&act.id)),
        });
    }
    fallback
}

pub fn decode_action_schemas_from_rdf_action_types(quads: &[Quad]) -> SpiResult<Vec<ActionSchema>> {
    let reg = ActionRegistry::from_quads(quads).map_err(|e| SpiError::ParseError(e.to_string()))?;
    let p_facet = vocab::rena(vocab::P_SIMULATION_FACET);
    let p_order = vocab::rena(vocab::P_ORDER);
    let mut order_by_iri: HashMap<String, usize> = HashMap::new();
    for q in quads {
        if q.p == p_facet {
            if let Term::NamedNode(ref at_iri) = q.s {
                if let Some(ord) = quads.iter().find_map(|oq| {
                    if oq.s == q.o && oq.p == p_order {
                        if let Term::Literal(l) = &oq.o {
                            return l.lexical.parse::<usize>().ok();
                        }
                    }
                    None
                }) {
                    order_by_iri.insert(at_iri.0.clone(), ord);
                }
            }
        }
    }
    let mut decoded = Vec::new();
    for (fallback_idx, compiled) in reg.action_types().into_iter().enumerate() {
        if let Some(ref facet) = compiled.simulation_facet {
            let ord = order_by_iri
                .get(&compiled.iri.0)
                .copied()
                .unwrap_or(usize::MAX - reg.action_types().len() + fallback_idx);
            let schema = simulation_facet_to_action_schema(facet)?;
            decoded.push((ord, compiled.iri.0.clone(), schema));
        }
    }
    decoded.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(decoded.into_iter().map(|(_, _, s)| s).collect())
}
