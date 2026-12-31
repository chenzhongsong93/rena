//! 校验主循环（详设 §3.3.7 五步：target 展开 → focus nodes → 约束求值 → 递归防环 → 报告）

use crate::constraint::{eval_constraint, ConstraintInput};
use crate::error::ShaclError;
use crate::report::{ValidationReport, ValidationResult};
use crate::shape::property_shape::PathExpr;
use crate::shape::target::Target;
use crate::shape::{rdf_nn, rdfs_nn, sh, term_key, Shape, ShapesGraph};
use crate::sparql_eval::SHAPES_GRAPH_IRI;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{
    Graph, NodeId, RawIdCursor, RawPredObjCursor, RawTripleCursor, ReadOnlySnapshot,
    ResolvedGraphId, ResolvedGraphPred, ResolvedTermId, StorageError,
};
use std::collections::{HashMap, HashSet};

/// 报告条数默认上限（详设 §3.3.3：超出截断并标注，防 OOM）
pub const DEFAULT_MAX_RESULTS: usize = 10_000;

/// 按 `(shape_id, focus_node)` 分区存储的 SHACL 校验结果映射
pub(crate) type PartitionedValidationResults = HashMap<(Term, Term), Vec<ValidationResult>>;

/// SHACL 校验器（详设 §3.3.8 签名原文）
pub trait ShaclValidator: Send + Sync {
    /// data：待校验图快照；shapes：已解析 shapes 图
    fn validate(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
    ) -> Result<ValidationReport, ShaclError>;
}

/// SHACL Core 校验器（F-SHC-1；批 N T1 起 + F-SHC-2 SPARQL 委托面）
#[derive(Clone)]
pub struct CoreValidator {
    /// 报告条数上限（详设 §3.3.3；超出截断并 truncated=true 标注）
    pub max_results: usize,
    /// SPARQL 求值委托（批 N T1，ADR-N1）：None = sh:sparql 等 SPARQL 组件
    /// 忽略 + WARN（批 F 现状保持，ADR-N4）；Some = SPARQL 约束求值生效
    pub sparql: Option<std::sync::Arc<dyn crate::sparql_eval::SparqlEvaluator>>,
}

impl std::fmt::Debug for CoreValidator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreValidator")
            .field("max_results", &self.max_results)
            .field("sparql", &self.sparql.as_ref().map(|_| "<injected>"))
            .finish()
    }
}

impl CoreValidator {
    /// 默认上限构造（10_000，无 SPARQL 委托）
    pub fn new() -> Self {
        Self {
            max_results: DEFAULT_MAX_RESULTS,
            sparql: None,
        }
    }

    /// SPARQL 委托注入构造（批 N T1，F-SHC-2 装配方入口）
    pub fn with_sparql_evaluator(
        evaluator: std::sync::Arc<dyn crate::sparql_eval::SparqlEvaluator>,
    ) -> Self {
        Self {
            max_results: DEFAULT_MAX_RESULTS,
            sparql: Some(evaluator),
        }
    }
    /// 自定义上限（防护测试/资源受限场景）。
    /// 0 会吞掉全部违例使 conforms 恒 true（push_result 全截断丢弃，结果集恒空）——
    /// 夹紧为 1 保底（库代码不 panic，批 F T2 质量评审 Minor2 修复）
    pub fn with_max_results(max_results: usize) -> Self {
        Self {
            max_results: max_results.max(1),
            sparql: None,
        }
    }
}

impl Default for CoreValidator {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) type ShaclTermId = u32;
pub(crate) type ShaclShapeId = u32;

#[derive(Default)]
pub(crate) struct ShaclTermInterner {
    map: HashMap<Term, ShaclTermId>,
    list: Vec<Term>,
}

impl ShaclTermInterner {
    fn intern(&mut self, t: &Term) -> ShaclTermId {
        if let Some(&id) = self.map.get(t) {
            return id;
        }
        let id = self.list.len() as ShaclTermId;
        self.list.push(t.clone());
        self.map.insert(t.clone(), id);
        id
    }
}

/// 求值上下文（一次 validate 调用全程共享）
pub(crate) struct EvalCx<'a> {
    pub data: &'a dyn ReadOnlySnapshot,
    pub shapes: &'a ShapesGraph,
    term_interner: ShaclTermInterner,
    shape_to_id: HashMap<Term, ShaclShapeId>,
    /// 紧凑 `(focus_id, shape_id)` 整数求值 memo（消除堆字符串分配）
    memo: HashMap<(ShaclTermId, ShaclShapeId), bool>,
    /// 求值中的 `(focus_id, shape_id)` 栈：环重入按 conforms 处理
    in_progress: HashSet<(ShaclTermId, ShaclShapeId)>,
    /// WARN 通道
    pub warnings: Vec<String>,
    /// Violation 级违例出现标记
    pub has_violation: bool,
    /// 截断标注
    pub truncated: bool,
    /// 报告条数上限
    pub max_results: usize,
    /// SPARQL 求值委托
    pub sparql: Option<&'a dyn crate::sparql_eval::SparqlEvaluator>,
    /// 执行级失败登记
    pub failure: Option<String>,
    /// node expression 求值当前深度
    pub expr_depth: u32,
    /// sh:uniqueValuesFor 跨 focus 重复键索引缓存
    uvf_dupes: HashMap<String, UvfIndex>,
    /// sh:deactivated [ sh:select ... ] 形状级缓存
    deactivated_cache: HashMap<String, bool>,
    /// sh:pattern 正则编译缓存
    pub(crate) regex_cache: HashMap<String, Option<regex::Regex>>,
    /// 逆路径反向边索引
    rev_index: Option<ReverseIndex>,
}

#[derive(Clone, Default)]
pub(crate) struct UvfIndex {
    pub dupes: HashSet<String>,
    pub key_to_foci: HashMap<String, HashSet<String>>,
}

/// 批 T ADR-T8：逆路径反向边索引（(谓语 IRI, 宾语 Term) → 主语项集）。
/// Term 直接作键（Eq+Hash 结构等值）免 term_key 字符串分配；图集合语义
/// 快照无重边故插入不去重（下游 push_unique 双保险）——探针实证分配数主导
/// 构建成本（term_key 版 100k 档 330ms → Term 键版实测见 batchT-shacl-matrix）。
pub(crate) struct ReverseIndex {
    by_po: HashMap<(String, Term), Vec<Term>>,
}

impl ReverseIndex {
    fn build(data: &dyn ReadOnlySnapshot) -> Self {
        let mut by_po: HashMap<(String, Term), Vec<Term>> = HashMap::new();
        // 迭代器产出 owned Quad——解构移动零额外克隆（残余成本 = 快照迭代
        // 自身克隆，Graph trait owned API 结构下限）
        for q in data.quads(None, None, None) {
            let Quad {
                s: qs,
                p: qp,
                o: qo,
                ..
            } = q;
            by_po.entry((qp.0, qo)).or_default().push(qs);
        }
        Self { by_po }
    }

    /// 逆谓语点查：(p, o=target) → 主语集
    fn lookup(&self, p: &NamedNode, target: &Term) -> &[Term] {
        self.by_po
            .get(&(p.0.clone(), target.clone()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

impl ShaclValidator for CoreValidator {
    fn validate(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
    ) -> Result<ValidationReport, ShaclError> {
        let mut dummy = None;
        self.validate_with_rules(data, shapes, None, None, &mut dummy)
    }
}

impl CoreValidator {
    /// 聚焦 SHACL 校验：仅评估 `active_shape_ids` 中的非失活形状，并与 `focus_nodes` 求交集（Wave 3 OP3 作用域化增量校验）
    pub fn validate_focus_nodes(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        active_shape_ids: &std::collections::BTreeSet<Term>,
        focus_nodes: &[Term],
    ) -> Result<ValidationReport, ShaclError> {
        let mut dummy = None;
        self.validate_with_rules(
            data,
            shapes,
            Some(active_shape_ids),
            Some(focus_nodes),
            &mut dummy,
        )
    }

    /// 仅针对指定启用 shape 集合评估目标节点（避免调用方预收集全图所有节点键）
    pub fn validate_active_shapes(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        active_shape_ids: &std::collections::BTreeSet<Term>,
    ) -> Result<ValidationReport, ShaclError> {
        let mut dummy = None;
        self.validate_with_rules(data, shapes, Some(active_shape_ids), None, &mut dummy)
    }

    /// 精确点对聚焦 SHACL 校验：仅评估指定的 `(shape_id, focus_node)` 对列表
    pub fn validate_focus_pairs(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        pairs: &[(Term, Term)],
    ) -> Result<ValidationReport, ShaclError> {
        let (part_map, truncated) = self.validate_focus_pairs_partitioned(data, shapes, pairs)?;
        let mut results = Vec::new();
        for pair in pairs {
            if let Some(vs) = part_map.get(pair) {
                results.extend(vs.iter().cloned());
            }
        }
        let sh_violation = sh("Violation");
        Ok(ValidationReport {
            conforms: !results.iter().any(|r| severity_breaks_default(&r.severity)),
            has_violation: results.iter().any(|r| r.severity == sh_violation),
            results,
            truncated,
            warnings: shapes.warnings().to_vec(),
        })
    }

    pub(crate) fn validate_with_partitioned(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
    ) -> Result<(ValidationReport, PartitionedValidationResults), ShaclError> {
        let mut partitions = Some(HashMap::new());
        let report = self.validate_with_rules(data, shapes, None, None, &mut partitions)?;
        Ok((report, partitions.unwrap_or_default()))
    }

    pub(crate) fn validate_focus_pairs_partitioned(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        pairs: &[(Term, Term)],
    ) -> Result<(PartitionedValidationResults, bool), ShaclError> {
        if pairs.is_empty() {
            return Ok((HashMap::new(), false));
        }
        let mut cx = self.new_eval_cx(data, shapes, Vec::new());
        let mut total_results: Vec<ValidationResult> = Vec::new();
        let mut out_map: HashMap<(Term, Term), Vec<ValidationResult>> = HashMap::new();
        for (shape_id, focus) in pairs {
            let Some(shape) = shapes.get(shape_id) else {
                continue;
            };
            let deact = is_shape_deactivated(shape, &mut cx);
            if let Some(f) = cx.failure.take() {
                return Err(ShaclError::EvalError(f));
            }
            if deact {
                continue;
            }
            let pre_len = total_results.len();
            validate_against_shape(focus, shape, None, &mut cx, &mut total_results, true);
            if let Some(f) = cx.failure.take() {
                return Err(ShaclError::EvalError(f));
            }
            if let Some(err) = data.take_scan_error() {
                return Err(ShaclError::EvalError(err.to_string()));
            }
            if total_results.len() > pre_len {
                out_map.insert(
                    (shape_id.clone(), focus.clone()),
                    total_results[pre_len..].to_vec(),
                );
            }
        }
        if let Some(err) = data.take_scan_error() {
            return Err(ShaclError::EvalError(err.to_string()));
        }
        Ok((out_map, cx.truncated))
    }

    fn new_eval_cx<'a>(
        &'a self,
        data: &'a dyn ReadOnlySnapshot,
        shapes: &'a ShapesGraph,
        extra_warnings: Vec<String>,
    ) -> EvalCx<'a> {
        let mut shape_to_id = HashMap::with_capacity(shapes.len());
        for (i, s) in shapes.shapes().iter().enumerate() {
            shape_to_id.insert(s.id.clone(), i as ShaclShapeId);
        }
        EvalCx {
            data,
            shapes,
            term_interner: ShaclTermInterner::default(),
            shape_to_id,
            memo: HashMap::new(),
            in_progress: HashSet::new(),
            warnings: {
                let mut w = shapes.warnings().to_vec();
                w.extend(extra_warnings);
                w
            },
            has_violation: false,
            truncated: false,
            max_results: self.max_results,
            sparql: self.sparql.as_deref(),
            failure: None,
            expr_depth: 0,
            uvf_dupes: HashMap::new(),
            deactivated_cache: HashMap::new(),
            regex_cache: HashMap::new(),
            rev_index: None,
        }
    }

    fn validate_with_rules(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        active_shape_ids: Option<&std::collections::BTreeSet<Term>>,
        focus_nodes: Option<&[Term]>,
        partitions: &mut Option<HashMap<(Term, Term), Vec<ValidationResult>>>,
    ) -> Result<ValidationReport, ShaclError> {
        if crate::rule::entails_rules(shapes.raw_quads()) {
            let Some(sparql) = &self.sparql else {
                return Err(ShaclError::EvalError(
                    "sh:entailment sh:Rules 声明但无 SPARQL 委托装配（规范：不支持规则的引擎 MUST 失败）"
                        .into(),
                ));
            };
            let mut rules = crate::rule::collect_rules(shapes.raw_quads())?;
            if let Some(allowed) = crate::rule::entailed_rule_filter(shapes.raw_quads())? {
                rules.layers = rules
                    .layers
                    .into_iter()
                    .map(|layer| {
                        layer
                            .into_iter()
                            .filter(|r| allowed.contains(&term_key(&r.id)))
                            .collect::<Vec<_>>()
                    })
                    .filter(|layer| !layer.is_empty())
                    .collect();
            }
            let outcome = crate::rule_eval::execute_rules(
                data,
                shapes,
                shapes.raw_quads(),
                &rules,
                sparql.as_ref(),
                &crate::rule_eval::RuleLimits::default(),
            )?;
            let inferred = outcome.inferred;
            let union = crate::rule_eval::UnionSnapshot::new(data, &inferred);
            return self.validate_with_filter(
                &union,
                shapes,
                outcome.warnings,
                active_shape_ids,
                focus_nodes,
                partitions,
            );
        }
        self.validate_with_filter(
            data,
            shapes,
            Vec::new(),
            active_shape_ids,
            focus_nodes,
            partitions,
        )
    }

    fn validate_with_filter(
        &self,
        data: &dyn ReadOnlySnapshot,
        shapes: &ShapesGraph,
        extra_warnings: Vec<String>,
        active_shape_ids: Option<&std::collections::BTreeSet<Term>>,
        focus_nodes: Option<&[Term]>,
        partitions: &mut Option<HashMap<(Term, Term), Vec<ValidationResult>>>,
    ) -> Result<ValidationReport, ShaclError> {
        let mut cx = self.new_eval_cx(data, shapes, extra_warnings);
        let focus_keys: Option<HashSet<String>> =
            focus_nodes.map(|nodes| nodes.iter().map(term_key).collect());
        let mut results: Vec<ValidationResult> = Vec::new();
        for shape in shapes.shapes() {
            if let Some(active) = active_shape_ids {
                if !active.contains(&shape.id) {
                    continue;
                }
            }
            let deact = is_shape_deactivated(shape, &mut cx);
            if let Some(f) = cx.failure.take() {
                return Err(ShaclError::EvalError(f));
            }
            if deact {
                continue;
            }
            let mut target_nodes = expand_targets(&mut cx, shape)?;
            if let Some(f) = cx.failure.take() {
                return Err(ShaclError::EvalError(f));
            }
            if let Some(err) = data.take_scan_error() {
                return Err(ShaclError::EvalError(err.to_string()));
            }
            if let Some(ref fkeys) = focus_keys {
                target_nodes.retain(|t| fkeys.contains(&term_key(t)));
            }
            for focus in &target_nodes {
                let pre_len = results.len();
                validate_against_shape(focus, shape, None, &mut cx, &mut results, true);
                if let Some(f) = cx.failure.take() {
                    return Err(ShaclError::EvalError(f));
                }
                if let Some(err) = data.take_scan_error() {
                    return Err(ShaclError::EvalError(err.to_string()));
                }
                if let Some(part_map) = partitions.as_mut() {
                    if results.len() > pre_len {
                        part_map
                            .entry((shape.id.clone(), focus.clone()))
                            .or_default()
                            .extend(results[pre_len..].iter().cloned());
                    }
                }
            }
        }
        if let Some(err) = data.take_scan_error() {
            return Err(ShaclError::EvalError(err.to_string()));
        }
        Ok(ValidationReport {
            conforms: !results.iter().any(|r| severity_breaks_default(&r.severity)),
            results,
            truncated: cx.truncated,
            has_violation: cx.has_violation,
            warnings: cx.warnings,
        })
    }
}

/// sh:resultSeverity 默认不允许集判定（批 R T5，ADR-R7）：sh:Violation/sh:Warning/sh:Info
/// ∈ 集（破坏 conforms）；sh:Debug/sh:Trace/集外自定义 severity  ∉ 集（不破坏）——
/// shacl12-core「缺省 = Violation/Warning/Info」原文 + severity-004/005/disallows-002 实证
pub(crate) fn severity_breaks_default(sev: &NamedNode) -> bool {
    matches!(
        sev.0.strip_prefix(crate::shape::SH),
        Some("Violation" | "Warning" | "Info")
    )
}

impl<'a> EvalCx<'a> {
    /// node-expr 求值面构造（批 R T3，ADR-R2）：nodeexpr.rs 求值器入口自建上下文
    /// （memo/in_progress 私有字段的 crate 内构造点）；批 R T4 增 sparql 委托透传
    /// （ADR-R3：sparql: 函数臂消费面）
    pub(crate) fn for_node_expr(
        data: &'a dyn ReadOnlySnapshot,
        shapes: &'a ShapesGraph,
        sparql: Option<&'a dyn crate::sparql_eval::SparqlEvaluator>,
    ) -> Self {
        let mut shape_to_id = HashMap::with_capacity(shapes.len());
        for (i, s) in shapes.shapes().iter().enumerate() {
            shape_to_id.insert(s.id.clone(), i as ShaclShapeId);
        }
        Self {
            data,
            shapes,
            term_interner: ShaclTermInterner::default(),
            shape_to_id,
            memo: HashMap::new(),
            in_progress: HashSet::new(),
            warnings: Vec::new(),
            has_violation: false,
            truncated: false,
            max_results: DEFAULT_MAX_RESULTS,
            sparql,
            failure: None,
            expr_depth: 0,
            uvf_dupes: HashMap::new(),
            deactivated_cache: HashMap::new(),
            regex_cache: HashMap::new(),
            rev_index: None,
        }
    }
}

/// 截断感知的报告追加（详设 §3.3.3：超限丢弃并标注）
pub(crate) fn push_result(
    cx: &mut EvalCx,
    results: &mut Vec<ValidationResult>,
    r: ValidationResult,
) {
    if results.len() >= cx.max_results {
        cx.truncated = true;
        return;
    }
    results.push(r);
}

/// 对单个 focus 求值单个形状；返回「本轮是否产出任何 validation result（任何
/// severity）」信号——与 C1 口径一致，即嵌套 conforms 信号（conforms_to 直接消费；
/// memo 缓存值同口径）。产出的违例条目照常入 results（截断丢弃不丢信号）。
/// Violation 级标记 has_violation（422 消费方过滤辅助）只在 record=true（结果入
/// 主报告的路径）累计；conforms_to 的丢弃型临时缓冲（record=false）不累计——否则
/// 嵌套 Violation 违例会污染信号：报告内零 Violation 条目而 has_violation=true
/// （批 F T3 质量评审 Important1）。返回信号（C1 口径）与 record 无关、不受影响。
/// property shape：value nodes = path 求值；node shape：value nodes = [focus]（ADR-F4）。
#[inline]
fn cx_pair_key(cx: &mut EvalCx, focus: &Term, shape_id: &Term) -> (ShaclTermId, ShaclShapeId) {
    let tid = cx.term_interner.intern(focus);
    let sid = match cx.shape_to_id.get(shape_id) {
        Some(&id) => id,
        None => 0x8000_0000 | cx.term_interner.intern(shape_id),
    };
    (tid, sid)
}

pub(crate) fn validate_against_shape(
    focus: &Term,
    shape: &Shape,
    parent: Option<&Shape>,
    cx: &mut EvalCx,
    results: &mut Vec<ValidationResult>,
    record: bool,
) -> bool {
    let key = cx_pair_key(cx, focus, &shape.id);
    if !record {
        if let Some(&produced) = cx.memo.get(&key) {
            return produced;
        }
    }
    if !cx.in_progress.insert(key) {
        return false;
    }
    // Shape 级 sh:condition 前置检查：任一非停用条件未满足 → focus 对本形状自动合规
    // （failure 透传由调用循环检查 cx.failure 收口，condition-failure-001/002 实证）
    if !shape.conditions.is_empty() && !meets_conditions(focus, &shape.conditions, cx) {
        cx.in_progress.remove(&key);
        if !record && cx.failure.is_none() {
            cx.memo.insert(key, false);
        }
        return false;
    }
    let mut produced_any = false;
    let value_nodes: Vec<Term> = match &shape.path {
        Some(p) => eval_path_cx(cx, focus, p),
        None => vec![focus.clone()],
    };
    // SHACL 1.2（批 R T6，ADR-R9④）：sh:values 计算值（SELECT/sparqlExpr/NodeExpr）并入值节点集
    let value_nodes = append_values_nodes(value_nodes, shape, focus, cx);
    // SHACL 1.2：sh:defaultValue（PropertyShape 无路径值与 sh:values 时回落默认值）
    let value_nodes = append_default_values(value_nodes, shape, focus, cx);
    let input = ConstraintInput {
        focus,
        value_nodes: &value_nodes,
        shape,
        parent,
    };
    for (c, ann) in shape.constraints.iter().zip(shape.constraint_anns.iter()) {
        // 深审 M-4②：failure 置位后同 focus 余下约束短路（失败已上报，
        // 继续求值只放大成本；validate() 主循环在 focus 边界统一 Err）
        if cx.failure.is_some() {
            break;
        }
        for mut r in eval_constraint(c, &input, cx) {
            // 语句级注解覆写（批 R T2，ADR-R4②）：该约束语句 {| |} 块上的
            // sh:severity/sh:message 注解值替换形状级值（severity-003/message-002 实证；
            // 覆写不追加）。has_violation 消费覆写后 severity（Warning 级注解结果
            // 不触发 422 面）
            if let Some(sev) = &ann.severity {
                r.severity = sev.clone();
            }
            if !ann.messages.is_empty() {
                r.messages = ann.messages.clone();
            }
            // 任何 severity 的 result 均计入信号（C1 口径；截断丢弃也不丢信号）
            produced_any = true;
            // Violation 级标记（422 消费方过滤辅助）只在主报告路径（record=true）累计，
            // 与「任何 result」信号语义分离；嵌套/丢弃型求值（record=false）不累计
            // （批 F T3 质量评审 Important1）
            if record {
                cx.has_violation |= r.severity == crate::shape::sh("Violation");
            }
            push_result(cx, results, r);
        }
    }
    // sh:property 结构化递归：嵌套形状违例原样进报告（property-001 实证，ADR-F4）
    let shapes = cx.shapes;
    for ps_id in &shape.property_shapes {
        if cx.failure.is_some() {
            break;
        }
        let Some(ps) = shapes.get(ps_id) else {
            cx.warnings.push(format!(
                "sh:property 引用未解析（WARN）: {}",
                term_key(ps_id)
            ));
            continue;
        };
        // 嵌套形状 sh:deactivated 视同 conforms（spec §2.1.5；套件无用例背书，M6 语义锁）
        if is_shape_deactivated(ps, cx) {
            continue;
        }
        if cx.failure.is_some() {
            break;
        }
        for v in &value_nodes {
            if cx.failure.is_some() {
                break;
            }
            produced_any |= validate_against_shape(v, ps, Some(shape), cx, results, record);
        }
    }
    cx.in_progress.remove(&key);
    // memo 仅缓存 conforms 信号（record=false 专用）；主报告路径（record=true）不写——
    // 主报告求值的违例条目已入 results，信号由返回值消费，无需落 memo（批 F 终审 C-1）
    if !record && cx.failure.is_none() {
        cx.memo.insert(key, produced_any);
    }
    produced_any
}

/// Shape 级停用判定（静态 `sh:deactivated true` 或动态 `sh:deactivated [ sh:select ... ]`）
pub(crate) fn is_shape_deactivated(shape: &Shape, cx: &mut EvalCx) -> bool {
    if shape.deactivated {
        return true;
    }
    if shape.deactivated_queries.is_empty() {
        return false;
    }
    let key = term_key(&shape.id);
    if let Some(&cached) = cx.deactivated_cache.get(&key) {
        return cached;
    }
    let mut deactivated = false;
    for q in &shape.deactivated_queries {
        match cx.sparql {
            Some(evaluator) => match evaluator.select(cx.data, q, &HashMap::new()) {
                Ok(rows) => {
                    for row in &rows {
                        let val = row.get("deactivated").or_else(|| {
                            if row.len() == 1 {
                                row.values().next()
                            } else {
                                None
                            }
                        });
                        if let Some(Term::Literal(l)) = val {
                            if l.datatype.as_ref().is_some_and(|dt| {
                                dt.0 == "http://www.w3.org/2001/XMLSchema#boolean"
                            }) && (l.lexical == "true" || l.lexical == "1")
                            {
                                deactivated = true;
                            }
                        }
                    }
                }
                Err(e) => {
                    cx.failure = Some(format!("sh:deactivated SPARQL 求值失败（{key}）: {e}"));
                    return false;
                }
            },
            None => {
                let warn_key = format!("sh:deactivated SPARQL 未求值: {key}");
                if !cx.warnings.iter().any(|w| w == &warn_key) {
                    cx.warnings.push(warn_key);
                }
            }
        }
    }
    cx.deactivated_cache.insert(key, deactivated);
    deactivated
}

/// Shape 级 `sh:condition` 前置检查：focus 须满足全部非停用条件形状；
/// 若条件形状同时为类（`rdfs:Class` / `sh:ShapeClass` / `rdfs:subClassOf`），
/// 则同样须满足其全部超类形状（condition-007 / condition-shape-class-superclass 实证）。
pub(crate) fn meets_conditions(focus: &Term, conditions: &[Term], cx: &mut EvalCx) -> bool {
    let shapes = cx.shapes;
    for cond_id in conditions {
        if cx.failure.is_some() {
            return false;
        }
        if let Some(cs) = shapes.get(cond_id) {
            if is_shape_deactivated(cs, cx) {
                continue;
            }
        }
        if !conforms_to(focus, cond_id, None, cx) || cx.failure.is_some() {
            return false;
        }
        for sup in shape_superclasses(cond_id, cx) {
            if shapes.get(&sup).is_some()
                && (!conforms_to(focus, &sup, None, cx) || cx.failure.is_some())
            {
                return false;
            }
        }
    }
    true
}

/// 形状若同时作为类使用，沿 `rdfs:subClassOf`（shapes 图 + data 图并集）收集全部真超类（保确定序、防环）
fn shape_superclasses(shape_id: &Term, cx: &EvalCx) -> Vec<Term> {
    let sub_p = rdfs_nn("subClassOf");
    let rdf_type = rdf_nn("type");
    let rdfs_class = Term::NamedNode(rdfs_nn("Class"));
    let shape_class = Term::NamedNode(sh("ShapeClass"));
    let sk = term_key(shape_id);
    let mut is_class = false;
    let mut parents_map: HashMap<String, Vec<Term>> = HashMap::new();
    for q in cx.shapes.raw_quads() {
        if q.p == rdf_type && term_key(&q.s) == sk && (q.o == rdfs_class || q.o == shape_class) {
            is_class = true;
        }
        if q.p == sub_p {
            if term_key(&q.s) == sk {
                is_class = true;
            }
            parents_map
                .entry(term_key(&q.s))
                .or_default()
                .push(q.o.clone());
        }
    }
    for q in cx.data.quads(None, Some(&rdf_type), None) {
        if term_key(&q.s) == sk && (q.o == rdfs_class || q.o == shape_class) {
            is_class = true;
        }
    }
    for q in cx.data.quads(None, Some(&sub_p), None) {
        if term_key(&q.s) == sk {
            is_class = true;
        }
        parents_map.entry(term_key(&q.s)).or_default().push(q.o);
    }
    if !is_class {
        return Vec::new();
    }
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(sk.clone());
    let mut out: Vec<Term> = Vec::new();
    let mut stack: Vec<String> = vec![sk];
    while let Some(cur) = stack.pop() {
        let Some(mut parents) = parents_map.get(&cur).cloned() else {
            continue;
        };
        parents.sort_by_key(term_key);
        for p in parents {
            let pk = term_key(&p);
            if seen.insert(pk.clone()) {
                out.push(p);
                stack.push(pk);
            }
        }
    }
    out
}

/// value 对嵌套形状的 conforms 信号（sh:node/qualified/logical 共用；
/// 嵌套形状自身违例不进报告——node-001 实证，结果缓冲丢弃）。
/// 嵌套 conforms = 嵌套求值无任何 validation result（不按 severity 过滤，spec §3.6.1.1
/// 同口径，C1）；嵌套形状 sh:deactivated 视同 conforms（spec §2.1.5，M6）。
/// T3 整臂替换后由 not/and/or/xone/node/qualified 求值消费。
pub(crate) fn conforms_to(
    value: &Term,
    shape_id: &Term,
    parent: Option<&Shape>,
    cx: &mut EvalCx,
) -> bool {
    let shapes = cx.shapes;
    let Some(shape) = shapes.get(shape_id) else {
        cx.warnings
            .push(format!("形状引用未解析（WARN）: {}", term_key(shape_id)));
        return true;
    };
    // deactivated 嵌套形状不执行、视同 conforms（spec §2.1.5；deactivated-004 实证）
    if is_shape_deactivated(shape, cx) {
        return true;
    }
    // conforms 信号直接消费 validate_against_shape 的「任何 result」返回值（C1 同口径），
    // 不依赖临时缓冲空否——memo 命中时不向缓冲推条目，若按缓冲空否判定会把已缓存的
    // 违例吞成恒 true（批 F T2 质量评审 Important1 修复）；max_results=0/截断同样不丢信号。
    // 嵌套形状自身违例不进报告（node-001 实证），结果缓冲丢弃；record=false——丢弃型
    // 求值不累计 has_violation，避免嵌套 Violation 污染 422 信号（批 F T3 质量评审 Important1）
    let mut tmp: Vec<ValidationResult> = Vec::new();
    !validate_against_shape(value, shape, parent, cx, &mut tmp, false)
}

/// target 展开（四种 + 隐式 class-as-shape + SHACL 1.2 三形态〔批 R T5：targetWhere
/// 表达式过滤/sh:shape 数据图自指/ShapeClass 隐式——后者在解析面归并 ImplicitClass〕；
/// 并集去重）
pub(crate) fn expand_targets(cx: &mut EvalCx, shape: &Shape) -> Result<Vec<Term>, ShaclError> {
    let mut out: Vec<Term> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for t in &shape.targets {
        match t {
            Target::Node(n) => push_unique(&mut out, &mut seen, n.clone()),
            Target::Class(c) | Target::ImplicitClass(c) => {
                // 实例集 = 类型 ∈ subclass_closure(c) 的主体（闭包含自反，ADR-F5）
                let rdf_type = rdf_nn("type");
                if cx.data.supports_native_term_ids() {
                    let closure_terms = subclass_closure_terms(cx.data, c, &mut cx.failure);
                    if let Some(f) = cx.failure.take() {
                        return Err(ShaclError::EvalError(f));
                    }
                    let closure_keys: HashSet<String> =
                        closure_terms.iter().map(term_key).collect();
                    let g_res = cx.data.resolve_graph_id(None);
                    if let Some(err) = cx.data.take_scan_error() {
                        return Err(ShaclError::EvalError(err.to_string()));
                    }
                    if let ResolvedGraphId::Found(g_id) = g_res {
                        match resolve_native_pred(cx.data, &rdf_type) {
                            Ok(Some(p_ord)) => {
                                if closure_terms.len() <= 32 {
                                    for cls_term in &closure_terms {
                                        if let Some(cls_nid) =
                                            resolve_native_term(cx.data, cls_term)?
                                        {
                                            if let Some(cur) = cx.data.open_id_scan_cursor(
                                                g_id,
                                                None,
                                                Some(p_ord),
                                                Some(cls_nid),
                                            ) {
                                                for row in cur {
                                                    let (s_id, _, _) = row.map_err(|e| {
                                                        ShaclError::EvalError(e.to_string())
                                                    })?;
                                                    let Some(subj) = cx
                                                        .data
                                                        .decode_term_id(s_id)
                                                        .map_err(|e| {
                                                        ShaclError::EvalError(e.to_string())
                                                    })?
                                                    else {
                                                        return Err(ShaclError::EvalError(
                                                            "missing term dict entry for subject id"
                                                                .into(),
                                                        ));
                                                    };
                                                    push_unique(&mut out, &mut seen, subj);
                                                }
                                            }
                                        }
                                    }
                                    if let Some(err) = cx.data.take_scan_error() {
                                        return Err(ShaclError::EvalError(err.to_string()));
                                    }
                                } else {
                                    for q in cx.data.quads(None, Some(&rdf_type), None) {
                                        if closure_keys.contains(&term_key(&q.o)) {
                                            push_unique(&mut out, &mut seen, q.s);
                                        }
                                    }
                                }
                            }
                            Ok(None) => {}
                            Err(err) => return Err(ShaclError::EvalError(err.to_string())),
                        }
                    }
                } else {
                    let closure = subclass_closure(cx.data, c);
                    for q in cx.data.quads(None, Some(&rdf_type), None) {
                        if closure.contains(&term_key(&q.o)) {
                            push_unique(&mut out, &mut seen, q.s);
                        }
                    }
                }
            }
            Target::SubjectsOf(p) => {
                if cx.data.supports_native_term_ids() {
                    if let ResolvedGraphId::Found(g_id) = cx.data.resolve_graph_id(None) {
                        if let Some(p_ord) = resolve_native_pred(cx.data, p)
                            .map_err(|e| ShaclError::EvalError(e.to_string()))?
                        {
                            if let Some(cur) =
                                cx.data.open_id_scan_cursor(g_id, None, Some(p_ord), None)
                            {
                                for row in cur {
                                    let (s_id, _, _) =
                                        row.map_err(|e| ShaclError::EvalError(e.to_string()))?;
                                    let Some(subj) = cx
                                        .data
                                        .decode_term_id(s_id)
                                        .map_err(|e| ShaclError::EvalError(e.to_string()))?
                                    else {
                                        return Err(ShaclError::EvalError(
                                            "missing term dict entry for subject id".into(),
                                        ));
                                    };
                                    push_unique(&mut out, &mut seen, subj);
                                }
                            }
                        }
                    }
                    if let Some(err) = cx.data.take_scan_error() {
                        return Err(ShaclError::EvalError(err.to_string()));
                    }
                } else {
                    for q in cx.data.quads(None, Some(p), None) {
                        push_unique(&mut out, &mut seen, q.s);
                    }
                }
            }
            Target::ObjectsOf(p) => {
                if cx.data.supports_native_term_ids() {
                    if let ResolvedGraphId::Found(g_id) = cx.data.resolve_graph_id(None) {
                        if let Some(p_ord) = resolve_native_pred(cx.data, p)
                            .map_err(|e| ShaclError::EvalError(e.to_string()))?
                        {
                            if let Some(cur) =
                                cx.data.open_id_scan_cursor(g_id, None, Some(p_ord), None)
                            {
                                for row in cur {
                                    let (_, _, o_id) =
                                        row.map_err(|e| ShaclError::EvalError(e.to_string()))?;
                                    let Some(obj) = cx
                                        .data
                                        .decode_term_id(o_id)
                                        .map_err(|e| ShaclError::EvalError(e.to_string()))?
                                    else {
                                        return Err(ShaclError::EvalError(
                                            "missing term dict entry for object id".into(),
                                        ));
                                    };
                                    push_unique(&mut out, &mut seen, obj);
                                }
                            }
                        }
                    }
                    if let Some(err) = cx.data.take_scan_error() {
                        return Err(ShaclError::EvalError(err.to_string()));
                    }
                } else {
                    for q in cx.data.quads(None, Some(p), None) {
                        push_unique(&mut out, &mut seen, q.o);
                    }
                }
            }
            // SHACL 1.2（批 R T5）：目标 = 数据图中对 where 形状 conforms 的节点
            // （spec：候选集实现定义，全图节点逐滤——targetWhere-001 实证）。
            // where 形状未解析/失活 → 无目标 + WARN（fail-closed：不放行全图枚举）
            Target::Where(shape_id) => {
                let shapes = cx.shapes;
                let usable = match shapes.get(shape_id) {
                    Some(ws) => !is_shape_deactivated(ws, cx),
                    None => {
                        cx.warnings.push(format!(
                            "sh:targetWhere 引用形状未解析（WARN）: {}",
                            term_key(shape_id)
                        ));
                        false
                    }
                };
                if cx.failure.is_some() {
                    return Ok(out);
                }
                if usable {
                    let data = cx.data;
                    let mut candidates: Vec<Term> = Vec::new();
                    let mut cseen: HashSet<String> = HashSet::new();
                    for q in data.quads(None, None, None) {
                        push_unique(&mut candidates, &mut cseen, q.s);
                        push_unique(&mut candidates, &mut cseen, q.o);
                    }
                    for c in candidates {
                        if conforms_to(&c, shape_id, None, cx) {
                            push_unique(&mut out, &mut seen, c);
                        }
                    }
                }
            }
            // SHACL 1.2（批 R T6，ADR-R9⑤）：SPARQL target——SELECT 产出行非预绑
            // 变量绑定 = target 节点（无 $this 预绑，targetNode-select-001 实证）。
            // 求值错误 → cx.failure（ADR-N3 同例）；无注入 → WARN 无目标
            // （fail-closed：不放行全图枚举）
            Target::Select(query) => match cx.sparql {
                Some(evaluator) => match evaluator.select(cx.data, query, &HashMap::new()) {
                    Ok(rows) => {
                        for row in &rows {
                            let mut keys: Vec<&String> = row.keys().collect();
                            keys.sort(); // 同行多变量确定性序（军规确定性）
                            for k in keys {
                                if PREBOUND_ROW_SKIP.contains(&k.as_str()) {
                                    continue;
                                }
                                if let Some(v) = row.get(k) {
                                    push_unique(&mut out, &mut seen, v.clone());
                                }
                            }
                        }
                    }
                    Err(e) => {
                        cx.failure = Some(format!(
                            "SPARQL target 求值失败（{}）: {e}",
                            term_key(&shape.id)
                        ));
                    }
                },
                None => {
                    let key = term_key(&shape.id);
                    if !cx.warnings.iter().any(|w| w.contains(&key)) {
                        cx.warnings.push(format!(
                            "SPARQL target 未求值（无 SparqlEvaluator 注入，ADR-N4）: {key}"
                        ));
                    }
                }
            },
        }
    }
    // SHACL 1.2（批 R T5）：数据图 `x sh:shape S` 自指 target
    let data = cx.data;
    let sh_shape_p = sh("shape");
    if data.supports_native_term_ids() {
        if let ResolvedGraphId::Found(g_id) = data.resolve_graph_id(None) {
            if let (Some(p_ord), Some(s_nid)) = (
                resolve_native_pred(data, &sh_shape_p)
                    .map_err(|e| ShaclError::EvalError(e.to_string()))?,
                resolve_native_term(data, &shape.id)?,
            ) {
                if let Some(cur) = data.open_id_scan_cursor(g_id, None, Some(p_ord), Some(s_nid)) {
                    for row in cur {
                        let (subj_id, _, _) =
                            row.map_err(|e| ShaclError::EvalError(e.to_string()))?;
                        let Some(subj) = data
                            .decode_term_id(subj_id)
                            .map_err(|e| ShaclError::EvalError(e.to_string()))?
                        else {
                            return Err(ShaclError::EvalError(
                                "missing term dict entry for sh:shape subject".into(),
                            ));
                        };
                        push_unique(&mut out, &mut seen, subj);
                    }
                }
            }
        }
    } else {
        for q in data.quads(None, Some(&sh_shape_p), Some(&shape.id)) {
            push_unique(&mut out, &mut seen, q.s);
        }
    }
    if let Some(err) = data.take_scan_error() {
        return Err(ShaclError::EvalError(err.to_string()));
    }
    Ok(out)
}

/// sh:values / SPARQL target 行收集时跳过的预绑变量名（?value/?PATH 本地面
/// 不预绑——查询合法投影须保留；批 R T6，ADR-R9④⑤）
const PREBOUND_ROW_SKIP: [&str; 3] = ["this", "currentShape", "shapesGraph"];

/// sh:values 计算值（SELECT/sparqlExpr/NodeExpr）并入值节点集
fn append_values_nodes(
    mut value_nodes: Vec<Term>,
    shape: &Shape,
    focus: &Term,
    cx: &mut EvalCx,
) -> Vec<Term> {
    if shape.values_queries.is_empty() && shape.values_exprs.is_empty() {
        return value_nodes;
    }
    let mut seen: HashSet<String> = value_nodes.iter().map(term_key).collect();
    for vq in &shape.values_queries {
        let Some(evaluator) = cx.sparql else {
            let key = term_key(&vq.node);
            if !cx.warnings.iter().any(|w| w.contains(&key)) {
                cx.warnings.push(format!(
                    "sh:values 计算值未求值（无 SparqlEvaluator 注入，ADR-N4）: {key}"
                ));
            }
            continue;
        };
        let mut prebound: HashMap<String, Term> = HashMap::new();
        prebound.insert("this".to_string(), focus.clone());
        prebound.insert("currentShape".to_string(), shape.id.clone());
        prebound.insert(
            "shapesGraph".to_string(),
            Term::NamedNode(NamedNode::new(SHAPES_GRAPH_IRI)),
        );
        match evaluator.select(cx.data, &vq.query, &prebound) {
            Ok(rows) => {
                for row in &rows {
                    let mut keys: Vec<&String> = row.keys().collect();
                    keys.sort(); // 同行多变量确定性序（军规确定性）
                    for k in keys {
                        if PREBOUND_ROW_SKIP.contains(&k.as_str()) {
                            continue;
                        }
                        if let Some(v) = row.get(k) {
                            if seen.insert(term_key(v)) {
                                value_nodes.push(v.clone());
                            }
                        }
                    }
                }
            }
            Err(e) => {
                cx.failure = Some(format!(
                    "sh:values 计算值查询求值失败（{}）: {e}",
                    term_key(&vq.node)
                ));
                return value_nodes;
            }
        }
    }
    for expr in &shape.values_exprs {
        let scope = crate::nodeexpr::Scope {
            focus: Some(focus.clone()),
            vars: HashMap::new(),
        };
        match crate::nodeexpr::eval_node_expr_seeded(
            expr,
            cx.data,
            cx.shapes,
            cx.shapes.raw_quads(),
            &scope,
            cx.sparql,
            cx.expr_depth + 1,
        ) {
            Ok(nodes) => {
                for v in nodes {
                    if seen.insert(term_key(&v)) {
                        value_nodes.push(v);
                    }
                }
            }
            Err(e) => {
                cx.failure = Some(format!(
                    "sh:values 节点表达式求值失败（{}）: {e}",
                    term_key(expr)
                ));
                return value_nodes;
            }
        }
    }
    value_nodes
}

/// sh:defaultValue（PropertyShape 在 path 与 sh:values 均无值时求值）
fn append_default_values(
    mut value_nodes: Vec<Term>,
    shape: &Shape,
    focus: &Term,
    cx: &mut EvalCx,
) -> Vec<Term> {
    if !value_nodes.is_empty()
        || !shape.is_property_shape()
        || shape.default_values.is_empty()
        || cx.failure.is_some()
    {
        return value_nodes;
    }
    let mut seen: HashSet<String> = HashSet::new();
    for dv in &shape.default_values {
        if let Some((is_select, raw_text)) = extract_sparql_node_query(cx.shapes.raw_quads(), dv) {
            let Some(evaluator) = cx.sparql else {
                let key = term_key(dv);
                if !cx.warnings.iter().any(|w| w.contains(&key)) {
                    cx.warnings.push(format!(
                        "sh:defaultValue SPARQL 未求值（无 SparqlEvaluator 注入，ADR-N4）: {key}"
                    ));
                }
                continue;
            };
            let query = if is_select {
                raw_text
            } else {
                crate::fnexpr::sparql_expr_as_select("", &raw_text)
            };
            let mut prebound: HashMap<String, Term> = HashMap::new();
            prebound.insert("this".to_string(), focus.clone());
            prebound.insert("currentShape".to_string(), shape.id.clone());
            prebound.insert(
                "shapesGraph".to_string(),
                Term::NamedNode(NamedNode::new(SHAPES_GRAPH_IRI)),
            );
            match evaluator.select(cx.data, &query, &prebound) {
                Ok(rows) => {
                    for row in &rows {
                        let mut keys: Vec<&String> = row.keys().collect();
                        keys.sort();
                        for k in keys {
                            if PREBOUND_ROW_SKIP.contains(&k.as_str()) {
                                continue;
                            }
                            if let Some(v) = row.get(k) {
                                if seen.insert(term_key(v)) {
                                    value_nodes.push(v.clone());
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    cx.failure = Some(format!(
                        "sh:defaultValue SPARQL 求值失败（{}）: {e}",
                        term_key(dv)
                    ));
                    return value_nodes;
                }
            }
            continue;
        }
        let scope = crate::nodeexpr::Scope {
            focus: Some(focus.clone()),
            vars: HashMap::new(),
        };
        match crate::nodeexpr::eval_node_expr_seeded(
            dv,
            cx.data,
            cx.shapes,
            cx.shapes.raw_quads(),
            &scope,
            cx.sparql,
            cx.expr_depth + 1,
        ) {
            Ok(nodes) => {
                for v in nodes {
                    if seen.insert(term_key(&v)) {
                        value_nodes.push(v);
                    }
                }
            }
            Err(e) => {
                cx.failure = Some(format!(
                    "sh:defaultValue 表达式求值失败（{}）: {e}",
                    term_key(dv)
                ));
                return value_nodes;
            }
        }
    }
    value_nodes
}

pub(crate) fn extract_sparql_node_query(
    shapes_quads: &[Quad],
    node: &Term,
) -> Option<(bool, String)> {
    if !matches!(node, Term::BlankNode(_)) {
        return None;
    }
    let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
    for q in shapes_quads {
        by_subject
            .entry(term_key(&q.s))
            .or_default()
            .push(q.clone());
    }
    let sq = by_subject.get(&term_key(node))?;
    let selects = crate::shape::objects(sq, &sh("select"));
    if let [Term::Literal(l)] = selects.as_slice() {
        let header = crate::shape::sparql::resolve_prefix_header(&by_subject, node);
        return Some((true, format!("{header}{}", l.lexical)));
    }
    let exprs = crate::shape::objects(sq, &sh("sparqlExpr"));
    if let [Term::Literal(l)] = exprs.as_slice() {
        let header = crate::shape::sparql::resolve_prefix_header(&by_subject, node);
        return Some((
            false,
            crate::fnexpr::sparql_expr_as_select(&header, &l.lexical),
        ));
    }
    None
}

fn focus_uvf_keys(data: &dyn ReadOnlySnapshot, focus: &Term, props: &[NamedNode]) -> Vec<String> {
    let mut per_prop: Vec<Vec<Term>> = Vec::with_capacity(props.len());
    for p in props {
        let mut vals: Vec<Term> = data
            .quads(Some(focus), Some(p), None)
            .map(|q| q.o)
            .collect();
        vals.sort_by_key(term_key);
        vals.dedup();
        if vals.is_empty() {
            return Vec::new();
        }
        per_prop.push(vals);
    }
    let mut tuples: Vec<String> = vec![String::new()];
    for vals in &per_prop {
        let mut next: Vec<String> = Vec::with_capacity(tuples.len() * vals.len());
        for prefix in &tuples {
            for v in vals {
                next.push(format!("{prefix}\u{1f}{}", term_key(v)));
            }
        }
        tuples = next;
    }
    tuples
}

/// sh:uniqueValuesFor 违例判定（批 R T5 + uniqueValuesFor-006）：
/// 若 focus 在 shape 的 target 重复集内，或 focus 的属性值元组与 shape 任一其他 target
/// 节点冲突（如经 sh:node 进入的 Outsider），即判违例。
pub(crate) fn unique_values_for_violates(
    cx: &mut EvalCx,
    shape: &Shape,
    props: &[NamedNode],
    focus: &Term,
) -> bool {
    let sig = format!(
        "{}|{}",
        term_key(&shape.id),
        props
            .iter()
            .map(|p| p.0.as_str())
            .collect::<Vec<_>>()
            .join(",")
    );
    if !cx.uvf_dupes.contains_key(&sig) {
        let mut idx = UvfIndex::default();
        match expand_targets(cx, shape) {
            Err(e) => {
                cx.failure = Some(format!("sh:uniqueValuesFor target 展开失败: {e}"));
            }
            Ok(foci) => {
                let data = cx.data;
                for f in &foci {
                    let fk = term_key(f);
                    for k in focus_uvf_keys(data, f, props) {
                        let entry = idx.key_to_foci.entry(k).or_default();
                        entry.insert(fk.clone());
                        if entry.len() > 1 {
                            for dupe_fk in entry.iter() {
                                idx.dupes.insert(dupe_fk.clone());
                            }
                        }
                    }
                }
            }
        }
        cx.uvf_dupes.insert(sig.clone(), idx);
    }
    let fk = term_key(focus);
    let data = cx.data;
    let focus_keys = focus_uvf_keys(data, focus, props);
    let idx = &cx.uvf_dupes[&sig];
    if idx.dupes.contains(&fk) {
        return true;
    }
    focus_keys.iter().any(|k| {
        idx.key_to_foci
            .get(k)
            .is_some_and(|foci| foci.iter().any(|other| other != &fk))
    })
}

fn push_unique(out: &mut Vec<Term>, seen: &mut HashSet<String>, t: Term) {
    if seen.insert(term_key(&t)) {
        out.push(t);
    }
}

/// rdfs:subClassOf 传递闭包（含自反；返回 Term 集供原生 ID 探针消费）
fn subclass_closure_terms(
    data: &dyn ReadOnlySnapshot,
    class: &Term,
    failure: &mut Option<String>,
) -> Vec<Term> {
    let sub = rdfs_nn("subClassOf");
    let mut children: HashMap<String, Vec<Term>> = HashMap::new();
    for q in data.quads(None, Some(&sub), None) {
        children.entry(term_key(&q.o)).or_default().push(q.s);
    }
    if let Some(err) = data.take_scan_error() {
        *failure = Some(err.to_string());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let mut stack = vec![class.clone()];
    while let Some(c) = stack.pop() {
        let ck = term_key(&c);
        if !seen.insert(ck.clone()) {
            continue;
        }
        out.push(c);
        if let Some(kids) = children.get(&ck) {
            stack.extend(kids.iter().cloned());
        }
    }
    out
}

fn resolve_native_pred(
    data: &dyn ReadOnlySnapshot,
    p: &NamedNode,
) -> Result<Option<u32>, StorageError> {
    match data.resolve_term_id(&Term::NamedNode(p.clone())) {
        ResolvedTermId::Found(pid) => data.term_id_to_pred_ord(pid),
        ResolvedTermId::NotFound | ResolvedTermId::Unsupported => {
            if let Some(err) = data.take_scan_error() {
                return Err(err);
            }
            Ok(None)
        }
    }
}

fn resolve_native_term(
    data: &dyn ReadOnlySnapshot,
    t: &Term,
) -> Result<Option<NodeId>, ShaclError> {
    match data.resolve_term_id(t) {
        ResolvedTermId::Found(id) => Ok(Some(id)),
        ResolvedTermId::NotFound | ResolvedTermId::Unsupported => {
            if let Some(err) = data.take_scan_error() {
                return Err(ShaclError::EvalError(err.to_string()));
            }
            Ok(None)
        }
    }
}

/// rdfs:subClassOf 传递闭包（含自反；闭包边取自数据图，ADR-F5）。
/// 反向 BFS：返回 class 的全部子孙类（含自身）的 term_key 集。
pub(crate) fn subclass_closure(data: &dyn ReadOnlySnapshot, class: &Term) -> HashSet<String> {
    let sub = rdfs_nn("subClassOf");
    let mut children: HashMap<String, Vec<String>> = HashMap::new();
    for q in data.quads(None, Some(&sub), None) {
        children
            .entry(term_key(&q.o))
            .or_default()
            .push(term_key(&q.s));
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut stack = vec![term_key(class)];
    while let Some(c) = stack.pop() {
        if !seen.insert(c.clone()) {
            continue;
        }
        if let Some(kids) = children.get(&c) {
            stack.extend(kids.iter().cloned());
        }
    }
    seen
}

/// path 是否含逆路径（AST 走查——决定是否触发反向索引构建）
fn path_has_inverse(p: &PathExpr) -> bool {
    match p {
        PathExpr::Predicate(_) => false,
        PathExpr::Inverse(_) => true,
        PathExpr::Sequence(steps) | PathExpr::Alternative(steps) => {
            steps.iter().any(path_has_inverse)
        }
        PathExpr::ZeroOrMore(i) | PathExpr::OneOrMore(i) | PathExpr::ZeroOrOne(i) => {
            path_has_inverse(i)
        }
    }
}

/// 批 T ADR-T8（Debt #15① 清偿）：cx 级 path 求值入口——含逆路径的 path 走
/// 反向索引求值（逐 focus O(deg^depth)），无逆路径保持原前向路径零扰动。
pub(crate) fn eval_path_cx(cx: &mut EvalCx, focus: &Term, path: &PathExpr) -> Vec<Term> {
    if !path_has_inverse(path) {
        let out = eval_path_checked(cx.data, focus, path, &mut cx.failure);
        return out;
    }
    let data: &dyn ReadOnlySnapshot = cx.data;
    if cx.rev_index.is_none() {
        cx.rev_index = Some(ReverseIndex::build(data));
        if let Some(err) = data.take_scan_error() {
            cx.failure = Some(err.to_string());
            return Vec::new();
        }
    }
    let rev = cx.rev_index.as_ref().expect("rev_index just built");
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    eval_path_rev_fwd(data, rev, focus, path, &mut out, &mut seen);
    if let Some(err) = data.take_scan_error() {
        cx.failure = Some(err.to_string());
    }
    out
}

/// 反向索引承载的前向求值（与 eval_path_into 逐臂对应；Inverse 臂转反向求值）
fn eval_path_rev_fwd(
    data: &dyn ReadOnlySnapshot,
    rev: &ReverseIndex,
    focus: &Term,
    path: &PathExpr,
    out: &mut Vec<Term>,
    seen: &mut HashSet<String>,
) {
    match path {
        PathExpr::Predicate(p) => {
            for q in data.quads(Some(focus), Some(p), None) {
                push_unique(out, seen, q.o);
            }
        }
        PathExpr::Inverse(inner) => eval_path_rev_bwd(data, rev, focus, inner, out, seen),
        PathExpr::Sequence(steps) => {
            let mut current = vec![focus.clone()];
            for step in steps {
                let mut next: Vec<Term> = Vec::new();
                let mut nseen: HashSet<String> = HashSet::new();
                for c in &current {
                    eval_path_rev_fwd(data, rev, c, step, &mut next, &mut nseen);
                }
                current = next;
            }
            for v in current {
                push_unique(out, seen, v);
            }
        }
        PathExpr::Alternative(alts) => {
            for a in alts {
                eval_path_rev_fwd(data, rev, focus, a, out, seen);
            }
        }
        PathExpr::ZeroOrMore(inner) => {
            let mut stack = vec![focus.clone()];
            let mut visited: HashSet<String> = HashSet::new();
            while let Some(n) = stack.pop() {
                if !visited.insert(term_key(&n)) {
                    continue;
                }
                push_unique(out, seen, n.clone());
                let mut tmp: Vec<Term> = Vec::new();
                let mut tseen: HashSet<String> = HashSet::new();
                eval_path_rev_fwd(data, rev, &n, inner, &mut tmp, &mut tseen);
                stack.extend(tmp);
            }
        }
        PathExpr::OneOrMore(inner) => {
            let mut first: Vec<Term> = Vec::new();
            let mut fseen: HashSet<String> = HashSet::new();
            eval_path_rev_fwd(data, rev, focus, inner, &mut first, &mut fseen);
            for f in first {
                eval_path_rev_fwd(
                    data,
                    rev,
                    &f,
                    &PathExpr::ZeroOrMore(inner.clone()),
                    out,
                    seen,
                );
            }
        }
        PathExpr::ZeroOrOne(inner) => {
            push_unique(out, seen, focus.clone());
            eval_path_rev_fwd(data, rev, focus, inner, out, seen);
        }
    }
}

/// 反向求值（逆关系像：sources s 使 target ∈ fwd(s, path)）——六臂逐式镜像；
/// Predicate 臂 O(deg) 点查反向索引（旧 = o 起首图段扫/复杂内层全扫）。
fn eval_path_rev_bwd(
    data: &dyn ReadOnlySnapshot,
    rev: &ReverseIndex,
    target: &Term,
    path: &PathExpr,
    out: &mut Vec<Term>,
    seen: &mut HashSet<String>,
) {
    match path {
        PathExpr::Predicate(p) => {
            for s in rev.lookup(p, target) {
                push_unique(out, seen, s.clone());
            }
        }
        // 双重取逆 = 前向
        PathExpr::Inverse(inner) => eval_path_rev_fwd(data, rev, target, inner, out, seen),
        // (P1/P2)^-1 = P2^-1 / P1^-1：自末步起逆向逐级
        PathExpr::Sequence(steps) => {
            let mut current = vec![target.clone()];
            for step in steps.iter().rev() {
                let mut next: Vec<Term> = Vec::new();
                let mut nseen: HashSet<String> = HashSet::new();
                for c in &current {
                    eval_path_rev_bwd(data, rev, c, step, &mut next, &mut nseen);
                }
                current = next;
            }
            for v in current {
                push_unique(out, seen, v);
            }
        }
        PathExpr::Alternative(alts) => {
            for a in alts {
                eval_path_rev_bwd(data, rev, target, a, out, seen);
            }
        }
        PathExpr::ZeroOrMore(inner) => {
            // 反向自反传递闭包（含 target 自身——与前向臂自反口径一致）
            let mut stack = vec![target.clone()];
            let mut visited: HashSet<String> = HashSet::new();
            while let Some(n) = stack.pop() {
                if !visited.insert(term_key(&n)) {
                    continue;
                }
                push_unique(out, seen, n.clone());
                let mut tmp: Vec<Term> = Vec::new();
                let mut tseen: HashSet<String> = HashSet::new();
                eval_path_rev_bwd(data, rev, &n, inner, &mut tmp, &mut tseen);
                stack.extend(tmp);
            }
        }
        PathExpr::OneOrMore(inner) => {
            // (P+)^-1 = (P^-1)+：首步逆 + 各点逆闭包并集（镜像前向臂结构）
            let mut first: Vec<Term> = Vec::new();
            let mut fseen: HashSet<String> = HashSet::new();
            eval_path_rev_bwd(data, rev, target, inner, &mut first, &mut fseen);
            for f in first {
                eval_path_rev_bwd(
                    data,
                    rev,
                    &f,
                    &PathExpr::ZeroOrMore(inner.clone()),
                    out,
                    seen,
                );
            }
        }
        PathExpr::ZeroOrOne(inner) => {
            push_unique(out, seen, target.clone());
            eval_path_rev_bwd(data, rev, target, inner, out, seen);
        }
    }
}

/// path 六式求值（value nodes 集合语义：去重，path-sequence-duplicate-001 实证）
#[allow(dead_code)]
pub(crate) fn eval_path(data: &dyn ReadOnlySnapshot, focus: &Term, path: &PathExpr) -> Vec<Term> {
    let mut ignore_failure = None;
    eval_path_checked(data, focus, path, &mut ignore_failure)
}

fn eval_path_checked(
    data: &dyn ReadOnlySnapshot,
    focus: &Term,
    path: &PathExpr,
    failure: &mut Option<String>,
) -> Vec<Term> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    eval_path_into(data, focus, path, &mut out, &mut seen, failure);
    if let Some(err) = data.take_scan_error() {
        failure.get_or_insert_with(|| err.to_string());
    }
    out
}

fn eval_path_into(
    data: &dyn ReadOnlySnapshot,
    focus: &Term,
    path: &PathExpr,
    out: &mut Vec<Term>,
    seen: &mut HashSet<String>,
    failure: &mut Option<String>,
) {
    match path {
        PathExpr::Predicate(p) => {
            if data.supports_native_term_ids() {
                if let ResolvedGraphId::Found(g_id) = data.resolve_graph_id(None) {
                    if let (Ok(Some(p_ord)), Ok(Some(f_nid))) = (
                        resolve_native_pred(data, p),
                        resolve_native_term(data, focus),
                    ) {
                        if let Some(cur) =
                            data.open_subject_pred_object_id_cursor(g_id, p_ord, f_nid)
                        {
                            for res in cur {
                                match res {
                                    Ok(o_id) => match data.decode_term_id(o_id) {
                                        Ok(Some(term)) => push_unique(out, seen, term),
                                        Ok(None) => {
                                            failure.get_or_insert_with(|| {
                                                "missing term dict entry in eval_path".into()
                                            });
                                            return;
                                        }
                                        Err(e) => {
                                            failure.get_or_insert_with(|| e.to_string());
                                            return;
                                        }
                                    },
                                    Err(e) => {
                                        failure.get_or_insert_with(|| e.to_string());
                                        return;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(err) = data.take_scan_error() {
                    failure.get_or_insert_with(|| err.to_string());
                }
                return;
            }
            for q in data.quads(Some(focus), Some(p), None) {
                push_unique(out, seen, q.o);
            }
        }
        PathExpr::Inverse(inner) => {
            if let PathExpr::Predicate(p) = inner.as_ref() {
                if data.supports_native_term_ids() {
                    if let ResolvedGraphId::Found(g_id) = data.resolve_graph_id(None) {
                        if let (Ok(Some(p_ord)), Ok(Some(f_nid))) = (
                            resolve_native_pred(data, p),
                            resolve_native_term(data, focus),
                        ) {
                            if let Some(cur) =
                                data.open_object_pred_subject_id_cursor(g_id, p_ord, f_nid)
                            {
                                for res in cur {
                                    match res {
                                        Ok(s_id) => match data.decode_term_id(s_id) {
                                            Ok(Some(term)) => push_unique(out, seen, term),
                                            Ok(None) => {
                                                failure.get_or_insert_with(|| {
                                                    "missing term dict entry in inverse eval_path"
                                                        .into()
                                                });
                                                return;
                                            }
                                            Err(e) => {
                                                failure.get_or_insert_with(|| e.to_string());
                                                return;
                                            }
                                        },
                                        Err(e) => {
                                            failure.get_or_insert_with(|| e.to_string());
                                            return;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(err) = data.take_scan_error() {
                        failure.get_or_insert_with(|| err.to_string());
                    }
                    return;
                }
                for q in data.quads(None, Some(p), Some(focus)) {
                    push_unique(out, seen, q.s);
                }
            } else {
                let mut candidates: Vec<Term> = Vec::new();
                let mut cseen: HashSet<String> = HashSet::new();
                for q in data.quads(None, None, None) {
                    push_unique(&mut candidates, &mut cseen, q.s);
                }
                for s in candidates {
                    if eval_path_checked(data, &s, inner, failure)
                        .iter()
                        .any(|v| v == focus)
                    {
                        push_unique(out, seen, s);
                    }
                }
            }
        }
        PathExpr::Sequence(steps) => {
            let mut current = vec![focus.clone()];
            for step in steps {
                let mut next: Vec<Term> = Vec::new();
                let mut nseen: HashSet<String> = HashSet::new();
                for c in &current {
                    eval_path_into(data, c, step, &mut next, &mut nseen, failure);
                }
                current = next;
            }
            for v in current {
                push_unique(out, seen, v);
            }
        }
        PathExpr::Alternative(alts) => {
            for a in alts {
                eval_path_into(data, focus, a, out, seen, failure);
            }
        }
        PathExpr::ZeroOrMore(inner) => {
            let mut stack = vec![focus.clone()];
            let mut visited: HashSet<String> = HashSet::new();
            while let Some(n) = stack.pop() {
                if !visited.insert(term_key(&n)) {
                    continue;
                }
                push_unique(out, seen, n.clone());
                let mut tmp: Vec<Term> = Vec::new();
                let mut tseen: HashSet<String> = HashSet::new();
                eval_path_into(data, &n, inner, &mut tmp, &mut tseen, failure);
                stack.extend(tmp);
            }
        }
        PathExpr::OneOrMore(inner) => {
            let mut first: Vec<Term> = Vec::new();
            let mut fseen: HashSet<String> = HashSet::new();
            eval_path_into(data, focus, inner, &mut first, &mut fseen, failure);
            for f in first {
                eval_path_into(
                    data,
                    &f,
                    &PathExpr::ZeroOrMore(inner.clone()),
                    out,
                    seen,
                    failure,
                );
            }
        }
        PathExpr::ZeroOrOne(inner) => {
            push_unique(out, seen, focus.clone());
            eval_path_into(data, focus, inner, out, seen, failure);
        }
    }
}

/// 命名图读视图包装（INT-019 graph 参数联合数据图的库级载体）：
/// 把 `quads_in_graph(g)` 投影为 Graph 默认视图；经 blanket impl 自动获得 ReadOnlySnapshot。
pub struct NamedGraphView<'a, G: Graph> {
    inner: &'a G,
    graph: NamedNode,
}

impl<'a, G: Graph> NamedGraphView<'a, G> {
    /// 包装命名图读视图
    pub fn new(inner: &'a G, graph: NamedNode) -> Self {
        Self { inner, graph }
    }

    #[inline]
    fn effective_g_id(&self, g_id: u64) -> Option<u64> {
        if g_id == 0 {
            match self.inner.resolve_graph_id(Some(&self.graph)) {
                ResolvedGraphId::Found(id) => Some(id),
                ResolvedGraphId::NotFound | ResolvedGraphId::Unsupported => None,
            }
        } else {
            Some(g_id)
        }
    }
}

impl<G: Graph> Graph for NamedGraphView<'_, G> {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.inner.quads_in_graph(&self.graph, s, p, o)
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        Box::new(std::iter::once(self.graph.clone()))
    }
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.inner.quads_in_graph(g, s, p, o)
    }
    fn len(&self) -> usize {
        self.inner
            .count_graph_triples(Some(&self.graph))
            .unwrap_or_else(|| self.quads(None, None, None).count())
    }
    fn count_graph_triples(&self, graph: Option<&NamedNode>) -> Option<usize> {
        self.inner
            .count_graph_triples(Some(graph.unwrap_or(&self.graph)))
    }
    fn take_scan_error(&self) -> Option<StorageError> {
        self.inner.take_scan_error()
    }
    fn supports_native_term_ids(&self) -> bool {
        self.inner.supports_native_term_ids()
    }
    fn resolve_graph_id(&self, g: Option<&NamedNode>) -> ResolvedGraphId {
        self.inner.resolve_graph_id(Some(g.unwrap_or(&self.graph)))
    }
    fn resolve_graph_pred_ids(&self, g: Option<&NamedNode>, p: &NamedNode) -> ResolvedGraphPred {
        self.inner
            .resolve_graph_pred_ids(Some(g.unwrap_or(&self.graph)), p)
    }
    fn resolve_term_id(&self, t: &Term) -> ResolvedTermId {
        self.inner.resolve_term_id(t)
    }
    fn decode_term_id(&self, id: NodeId) -> Result<Option<Term>, StorageError> {
        self.inner.decode_term_id(id)
    }
    fn pred_ord_to_term_id(&self, p_ord: u32) -> Result<Option<NodeId>, StorageError> {
        self.inner.pred_ord_to_term_id(p_ord)
    }
    fn term_id_to_pred_ord(&self, p_id: NodeId) -> Result<Option<u32>, StorageError> {
        self.inner.term_id_to_pred_ord(p_id)
    }
    fn supports_inline_ordered_scalars(&self) -> bool {
        self.inner.supports_inline_ordered_scalars()
    }
    fn try_reifiers_of(&self, tt: &Term) -> Result<Option<Vec<Term>>, StorageError> {
        self.inner.try_reifiers_of(tt)
    }
    fn open_id_scan_cursor(
        &self,
        g_id: u64,
        s: Option<NodeId>,
        p_ord: Option<u32>,
        o: Option<NodeId>,
    ) -> Option<RawTripleCursor> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self
                .inner
                .supports_native_term_ids()
                .then(|| Box::new(std::iter::empty()) as RawTripleCursor);
        };
        self.inner.open_id_scan_cursor(eff, s, p_ord, o)
    }
    fn open_subject_pred_object_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        s_id: NodeId,
    ) -> Option<RawIdCursor> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self
                .inner
                .supports_native_term_ids()
                .then(|| Box::new(std::iter::empty()) as RawIdCursor);
        };
        self.inner
            .open_subject_pred_object_id_cursor(eff, p_ord, s_id)
    }
    fn open_object_pred_subject_id_cursor(
        &self,
        g_id: u64,
        p_ord: u32,
        o_id: NodeId,
    ) -> Option<RawIdCursor> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self
                .inner
                .supports_native_term_ids()
                .then(|| Box::new(std::iter::empty()) as RawIdCursor);
        };
        self.inner
            .open_object_pred_subject_id_cursor(eff, p_ord, o_id)
    }
    fn open_subject_pred_object_pair_id_cursor(
        &self,
        g_id: u64,
        s_id: NodeId,
    ) -> Option<RawPredObjCursor> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self
                .inner
                .supports_native_term_ids()
                .then(|| Box::new(std::iter::empty()) as RawPredObjCursor);
        };
        self.inner
            .open_subject_pred_object_pair_id_cursor(eff, s_id)
    }
    fn contains_raw_ids(&self, g_id: u64, s_id: NodeId, p_ord: u32, o_id: NodeId) -> Option<bool> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self.inner.supports_native_term_ids().then_some(false);
        };
        self.inner.contains_raw_ids(eff, s_id, p_ord, o_id)
    }
    fn count_pred_up_to(&self, g_id: u64, p_ord: u32, limit: usize) -> Option<usize> {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self.inner.supports_native_term_ids().then_some(0);
        };
        self.inner.count_pred_up_to(eff, p_ord, limit)
    }
    fn for_each_pred_object_by_id(
        &self,
        g_id: u64,
        s: &Term,
        f: &mut dyn FnMut(NamedNode, Term),
    ) -> bool {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self.inner.supports_native_term_ids();
        };
        self.inner.for_each_pred_object_by_id(eff, s, f)
    }
    fn for_each_subject_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        o: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self.inner.supports_native_term_ids();
        };
        self.inner.for_each_subject_by_ids(eff, p_ord, o, f)
    }
    fn for_each_object_by_ids(
        &self,
        g_id: u64,
        p_ord: u32,
        s: &Term,
        f: &mut dyn FnMut(Term),
    ) -> bool {
        let Some(eff) = self.effective_g_id(g_id) else {
            return self.inner.supports_native_term_ids();
        };
        self.inner.for_each_object_by_ids(eff, p_ord, s, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::parser::{turtle::TurtleParser, RdfParser};
    use rena_storage::{Dataset, MemoryDataset};

    const EX: &str = "http://ex.org/";

    fn parse_quads(ttl: &str) -> Vec<Quad> {
        TurtleParser
            .parse(ttl.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .expect("turtle 解析")
    }

    fn nn(local: &str) -> Term {
        Term::NamedNode(NamedNode::new(format!("{EX}{local}")))
    }

    fn shapes_graph(shape_ttl: &str) -> ShapesGraph {
        ShapesGraph::from_quads(&parse_quads(&format!(
            "@prefix : <{EX}> .\n@prefix sh: <http://www.w3.org/ns/shacl#> .\n{shape_ttl}"
        )))
        .expect("shapes 解析")
    }

    // T3 整臂替换后 conforms_to 已由 logical（not/and/or/xone）与 shape_based
    // （node/qualified 两处）共六处消费；本组测试仍不经 pub API 而直接构造 EvalCx，
    // 驱动 conforms_to/主路径求值做回归锁定
    fn eval_cx<'a>(g: &'a dyn ReadOnlySnapshot, sg: &'a ShapesGraph) -> EvalCx<'a> {
        EvalCx {
            data: g,
            shapes: sg,
            memo: HashMap::new(),
            in_progress: HashSet::new(),
            warnings: Vec::new(),
            has_violation: false,
            truncated: false,
            max_results: DEFAULT_MAX_RESULTS,
            sparql: None, // 批 N T1：测试直构点不涉 SPARQL 委托
            failure: None,
            expr_depth: 0,
            uvf_dupes: HashMap::new(),
            deactivated_cache: HashMap::new(),
            regex_cache: HashMap::new(),
            rev_index: None,
            term_interner: ShaclTermInterner::default(),
            shape_to_id: sg
                .shapes()
                .iter()
                .enumerate()
                .map(|(i, s)| (s.id.clone(), i as ShaclShapeId))
                .collect(),
        }
    }

    // 覆盖:批 F T2 质量评审 Important1（conforms_to 命中 memo 后不得恒 true）
    // 批 F 终审 C-1 修订：memo 仅服务 conforms 信号路径（record=false）——主报告路径
    // 不读 memo，违例条目必须入报告；memo 改由 conforms_to（record=false）先行求值灌注
    #[test]
    fn conforms_to_memo_hit_not_swallowed() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().expect("default_graph");
        // :B 对值 :A 产 minCount 违例（node shape value_nodes=[:A]，计数 1 < 2）
        let sg = shapes_graph(":B a sh:NodeShape ; sh:minCount 2 .\n");
        let mut cx = eval_cx(&g, &sg);
        let a = nn("A");
        let b_id = nn("B");
        let b = sg.get(&b_id).expect("shape B").clone();
        // 首次 conforms_to（record=false）：完整求值产违例信号并缓存 (A, B)
        assert!(
            !conforms_to(&a, &b_id, None, &mut cx),
            "首次 conforms_to 应判不 conforms"
        );
        // 第二次 conforms_to：memo 命中，嵌套判定必须仍是「不 conforms」（任何 result
        // 即不 conforms，C1），而非被 memo 吞成 true
        assert!(
            !conforms_to(&a, &b_id, None, &mut cx),
            "memo 命中后 conforms_to 不得恒 true"
        );
        // C-1 核心：memo 已热，主报告路径（record=true）对同一 (A, B) 求值不得命中
        // memo 提前返回——违例条目必须入报告（SHACL §3.6 报告完备性）
        let mut results = Vec::new();
        assert!(
            validate_against_shape(&a, &b, None, &mut cx, &mut results, true),
            "主报告路径应产出 result 信号"
        );
        assert_eq!(results.len(), 1, "memo 已热时主报告路径违例条目仍须入报告");
        assert!(cx.has_violation, "Violation 级标记独立累计");
    }

    // 互补锁定：合规 (value, shape) 对缓存后 conforms_to 仍为 true
    #[test]
    fn conforms_to_memo_hit_conforming_stays_true() {
        let ds = MemoryDataset::new(1);
        let g = ds.default_graph().expect("default_graph");
        let sg = shapes_graph(":B a sh:NodeShape ; sh:minCount 1 .\n");
        let mut cx = eval_cx(&g, &sg);
        let a = nn("A");
        let b_id = nn("B");
        let b = sg.get(&b_id).expect("shape B").clone();
        // 首次 conforms_to（record=false）完整求值并缓存合规信号
        assert!(conforms_to(&a, &b_id, None, &mut cx));
        // memo 命中后仍为 true
        assert!(
            conforms_to(&a, &b_id, None, &mut cx),
            "合规对 memo 命中后 conforms_to 应为 true"
        );
        // 主报告路径（record=true）完整求值：无违例、无条目、无 Violation 标记
        let mut results = Vec::new();
        assert!(!validate_against_shape(
            &a,
            &b,
            None,
            &mut cx,
            &mut results,
            true
        ));
        assert!(results.is_empty());
        assert!(!cx.has_violation);
    }

    // 覆盖:批 F T2 质量评审 Minor2（with_max_results(0) 夹紧为 1——0 会吞掉全部违例
    // 使 conforms 恒 true）
    #[test]
    fn with_max_results_zero_clamped_to_one() {
        assert_eq!(CoreValidator::with_max_results(0).max_results, 1);
        assert_eq!(CoreValidator::with_max_results(7).max_results, 7);
    }

    #[test]
    fn validate_focus_nodes_filters_by_active_shapes() {
        use rena_storage::WriteTx;
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        for q in parse_quads(&format!(
            "@prefix : <{EX}> .\n:alice a :Person .\n:sword a :Item .\n"
        )) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
        let g = ds.default_graph().unwrap();
        let sg = shapes_graph(
            ":PersonShape a sh:NodeShape ; sh:targetClass :Person ; sh:property [ sh:path :name ; sh:minCount 1 ] .\n\
             :ItemShape a sh:NodeShape ; sh:targetClass :Item ; sh:property [ sh:path :weight ; sh:minCount 1 ] .\n",
        );
        let mut active = std::collections::BTreeSet::new();
        active.insert(nn("PersonShape"));
        let report = CoreValidator::new()
            .validate_focus_nodes(&g, &sg, &active, &[nn("alice"), nn("sword")])
            .unwrap();
        assert!(!report.conforms);
        assert_eq!(report.results.len(), 1);
        assert_eq!(report.results[0].focus_node, nn("alice"));
    }

    #[test]
    fn validate_focus_nodes_skips_untargeted_nodes_and_avoids_cross_class_false_positive() {
        use rena_storage::WriteTx;
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        for q in parse_quads(&format!(
            "@prefix : <{EX}> .\n:alice a :Person ; :name \"Alice\" .\n:bob a :Person .\n:sword a :Item .\n"
        )) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
        let g = ds.default_graph().unwrap();
        let sg = shapes_graph(
            ":PersonShape a sh:NodeShape ; sh:targetClass :Person ; sh:property [ sh:path :name ; sh:minCount 1 ] .\n",
        );
        let mut active = std::collections::BTreeSet::new();
        active.insert(nn("PersonShape"));
        // bob 违规但不在 focus_nodes；sword 在 focus_nodes 但不是 :Person，不得误报
        let report = CoreValidator::new()
            .validate_focus_nodes(&g, &sg, &active, &[nn("alice"), nn("sword")])
            .unwrap();
        assert!(report.conforms);
        assert!(report.results.is_empty());
    }

    #[test]
    fn validate_focus_nodes_empty_shapes_or_focus_conforms() {
        use rena_storage::WriteTx;
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().unwrap();
        for q in parse_quads(&format!("@prefix : <{EX}> .\n:bob a :Person .\n")) {
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
        let g = ds.default_graph().unwrap();
        let sg = shapes_graph(
            ":PersonShape a sh:NodeShape ; sh:targetClass :Person ; sh:property [ sh:path :name ; sh:minCount 1 ] .\n",
        );
        let empty_shapes = std::collections::BTreeSet::new();
        let r1 = CoreValidator::new()
            .validate_focus_nodes(&g, &sg, &empty_shapes, &[nn("bob")])
            .unwrap();
        assert!(r1.conforms && r1.results.is_empty());

        let mut active = std::collections::BTreeSet::new();
        active.insert(nn("PersonShape"));
        let r2 = CoreValidator::new()
            .validate_focus_nodes(&g, &sg, &active, &[])
            .unwrap();
        assert!(r2.conforms && r2.results.is_empty());
    }
}
