//! SHACL 1.1/1.2 编译期反向路径依赖计划 `ShapeDependencyPlan` 与写后增量维护会话（Issue #152 `T-11`, `T-12`）

use crate::constraint::Constraint;
use crate::engine::{CoreValidator, ShaclValidator};
use crate::error::ShaclError;
use crate::report::{ValidationReport, ValidationResult};
use crate::shape::property_shape::PathExpr;
use crate::shape::target::Target;
use crate::shape::{rdf_nn, rdfs_nn, sh, term_key, Shape, ShapesGraph};
use rena_rdf::term::{NamedNode, Term};
use rena_storage::{ReadOnlySnapshot, ResolvedGraphId, ResolvedTermId};
use std::collections::{HashMap, HashSet, VecDeque};

const MAX_REVERSE_HOPS: usize = 1024;
const MAX_VISITED_NODES: usize = 10_000;
const MAX_DELTA_TRIPLES: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncrementalSafety {
    /// 可安全执行反向路径前缀局部重检
    IncrementalSafe,
    /// 含 sh:Rules / sh:sparql / SparqlComponent / UniqueValuesFor / 递归形状 / 不可局域特征 -> 强制全检
    ForceFull(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub enum ReversePathExpr {
    Pred(NamedNode),
    Inverse(Box<ReversePathExpr>),
    Sequence(Vec<ReversePathExpr>),
    Alternative(Vec<ReversePathExpr>),
    ZeroOrOne(Box<ReversePathExpr>),
    ZeroOrMore(Box<ReversePathExpr>),
    OneOrMore(Box<ReversePathExpr>),
}

#[derive(Clone, Debug)]
pub struct PredicateTrigger {
    pub shape_id: Term,
    /// 若触发命中有界中间节点 anchor，沿 ReversePathExpr 逆向走回焦点候选集
    pub anchor_from_subject: bool,
    pub reify_anchor_mode: Option<bool>,
    pub prefix_back_path: Option<ReversePathExpr>,
}

#[derive(Clone, Debug)]
pub struct ShapeDependencyPlan {
    pub safety: IncrementalSafety,
    pub watch_subclass_of: bool,
    pub watch_rdf_list: bool,
    pub pred_triggers: HashMap<NamedNode, Vec<PredicateTrigger>>,
    pub class_target_triggers: HashMap<Term, Vec<Term>>,
    pub subj_target_triggers: HashMap<NamedNode, Vec<Term>>,
    pub obj_target_triggers: HashMap<NamedNode, Vec<Term>>,
    pub explicit_sh_shape_targets: bool,
    pub recursive_shapes: bool,
    pub max_reverse_hops: usize,
    pub max_visited_nodes: usize,
    pub max_delta_triples: usize,
}

impl ShapeDependencyPlan {
    /// 编译静态依赖图、反向路径前缀触发器与全量门控分类器
    pub fn compile(shapes: &ShapesGraph) -> Self {
        let mut plan = Self {
            safety: IncrementalSafety::IncrementalSafe,
            watch_subclass_of: false,
            watch_rdf_list: false,
            pred_triggers: HashMap::new(),
            class_target_triggers: HashMap::new(),
            subj_target_triggers: HashMap::new(),
            obj_target_triggers: HashMap::new(),
            explicit_sh_shape_targets: true,
            recursive_shapes: false,
            max_reverse_hops: MAX_REVERSE_HOPS,
            max_visited_nodes: MAX_VISITED_NODES,
            max_delta_triples: MAX_DELTA_TRIPLES,
        };

        if crate::rule::entails_rules(shapes.raw_quads()) {
            plan.safety = IncrementalSafety::ForceFull("sh:entailment sh:Rules");
            return plan;
        }

        for root in shapes.shapes() {
            if root.deactivated {
                continue;
            }
            if !root.deactivated_queries.is_empty() {
                plan.safety = IncrementalSafety::ForceFull("sh:deactivated select");
                return plan;
            }
            for t in &root.targets {
                match t {
                    Target::Select(_) => {
                        plan.safety = IncrementalSafety::ForceFull("Target::Select");
                        return plan;
                    }
                    Target::Where(_) => {
                        plan.safety = IncrementalSafety::ForceFull("Target::Where");
                        return plan;
                    }
                    Target::Class(c) | Target::ImplicitClass(c) => {
                        plan.watch_subclass_of = true;
                        plan.class_target_triggers
                            .entry(c.clone())
                            .or_default()
                            .push(root.id.clone());
                    }
                    Target::SubjectsOf(p) => {
                        plan.subj_target_triggers
                            .entry(p.clone())
                            .or_default()
                            .push(root.id.clone());
                    }
                    Target::ObjectsOf(p) => {
                        plan.obj_target_triggers
                            .entry(p.clone())
                            .or_default()
                            .push(root.id.clone());
                    }
                    Target::Node(_) => {}
                }
            }

            let mut visiting: HashSet<String> = HashSet::new();
            plan.visit_shape(shapes, root, &root.id, None, &mut visiting);
            if matches!(plan.safety, IncrementalSafety::ForceFull(_)) {
                return plan;
            }
        }

        plan
    }

    fn visit_shape(
        &mut self,
        shapes: &ShapesGraph,
        shape: &Shape,
        root_id: &Term,
        prefix_to_focus: Option<&PathExpr>,
        visiting: &mut HashSet<String>,
    ) {
        if matches!(self.safety, IncrementalSafety::ForceFull(_)) {
            return;
        }
        let skey = term_key(&shape.id);
        if !visiting.insert(skey.clone()) {
            self.recursive_shapes = true;
            self.safety = IncrementalSafety::ForceFull("recursive shapes");
            return;
        }
        if shape.deactivated {
            visiting.remove(&skey);
            return;
        }
        if !shape.deactivated_queries.is_empty() {
            self.safety = IncrementalSafety::ForceFull("sh:deactivated select");
            visiting.remove(&skey);
            return;
        }
        if !shape.conditions.is_empty() {
            self.safety = IncrementalSafety::ForceFull("sh:condition");
            visiting.remove(&skey);
            return;
        }
        if !shape.values_queries.is_empty()
            || !shape.values_exprs.is_empty()
            || !shape.default_values.is_empty()
        {
            self.safety = IncrementalSafety::ForceFull("sh:values/sh:defaultValue");
            visiting.remove(&skey);
            return;
        }

        let prefix_to_values = match &shape.path {
            Some(p) => {
                self.register_path_triggers(root_id, prefix_to_focus, p);
                Some(compose_seq(prefix_to_focus, p))
            }
            None => prefix_to_focus.cloned(),
        };

        for c in &shape.constraints {
            match c {
                Constraint::SparqlSelect { .. } => {
                    self.safety = IncrementalSafety::ForceFull("sh:sparql SparqlSelect");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::SparqlComponent { .. } => {
                    self.safety = IncrementalSafety::ForceFull("sh:sparql SparqlComponent");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::Closed { .. } | Constraint::ClosedByTypes => {
                    self.safety = IncrementalSafety::ForceFull("sh:closed/sh:ByTypes");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::UniqueValuesFor(_) => {
                    self.safety = IncrementalSafety::ForceFull("sh:uniqueValuesFor");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::Expression(_) | Constraint::NodeByExpression(_) => {
                    self.safety = IncrementalSafety::ForceFull("sh:expression/nodeByExpression");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::MemberShape(_) => {
                    self.safety = IncrementalSafety::ForceFull("sh:memberShape");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::ReifierShape { .. } => {
                    self.safety = IncrementalSafety::ForceFull("sh:reifierShape");
                    visiting.remove(&skey);
                    return;
                }
                Constraint::MinListLength(_)
                | Constraint::MaxListLength(_)
                | Constraint::UniqueMembers(_) => {
                    self.watch_rdf_list = true;
                }
                Constraint::Class(_) | Constraint::RootClass(_) => {
                    self.watch_subclass_of = true;
                    let back = prefix_to_values.as_ref().map(invert_path);
                    self.pred_triggers
                        .entry(rdf_nn("type"))
                        .or_default()
                        .push(PredicateTrigger {
                            shape_id: root_id.clone(),
                            anchor_from_subject: true,
                            reify_anchor_mode: None,
                            prefix_back_path: back,
                        });
                }
                Constraint::Equals(other)
                | Constraint::Disjoint(other)
                | Constraint::LessThan(other)
                | Constraint::LessThanOrEquals(other) => {
                    // Property-pair 比较在 P_to_focus（PropertyShape 的宿主聚焦节点）求值 other_path
                    self.register_path_triggers(root_id, prefix_to_focus, other);
                }
                Constraint::SubsetOf(preds) => {
                    if !preds.is_empty() {
                        let seq = if preds.len() == 1 {
                            PathExpr::Predicate(preds[0].clone())
                        } else {
                            PathExpr::Sequence(
                                preds.iter().cloned().map(PathExpr::Predicate).collect(),
                            )
                        };
                        self.register_path_triggers(root_id, prefix_to_focus, &seq);
                    }
                }
                Constraint::Node(sub)
                | Constraint::Not(sub)
                | Constraint::SomeValue(sub)
                | Constraint::QualifiedValueShape { shape: sub, .. } => {
                    if let Some(sub_shape) = shapes.get(sub) {
                        self.visit_shape(
                            shapes,
                            sub_shape,
                            root_id,
                            prefix_to_values.as_ref(),
                            visiting,
                        );
                    }
                }
                Constraint::And(subs) | Constraint::Or(subs) | Constraint::Xone(subs) => {
                    for sub in subs {
                        if let Some(sub_shape) = shapes.get(sub) {
                            self.visit_shape(
                                shapes,
                                sub_shape,
                                root_id,
                                prefix_to_values.as_ref(),
                                visiting,
                            );
                        }
                    }
                }
                Constraint::MinCount(_)
                | Constraint::MaxCount(_)
                | Constraint::MinInclusive(_)
                | Constraint::MaxInclusive(_)
                | Constraint::MinExclusive(_)
                | Constraint::MaxExclusive(_)
                | Constraint::MinLength(_)
                | Constraint::MaxLength(_)
                | Constraint::Pattern { .. }
                | Constraint::LanguageIn(_)
                | Constraint::UniqueLang(_)
                | Constraint::Datatype(_)
                | Constraint::NodeKind(_)
                | Constraint::HasValue(_)
                | Constraint::In(_)
                | Constraint::SingleLine(_) => {}
            }
            if matches!(self.safety, IncrementalSafety::ForceFull(_)) {
                visiting.remove(&skey);
                return;
            }
        }

        for ps_id in &shape.property_shapes {
            if let Some(ps) = shapes.get(ps_id) {
                self.visit_shape(shapes, ps, root_id, prefix_to_values.as_ref(), visiting);
                if matches!(self.safety, IncrementalSafety::ForceFull(_)) {
                    visiting.remove(&skey);
                    return;
                }
            }
        }

        visiting.remove(&skey);
    }

    fn register_path_triggers(
        &mut self,
        root_id: &Term,
        before_path: Option<&PathExpr>,
        path: &PathExpr,
    ) {
        self.register_path_oriented(root_id, before_path, path, true);
    }

    fn register_path_oriented(
        &mut self,
        root_id: &Term,
        before_path: Option<&PathExpr>,
        path: &PathExpr,
        forward: bool,
    ) {
        match path {
            PathExpr::Predicate(p) => {
                self.pred_triggers
                    .entry(p.clone())
                    .or_default()
                    .push(PredicateTrigger {
                        shape_id: root_id.clone(),
                        anchor_from_subject: forward,
                        reify_anchor_mode: None,
                        prefix_back_path: before_path.map(invert_path),
                    });
            }
            PathExpr::Inverse(inner) => {
                self.register_path_oriented(root_id, before_path, inner, !forward);
            }
            PathExpr::Sequence(steps) => {
                let mut cur_prefix = before_path.cloned();
                if forward {
                    for step in steps {
                        self.register_path_oriented(root_id, cur_prefix.as_ref(), step, true);
                        cur_prefix = Some(compose_seq(cur_prefix.as_ref(), step));
                    }
                } else {
                    for step in steps.iter().rev() {
                        self.register_path_oriented(root_id, cur_prefix.as_ref(), step, false);
                        let inv_step = PathExpr::Inverse(Box::new(step.clone()));
                        cur_prefix = Some(compose_seq(cur_prefix.as_ref(), &inv_step));
                    }
                }
            }
            PathExpr::Alternative(alts) => {
                for a in alts {
                    self.register_path_oriented(root_id, before_path, a, forward);
                }
            }
            PathExpr::ZeroOrOne(inner) => {
                self.register_path_oriented(root_id, before_path, inner, forward);
            }
            PathExpr::ZeroOrMore(inner) | PathExpr::OneOrMore(inner) => {
                // 对递归自身闭包的每步而言，可先经 0..N 次内层步骤从 anchor 回到 before_path 端
                let repeat_prefix = if forward {
                    PathExpr::ZeroOrMore(inner.clone())
                } else {
                    PathExpr::ZeroOrMore(Box::new(PathExpr::Inverse(inner.clone())))
                };
                let step_prefix = compose_seq(before_path, &repeat_prefix);
                self.register_path_oriented(root_id, Some(&step_prefix), inner, forward);
            }
        }
    }
}

fn compose_seq(left: Option<&PathExpr>, right: &PathExpr) -> PathExpr {
    match left {
        None => right.clone(),
        Some(PathExpr::Sequence(ls)) => {
            let mut combined = ls.clone();
            if let PathExpr::Sequence(rs) = right {
                combined.extend(rs.iter().cloned());
            } else {
                combined.push(right.clone());
            }
            PathExpr::Sequence(combined)
        }
        Some(l) => {
            let mut combined = vec![l.clone()];
            if let PathExpr::Sequence(rs) = right {
                combined.extend(rs.iter().cloned());
            } else {
                combined.push(right.clone());
            }
            PathExpr::Sequence(combined)
        }
    }
}

/// 递归反转前向 PathExpr 为 ReversePathExpr
pub fn invert_path(path: &PathExpr) -> ReversePathExpr {
    invert_oriented(path, false)
}

fn invert_oriented(path: &PathExpr, flip_polarity: bool) -> ReversePathExpr {
    // 当 flip_polarity == false 时构造 path^-1；当 flip_polarity == true 时构造 path（双向反转抵消）
    match path {
        PathExpr::Predicate(p) => {
            if flip_polarity {
                ReversePathExpr::Pred(p.clone())
            } else {
                ReversePathExpr::Inverse(Box::new(ReversePathExpr::Pred(p.clone())))
            }
        }
        PathExpr::Inverse(inner) => invert_oriented(inner, !flip_polarity),
        PathExpr::Sequence(steps) => {
            if flip_polarity {
                ReversePathExpr::Sequence(steps.iter().map(|s| invert_oriented(s, true)).collect())
            } else {
                ReversePathExpr::Sequence(
                    steps
                        .iter()
                        .rev()
                        .map(|s| invert_oriented(s, false))
                        .collect(),
                )
            }
        }
        PathExpr::Alternative(alts) => ReversePathExpr::Alternative(
            alts.iter()
                .map(|a| invert_oriented(a, flip_polarity))
                .collect(),
        ),
        PathExpr::ZeroOrOne(inner) => {
            ReversePathExpr::ZeroOrOne(Box::new(invert_oriented(inner, flip_polarity)))
        }
        PathExpr::ZeroOrMore(inner) => {
            ReversePathExpr::ZeroOrMore(Box::new(invert_oriented(inner, flip_polarity)))
        }
        PathExpr::OneOrMore(inner) => {
            ReversePathExpr::OneOrMore(Box::new(invert_oriented(inner, flip_polarity)))
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ShaclDelta {
    pub removed: Vec<(Term, NamedNode, Term)>,
    pub inserted: Vec<(Term, NamedNode, Term)>,
}

#[derive(Clone, Debug)]
pub enum IncrementalEvalOutcome {
    Incremental {
        report: ValidationReport,
        affected_pairs: usize,
    },
    FallbackFull {
        report: ValidationReport,
        reason: &'static str,
    },
}

#[derive(Clone, Debug)]
pub struct IncrementalShaclSession {
    plan: ShapeDependencyPlan,
    /// 按顶层 (root_target_shape, root_focus_node) 分区存储现有违例，杜绝子 PropertyShape 幽灵残留
    by_root_pair: HashMap<(Term, Term), Vec<ValidationResult>>,
    /// data 图抽取的 subClassOf*（sub -> inclusive supers）
    data_subclass_map: HashMap<Term, Vec<Term>>,
    shape_warnings: Vec<String>,
    last_truncated: bool,
    last_warnings: Vec<String>,
    baseline_report: ValidationReport,
    max_results: usize,
}

impl IncrementalShaclSession {
    /// 建立全量基线与分区状态（支持任意 Snapshot 与 CoreValidator）
    pub fn from_baseline(
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        validator: &CoreValidator,
    ) -> Result<Self, ShaclError> {
        let plan = ShapeDependencyPlan::compile(shapes);
        Self::from_baseline_with_plan(data, shapes, plan, validator)
    }

    /// 复用已编译 `ShapeDependencyPlan` 建立全量基线与分区状态（避免 HTTP 缓存命中时重复编译依赖计划）
    pub fn from_baseline_with_plan(
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        plan: ShapeDependencyPlan,
        validator: &CoreValidator,
    ) -> Result<Self, ShaclError> {
        let data_subclass_map = if plan.watch_subclass_of {
            extract_data_subclass_map(data)?
        } else {
            HashMap::new()
        };
        let (baseline_report, by_root_pair) =
            if matches!(plan.safety, IncrementalSafety::ForceFull(_)) {
                (validator.validate(data, shapes)?, HashMap::new())
            } else {
                validator.validate_with_partitioned(data, shapes)?
            };
        let last_truncated = baseline_report.truncated;
        let last_warnings = baseline_report.warnings.clone();
        Ok(Self {
            plan,
            by_root_pair,
            data_subclass_map,
            shape_warnings: shapes.warnings().to_vec(),
            last_truncated,
            last_warnings,
            baseline_report,
            max_results: validator.max_results,
        })
    }

    pub fn plan(&self) -> &ShapeDependencyPlan {
        &self.plan
    }

    pub fn baseline_report(&self) -> &ValidationReport {
        &self.baseline_report
    }

    pub fn estimated_bytes(&self) -> usize {
        self.by_root_pair
            .values()
            .map(|v| 128 + v.len() * 256)
            .sum::<usize>()
            .saturating_add(self.data_subclass_map.len() * 96)
            .saturating_add(self.plan.pred_triggers.len() * 128)
            .saturating_add(1024)
    }

    /// 写后基于 Delta 增量复检（不满足局域安全边界时 Fail-Closed 自动全量重算并重建基线）
    pub fn apply_delta(
        &mut self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        validator: &CoreValidator,
        delta: &ShaclDelta,
    ) -> Result<IncrementalEvalOutcome, ShaclError> {
        if let IncrementalSafety::ForceFull(reason) = self.plan.safety {
            return self.reset_full(data, shapes, validator, reason);
        }
        if self.last_truncated {
            return self.reset_full(data, shapes, validator, "baseline report truncated");
        }
        let delta_len = delta.removed.len().saturating_add(delta.inserted.len());
        if delta_len > self.plan.max_delta_triples {
            return self.reset_full(data, shapes, validator, "delta exceeds max_delta_triples");
        }
        if delta_len == 0 {
            return Ok(IncrementalEvalOutcome::Incremental {
                report: self.baseline_report.clone(),
                affected_pairs: 0,
            });
        }

        let rdf_type = rdf_nn("type");
        let rdf_first = rdf_nn("first");
        let rdf_rest = rdf_nn("rest");
        let rdfs_sub = rdfs_nn("subClassOf");
        let sh_shape = sh("shape");

        for (_, p, _) in delta.removed.iter().chain(delta.inserted.iter()) {
            if self.plan.watch_subclass_of && *p == rdfs_sub {
                return self.reset_full(data, shapes, validator, "rdfs:subClassOf mutation");
            }
            if self.plan.watch_rdf_list && (*p == rdf_first || *p == rdf_rest) {
                return self.reset_full(data, shapes, validator, "rdf:first/rest mutation");
            }
        }

        let mut candidate_pairs: HashSet<(Term, Term)> = HashSet::new();
        let mut walker_visited_budget = self.plan.max_visited_nodes;

        for (s, p, o) in delta.removed.iter().chain(delta.inserted.iter()) {
            if *p == rdf_type {
                if let Some(shape_ids) = self.plan.class_target_triggers.get(o) {
                    for sid in shape_ids {
                        candidate_pairs.insert((sid.clone(), s.clone()));
                    }
                }
                if let Some(supers) = self.data_subclass_map.get(o) {
                    for sup in supers {
                        if let Some(shape_ids) = self.plan.class_target_triggers.get(sup) {
                            for sid in shape_ids {
                                candidate_pairs.insert((sid.clone(), s.clone()));
                            }
                        }
                    }
                }
            }
            if self.plan.explicit_sh_shape_targets && *p == sh_shape && shapes.get(o).is_some() {
                candidate_pairs.insert((o.clone(), s.clone()));
            }
            if let Some(shape_ids) = self.plan.subj_target_triggers.get(p) {
                for sid in shape_ids {
                    candidate_pairs.insert((sid.clone(), s.clone()));
                }
            }
            if let Some(shape_ids) = self.plan.obj_target_triggers.get(p) {
                for sid in shape_ids {
                    candidate_pairs.insert((sid.clone(), o.clone()));
                }
            }
            if let Some(triggers) = self.plan.pred_triggers.get(p) {
                for trig in triggers {
                    let anchor = match (trig.reify_anchor_mode, o) {
                        (Some(true), Term::Triple(tt)) => tt.s().clone(),
                        (Some(false), Term::Triple(tt)) => tt.o().clone(),
                        _ if trig.anchor_from_subject => s.clone(),
                        _ => o.clone(),
                    };
                    match &trig.prefix_back_path {
                        None => {
                            candidate_pairs.insert((trig.shape_id.clone(), anchor));
                        }
                        Some(back_path) => {
                            match walk_reverse_path(
                                data,
                                &anchor,
                                back_path,
                                self.plan.max_reverse_hops,
                                &mut walker_visited_budget,
                            )? {
                                Some(foci) => {
                                    for f in foci {
                                        candidate_pairs.insert((trig.shape_id.clone(), f));
                                    }
                                }
                                None => {
                                    return self.reset_full(
                                        data,
                                        shapes,
                                        validator,
                                        "reverse path walk exceeded hop or node limit",
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        // O(1) 点目标复核：仅对仍是有效 target 的 (shape, focus) 重评；脱靶对即刻清除其全量违例（含子 PropertyShape）
        let mut to_reeval: Vec<(Term, Term)> = Vec::new();
        for (shape_id, focus) in candidate_pairs {
            let Some(shape) = shapes.get(&shape_id) else {
                self.by_root_pair.remove(&(shape_id, focus));
                continue;
            };
            if shape.deactivated {
                self.by_root_pair.remove(&(shape_id, focus));
                continue;
            }
            if is_focus_for_shape(data, shape, &focus, &self.data_subclass_map)? {
                to_reeval.push((shape_id, focus));
            } else {
                self.by_root_pair.remove(&(shape_id, focus));
            }
        }
        to_reeval.sort_by(|a, b| {
            (term_key(&a.0), term_key(&a.1)).cmp(&(term_key(&b.0), term_key(&b.1)))
        });
        let affected_pairs = to_reeval.len();

        let (updated_map, partial_truncated) =
            validator.validate_focus_pairs_partitioned(data, shapes, &to_reeval)?;
        if partial_truncated {
            return self.reset_full(data, shapes, validator, "local reeval hit max_results");
        }
        for pair in &to_reeval {
            match updated_map.get(pair) {
                Some(res) if !res.is_empty() => {
                    self.by_root_pair.insert(pair.clone(), res.clone());
                }
                _ => {
                    self.by_root_pair.remove(pair);
                }
            }
        }

        // 确定性合成终报告；若总条数达 max_results 上限回退全量以对齐截断边界
        let mut total_results = 0usize;
        for v in self.by_root_pair.values() {
            total_results = total_results.saturating_add(v.len());
            if total_results >= self.max_results {
                return self.reset_full(
                    data,
                    shapes,
                    validator,
                    "merged results reached max_results",
                );
            }
        }

        let sh_violation = sh("Violation");
        let mut results: Vec<ValidationResult> = Vec::with_capacity(total_results);
        for shape in shapes.shapes() {
            let mut matching_keys: Vec<&(Term, Term)> = self
                .by_root_pair
                .keys()
                .filter(|(sid, _)| *sid == shape.id)
                .collect();
            matching_keys.sort_by_key(|a| term_key(&a.1));
            for k in matching_keys {
                if let Some(vs) = self.by_root_pair.get(k) {
                    results.extend(vs.iter().cloned());
                }
            }
        }
        let conforms = !results
            .iter()
            .any(|r| crate::engine::severity_breaks_default(&r.severity));
        let has_violation = results.iter().any(|r| r.severity == sh_violation);
        let report = ValidationReport {
            conforms,
            results,
            truncated: false,
            has_violation,
            warnings: self.last_warnings.clone(),
        };
        self.baseline_report = report.clone();
        Ok(IncrementalEvalOutcome::Incremental {
            report,
            affected_pairs,
        })
    }

    fn reset_full(
        &mut self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        validator: &CoreValidator,
        reason: &'static str,
    ) -> Result<IncrementalEvalOutcome, ShaclError> {
        if self.plan.watch_subclass_of {
            self.data_subclass_map = extract_data_subclass_map(data)?;
        }
        let (report, by_root_pair) = if matches!(self.plan.safety, IncrementalSafety::ForceFull(_))
        {
            (validator.validate(data, shapes)?, HashMap::new())
        } else {
            validator.validate_with_partitioned(data, shapes)?
        };
        self.by_root_pair = by_root_pair;
        self.last_truncated = report.truncated;
        self.last_warnings = report.warnings.clone();
        if self.shape_warnings.is_empty() && !shapes.warnings().is_empty() {
            self.shape_warnings = shapes.warnings().to_vec();
        }
        self.baseline_report = report.clone();
        Ok(IncrementalEvalOutcome::FallbackFull { report, reason })
    }
}

fn extract_data_subclass_map(
    data: &dyn ReadOnlySnapshot,
) -> Result<HashMap<Term, Vec<Term>>, ShaclError> {
    let sub_p = rdfs_nn("subClassOf");
    let mut parents: HashMap<Term, Vec<Term>> = HashMap::new();
    for q in data.quads(None, Some(&sub_p), None) {
        parents.entry(q.s).or_default().push(q.o);
    }
    if let Some(err) = data.take_scan_error() {
        return Err(ShaclError::EvalError(err.to_string()));
    }
    let mut map: HashMap<Term, Vec<Term>> = HashMap::new();
    for start in parents.keys() {
        let mut seen: HashSet<Term> = HashSet::new();
        let mut supers: Vec<Term> = Vec::new();
        let mut stack: Vec<Term> = vec![start.clone()];
        while let Some(c) = stack.pop() {
            if !seen.insert(c.clone()) {
                continue;
            }
            supers.push(c.clone());
            if let Some(ps) = parents.get(&c) {
                for p in ps {
                    if !seen.contains(p) {
                        stack.push(p.clone());
                    }
                }
            }
        }
        map.insert(start.clone(), supers);
    }
    Ok(map)
}

/// O(1) 点目标判断（绝对禁止全表 expand_targets）：验证 `cand_focus` 是否仍是 `shape` 有效 target
fn is_focus_for_shape(
    data: &dyn ReadOnlySnapshot,
    shape: &Shape,
    cand_focus: &Term,
    data_subclass_map: &HashMap<Term, Vec<Term>>,
) -> Result<bool, ShaclError> {
    let rdf_type = rdf_nn("type");
    let sh_shape = sh("shape");
    if has_triple(data, Some(cand_focus), Some(&sh_shape), Some(&shape.id))? {
        return Ok(true);
    }
    for t in &shape.targets {
        match t {
            Target::Node(n) => {
                if n == cand_focus {
                    return Ok(true);
                }
            }
            Target::Class(c) | Target::ImplicitClass(c) => {
                if has_triple(data, Some(cand_focus), Some(&rdf_type), Some(c))? {
                    return Ok(true);
                }
                if !data_subclass_map.is_empty() {
                    let mut hit = false;
                    for q in data.quads(Some(cand_focus), Some(&rdf_type), None) {
                        if &q.o == c
                            || data_subclass_map
                                .get(&q.o)
                                .is_some_and(|sups| sups.contains(c))
                        {
                            hit = true;
                            break;
                        }
                    }
                    if let Some(err) = data.take_scan_error() {
                        return Err(ShaclError::EvalError(err.to_string()));
                    }
                    if hit {
                        return Ok(true);
                    }
                }
            }
            Target::SubjectsOf(p) => {
                if has_triple(data, Some(cand_focus), Some(p), None)? {
                    return Ok(true);
                }
            }
            Target::ObjectsOf(p) => {
                if has_triple(data, None, Some(p), Some(cand_focus))? {
                    return Ok(true);
                }
            }
            Target::Where(_) | Target::Select(_) => {
                return Err(ShaclError::EvalError(
                    "ForceFull target unexpectedly entered incremental point target check".into(),
                ));
            }
        }
    }
    Ok(false)
}

fn has_triple(
    data: &dyn ReadOnlySnapshot,
    s: Option<&Term>,
    p: Option<&NamedNode>,
    o: Option<&Term>,
) -> Result<bool, ShaclError> {
    if data.supports_native_term_ids() {
        if let (Some(sv), Some(pv), Some(ov)) = (s, p, o) {
            if let ResolvedGraphId::Found(g_id) = data.resolve_graph_id(None) {
                if let (
                    ResolvedTermId::Found(sid),
                    ResolvedTermId::Found(pid),
                    ResolvedTermId::Found(oid),
                ) = (
                    data.resolve_term_id(sv),
                    data.resolve_term_id(&Term::NamedNode(pv.clone())),
                    data.resolve_term_id(ov),
                ) {
                    if let Ok(Some(p_ord)) = data.term_id_to_pred_ord(pid) {
                        if let Some(res) = data.contains_raw_ids(g_id, sid, p_ord, oid) {
                            if let Some(err) = data.take_scan_error() {
                                return Err(ShaclError::EvalError(err.to_string()));
                            }
                            return Ok(res);
                        }
                    }
                }
                if let Some(err) = data.take_scan_error() {
                    return Err(ShaclError::EvalError(err.to_string()));
                }
            } else if matches!(data.resolve_graph_id(None), ResolvedGraphId::NotFound) {
                if let Some(err) = data.take_scan_error() {
                    return Err(ShaclError::EvalError(err.to_string()));
                }
                return Ok(false);
            }
        }
    }
    let hit = data.quads(s, p, o).next().is_some();
    if let Some(err) = data.take_scan_error() {
        return Err(ShaclError::EvalError(err.to_string()));
    }
    Ok(hit)
}

/// 有限深度/有限节点反向路径前缀行走（超限返回 `Ok(None)` 触发 Fail-Closed FallbackFull，底层损坏返回 `Err`）
fn walk_reverse_path(
    data: &dyn ReadOnlySnapshot,
    start: &Term,
    expr: &ReversePathExpr,
    max_hops: usize,
    node_budget: &mut usize,
) -> Result<Option<Vec<Term>>, ShaclError> {
    let mut frontier = vec![start.clone()];
    match expr {
        ReversePathExpr::Pred(p) => step_pred_fwd(data, &frontier, p, max_hops, node_budget),
        ReversePathExpr::Inverse(inner) => match inner.as_ref() {
            ReversePathExpr::Pred(p) => step_pred_bwd(data, &frontier, p, max_hops, node_budget),
            other => {
                // 其他受 ReversePathExpr 包装的前向节点等价反转（由 invert_oriented 仅对 Repeat/Alt 产生）
                walk_reverse_path(data, start, other, max_hops, node_budget)
            }
        },
        ReversePathExpr::Sequence(steps) => {
            for step in steps {
                let mut next: Vec<Term> = Vec::new();
                let mut seen: HashSet<Term> = HashSet::new();
                for node in &frontier {
                    let Some(reached) = walk_reverse_path(data, node, step, max_hops, node_budget)?
                    else {
                        return Ok(None);
                    };
                    for r in reached {
                        if seen.insert(r.clone()) {
                            next.push(r);
                        }
                    }
                }
                frontier = next;
                if frontier.is_empty() {
                    break;
                }
            }
            Ok(Some(frontier))
        }
        ReversePathExpr::Alternative(alts) => {
            let mut out: Vec<Term> = Vec::new();
            let mut seen: HashSet<Term> = HashSet::new();
            for alt in alts {
                let Some(reached) = walk_reverse_path(data, start, alt, max_hops, node_budget)?
                else {
                    return Ok(None);
                };
                for r in reached {
                    if seen.insert(r.clone()) {
                        out.push(r);
                    }
                }
            }
            Ok(Some(out))
        }
        ReversePathExpr::ZeroOrOne(inner) => {
            let mut out = vec![start.clone()];
            let Some(reached) = walk_reverse_path(data, start, inner, max_hops, node_budget)?
            else {
                return Ok(None);
            };
            for r in reached {
                if !out.contains(&r) {
                    out.push(r);
                }
            }
            Ok(Some(out))
        }
        ReversePathExpr::ZeroOrMore(inner) => {
            walk_bfs(data, start, inner, true, max_hops, node_budget)
        }
        ReversePathExpr::OneOrMore(inner) => {
            walk_bfs(data, start, inner, false, max_hops, node_budget)
        }
    }
}

fn step_pred_fwd(
    data: &dyn ReadOnlySnapshot,
    starts: &[Term],
    p: &NamedNode,
    max_hops: usize,
    node_budget: &mut usize,
) -> Result<Option<Vec<Term>>, ShaclError> {
    if max_hops == 0 {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut seen: HashSet<Term> = HashSet::new();
    for s in starts {
        for q in data.quads(Some(s), Some(p), None) {
            if seen.insert(q.o.clone()) {
                if *node_budget == 0 {
                    return Ok(None);
                }
                *node_budget -= 1;
                out.push(q.o);
            }
        }
        if let Some(err) = data.take_scan_error() {
            return Err(ShaclError::EvalError(err.to_string()));
        }
    }
    Ok(Some(out))
}

fn step_pred_bwd(
    data: &dyn ReadOnlySnapshot,
    ends: &[Term],
    p: &NamedNode,
    max_hops: usize,
    node_budget: &mut usize,
) -> Result<Option<Vec<Term>>, ShaclError> {
    if max_hops == 0 {
        return Ok(None);
    }
    let mut out = Vec::new();
    let mut seen: HashSet<Term> = HashSet::new();
    for o in ends {
        for q in data.quads(None, Some(p), Some(o)) {
            if seen.insert(q.s.clone()) {
                if *node_budget == 0 {
                    return Ok(None);
                }
                *node_budget -= 1;
                out.push(q.s);
            }
        }
        if let Some(err) = data.take_scan_error() {
            return Err(ShaclError::EvalError(err.to_string()));
        }
    }
    Ok(Some(out))
}

fn walk_bfs(
    data: &dyn ReadOnlySnapshot,
    start: &Term,
    step: &ReversePathExpr,
    include_zero: bool,
    max_hops: usize,
    node_budget: &mut usize,
) -> Result<Option<Vec<Term>>, ShaclError> {
    let mut out = Vec::new();
    let mut visited: HashSet<Term> = HashSet::new();
    let mut q: VecDeque<(Term, usize)> = VecDeque::new();
    if include_zero {
        visited.insert(start.clone());
        out.push(start.clone());
    }
    q.push_back((start.clone(), 0));
    while let Some((cur, depth)) = q.pop_front() {
        if depth >= max_hops {
            return Ok(None);
        }
        let Some(nexts) = walk_reverse_path(data, &cur, step, max_hops - depth, node_budget)?
        else {
            return Ok(None);
        };
        for nxt in nexts {
            if visited.insert(nxt.clone()) {
                if *node_budget == 0 {
                    return Ok(None);
                }
                *node_budget -= 1;
                out.push(nxt.clone());
                q.push_back((nxt, depth + 1));
            }
        }
    }
    Ok(Some(out))
}
