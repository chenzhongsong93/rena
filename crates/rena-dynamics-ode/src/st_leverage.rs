use crate::compile_match::local_name;
use crate::expr::{parse_expr, BinOp, Expr, FuncName, MAX_EXPR_DEPTH};
use crate::st_derive::{DerivedLoopKind, StDerivationSummary};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_world_spi::{
    DiagnosticItem, EquationSpec, GraphEffect, LookupTable, MechanismBundle, Polarity, PrefixMap,
    SpiError, SpiResult, RDF_TYPE, ST_NS, XSD_INTEGER,
};
use std::collections::BTreeMap;

pub const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
pub const ST_LEVERAGE_LEVEL: &str = "https://rena.dev/st#LeverageLevel";
pub const ST_HAS_LEVERAGE_LEVEL: &str = "https://rena.dev/st#hasLeverageLevel";
pub const ST_LEVERAGE_RANK: &str = "https://rena.dev/st#leverageRank";

pub const ST_LEV_PARAMETERS: &str = "https://rena.dev/st#LeverageParameters";
pub const ST_LEV_BUFFERS_AND_STOCKS: &str = "https://rena.dev/st#LeverageBuffersAndStocks";
pub const ST_LEV_MATERIAL_DELAYS: &str = "https://rena.dev/st#LeverageMaterialDelays";
pub const ST_LEV_NEGATIVE_LOOPS: &str = "https://rena.dev/st#LeverageNegativeFeedbackLoops";
pub const ST_LEV_POSITIVE_LOOPS: &str = "https://rena.dev/st#LeveragePositiveFeedbackLoops";
pub const ST_LEV_INFORMATION_FLOWS: &str = "https://rena.dev/st#LeverageInformationFlows";
pub const ST_LEV_RULES_AND_CONTRACTS: &str = "https://rena.dev/st#LeverageRulesAndContracts";
pub const ST_LEV_GOALS_AND_ANCHORS: &str = "https://rena.dev/st#LeverageGoalsAndAnchors";

struct LeverageTierDef {
    iri: &'static str,
    rank: i32,
    label: &'static str,
}

const MEADOWS_TIERS: [LeverageTierDef; 8] = [
    LeverageTierDef {
        iri: ST_LEV_PARAMETERS,
        rank: 12,
        label: "Parameters",
    },
    LeverageTierDef {
        iri: ST_LEV_BUFFERS_AND_STOCKS,
        rank: 11,
        label: "BuffersAndStocks",
    },
    LeverageTierDef {
        iri: ST_LEV_MATERIAL_DELAYS,
        rank: 9,
        label: "MaterialDelays",
    },
    LeverageTierDef {
        iri: ST_LEV_NEGATIVE_LOOPS,
        rank: 8,
        label: "NegativeFeedbackLoops",
    },
    LeverageTierDef {
        iri: ST_LEV_POSITIVE_LOOPS,
        rank: 7,
        label: "PositiveFeedbackLoops",
    },
    LeverageTierDef {
        iri: ST_LEV_INFORMATION_FLOWS,
        rank: 6,
        label: "InformationFlows",
    },
    LeverageTierDef {
        iri: ST_LEV_RULES_AND_CONTRACTS,
        rank: 5,
        label: "RulesAndContracts",
    },
    LeverageTierDef {
        iri: ST_LEV_GOALS_AND_ANCHORS,
        rank: 3,
        label: "GoalsAndAnchors",
    },
];

fn q_triple(subj: &str, pred: &str, obj: Term) -> Quad {
    Quad::triple(
        Term::NamedNode(NamedNode::new(subj)),
        NamedNode::new(pred),
        obj,
    )
}

fn q_iri(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn q_int(v: i32) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    })
}

fn default_ns(prefixes: &PrefixMap) -> String {
    for (p, ns) in &prefixes.prefixes {
        if !matches!(
            p.as_str(),
            "rdf" | "rdfs" | "xsd" | "cog" | "prov" | "sh" | "st"
        ) {
            return ns.clone();
        }
    }
    ST_NS.to_string()
}

fn resolve_iri(raw: &str, domain_ns: &str, prefixes: &PrefixMap) -> String {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("urn:") {
        return t.to_string();
    }
    if let Some(id) = t.strip_prefix("aux.") {
        return format!("urn:rena:st:aux:{}", local_name(id));
    }
    if let Some(id) = t.strip_prefix("delay.") {
        return format!("urn:rena:st:delay:{}", local_name(id));
    }
    let prop = t.split_once('.').map_or(t, |(_, rhs)| rhs);
    let exp = prefixes.expand(prop);
    if exp.starts_with("http://") || exp.starts_with("https://") || exp.starts_with("urn:") {
        return exp;
    }
    format!("{domain_ns}{}", local_name(prop))
}

fn link_tier(quads: &mut Vec<Quad>, node: &str, level_iri: &str, rank: i32) {
    quads.push(q_triple(node, ST_HAS_LEVERAGE_LEVEL, q_iri(level_iri)));
    quads.push(q_triple(node, ST_LEVERAGE_RANK, q_int(rank)));
}

pub(crate) fn derive_leverage_quads(
    bundle: &MechanismBundle,
    summary: &StDerivationSummary,
    prefixes: &PrefixMap,
) -> Vec<Quad> {
    let mut quads = Vec::new();
    let domain_ns = default_ns(prefixes);
    for tier in &MEADOWS_TIERS {
        quads.push(q_triple(tier.iri, RDF_TYPE, q_iri(ST_LEVERAGE_LEVEL)));
        quads.push(q_triple(tier.iri, ST_LEVERAGE_RANK, q_int(tier.rank)));
        quads.push(q_triple(
            tier.iri,
            RDFS_LABEL,
            Term::Literal(Literal {
                lexical: tier.label.into(),
                datatype: None,
                lang: None,
                dir: None,
            }),
        ));
    }

    for prop in bundle.dimensions.property_units.keys() {
        let node = format!("urn:rena:st:param:{}", local_name(prop));
        link_tier(&mut quads, &node, ST_LEV_PARAMETERS, 12);
    }
    for tbl in &bundle.lookup_tables {
        let node = format!("urn:rena:st:lookup:{}", local_name(&tbl.id));
        link_tier(&mut quads, &node, ST_LEV_PARAMETERS, 12);
    }
    for aux in &bundle.aux_formulas {
        let node = format!("urn:rena:st:aux:{}", local_name(&aux.id));
        link_tier(&mut quads, &node, ST_LEV_PARAMETERS, 12);
    }

    for f in &bundle.flow_templates {
        for ep in [f.outflow.as_ref(), f.inflow.as_ref()]
            .into_iter()
            .flatten()
        {
            let iri = resolve_iri(&ep.stock, &domain_ns, prefixes);
            link_tier(&mut quads, &iri, ST_LEV_BUFFERS_AND_STOCKS, 11);
        }
    }
    for b in &bundle.stock_boundaries {
        let iri = resolve_iri(&b.stock, &domain_ns, prefixes);
        link_tier(&mut quads, &iri, ST_LEV_BUFFERS_AND_STOCKS, 11);
    }

    for d in &bundle.delay_chains {
        let node = format!("urn:rena:st:delay:{}", local_name(&d.id));
        link_tier(&mut quads, &node, ST_LEV_MATERIAL_DELAYS, 9);
    }
    for e in &summary.edges {
        if e.has_delay {
            link_tier(&mut quads, &e.edge_iri, ST_LEV_MATERIAL_DELAYS, 9);
        }
    }

    for lp in &summary.loops {
        match lp.kind {
            DerivedLoopKind::Balancing => {
                link_tier(&mut quads, &lp.loop_iri, ST_LEV_NEGATIVE_LOOPS, 8);
            }
            DerivedLoopKind::Mixed => {
                link_tier(&mut quads, &lp.loop_iri, ST_LEV_NEGATIVE_LOOPS, 8);
            }
            DerivedLoopKind::Reinforcing => {
                link_tier(&mut quads, &lp.loop_iri, ST_LEV_POSITIVE_LOOPS, 7);
            }
        }
    }

    for (idx, obs) in bundle.observability.iter().enumerate() {
        let node = format!("urn:rena:st:info:obs:{idx}:{}", local_name(&obs.predicate));
        link_tier(&mut quads, &node, ST_LEV_INFORMATION_FLOWS, 6);
    }
    for act in &bundle.action_schemas {
        let rule_node = format!("urn:rena:st:rule:{}", local_name(&act.id));
        link_tier(&mut quads, &rule_node, ST_LEV_RULES_AND_CONTRACTS, 5);
        if act
            .effects
            .iter()
            .any(|e| matches!(e, GraphEffect::RecordReport { .. }))
        {
            let info_node = format!("urn:rena:st:info:action:{}", local_name(&act.id));
            link_tier(&mut quads, &info_node, ST_LEV_INFORMATION_FLOWS, 6);
        }
    }

    for th in &bundle.threshold_rules {
        let node = format!("urn:rena:st:goal:threshold:{}", local_name(&th.id));
        link_tier(&mut quads, &node, ST_LEV_GOALS_AND_ANCHORS, 3);
    }
    for anchor in &bundle.anchors {
        let node = format!("urn:rena:st:goal:anchor:{}", local_name(&anchor.id));
        link_tier(&mut quads, &node, ST_LEV_GOALS_AND_ANCHORS, 3);
    }
    quads
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartialSign {
    Pos,
    Neg,
    Mixed,
}

impl PartialSign {
    fn flip(self) -> Self {
        match self {
            Self::Pos => Self::Neg,
            Self::Neg => Self::Pos,
            Self::Mixed => Self::Mixed,
        }
    }
    fn combine(self, other: Self) -> Self {
        if self == other {
            self
        } else {
            Self::Mixed
        }
    }
}

fn eval_const(expr: &Expr) -> Option<f64> {
    match expr {
        Expr::Number { value, .. } => Some(*value),
        Expr::UnaryNeg(inner) => eval_const(inner).map(|v| -v),
        Expr::Binary { op, left, right } => {
            let l = eval_const(left)?;
            let r = eval_const(right)?;
            match op {
                BinOp::Add => Some(l + r),
                BinOp::Sub => Some(l - r),
                BinOp::Mul => Some(l * r),
                BinOp::Div => (r != 0.0).then_some(l / r),
            }
        }
        _ => None,
    }
}

fn lookup_monotonic_sign(tbl: &LookupTable) -> PartialSign {
    let (mut inc, mut dec) = (false, false);
    for w in tbl.points.windows(2) {
        let dy = w[1].1 - w[0].1;
        inc |= dy > 1e-12;
        dec |= dy < -1e-12;
    }
    match (inc, dec) {
        (true, false) => PartialSign::Pos,
        (false, true) => PartialSign::Neg,
        _ => PartialSign::Mixed,
    }
}

struct UpgradeCheckCtx<'a> {
    domain_ns: &'a str,
    prefixes: &'a PrefixMap,
    tables: &'a BTreeMap<String, LookupTable>,
}

fn collect_partial_signs(
    expr: &Expr,
    sign: PartialSign,
    ctx: &UpgradeCheckCtx<'_>,
    out: &mut BTreeMap<String, PartialSign>,
    depth: usize,
) -> SpiResult<()> {
    if depth > MAX_EXPR_DEPTH {
        return Err(SpiError::ParseError(format!(
            "calibrated AST depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
        )));
    }
    match expr {
        Expr::Field { target, prop } => {
            let iri = if target == "aux" {
                format!("urn:rena:st:aux:{}", local_name(prop))
            } else if target == "delay" {
                format!("urn:rena:st:delay:{}", local_name(prop))
            } else {
                resolve_iri(prop, ctx.domain_ns, ctx.prefixes)
            };
            let entry = out.entry(iri).or_insert(sign);
            *entry = entry.combine(sign);
        }
        Expr::Number { .. } | Expr::EntityRef(_) => {}
        Expr::UnaryNeg(inner) => collect_partial_signs(inner, sign.flip(), ctx, out, depth + 1)?,
        Expr::Lookup { table, arg } => {
            let ls = ctx
                .tables
                .get(table)
                .map_or(PartialSign::Mixed, lookup_monotonic_sign);
            let combined = match (sign, ls) {
                (PartialSign::Mixed, _) | (_, PartialSign::Mixed) => PartialSign::Mixed,
                (a, b) if a == b => PartialSign::Pos,
                _ => PartialSign::Neg,
            };
            collect_partial_signs(arg, combined, ctx, out, depth + 1)?;
        }
        Expr::Binary { op, left, right } => match op {
            BinOp::Add => {
                collect_partial_signs(left, sign, ctx, out, depth + 1)?;
                collect_partial_signs(right, sign, ctx, out, depth + 1)?;
            }
            BinOp::Sub => {
                collect_partial_signs(left, sign, ctx, out, depth + 1)?;
                collect_partial_signs(right, sign.flip(), ctx, out, depth + 1)?;
            }
            BinOp::Mul => {
                let (lc, rc) = (eval_const(left), eval_const(right));
                let flip_if_neg = |c: Option<f64>| {
                    if c.is_some_and(|v| v < 0.0) {
                        sign.flip()
                    } else {
                        sign
                    }
                };
                if lc.is_none() {
                    collect_partial_signs(left, flip_if_neg(rc), ctx, out, depth + 1)?;
                }
                if rc.is_none() {
                    collect_partial_signs(right, flip_if_neg(lc), ctx, out, depth + 1)?;
                }
            }
            BinOp::Div => {
                let rc = eval_const(right);
                let ls = if rc.is_some_and(|v| v < 0.0) {
                    sign.flip()
                } else {
                    sign
                };
                collect_partial_signs(left, ls, ctx, out, depth + 1)?;
                if rc.is_none() {
                    collect_partial_signs(right, sign.flip(), ctx, out, depth + 1)?;
                }
            }
        },
        Expr::Compare { left, right, .. } => {
            collect_partial_signs(left, PartialSign::Mixed, ctx, out, depth + 1)?;
            collect_partial_signs(right, PartialSign::Mixed, ctx, out, depth + 1)?;
        }
        Expr::Call { func, args } => {
            let child_sign = match func {
                FuncName::Exp
                | FuncName::Ln
                | FuncName::Sqrt
                | FuncName::Step
                | FuncName::Clamp
                | FuncName::Min
                | FuncName::Max
                | FuncName::Sum
                | FuncName::Avg => sign,
                FuncName::Abs
                | FuncName::Pow
                | FuncName::Count
                | FuncName::Delay1
                | FuncName::Delay3
                | FuncName::IfElse => PartialSign::Mixed,
            };
            for a in args {
                collect_partial_signs(a, child_sign, ctx, out, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn check_single_upgrade(
    kind: &str,
    id: &str,
    json_ptr: &str,
    old_spec: Option<&EquationSpec>,
    new_spec: Option<&EquationSpec>,
    fallback_expr: &str,
    ctx: &UpgradeCheckCtx<'_>,
) -> SpiResult<Vec<DiagnosticItem>> {
    let Some(EquationSpec::Qualitative {
        drivers,
        non_monotonic: false,
        ..
    }) = old_spec
    else {
        return Ok(Vec::new());
    };
    let Some(EquationSpec::Calibrated { expr, .. }) = new_spec else {
        return Ok(Vec::new());
    };
    let expr_src = if expr.trim().is_empty() {
        fallback_expr
    } else {
        expr.as_str()
    };
    let ast = parse_expr(expr_src)?;
    let mut partial_map = BTreeMap::new();
    collect_partial_signs(&ast, PartialSign::Pos, ctx, &mut partial_map, 0)?;

    let mut items = Vec::new();
    for drv in drivers {
        let drv_iri = resolve_iri(&drv.target, ctx.domain_ns, ctx.prefixes);
        let found = partial_map.get(&drv_iri).copied().or_else(|| {
            let want = local_name(&drv_iri);
            partial_map
                .iter()
                .find(|(k, _)| local_name(k) == want)
                .map(|(_, &s)| s)
        });
        let Some(new_sign) = found else { continue };
        let flipped = matches!(
            (drv.polarity, new_sign),
            (Polarity::Pos, PartialSign::Neg) | (Polarity::Neg, PartialSign::Pos)
        );
        if flipped {
            items.push(DiagnosticItem::new(
                "CALIBRATED_SIGN_FLIP",
                json_ptr,
                format!("{kind}:{id}"),
                format!(
                    "{kind} '{id}' calibrated expression '{expr_src}' flips qualitative polarity {:?} -> {:?} for driver '{}'",
                    drv.polarity, new_sign, drv.target
                ),
                "Align calibrated partial-derivative sign with qualitative driver polarity or set non_monotonic=true before upgrading".to_string(),
            ));
        }
    }
    Ok(items)
}

pub(crate) fn check_calibrated_upgrade_consistency(
    old: &MechanismBundle,
    new: &MechanismBundle,
    prefixes: &PrefixMap,
) -> SpiResult<Vec<DiagnosticItem>> {
    let domain_ns = default_ns(prefixes);
    let tables: BTreeMap<String, LookupTable> = new
        .lookup_tables
        .iter()
        .map(|t| (t.id.clone(), t.clone()))
        .collect();
    let ctx = UpgradeCheckCtx {
        domain_ns: &domain_ns,
        prefixes,
        tables: &tables,
    };

    let mut out = Vec::new();
    for (idx, nf) in new.flow_templates.iter().enumerate() {
        if let Some(of) = old.flow_templates.iter().find(|f| f.id == nf.id) {
            out.extend(check_single_upgrade(
                "flow",
                &nf.id,
                &format!("/flow_templates/{idx}"),
                of.equation_spec.as_ref(),
                nf.equation_spec.as_ref(),
                &nf.rate_expression,
                &ctx,
            )?);
        }
    }
    for (idx, na) in new.aux_formulas.iter().enumerate() {
        if let Some(oa) = old.aux_formulas.iter().find(|a| a.id == na.id) {
            out.extend(check_single_upgrade(
                "aux",
                &na.id,
                &format!("/aux_formulas/{idx}"),
                oa.equation_spec.as_ref(),
                na.equation_spec.as_ref(),
                &na.expression,
                &ctx,
            )?);
        }
    }
    Ok(out)
}
