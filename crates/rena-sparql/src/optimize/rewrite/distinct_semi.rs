//! Issue `#212` (`RENA-QUERY-I212-03`): `DISTINCT` 非投影连通分量半连接早去重与纯载荷晚物化。
//!
//! - 全迭代工作栈，严禁递归 `PartialEq`/`Debug`；
//! - 严格以 `Graph(_)`、`Extend`、`Distinct`、`Reduced`、`OrderBy`、`Slice`、`LeftJoin`、
//!   `Minus`、`SemiJoin`、`AntiJoin`、`Union`、`Group`、`Subquery`、`Service`、`Values` 为硬屏障；
//! - 显式递归拒绝 `BlankNode`/`Reified`/`TripleTerm`（不依赖不拒 `BlankNode` 的 `bgp_is_simple_triples_only`）；
//! - `protected = proj ∪ fv(conditions) ∪ fv(all_cluster_filters)`；逐分量校验 `remaining_core` 非空含锚点
//!   且 `shared_vars ⊆ guaranteed_bound(remaining_core)` 后抽离为 `SemiJoin`。

use crate::algebra::{Expr, GraphName, GraphPattern, TriplePattern};
use crate::ast::{PathExpr, PredicatePat, TermPat};
use crate::exec::physical::expr_may_raise_static_error;
use crate::optimize::rewrite::analysis::{
    bgp_is_simple_triples_only, collect_triple_pat_vars, expr_free_vars,
    expr_is_pure_deterministic, node_count, pattern_has_static_error,
};
use std::collections::{HashMap, HashSet};

pub(crate) fn run(
    root: GraphPattern,
    _graph: &GraphName,
    mut budget: usize,
) -> (GraphPattern, bool) {
    let mut changed = false;
    let mut stack: Vec<*mut GraphPattern> = Vec::new();
    let mut root_box = root;
    stack.push(&mut root_box as *mut GraphPattern);

    // 迭代遍历所有节点（仅对命中 Distinct -> Project 的子树原地尝试改写）
    while let Some(ptr) = stack.pop() {
        // Safety: 每个指针来自唯一的 `Box<GraphPattern>` 拥有权节点，入栈后父节点不再访问此子节点。
        let node = unsafe { &mut *ptr };
        if let Some(rewritten) = try_rewrite_distinct(node, &mut budget) {
            *node = rewritten;
            changed = true;
            continue;
        }
        match node {
            GraphPattern::Bgp(_)
            | GraphPattern::Path { .. }
            | GraphPattern::Values { .. }
            | GraphPattern::Empty => {}
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::Distinct(inner)
            | GraphPattern::Reduced(inner)
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Group { inner, .. }
            | GraphPattern::Service { inner, .. } => {
                stack.push(inner.as_mut() as *mut GraphPattern);
            }
            GraphPattern::Subquery { algebra, .. } => {
                stack.push(algebra.as_mut() as *mut GraphPattern);
            }
            GraphPattern::Join(l, r)
            | GraphPattern::Union(l, r)
            | GraphPattern::Minus(l, r)
            | GraphPattern::LeftJoin {
                left: l, right: r, ..
            }
            | GraphPattern::SemiJoin { left: l, right: r }
            | GraphPattern::AntiJoin { left: l, right: r } => {
                stack.push(r.as_mut() as *mut GraphPattern);
                stack.push(l.as_mut() as *mut GraphPattern);
            }
        }
    }
    (root_box, changed)
}

fn comp_has_streaming_semi_path(comp: &[TriplePattern], shared: &[&String]) -> bool {
    if comp.len() == 1 {
        return true;
    }
    if comp.len() != 2 || shared.len() != 1 {
        return false;
    }
    let key = shared[0].as_str();
    let is_shared_attr = |a: &TriplePattern, b: &TriplePattern| {
        matches!(
            (&a.s, &a.p, &a.o, &b.s, &b.p, &b.o),
            (
                TermPat::Iri(_),
                PredicatePat::Iri(p1),
                TermPat::Var(k1),
                TermPat::Var(x),
                PredicatePat::Iri(p2),
                TermPat::Var(k2),
            ) if p1 == p2 && k1 == k2 && x == key && k1 != x
        )
    };
    is_shared_attr(&comp[0], &comp[1]) || is_shared_attr(&comp[1], &comp[0])
}

#[inline]
fn term_pat_has_bnode_or_reified(tp: &TermPat) -> bool {
    let mut stack = vec![tp];
    while let Some(cur) = stack.pop() {
        match cur {
            TermPat::BlankNode(_) | TermPat::Reified(_) | TermPat::TripleTerm(_) => return true,
            TermPat::Var(_) | TermPat::Iri(_) | TermPat::Literal(..) => {}
        }
    }
    false
}

fn triple_pat_safe(tp: &TriplePattern) -> bool {
    if term_pat_has_bnode_or_reified(&tp.s) || term_pat_has_bnode_or_reified(&tp.o) {
        return false;
    }
    matches!(&tp.p, PredicatePat::Iri(_))
        || matches!(&tp.p, PredicatePat::Path(PathExpr::Iri(s)) if s.starts_with('?'))
}

fn expr_has_exists_or_bound(e: &Expr) -> bool {
    let mut stack = vec![e];
    while let Some(cur) = stack.pop() {
        match cur {
            Expr::Exists(_) | Expr::NotExists(_) => return true,
            Expr::FunctionCall { iri, args } => {
                if iri.0.eq_ignore_ascii_case("BOUND") {
                    return true;
                }
                stack.extend(args);
            }
            Expr::Not(a) => stack.push(a),
            Expr::And(l, r)
            | Expr::Or(l, r)
            | Expr::Eq(l, r)
            | Expr::Ne(l, r)
            | Expr::Lt(l, r)
            | Expr::Le(l, r)
            | Expr::Gt(l, r)
            | Expr::Ge(l, r)
            | Expr::Add(l, r)
            | Expr::Sub(l, r)
            | Expr::Mul(l, r)
            | Expr::Div(l, r) => {
                stack.push(l);
                stack.push(r);
            }
            Expr::Variable(_) | Expr::Term(_) => {}
        }
    }
    false
}

struct UnionFind {
    parent: Vec<usize>,
}

impl UnionFind {
    fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
        }
    }
    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            let p = self.parent[x];
            self.parent[x] = self.parent[p];
            x = p;
        }
        x
    }
    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[ra] = rb;
        }
    }
}

fn triple_guaranteed_vars(tp: &TriplePattern, out: &mut HashSet<String>) {
    if let TermPat::Var(v) = &tp.s {
        out.insert(v.clone());
    }
    if let TermPat::Var(v) = &tp.o {
        out.insert(v.clone());
    }
    if let PredicatePat::Path(PathExpr::Iri(v)) = &tp.p {
        if let Some(name) = v.strip_prefix('?') {
            out.insert(name.to_string());
        }
    }
}

fn try_rewrite_distinct(node: &GraphPattern, budget: &mut usize) -> Option<GraphPattern> {
    let GraphPattern::Distinct(d_in) = node else {
        return None;
    };
    let GraphPattern::Project {
        projection,
        inner: p_in,
    } = d_in.as_ref()
    else {
        return None;
    };
    if projection.is_empty() || projection.iter().any(|v| v.0 == "*") {
        return None;
    }
    let proj_set: HashSet<String> = projection.iter().map(|v| v.0.clone()).collect();
    let (body, order_conds): (&GraphPattern, Option<Vec<(Expr, bool)>>) = match p_in.as_ref() {
        GraphPattern::OrderBy { inner, conditions } => {
            for (e, _) in conditions {
                if expr_has_exists_or_bound(e)
                    || !expr_is_pure_deterministic(e)
                    || expr_may_raise_static_error(e)
                {
                    return None;
                }
                let fv = expr_free_vars(e);
                if !fv.is_subset(&proj_set) {
                    return None;
                }
            }
            (inner.as_ref(), Some(conditions.clone()))
        }
        other => (other, None),
    };

    // 硬屏障收集：仅穿透 Bgp / Join / Filter / Empty
    let mut triples: Vec<TriplePattern> = Vec::new();
    let mut filters: Vec<Expr> = Vec::new();
    let mut work = vec![body];
    while let Some(cur) = work.pop() {
        match cur {
            GraphPattern::Empty => {}
            GraphPattern::Bgp(pats) => {
                if !bgp_is_simple_triples_only(pats) || pats.iter().any(|t| !triple_pat_safe(t)) {
                    return None;
                }
                triples.extend(pats.iter().cloned());
            }
            GraphPattern::Join(l, r) => {
                work.push(r);
                work.push(l);
            }
            GraphPattern::Filter { inner, expr } => {
                if expr_has_exists_or_bound(expr)
                    || !expr_is_pure_deterministic(expr)
                    || expr_may_raise_static_error(expr)
                {
                    return None;
                }
                filters.push(expr.clone());
                work.push(inner);
            }
            _ => return None,
        }
    }
    if triples.len() < 2 || pattern_has_static_error(body) {
        return None;
    }

    // 保护集合：projection ∪ fv(conditions) ∪ fv(all_cluster_filters)
    let mut protected: HashSet<String> = proj_set.clone();
    let mut filter_vars: HashSet<String> = HashSet::new();
    for f in &filters {
        let fv = expr_free_vars(f);
        filter_vars.extend(fv.iter().cloned());
        protected.extend(fv);
    }
    if let Some(conds) = &order_conds {
        for (e, _) in conds {
            protected.extend(expr_free_vars(e));
        }
    }

    // 收集每条三元组的变量及非受保护局部变量并查集
    let mut triple_vars: Vec<HashSet<String>> = Vec::with_capacity(triples.len());
    let mut local_id: HashMap<String, usize> = HashMap::new();
    let mut local_names: Vec<String> = Vec::new();
    for tp in &triples {
        let mut vs = HashSet::new();
        collect_triple_pat_vars(tp, &mut vs);
        for v in &vs {
            if !protected.contains(v) && !local_id.contains_key(v) {
                let id = local_names.len();
                local_id.insert(v.clone(), id);
                local_names.push(v.clone());
            }
        }
        triple_vars.push(vs);
    }
    if local_names.is_empty() {
        return None;
    }

    let mut uf = UnionFind::new(local_names.len());
    let mut triple_root: Vec<Option<usize>> = vec![None; triples.len()];
    for (ti, vs) in triple_vars.iter().enumerate() {
        let mut first: Option<usize> = None;
        for v in vs {
            if let Some(&id) = local_id.get(v) {
                match first {
                    None => first = Some(id),
                    Some(f) => uf.union(f, id),
                }
            }
        }
        triple_root[ti] = first;
    }

    let mut comps: HashMap<usize, Vec<usize>> = HashMap::new();
    for (ti, r_opt) in triple_root.iter().enumerate() {
        if let Some(id) = *r_opt {
            comps.entry(uf.find(id)).or_default().push(ti);
        }
    }
    let mut comp_keys: Vec<usize> = comps.keys().copied().collect();
    comp_keys.sort_unstable();

    // 逐分量检验并抽离为 SemiJoin
    let mut alive = vec![true; triples.len()];
    let mut extracted_semis: Vec<Vec<TriplePattern>> = Vec::new();
    let mut est_added_nodes = 0usize;
    for ck in comp_keys {
        if est_added_nodes + 2 > *budget {
            break;
        }
        let idxs = &comps[&ck];
        if idxs.is_empty() {
            continue;
        }
        let in_comp: HashSet<usize> = idxs.iter().copied().collect();
        let mut rem_count = 0usize;
        let mut rem_has_const = false;
        let mut rem_vars = HashSet::new();
        let mut rem_bound = HashSet::new();
        for (ti, tp) in triples.iter().enumerate() {
            if alive[ti] && !in_comp.contains(&ti) {
                rem_count += 1;
                if !matches!(&tp.s, TermPat::Var(_)) || !matches!(&tp.o, TermPat::Var(_)) {
                    rem_has_const = true;
                }
                rem_vars.extend(triple_vars[ti].iter().cloned());
                triple_guaranteed_vars(tp, &mut rem_bound);
            }
        }
        if rem_count == 0 {
            continue;
        }
        let rem_has_filter = filters
            .iter()
            .any(|f| expr_free_vars(f).iter().any(|v| rem_vars.contains(v)));
        if !rem_has_const && !rem_has_filter {
            continue;
        }
        let mut comp_vars = HashSet::new();
        for &ti in idxs {
            comp_vars.extend(triple_vars[ti].iter().cloned());
        }
        let has_exclusive_local = comp_vars
            .iter()
            .any(|v| !protected.contains(v) && !rem_vars.contains(v));
        if !has_exclusive_local {
            continue;
        }
        let shared: Vec<&String> = comp_vars.iter().filter(|v| rem_vars.contains(*v)).collect();
        if shared.is_empty() || shared.iter().any(|v| !rem_bound.contains(*v)) {
            continue;
        }
        // 仅抽离具备对应流式快路径的分量（单三元组 Inl 或对称共享属性 Path D），
        // 避免将多跳外键链（如 BSBM_E10 的 ?offer -> ?v -> <DE>）抽离后落入全表 RightKeyTable。
        let comp_pats: Vec<TriplePattern> = idxs.iter().map(|&ti| triples[ti].clone()).collect();
        if !comp_has_streaming_semi_path(&comp_pats, &shared) {
            continue;
        }
        for &ti in idxs {
            alive[ti] = false;
        }
        extracted_semis.push(comp_pats);
        est_added_nodes += 2;
    }

    if extracted_semis.is_empty() {
        return None;
    }

    // Rule B：纯投影/排序载荷晚物化（仅当至少拆出 1 个 SemiJoin 时触发）
    let mut semi_vars: HashSet<String> = HashSet::new();
    for comp in &extracted_semis {
        for tp in comp {
            collect_triple_pat_vars(tp, &mut semi_vars);
        }
    }
    let mut late_payloads: Vec<TriplePattern> = Vec::new();
    let core_indices: Vec<usize> = (0..triples.len()).filter(|&i| alive[i]).collect();
    for &ti in &core_indices {
        let tp = &triples[ti];
        let (TermPat::Var(kv), PredicatePat::Iri(_), TermPat::Var(pv)) = (&tp.s, &tp.p, &tp.o)
        else {
            continue;
        };
        if kv == pv || !proj_set.contains(pv) || filter_vars.contains(pv) || semi_vars.contains(pv)
        {
            continue;
        }
        let used_elsewhere =
            (0..triples.len()).any(|oi| alive[oi] && oi != ti && triple_vars[oi].contains(pv));
        if used_elsewhere {
            continue;
        }
        // 校验移除 t 后剩余 core 非空且仍必绑 ?k 与全部 SemiJoin 共享变量
        let mut after_bound = HashSet::new();
        let mut after_vars = HashSet::new();
        let mut after_count = 0usize;
        for (oi, otp) in triples.iter().enumerate() {
            if alive[oi] && oi != ti {
                after_count += 1;
                triple_guaranteed_vars(otp, &mut after_bound);
                after_vars.extend(triple_vars[oi].iter().cloned());
            }
        }
        if after_count == 0 || !after_bound.contains(kv) {
            continue;
        }
        let semis_still_bound = extracted_semis.iter().all(|comp| {
            let mut cv = HashSet::new();
            for ctp in comp {
                collect_triple_pat_vars(ctp, &mut cv);
            }
            cv.iter()
                .filter(|v| after_vars.contains(*v) || v == &kv || v == &pv)
                .all(|v| after_bound.contains(v))
        });
        if !semis_still_bound || est_added_nodes + 2 > *budget {
            continue;
        }
        alive[ti] = false;
        late_payloads.push(tp.clone());
        est_added_nodes += 2;
    }

    let core_pats: Vec<TriplePattern> = triples
        .into_iter()
        .enumerate()
        .filter_map(|(i, tp)| alive[i].then_some(tp))
        .collect();
    if core_pats.is_empty() {
        return None;
    }
    let mut plan = GraphPattern::Bgp(core_pats);
    for f in filters {
        plan = GraphPattern::Filter {
            inner: Box::new(plan),
            expr: f,
        };
    }
    for comp in extracted_semis {
        let right = GraphPattern::Bgp(comp);
        plan = GraphPattern::SemiJoin {
            left: Box::new(plan),
            right: Box::new(right),
        };
    }
    if !late_payloads.is_empty() {
        plan = GraphPattern::Join(Box::new(plan), Box::new(GraphPattern::Bgp(late_payloads)));
    }
    if let Some(conditions) = order_conds {
        plan = GraphPattern::OrderBy {
            inner: Box::new(plan),
            conditions,
        };
    }
    let result = GraphPattern::Distinct(Box::new(GraphPattern::Project {
        projection: projection.clone(),
        inner: Box::new(plan),
    }));
    let orig_nodes = node_count(node);
    let new_nodes = node_count(&result);
    if new_nodes > orig_nodes.saturating_add(*budget) {
        return None;
    }
    *budget = (*budget).saturating_sub(new_nodes.saturating_sub(orig_nodes));
    Some(result)
}
