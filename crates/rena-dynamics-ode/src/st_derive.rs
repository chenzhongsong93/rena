use crate::compile_match::local_name;
use crate::expr::{parse_expr, BinOp, Expr, FuncName, MAX_EXPR_DEPTH};
pub use crate::st_leverage::{
    ST_HAS_LEVERAGE_LEVEL, ST_LEVERAGE_LEVEL, ST_LEVERAGE_RANK, ST_LEV_BUFFERS_AND_STOCKS,
    ST_LEV_GOALS_AND_ANCHORS, ST_LEV_INFORMATION_FLOWS, ST_LEV_MATERIAL_DELAYS,
    ST_LEV_NEGATIVE_LOOPS, ST_LEV_PARAMETERS, ST_LEV_POSITIVE_LOOPS, ST_LEV_RULES_AND_CONTRACTS,
};
use crate::st_loops::find_bounded_tarjan_loops;
pub use crate::st_loops::{MAX_TARJAN_CYCLES, MAX_TARJAN_CYCLE_LEN};
pub use crate::st_quads::derive_st_quads;
use rena_world_spi::{
    DelayMagnitude, EquationSpec, LookupTable, MechanismBundle, Polarity, PrefixMap, SpiError,
    SpiResult, ST_NS,
};
use std::collections::BTreeMap;

pub const RDF_SUBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#subject";
pub const RDF_PREDICATE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#predicate";
pub const RDF_OBJECT: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#object";

pub const ST_POSITIVELY_INFLUENCES: &str = "https://rena.dev/st#positivelyInfluences";
pub const ST_NEGATIVELY_INFLUENCES: &str = "https://rena.dev/st#negativelyInfluences";
pub const ST_NON_MONOTONIC_INFLUENCE: &str = "https://rena.dev/st#nonMonotonicInfluence";
pub const ST_INFLUENCE_EDGE: &str = "https://rena.dev/st#InfluenceEdge";
pub const ST_FROM: &str = "https://rena.dev/st#from";
pub const ST_TO: &str = "https://rena.dev/st#to";
pub const ST_POLARITY: &str = "https://rena.dev/st#polarity";
pub const ST_ENDPOINT_ROLE: &str = "https://rena.dev/st#endpointRole";
pub const ST_TARGET_ROLE: &str = "https://rena.dev/st#targetRole";
pub const ST_DELAY_MAGNITUDE: &str = "https://rena.dev/st#delayMagnitude";
pub const ST_HAS_DELAY: &str = "https://rena.dev/st#hasDelay";
pub const ST_CONFIDENCE: &str = "https://rena.dev/st#confidence";
pub const ST_REVEALED_AT: &str = "https://rena.dev/st#revealedAt";
pub const ST_SOURCE_MECHANISM: &str = "https://rena.dev/st#sourceMechanism";
pub const ST_REINFORCING_LOOP: &str = "https://rena.dev/st#ReinforcingLoop";
pub const ST_BALANCING_LOOP: &str = "https://rena.dev/st#BalancingLoop";
pub const ST_MIXED_LOOP: &str = "https://rena.dev/st#MixedLoop";
pub const ST_HAS_MEMBER: &str = "https://rena.dev/st#hasMember";
pub const ST_HAS_EDGE: &str = "https://rena.dev/st#hasEdge";
pub const ST_CYCLE_LENGTH: &str = "https://rena.dev/st#cycleLength";
pub const ST_DOMINANT_DELAY_MAG: &str = "https://rena.dev/st#dominantDelayMagnitude";
pub const ST_MINOR_DELAY: &str = "https://rena.dev/st#MinorDelay";
pub const ST_SIGNIFICANT_DELAY: &str = "https://rena.dev/st#SignificantDelay";
pub const ST_DOMINANT_DELAY: &str = "https://rena.dev/st#DominantDelay";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DerivedLoopKind {
    Reinforcing,
    Balancing,
    Mixed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DerivedInfluenceEdge {
    pub edge_iri: String,
    pub from: String,
    pub to: String,
    pub polarity: Polarity,
    pub non_monotonic: bool,
    pub delay_magnitude: Option<DelayMagnitude>,
    pub has_delay: bool,
    pub confidence: Option<f32>,
    pub revealed_at: Option<String>,
    pub source_mechanism: String,
    pub endpoint_role: Option<String>,
    pub target_role: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedLoop {
    pub loop_iri: String,
    pub kind: DerivedLoopKind,
    pub members: Vec<String>,
    pub edge_iris: Vec<String>,
    pub has_delay: bool,
    pub dominant_delay: Option<DelayMagnitude>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StDerivationSummary {
    pub edges: Vec<DerivedInfluenceEdge>,
    pub loops: Vec<DerivedLoop>,
    pub truncated_cycles: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignInfo {
    Pos,
    Neg,
    Mixed,
}

impl SignInfo {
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
    fn mul_sign(self, other: Self) -> Self {
        match (self, other) {
            (Self::Mixed, _) | (_, Self::Mixed) => Self::Mixed,
            (a, b) if a == b => Self::Pos,
            _ => Self::Neg,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct DriverSig {
    sign: SignInfo,
    delay: Option<DelayMagnitude>,
    non_monotonic: bool,
}

impl DriverSig {
    fn with_sign(self, sign: SignInfo) -> Self {
        Self { sign, ..self }
    }
    fn flip_if(self, cond: bool) -> Self {
        if cond {
            self.with_sign(self.sign.flip())
        } else {
            self
        }
    }
    fn with_nm(self, nm: bool) -> Self {
        Self {
            non_monotonic: self.non_monotonic || nm,
            ..self
        }
    }
}

struct AstCtx<'a> {
    domain_ns: &'a str,
    prefixes: &'a PrefixMap,
    lookup_tables: &'a BTreeMap<String, LookupTable>,
}

fn delay_rank(d: DelayMagnitude) -> u8 {
    match d {
        DelayMagnitude::MinorDelay => 1,
        DelayMagnitude::SignificantDelay => 2,
        DelayMagnitude::DominantDelay => 3,
    }
}

pub(crate) fn max_delay(
    a: Option<DelayMagnitude>,
    b: Option<DelayMagnitude>,
) -> Option<DelayMagnitude> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(x), Some(y)) => Some(if delay_rank(x) >= delay_rank(y) { x } else { y }),
    }
}

pub(crate) fn delay_iri(d: DelayMagnitude) -> &'static str {
    match d {
        DelayMagnitude::MinorDelay => ST_MINOR_DELAY,
        DelayMagnitude::SignificantDelay => ST_SIGNIFICANT_DELAY,
        DelayMagnitude::DominantDelay => ST_DOMINANT_DELAY,
    }
}

fn default_domain_ns(prefixes: &PrefixMap) -> String {
    for (p, ns) in &prefixes.prefixes {
        if !matches!(p.as_str(), "rdf" | "rdfs" | "xsd" | "cog" | "prov") {
            return ns.clone();
        }
    }
    ST_NS.to_string()
}

fn aux_node_iri(aux_id: &str) -> String {
    format!("urn:rena:st:aux:{}", local_name(aux_id))
}

fn resolve_var_iri(raw: &str, domain_ns: &str, prefixes: &PrefixMap) -> String {
    let t = raw.trim();
    if t.starts_with("http://") || t.starts_with("https://") || t.starts_with("urn:") {
        return t.to_string();
    }
    if let Some(id) = t.strip_prefix("aux.") {
        return aux_node_iri(id);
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

fn lookup_sign(tbl: &LookupTable) -> (SignInfo, bool) {
    let (mut inc, mut dec) = (false, false);
    for w in tbl.points.windows(2) {
        let dy = w[1].1 - w[0].1;
        inc |= dy > 1e-12;
        dec |= dy < -1e-12;
    }
    match (inc, dec) {
        (true, true) => (SignInfo::Mixed, true),
        (false, true) => (SignInfo::Neg, false),
        _ => (SignInfo::Pos, false),
    }
}

fn ast_drivers_rec(
    expr: &Expr,
    sig: DriverSig,
    ctx: &AstCtx<'_>,
    out: &mut BTreeMap<String, DriverSig>,
    depth: usize,
) -> SpiResult<()> {
    if depth > MAX_EXPR_DEPTH {
        return Err(SpiError::ParseError(format!(
            "st_derive AST depth exceeds MAX_EXPR_DEPTH ({MAX_EXPR_DEPTH})"
        )));
    }
    match expr {
        Expr::Field { target, prop } => {
            let iri = match target.as_str() {
                "aux" => aux_node_iri(prop),
                "delay" => format!("urn:rena:st:delay:{prop}"),
                _ => resolve_var_iri(prop, ctx.domain_ns, ctx.prefixes),
            };
            let e = out.entry(iri).or_insert(sig);
            let combined = e.sign.combine(sig.sign);
            e.non_monotonic |= sig.non_monotonic || combined != e.sign;
            e.sign = combined;
            e.delay = max_delay(e.delay, sig.delay);
        }
        Expr::Number { .. } | Expr::EntityRef(_) => {}
        Expr::UnaryNeg(inner) => ast_drivers_rec(inner, sig.flip_if(true), ctx, out, depth + 1)?,
        Expr::Lookup { table, arg } => {
            let (lsign, nm) = ctx
                .lookup_tables
                .get(table)
                .map(lookup_sign)
                .unwrap_or((SignInfo::Pos, false));
            let next = sig.with_sign(sig.sign.mul_sign(lsign)).with_nm(nm);
            ast_drivers_rec(arg, next, ctx, out, depth + 1)?;
        }
        Expr::Binary { op, left, right } => match op {
            BinOp::Add => {
                ast_drivers_rec(left, sig, ctx, out, depth + 1)?;
                ast_drivers_rec(right, sig, ctx, out, depth + 1)?;
            }
            BinOp::Sub => {
                ast_drivers_rec(left, sig, ctx, out, depth + 1)?;
                ast_drivers_rec(right, sig.flip_if(true), ctx, out, depth + 1)?;
            }
            BinOp::Mul => {
                let l_neg = matches!(&**left, Expr::Number { value, .. } if *value < 0.0);
                let r_neg = matches!(&**right, Expr::Number { value, .. } if *value < 0.0);
                ast_drivers_rec(left, sig.flip_if(r_neg), ctx, out, depth + 1)?;
                ast_drivers_rec(right, sig.flip_if(l_neg), ctx, out, depth + 1)?;
            }
            BinOp::Div => {
                let r_neg = matches!(&**right, Expr::Number { value, .. } if *value < 0.0);
                ast_drivers_rec(left, sig.flip_if(r_neg), ctx, out, depth + 1)?;
                ast_drivers_rec(right, sig.flip_if(true), ctx, out, depth + 1)?;
            }
        },
        Expr::Compare { left, right, .. } => {
            ast_drivers_rec(left, sig.with_nm(true), ctx, out, depth + 1)?;
            ast_drivers_rec(right, sig.flip_if(true).with_nm(true), ctx, out, depth + 1)?;
        }
        Expr::Call { func, args } => match func {
            FuncName::Delay1 | FuncName::Delay3 => {
                let dmag = if *func == FuncName::Delay1 {
                    DelayMagnitude::SignificantDelay
                } else {
                    DelayMagnitude::DominantDelay
                };
                if let Some(inp) = args.first() {
                    let next = DriverSig {
                        delay: max_delay(sig.delay, Some(dmag)),
                        ..sig
                    };
                    ast_drivers_rec(inp, next, ctx, out, depth + 1)?;
                }
            }
            FuncName::Abs => {
                if let Some(a) = args.first() {
                    ast_drivers_rec(
                        a,
                        sig.with_sign(SignInfo::Mixed).with_nm(true),
                        ctx,
                        out,
                        depth + 1,
                    )?;
                }
            }
            FuncName::Pow => {
                if let Some(base) = args.first() {
                    let is_one = matches!(
                        args.get(1),
                        Some(Expr::Number { value, .. }) if (*value - 1.0).abs() < 1e-12
                    );
                    let next = DriverSig {
                        sign: if is_one { sig.sign } else { SignInfo::Mixed },
                        non_monotonic: sig.non_monotonic || !is_one,
                        ..sig
                    };
                    ast_drivers_rec(base, next, ctx, out, depth + 1)?;
                }
            }
            _ => {
                for a in args {
                    ast_drivers_rec(a, sig, ctx, out, depth + 1)?;
                }
            }
        },
    }
    Ok(())
}

struct EdgeSpecTarget<'a> {
    source_mech: &'a str,
    dst: &'a str,
    flip_polarity: bool,
    endpoint_role: Option<&'a str>,
    target_role: Option<&'a str>,
}

fn push_equation_edges(
    target: EdgeSpecTarget<'_>,
    fallback_expr: Option<&str>,
    eq_spec: Option<&EquationSpec>,
    ctx: &AstCtx<'_>,
    raw_edges: &mut Vec<DerivedInfluenceEdge>,
) -> SpiResult<()> {
    if let Some(EquationSpec::Qualitative {
        drivers,
        delay_mag,
        non_monotonic,
    }) = eq_spec
    {
        for drv in drivers {
            let pol = match (drv.polarity, target.flip_polarity) {
                (Polarity::Pos, false) | (Polarity::Neg, true) => Polarity::Pos,
                (Polarity::Neg, false) | (Polarity::Pos, true) => Polarity::Neg,
            };
            raw_edges.push(DerivedInfluenceEdge {
                edge_iri: String::new(),
                from: resolve_var_iri(&drv.target, ctx.domain_ns, ctx.prefixes),
                to: target.dst.to_string(),
                polarity: pol,
                non_monotonic: *non_monotonic,
                delay_magnitude: Some(*delay_mag),
                has_delay: true,
                confidence: drv.confidence,
                revealed_at: drv.revealed_at.clone(),
                source_mechanism: target.source_mech.to_string(),
                endpoint_role: target.endpoint_role.map(str::to_string),
                target_role: target.target_role.map(str::to_string),
            });
        }
        return Ok(());
    }
    let expr_src = match eq_spec {
        Some(EquationSpec::Calibrated { expr, .. }) if !expr.trim().is_empty() => expr.as_str(),
        _ => fallback_expr.unwrap_or(""),
    };
    if expr_src.trim().is_empty() {
        return Ok(());
    }
    let ast = parse_expr(expr_src)?;
    let mut map = BTreeMap::new();
    let root_sig = DriverSig {
        sign: if target.flip_polarity {
            SignInfo::Neg
        } else {
            SignInfo::Pos
        },
        delay: None,
        non_monotonic: false,
    };
    ast_drivers_rec(&ast, root_sig, ctx, &mut map, 0)?;
    for (from, sig) in map {
        raw_edges.push(DerivedInfluenceEdge {
            edge_iri: String::new(),
            from,
            to: target.dst.to_string(),
            polarity: if sig.sign == SignInfo::Neg {
                Polarity::Neg
            } else {
                Polarity::Pos
            },
            non_monotonic: sig.non_monotonic || sig.sign == SignInfo::Mixed,
            delay_magnitude: sig.delay,
            has_delay: sig.delay.is_some(),
            confidence: None,
            revealed_at: None,
            source_mechanism: target.source_mech.to_string(),
            endpoint_role: target.endpoint_role.map(str::to_string),
            target_role: target.target_role.map(str::to_string),
        });
    }
    Ok(())
}

/// Computes unidirectional `st:*` influence graph and Tarjan bounded simple cycles (`DEC-007`).
pub fn derive_st_graph(
    bundle: &MechanismBundle,
    prefixes: &PrefixMap,
) -> SpiResult<StDerivationSummary> {
    let domain_ns = default_domain_ns(prefixes);
    let lookup_map: BTreeMap<String, LookupTable> = bundle
        .lookup_tables
        .iter()
        .map(|t| (t.id.clone(), t.clone()))
        .collect();
    let ctx = AstCtx {
        domain_ns: &domain_ns,
        prefixes,
        lookup_tables: &lookup_map,
    };

    let mut raw_edges = Vec::new();
    for aux in &bundle.aux_formulas {
        let dst = aux_node_iri(&aux.id);
        let source_mech = format!("aux:{}", aux.id);
        push_equation_edges(
            EdgeSpecTarget {
                source_mech: &source_mech,
                dst: &dst,
                flip_polarity: false,
                endpoint_role: None,
                target_role: None,
            },
            Some(&aux.expression),
            aux.equation_spec.as_ref(),
            &ctx,
            &mut raw_edges,
        )?;
    }
    for flow in &bundle.flow_templates {
        let source_mech = format!("flow:{}", flow.id);
        for (ep_opt, flip, ep_role) in [
            (&flow.inflow, false, "inflow"),
            (&flow.outflow, true, "outflow"),
        ] {
            if let Some(ep) = ep_opt {
                let dst = resolve_var_iri(&ep.stock, &domain_ns, prefixes);
                push_equation_edges(
                    EdgeSpecTarget {
                        source_mech: &source_mech,
                        dst: &dst,
                        flip_polarity: flip,
                        endpoint_role: Some(ep_role),
                        target_role: Some(ep.target.as_str()),
                    },
                    Some(&flow.rate_expression),
                    flow.equation_spec.as_ref(),
                    &ctx,
                    &mut raw_edges,
                )?;
            }
        }
    }

    raw_edges.sort_by(|a, b| {
        a.from
            .cmp(&b.from)
            .then_with(|| a.to.cmp(&b.to))
            .then_with(|| a.polarity.cmp(&b.polarity))
            .then_with(|| a.source_mechanism.cmp(&b.source_mechanism))
            .then_with(|| a.endpoint_role.cmp(&b.endpoint_role))
            .then_with(|| a.target_role.cmp(&b.target_role))
    });
    for (idx, e) in raw_edges.iter_mut().enumerate() {
        e.edge_iri = format!("urn:rena:st:edge:{idx}");
    }

    let (loops, truncated_cycles) = find_bounded_tarjan_loops(&raw_edges);
    Ok(StDerivationSummary {
        edges: raw_edges,
        loops,
        truncated_cycles,
    })
}
