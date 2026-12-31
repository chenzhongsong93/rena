use crate::compile_match::local_name;
use crate::expr::{collect_aux_deps, parse_expr, CmpOp, Expr, MAX_EXPR_DEPTH};
use rena_world_spi::{
    BoundaryKind, EquationSpec, GraphEffect, MechanismBundle, PrefixMap, SpiResult, WorldView,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrphanStockKind {
    Isolated,
    WriteOnlySink,
    OutsideAnchorSlice,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrphanStockFinding {
    pub stock_key: String,
    pub kind: OrphanStockKind,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackwardSliceReport {
    pub shadow_mode: bool,
    pub anchor_roots: BTreeSet<String>,
    pub protected_dormant_seeds: BTreeSet<String>,
    pub invariant_targets_excluded: BTreeSet<String>,
    pub reachable_stocks: BTreeSet<String>,
    pub reachable_flows: BTreeSet<String>,
    pub reachable_aux: BTreeSet<String>,
    pub reachable_delays: BTreeSet<String>,
    pub reachable_thresholds: BTreeSet<String>,
    pub reachable_actions: BTreeSet<String>,
    pub pruned_flows: BTreeSet<String>,
    pub pruned_aux: BTreeSet<String>,
    pub orphan_stocks: Vec<OrphanStockFinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NodeId {
    Stock(String),
    Aux(String),
    Delay(String),
    Flow(String),
    Threshold(String),
    Action(String),
}

fn canon_stock(prefixes: &PrefixMap, raw: &str) -> String {
    let trimmed = raw.trim();
    let prop = trimmed.rsplit_once('.').map_or(trimmed, |(_, rhs)| rhs);
    local_name(&prefixes.expand(prop)).to_string()
}

fn resolve_target_stock(
    prefixes: &PrefixMap,
    raw: &str,
    _known_stocks: &BTreeSet<String>,
) -> String {
    canon_stock(prefixes, raw)
}

fn collect_expr_deps(
    expr: &Expr,
    prefixes: &PrefixMap,
    out_stocks: &mut BTreeSet<String>,
    out_aux: &mut BTreeSet<String>,
    out_delays: &mut BTreeSet<String>,
) {
    collect_aux_deps(expr, out_aux);
    let mut stack = vec![(expr, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if depth > MAX_EXPR_DEPTH {
            continue;
        }
        match node {
            Expr::Field { target, prop } if target == "aux" => {
                out_aux.insert(prop.clone());
            }
            Expr::Field { target, prop } if target == "delay" => {
                out_delays.insert(prop.clone());
            }
            Expr::Field { prop, .. } => {
                out_stocks.insert(canon_stock(prefixes, prop));
            }
            Expr::Lookup { arg, .. } | Expr::UnaryNeg(arg) => stack.push((arg, depth + 1)),
            Expr::Binary { left, right, .. } | Expr::Compare { left, right, .. } => {
                stack.push((left, depth + 1));
                stack.push((right, depth + 1));
            }
            Expr::Call { args, .. } => stack.extend(args.iter().map(|a| (a, depth + 1))),
            Expr::Number { .. } | Expr::EntityRef(_) => {}
        }
    }
}

fn add_edge(adj: &mut BTreeMap<NodeId, BTreeSet<NodeId>>, from: NodeId, to: NodeId) {
    adj.entry(from).or_default().insert(to);
}

fn bfs_nodes(
    adj: &BTreeMap<NodeId, BTreeSet<NodeId>>,
    seeds: impl IntoIterator<Item = NodeId>,
) -> BTreeSet<NodeId> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    for s in seeds {
        if visited.insert(s.clone()) {
            queue.push_back(s);
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(nexts) = adj.get(&cur) {
            for nx in nexts {
                if visited.insert(nx.clone()) {
                    queue.push_back(nx.clone());
                }
            }
        }
    }
    visited
}

#[derive(Default)]
struct GraphAcc {
    adj: BTreeMap<NodeId, BTreeSet<NodeId>>,
    all_stocks: BTreeSet<String>,
    all_writers: BTreeSet<String>,
    all_readers: BTreeSet<String>,
}

impl GraphAcc {
    fn link_writer(&mut self, stock: String, owner: &NodeId) {
        self.all_stocks.insert(stock.clone());
        self.all_writers.insert(stock.clone());
        add_edge(&mut self.adj, NodeId::Stock(stock), owner.clone());
    }
    fn link_reader(&mut self, stock: String, owner: &NodeId) {
        self.all_stocks.insert(stock.clone());
        self.all_readers.insert(stock.clone());
        add_edge(&mut self.adj, owner.clone(), NodeId::Stock(stock));
    }
    fn record_effects(&mut self, effects: &[GraphEffect], prefixes: &PrefixMap, owner: &NodeId) {
        for eff in effects {
            match eff {
                GraphEffect::SetScalar { stock, .. } => {
                    self.link_writer(canon_stock(prefixes, stock), owner);
                }
                GraphEffect::JumpStock { stock, .. } => {
                    let k = canon_stock(prefixes, stock);
                    self.link_writer(k.clone(), owner);
                    self.all_readers.insert(k);
                }
                _ => {}
            }
        }
    }
    fn link_parsed(
        &mut self,
        expr: &Expr,
        prefixes: &PrefixMap,
        owner: &NodeId,
        mut flow_conn: Option<&mut BTreeSet<String>>,
    ) {
        let (mut stocks, mut aux, mut delays) = (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        collect_expr_deps(expr, prefixes, &mut stocks, &mut aux, &mut delays);
        for s in stocks {
            if let Some(fc) = flow_conn.as_deref_mut() {
                fc.insert(s.clone());
            }
            self.link_reader(s, owner);
        }
        for a in aux {
            add_edge(&mut self.adj, owner.clone(), NodeId::Aux(a));
        }
        for d in delays {
            add_edge(&mut self.adj, owner.clone(), NodeId::Delay(d));
        }
    }
    fn record_expr(&mut self, src: &str, prefixes: &PrefixMap, owner: &NodeId) -> SpiResult<()> {
        if !src.trim().is_empty() {
            let expr = parse_expr(src)?;
            self.link_parsed(&expr, prefixes, owner, None);
        }
        Ok(())
    }
    fn record_flow_expr(
        &mut self,
        src: &str,
        prefixes: &PrefixMap,
        owner: &NodeId,
        flow_conn: &mut BTreeSet<String>,
    ) -> SpiResult<()> {
        if !src.trim().is_empty() {
            let expr = parse_expr(src)?;
            self.link_parsed(&expr, prefixes, owner, Some(flow_conn));
        }
        Ok(())
    }
}

/// Computes question/attractor-driven backward dependency slice + shadow orphan stock check (`DEC-013`).
pub fn analyze_backward_slice(
    bundle: &MechanismBundle,
    view: Option<&dyn WorldView>,
    extra_roots: &[String],
) -> SpiResult<BackwardSliceReport> {
    let empty_prefix = PrefixMap::with_standard_defaults();
    let prefixes = view.map(|v| v.prefixes()).unwrap_or(&empty_prefix);
    analyze_backward_slice_with_prefixes(bundle, prefixes, extra_roots)
}

/// Computes backward dependency slice using pre-resolved prefixes without loading full branch triples.
pub fn analyze_backward_slice_with_prefixes(
    bundle: &MechanismBundle,
    prefixes: &PrefixMap,
    extra_roots: &[String],
) -> SpiResult<BackwardSliceReport> {
    let mut g = GraphAcc::default();
    let (
        mut boundary_declared_stocks,
        mut flow_connected,
        mut all_flows,
        mut all_aux,
        mut strict_invariant_stocks,
    ) = (
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
        BTreeSet::new(),
    );

    for b in &bundle.stock_boundaries {
        let sk = canon_stock(prefixes, &b.stock);
        g.all_stocks.insert(sk.clone());
        boundary_declared_stocks.insert(sk.clone());
        if b.kind == BoundaryKind::StrictInvariant {
            strict_invariant_stocks.insert(sk);
        }
    }
    for f in &bundle.flow_templates {
        all_flows.insert(f.id.clone());
        let fnode = NodeId::Flow(f.id.clone());
        for ep in [&f.outflow, &f.inflow].into_iter().flatten() {
            let sk = canon_stock(prefixes, &ep.stock);
            flow_connected.insert(sk.clone());
            g.link_writer(sk, &fnode);
        }
        g.record_flow_expr(&f.rate_expression, prefixes, &fnode, &mut flow_connected)?;
        if let Some(cond) = &f.active_when {
            g.record_flow_expr(cond, prefixes, &fnode, &mut flow_connected)?;
        }
        match &f.equation_spec {
            Some(EquationSpec::Qualitative { drivers, .. }) => {
                for d in drivers {
                    let s = canon_stock(prefixes, &d.target);
                    flow_connected.insert(s.clone());
                    g.link_reader(s, &fnode);
                }
            }
            Some(EquationSpec::Calibrated { expr, .. }) => {
                g.record_flow_expr(expr, prefixes, &fnode, &mut flow_connected)?;
            }
            None => {}
        }
    }
    for aux in &bundle.aux_formulas {
        all_aux.insert(aux.id.clone());
        let anode = NodeId::Aux(aux.id.clone());
        g.record_expr(&aux.expression, prefixes, &anode)?;
        match &aux.equation_spec {
            Some(EquationSpec::Qualitative { drivers, .. }) => {
                for d in drivers {
                    g.link_reader(canon_stock(prefixes, &d.target), &anode);
                }
            }
            Some(EquationSpec::Calibrated { expr, .. }) => g.record_expr(expr, prefixes, &anode)?,
            None => {}
        }
    }
    for d in &bundle.delay_chains {
        let dnode = NodeId::Delay(d.id.clone());
        g.record_expr(&d.input_expression, prefixes, &dnode)?;
        g.record_expr(&d.delay_time_expression, prefixes, &dnode)?;
        if let Some(init_s) = &d.initial_output_expression {
            g.record_expr(init_s, prefixes, &dnode)?;
        }
    }
    for rule in &bundle.threshold_rules {
        let rnode = NodeId::Threshold(rule.id.clone());
        g.record_expr(&rule.condition, prefixes, &rnode)?;
        g.record_effects(&rule.graph_effects, prefixes, &rnode);
    }
    for act in &bundle.action_schemas {
        let anode = NodeId::Action(act.id.clone());
        g.record_effects(&act.effects, prefixes, &anode);
        for precond in &act.preconditions {
            scan_precondition_readers(precond, prefixes, &mut g, &anode);
        }
    }

    let all_stocks = g.all_stocks;
    let all_writers = g.all_writers;
    let all_readers = g.all_readers;
    let adj = g.adj;

    // Roots come strictly from Question/Attractor anchors + caller extra_roots (NEVER StrictInvariant).
    let mut anchor_roots = BTreeSet::new();
    let mut dormant_seed_roots = BTreeSet::new();
    let mut threshold_focus_seeds = BTreeSet::new();
    for a in &bundle.anchors {
        let mut targets = BTreeSet::new();
        if let Some(ts) = &a.target_stock {
            targets.insert(resolve_target_stock(prefixes, ts, &all_stocks));
        }
        for fe in &a.focus_entities {
            let norm = resolve_target_stock(prefixes, fe, &all_stocks);
            if all_stocks.contains(&norm) {
                targets.insert(norm);
            }
        }
        if let Some(cond) = &a.activation_condition {
            if let Ok(expr) = parse_expr(cond.trim()) {
                let (mut ra, mut rd) = (BTreeSet::new(), BTreeSet::new());
                collect_expr_deps(&expr, prefixes, &mut targets, &mut ra, &mut rd);
            }
        }
        if a.is_dormant_seed() {
            dormant_seed_roots.extend(targets);
        } else {
            anchor_roots.extend(targets);
            for fe in &a.focus_entities {
                let norm = canon_stock(prefixes, fe);
                for r in &bundle.threshold_rules {
                    if canon_stock(prefixes, &r.match_type) == norm {
                        threshold_focus_seeds.insert(NodeId::Threshold(r.id.clone()));
                    }
                }
            }
        }
    }
    for er in extra_roots {
        anchor_roots.insert(resolve_target_stock(prefixes, er, &all_stocks));
    }

    let (mut active_seeds, dormant_seeds): (Vec<NodeId>, Vec<NodeId>) = (
        anchor_roots
            .iter()
            .map(|s| NodeId::Stock(s.clone()))
            .collect(),
        dormant_seed_roots
            .iter()
            .map(|s| NodeId::Stock(s.clone()))
            .collect(),
    );
    active_seeds.extend(threshold_focus_seeds);
    let dormant = Partitioned::from_nodes(bfs_nodes(&adj, dormant_seeds));
    let reached = Partitioned::from_nodes(bfs_nodes(&adj, active_seeds));
    let mut protected_dormant_seeds = dormant_seed_roots;
    protected_dormant_seeds.extend(dormant.stocks);

    let pruned_flows = prune_unreachable(
        &all_flows,
        &reached.flows,
        &dormant.flows,
        !anchor_roots.is_empty(),
    );
    let pruned_aux = prune_unreachable(
        &all_aux,
        &reached.aux,
        &dormant.aux,
        !anchor_roots.is_empty(),
    );

    let referenced_anchor_stocks: BTreeSet<String> = anchor_roots
        .union(&protected_dormant_seeds)
        .cloned()
        .collect();
    let invariant_targets_excluded: BTreeSet<String> = strict_invariant_stocks
        .difference(&referenced_anchor_stocks)
        .cloned()
        .collect();

    let mut orphan_stocks = Vec::new();
    for stock in &all_stocks {
        if protected_dormant_seeds.contains(stock) {
            continue;
        }
        let (has_w, has_r, anchored) = (
            all_writers.contains(stock),
            all_readers.contains(stock),
            referenced_anchor_stocks.contains(stock),
        );
        if boundary_declared_stocks.contains(stock) && !has_w && !has_r && !anchored {
            orphan_stocks.push(orphan(stock, OrphanStockKind::Isolated));
        } else if has_w && !has_r && !anchored {
            orphan_stocks.push(orphan(stock, OrphanStockKind::WriteOnlySink));
        } else if !anchor_roots.is_empty()
            && (flow_connected.contains(stock) || has_w)
            && !reached.stocks.contains(stock)
        {
            orphan_stocks.push(orphan(stock, OrphanStockKind::OutsideAnchorSlice));
        }
    }

    Ok(BackwardSliceReport {
        shadow_mode: true,
        anchor_roots,
        protected_dormant_seeds,
        invariant_targets_excluded,
        reachable_stocks: reached.stocks,
        reachable_flows: reached.flows,
        reachable_aux: reached.aux,
        reachable_delays: reached.delays,
        reachable_thresholds: reached.thresholds,
        reachable_actions: reached.actions,
        pruned_flows,
        pruned_aux,
        orphan_stocks,
    })
}

#[derive(Default)]
struct Partitioned {
    stocks: BTreeSet<String>,
    flows: BTreeSet<String>,
    aux: BTreeSet<String>,
    delays: BTreeSet<String>,
    thresholds: BTreeSet<String>,
    actions: BTreeSet<String>,
}

impl Partitioned {
    fn from_nodes(nodes: impl IntoIterator<Item = NodeId>) -> Self {
        let mut out = Self::default();
        for n in nodes {
            match n {
                NodeId::Stock(s) => out.stocks.insert(s),
                NodeId::Flow(s) => out.flows.insert(s),
                NodeId::Aux(s) => out.aux.insert(s),
                NodeId::Delay(s) => out.delays.insert(s),
                NodeId::Threshold(s) => out.thresholds.insert(s),
                NodeId::Action(s) => out.actions.insert(s),
            };
        }
        out
    }
}

fn orphan(stock_key: &str, kind: OrphanStockKind) -> OrphanStockFinding {
    let detail = match kind {
        OrphanStockKind::Isolated => {
            format!("stock '{stock_key}' has zero readers and zero writers (isolated candidate)")
        }
        OrphanStockKind::WriteOnlySink => format!(
            "stock '{stock_key}' is mutated by flows/actions but read by no equation or anchor"
        ),
        OrphanStockKind::OutsideAnchorSlice => {
            format!("stock '{stock_key}' lies outside active Question/Attractor backward slice")
        }
    };
    OrphanStockFinding {
        stock_key: stock_key.to_string(),
        kind,
        detail,
    }
}

fn prune_unreachable(
    all: &BTreeSet<String>,
    reached: &BTreeSet<String>,
    protected: &BTreeSet<String>,
    has_roots: bool,
) -> BTreeSet<String> {
    if !has_roots && reached.is_empty() {
        return BTreeSet::new();
    }
    all.iter()
        .filter(|k| !reached.contains(*k) && !protected.contains(*k))
        .cloned()
        .collect()
}

fn expr_has_numeric_signal(
    expr: &Expr,
    known_stocks: &BTreeSet<String>,
    prefixes: &PrefixMap,
) -> bool {
    let mut stack = vec![expr];
    while let Some(node) = stack.pop() {
        match node {
            Expr::Number { .. }
            | Expr::Binary { .. }
            | Expr::UnaryNeg(_)
            | Expr::Lookup { .. }
            | Expr::Call { .. } => return true,
            Expr::Compare {
                op: CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge,
                ..
            } => return true,
            Expr::Field { target, prop }
                if target != "aux"
                    && target != "delay"
                    && known_stocks.contains(&canon_stock(prefixes, prop)) =>
            {
                return true
            }
            Expr::Compare { left, right, .. } => stack.extend([left.as_ref(), right.as_ref()]),
            Expr::Field { .. } | Expr::EntityRef(_) => {}
        }
    }
    false
}

fn scan_precondition_readers(
    precond: &str,
    prefixes: &PrefixMap,
    g: &mut GraphAcc,
    owner: &NodeId,
) {
    for clause in precond.split("||").flat_map(|d| d.split("&&")) {
        if let Ok(expr) = parse_expr(clause.trim()) {
            if !clause.trim().is_empty() && expr_has_numeric_signal(&expr, &g.all_stocks, prefixes)
            {
                g.link_parsed(&expr, prefixes, owner, None);
            }
        }
    }
}
