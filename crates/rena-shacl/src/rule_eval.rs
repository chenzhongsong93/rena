//! SHACL 1.2 Rules 执行面（全面对齐 W3C shacl12-inference-rules）：
//! - 逐层（layer 升序）→ 层前 expected derived triples（与 derived 分离存储）
//! - run-once 规则单迭代（按 order 分批，跨形状与迭代按 `(rule, focus)` 去重执行一次）
//! - do-while 迭代规则至无新增：同 `(order)` 批次内所有规则与所有 focus 节点共享同批前快照，
//!   批末提交到 derived，下一更大 `order` 批次立即可见
//! - 支持 `RuleKind::Sparql`（含 `SPARQLRuleTemplate` 参数预绑）与 `RuleKind::Triple`（笛卡尔积+跳过非法三元组+失败透传）
//! - `UnionSnapshot::quads_in_graph` 支持 `<urn:graph:base>` 读取原始基图；全层毕清扫 `sh:tempTriple`

use crate::engine::{
    expand_targets, extract_sparql_node_query, is_shape_deactivated, meets_conditions, EvalCx,
};
use crate::error::ShaclError;
use crate::nodeexpr::{eval_node_expr, Scope};
use crate::rule::{collect_derived_sources, RuleKind, RuleSet, ShaclRule};
use crate::shape::{sh, term_key, ShapesGraph};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Graph, ReadOnlySnapshot};
use std::collections::{HashMap, HashSet};

const BASE_GRAPH_URN: &str = "urn:graph:base";

/// 引擎守卫
#[derive(Debug, Clone, Copy)]
pub struct RuleLimits {
    /// do-while 迭代上限（跨层累计）
    pub max_iterations: usize,
    /// 派生三元组驻留上限
    pub max_inferred: usize,
}

impl Default for RuleLimits {
    fn default() -> Self {
        Self {
            max_iterations: 10_000,
            max_inferred: 1_000_000,
        }
    }
}

/// 规则执行产出
#[derive(Debug, Clone, Default)]
pub struct RulesOutcome {
    /// 净派生三元组（层尾派生集剔除 + 临时三元组剔除后的终态）
    pub inferred: Vec<Quad>,
    /// WARN 通道
    pub warnings: Vec<String>,
}

/// 规则执行主入口。
pub fn execute_rules(
    data: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    shapes_quads: &[Quad],
    rules: &RuleSet,
    sparql: &dyn crate::sparql_eval::SparqlEvaluator,
    limits: &RuleLimits,
) -> Result<RulesOutcome, ShaclError> {
    let mut derived: Vec<Quad> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut iterations = 0usize;
    let mut executed_run_once: HashSet<(String, Option<String>)> = HashSet::new();

    for layer in &rules.layers {
        // 层前：expected derived triples 独立存放于 expected_triples（不混入 derived）
        let expected_triples = compute_expected_triples(
            layer,
            data,
            shapes,
            shapes_quads,
            &derived,
            sparql,
            &mut warnings,
        )?;

        let once_rules: Vec<&ShaclRule> = layer.iter().filter(|r| r.run_once).collect();
        let iter_rules: Vec<&ShaclRule> = layer.iter().filter(|r| !r.run_once).collect();

        if !once_rules.is_empty() {
            run_order_batches(
                &once_rules,
                data,
                shapes,
                shapes_quads,
                &mut derived,
                &expected_triples,
                sparql,
                &mut warnings,
                &mut executed_run_once,
            )?;
            iterations += 1;
            guard_iterations(iterations, limits)?;
            guard_inferred(derived.len(), limits)?;
        }

        if !iter_rules.is_empty() {
            loop {
                let before = derived.len();
                run_order_batches(
                    &iter_rules,
                    data,
                    shapes,
                    shapes_quads,
                    &mut derived,
                    &expected_triples,
                    sparql,
                    &mut warnings,
                    &mut executed_run_once,
                )?;
                iterations += 1;
                guard_iterations(iterations, limits)?;
                guard_inferred(derived.len(), limits)?;
                if derived.len() == before {
                    break;
                }
            }
        }
        // 层尾：expected_triples 随作用域自然释放；所有由规则推理得到（即便是同键的 expected triple）
        // 已真实进入 derived 并保留（expectedPredicate-also-inferred）。
    }

    // 全层毕：删临时三元组及其 reifier（sh:tempTriple true 的 reifier 语句集）
    let temp_reifiers: HashSet<String> = derived
        .iter()
        .filter(|q| {
            q.p.0 == sh("tempTriple").0
                && matches!(&q.o, Term::Literal(l) if l.lexical == "true" || l.lexical == "1")
        })
        .map(|q| term_key(&q.s))
        .collect();
    if !temp_reifiers.is_empty() {
        let reifies =
            NamedNode::new("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies".to_string());
        let temp_triple_keys: HashSet<String> = derived
            .iter()
            .filter(|rq| rq.p == reifies && temp_reifiers.contains(&term_key(&rq.s)))
            .filter_map(|rq| match &rq.o {
                Term::Triple(tt) => Some(format!(
                    "{}|{}|{}",
                    term_key(tt.s()),
                    tt.p.0,
                    term_key(tt.o())
                )),
                _ => None,
            })
            .collect();
        derived.retain(|q| {
            if temp_reifiers.contains(&term_key(&q.s)) {
                return false;
            }
            let tk = format!("{}|{}|{}", term_key(&q.s), q.p.0, term_key(&q.o));
            !temp_triple_keys.contains(&tk)
        });
    }

    Ok(RulesOutcome {
        inferred: derived,
        warnings,
    })
}

fn compute_expected_triples(
    layer: &[ShaclRule],
    data: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    shapes_quads: &[Quad],
    derived: &[Quad],
    sparql: &dyn crate::sparql_eval::SparqlEvaluator,
    warnings: &mut Vec<String>,
) -> Result<Vec<Quad>, ShaclError> {
    let mut preds = HashSet::new();
    for r in layer {
        for p in &r.expected_predicates {
            preds.insert(p.0.clone());
        }
    }
    if preds.is_empty() {
        return Ok(Vec::new());
    }
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in shapes_quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let sources = collect_derived_sources(&by_subject, &preds);
    let union = UnionSnapshot::new(data, derived);
    let mut cx = EvalCx::for_node_expr(&union, shapes, Some(sparql));
    let prop_pred = sh("property");
    let mut staged: Vec<Quad> = Vec::new();
    let mut staged_keys: HashSet<String> = HashSet::new();

    for src in &sources {
        let Some(pshape) = shapes.get(&src.shape) else {
            warnings.push(format!(
                "派生值源形状未入 ShapesGraph（WARN）: {}",
                term_key(&src.shape)
            ));
            continue;
        };
        if is_shape_deactivated(pshape, &mut cx) {
            continue;
        }
        if let Some(f) = cx.failure.take() {
            return Err(ShaclError::EvalError(f));
        }

        let mut focus_set: Vec<Term> = Vec::new();
        let mut seen_focus: HashSet<String> = HashSet::new();
        for hq in shapes_quads
            .iter()
            .filter(|q| q.p == prop_pred && q.o == src.shape)
        {
            let Some(host) = shapes.get(&hq.s) else {
                continue;
            };
            if is_shape_deactivated(host, &mut cx) {
                continue;
            }
            if let Some(f) = cx.failure.take() {
                return Err(ShaclError::EvalError(f));
            }
            for focus in expand_targets(&mut cx, host)? {
                if seen_focus.insert(term_key(&focus)) {
                    focus_set.push(focus);
                }
            }
        }
        for focus in expand_targets(&mut cx, pshape)? {
            if seen_focus.insert(term_key(&focus)) {
                focus_set.push(focus);
            }
        }
        if let Some(f) = cx.failure.take() {
            return Err(ShaclError::EvalError(f));
        }

        for focus in focus_set {
            let asserted = union
                .quads(Some(&focus), Some(&src.predicate), None)
                .next()
                .is_some();
            let mut values: Vec<Term> = Vec::new();
            for vnode in &src.values {
                if let Some((is_select, query)) = extract_sparql_node_query(shapes_quads, vnode) {
                    let mut pb = HashMap::new();
                    pb.insert("this".to_string(), focus.clone());
                    let rows = sparql.select(&union, &query, &pb)?;
                    for row in rows {
                        let mut keys: Vec<&String> = row.keys().collect();
                        keys.sort();
                        if is_select {
                            if let Some(v) = keys
                                .into_iter()
                                .find(|k| *k != "this")
                                .and_then(|k| row.get(k))
                            {
                                values.push(v.clone());
                            }
                        } else if let Some(v) = row.get(crate::fnexpr::FN_EXPR_OUT_VAR) {
                            values.push(v.clone());
                        }
                    }
                } else {
                    let scope = Scope {
                        focus: Some(focus.clone()),
                        vars: HashMap::new(),
                    };
                    let produced =
                        eval_node_expr(vnode, &union, shapes, shapes_quads, &scope, Some(sparql))?;
                    values.extend(produced);
                }
            }
            if values.is_empty() && !asserted {
                if let Some(dv) = &src.default_value {
                    let scope = Scope {
                        focus: Some(focus.clone()),
                        vars: HashMap::new(),
                    };
                    let produced =
                        eval_node_expr(dv, &union, shapes, shapes_quads, &scope, Some(sparql))?;
                    values.extend(produced);
                }
            }
            for v in values {
                let q = Quad::triple(focus.clone(), src.predicate.clone(), v);
                let already = union
                    .quads(Some(&q.s), Some(&q.p), Some(&q.o))
                    .any(|uq| uq.g.is_none());
                if !already && staged_keys.insert(quad_key(&q)) {
                    staged.push(q);
                }
            }
        }
    }
    Ok(staged)
}

/// 按 `(order)` 分批执行：同批规则及同规则的所有 focus 节点共享同批前快照，批末统一提交到 `derived`
#[allow(clippy::too_many_arguments)]
fn run_order_batches(
    rules: &[&ShaclRule],
    data: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    shapes_quads: &[Quad],
    derived: &mut Vec<Quad>,
    expected_triples: &[Quad],
    sparql: &dyn crate::sparql_eval::SparqlEvaluator,
    warnings: &mut Vec<String>,
    executed_run_once: &mut HashSet<(String, Option<String>)>,
) -> Result<(), ShaclError> {
    let mut batches: Vec<Vec<&ShaclRule>> = Vec::new();
    for &r in rules {
        if r.deactivated {
            continue;
        }
        if let Some(last) = batches.last_mut() {
            if last[0].order.total_cmp(&r.order) == std::cmp::Ordering::Equal {
                last.push(r);
                continue;
            }
        }
        batches.push(vec![r]);
    }

    for batch in batches {
        let mut batch_staged: Vec<Quad> = Vec::new();
        {
            let union = UnionSnapshot::with_temp(data, derived, expected_triples);
            for rule in &batch {
                let rk = term_key(&rule.id);
                if rule.shapes.is_empty() {
                    if rule.run_once && !executed_run_once.insert((rk, None)) {
                        continue;
                    }
                    let mut cx = EvalCx::for_node_expr(&union, shapes, Some(sparql));
                    if !rule.conditions.is_empty() {
                        // 全局规则通常无条件；若有条件则无焦点不执行
                        continue;
                    }
                    if let Some(f) = cx.failure.take() {
                        return Err(ShaclError::EvalError(f));
                    }
                    let quads =
                        eval_rule_for_focus(rule, None, &union, shapes, shapes_quads, sparql)?;
                    batch_staged.extend(quads);
                } else {
                    let mut cx = EvalCx::for_node_expr(&union, shapes, Some(sparql));
                    let mut focus_set: Vec<Term> = Vec::new();
                    let mut seen: HashSet<String> = HashSet::new();
                    for shape_id in &rule.shapes {
                        let Some(shape) = shapes.get(shape_id) else {
                            warnings.push(format!(
                                "sh:rule 链接形状未解析（WARN）: {}",
                                term_key(shape_id)
                            ));
                            continue;
                        };
                        if is_shape_deactivated(shape, &mut cx) {
                            continue;
                        }
                        if let Some(f) = cx.failure.take() {
                            return Err(ShaclError::EvalError(f));
                        }
                        for focus in expand_targets(&mut cx, shape)? {
                            if seen.insert(term_key(&focus)) {
                                focus_set.push(focus);
                            }
                        }
                        if let Some(f) = cx.failure.take() {
                            return Err(ShaclError::EvalError(f));
                        }
                    }
                    for focus in focus_set {
                        let fk = term_key(&focus);
                        if !rule.conditions.is_empty()
                            && !meets_conditions(&focus, &rule.conditions, &mut cx)
                        {
                            if let Some(f) = cx.failure.take() {
                                return Err(ShaclError::EvalError(f));
                            }
                            continue;
                        }
                        if let Some(f) = cx.failure.take() {
                            return Err(ShaclError::EvalError(f));
                        }
                        if rule.run_once && !executed_run_once.insert((rk.clone(), Some(fk))) {
                            continue;
                        }
                        let quads = eval_rule_for_focus(
                            rule,
                            Some(&focus),
                            &union,
                            shapes,
                            shapes_quads,
                            sparql,
                        )?;
                        batch_staged.extend(quads);
                    }
                }
            }
        }
        push_new(derived, batch_staged, data);
    }
    Ok(())
}

fn eval_rule_for_focus(
    rule: &ShaclRule,
    focus: Option<&Term>,
    snapshot: &dyn ReadOnlySnapshot,
    shapes: &ShapesGraph,
    shapes_quads: &[Quad],
    sparql: &dyn crate::sparql_eval::SparqlEvaluator,
) -> Result<Vec<Quad>, ShaclError> {
    match &rule.kind {
        RuleKind::Sparql {
            construct,
            prebound_params,
        } => {
            let mut prebound = HashMap::new();
            if let Some(f) = focus {
                prebound.insert("this".to_string(), f.clone());
            }
            for (k, v) in prebound_params {
                prebound.insert(k.clone(), v.clone());
            }
            sparql.construct(snapshot, construct, &prebound)
        }
        RuleKind::Triple {
            subjects,
            predicates,
            objects,
        } => {
            let scope = Scope {
                focus: focus.cloned(),
                vars: HashMap::new(),
            };
            let eval_list = |exprs: &[Term]| -> Result<Vec<Term>, ShaclError> {
                let mut out = Vec::new();
                for expr in exprs {
                    if *expr == Term::NamedNode(sh("this")) {
                        let Some(f) = &scope.focus else {
                            return Err(ShaclError::EvalError(
                                "全局 sh:TripleRule 禁止无焦点 sh:this".into(),
                            ));
                        };
                        out.push(f.clone());
                    } else {
                        out.extend(eval_node_expr(
                            expr,
                            snapshot,
                            shapes,
                            shapes_quads,
                            &scope,
                            Some(sparql),
                        )?);
                    }
                }
                Ok(out)
            };
            let s_terms = eval_list(subjects)?;
            let p_terms = eval_list(predicates)?;
            let o_terms = eval_list(objects)?;
            let mut out = Vec::new();
            for s in &s_terms {
                if !matches!(s, Term::NamedNode(_) | Term::BlankNode(_)) {
                    continue; // 跳过非 IRI/bnode 主语（TripleRule-skips-ill-formed）
                }
                for p in &p_terms {
                    let Term::NamedNode(pn) = p else {
                        continue; // 跳过非 IRI 谓语（TripleRule-skips-ill-formed）
                    };
                    for o in &o_terms {
                        out.push(Quad::triple(s.clone(), pn.clone(), o.clone()));
                    }
                }
            }
            Ok(out)
        }
    }
}

fn guard_iterations(n: usize, limits: &RuleLimits) -> Result<(), ShaclError> {
    if n > limits.max_iterations {
        return Err(ShaclError::EvalError(format!(
            "规则迭代超守卫（{n} > {}；规范认可引擎哨）",
            limits.max_iterations
        )));
    }
    Ok(())
}

fn guard_inferred(n: usize, limits: &RuleLimits) -> Result<(), ShaclError> {
    if n > limits.max_inferred {
        return Err(ShaclError::EvalError(format!(
            "派生三元组超守卫（{n} > {}；规范认可引擎哨）",
            limits.max_inferred
        )));
    }
    Ok(())
}

/// 推新口径：候选须不在 data（默认图面断言集）∪ derived
fn push_new(derived: &mut Vec<Quad>, quads: Vec<Quad>, data: &dyn ReadOnlySnapshot) {
    let mut existing: HashSet<String> = derived.iter().map(quad_key).collect();
    for q in quads {
        if q.g.is_some() {
            continue;
        }
        let asserted = data
            .quads(Some(&q.s), Some(&q.p), Some(&q.o))
            .any(|bq| bq.g.is_none());
        if asserted {
            continue;
        }
        let k = quad_key(&q);
        if existing.insert(k) {
            derived.push(q);
        }
    }
}

/// 四元组同一性键
pub(crate) fn quad_key(q: &Quad) -> String {
    format!(
        "{:?}|{}|{}|{}",
        q.g.as_ref().map(|g| &g.0),
        q.p.0,
        term_key(&q.s),
        term_key(&q.o)
    )
}

/// 原始快照 ∪ 派生集（可选叠加层内 expected_triples）的只读并集视图
pub struct UnionSnapshot<'a> {
    base: &'a dyn ReadOnlySnapshot,
    extra: &'a [Quad],
    temp: &'a [Quad],
}

impl<'a> UnionSnapshot<'a> {
    /// 构造默认图并集视图（base ∪ extra）
    pub fn new(base: &'a dyn ReadOnlySnapshot, extra: &'a [Quad]) -> Self {
        Self {
            base,
            extra,
            temp: &[],
        }
    }

    /// 构造带层前 expected derived triples 的并集视图（base ∪ extra ∪ temp）
    pub(crate) fn with_temp(
        base: &'a dyn ReadOnlySnapshot,
        extra: &'a [Quad],
        temp: &'a [Quad],
    ) -> Self {
        Self { base, extra, temp }
    }
}

impl Graph for UnionSnapshot<'_> {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let extra: Vec<Quad> = self
            .extra
            .iter()
            .chain(self.temp.iter())
            .filter(|q| {
                q.g.is_none()
                    && s.is_none_or(|x| q.s == *x)
                    && p.is_none_or(|x| q.p == *x)
                    && o.is_none_or(|x| q.o == *x)
            })
            .cloned()
            .collect();
        let base = self.base.quads(s, p, o).filter(|q| q.g.is_none());
        let mut seen = HashSet::new();
        Box::new(base.chain(extra).filter(move |q| seen.insert(quad_key(q))))
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.base.named_graphs()
    }
    fn len(&self) -> usize {
        self.quads(None, None, None).count()
    }
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        // SHACL 1.2 <urn:graph:base>：返回未经推理污染的原始数据默认图
        if g.0 == BASE_GRAPH_URN {
            return Box::new(self.base.quads(s, p, o).filter(|q| q.g.is_none()));
        }
        self.base.quads_in_graph(g, s, p, o)
    }
}
