//! ShapesGraph 解析入口（RDF 图 → Shape 对象图；详设 §2.2.3/§3.3.7①）

pub mod node_shape;
pub mod property_shape;
pub mod target;

pub(crate) mod sparql;

use crate::constraint::{Constraint, NodeKind};
use crate::error::ShaclError;
use property_shape::{parse_path, PathExpr};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};
use target::Target;

/// SHACL 词汇命名空间
pub const SH: &str = "http://www.w3.org/ns/shacl#";
/// RDF 词汇命名空间
pub const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
/// RDFS 词汇命名空间
pub const RDFS: &str = "http://www.w3.org/2000/01/rdf-schema#";
/// XSD 词汇命名空间
pub const XSD: &str = "http://www.w3.org/2001/XMLSchema#";
/// SHACL 1.2 node expressions 词汇命名空间（批 R T3，ADR-R2）
pub const SHNEX: &str = "http://www.w3.org/ns/shacl-node-expr#";

/// sh: 词汇构造
pub fn sh(local: &str) -> NamedNode {
    NamedNode::new(format!("{SH}{local}"))
}
/// shnex: 词汇构造（批 R T3，ADR-R2）
pub fn shnex(local: &str) -> NamedNode {
    NamedNode::new(format!("{SHNEX}{local}"))
}
/// rdf: 词汇构造
pub fn rdf_nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{RDF}{local}"))
}
/// rdfs: 词汇构造
pub fn rdfs_nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{RDFS}{local}"))
}
/// xsd: 词汇构造
pub fn xsd_nn(local: &str) -> NamedNode {
    NamedNode::new(format!("{XSD}{local}"))
}

/// Term → 稳定键（by_subject 索引/visited memo 共用；bnode 按标签）
pub(crate) fn term_key(t: &Term) -> String {
    match t {
        Term::NamedNode(n) => format!("iri:{}", n.0),
        Term::BlankNode(b) => format!("bnode:{b}"),
        Term::Literal(l) => format!(
            "lit:{}|{}|{}",
            l.lexical,
            l.datatype.as_ref().map(|d| d.0.as_str()).unwrap_or(""),
            l.lang.as_deref().unwrap_or("")
        ),
        Term::Triple(tt) => format!(
            "triple:({}|{}|{})",
            term_key(tt.s()),
            tt.p.0,
            term_key(tt.o())
        ),
    }
}

/// NamedNode → Term 便捷构造
pub(crate) fn nn_term(n: &NamedNode) -> Term {
    Term::NamedNode(n.clone())
}

/// sh:values SPARQL 计算值查询（SHACL 1.2，批 R T6，ADR-R9④）
#[derive(Debug, Clone, PartialEq)]
pub struct ValuesQuery {
    /// sh:values 节点（fail-closed/WARN 归因键）
    pub node: Term,
    /// SELECT 查询文本（sh:prefixes 已展开为 PREFIX 头）
    pub query: String,
}

/// Shape（NodeShape/PropertyShape 统一表示：有 path 即 property shape）
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    /// 形状节点（NamedNode 或 BlankNode）
    pub id: Term,
    /// property shape 的 path 表达式（六式，ADR-F4）
    pub path: Option<PathExpr>,
    /// target 声明（四种 + 隐式 class-as-shape）
    pub targets: Vec<Target>,
    /// 约束组件参数（同谓语多值保留多份，class-003 双 sh:class 实证）
    pub constraints: Vec<Constraint>,
    /// 与 constraints 索引对齐的语句级注解（批 R T2，ADR-R4；解析期一次性构造，
    /// 不变量：len 相等。零注解 = 全默认空——1.1 零注解路径行为零变化铁线）
    pub constraint_anns: Vec<StmtAnn>,
    /// sh:property 引用的嵌套形状 id（结构化递归，property-001 实证）
    pub property_shapes: Vec<Term>,
    /// sh:deactivated true（该 shape 整体跳过，详设 §3.3.10）
    pub deactivated: bool,
    /// sh:severity（默认 sh:Violation；不影响 conforms 判定与违例产出——任何 result 即不
    /// conforms，C1；severity 仅由消费方按 Violation 过滤，如 HTTP 422 判定）
    pub severity: NamedNode,
    /// sh:message（传递到每条结果的 sh:resultMessage，message-001 实证）
    pub messages: Vec<Literal>,
    /// sh:values SPARQL 计算值查询（SHACL 1.2，批 R T6，ADR-R9④）：
    /// 值节点集 = path 枚举 ∪ SELECT 产出（property-select-001 实证）
    pub values_queries: Vec<ValuesQuery>,
    /// sh:values 非 SELECT/sparqlExpr 的通用节点表达式（SHACL 1.2，values-001 等实证）
    pub values_exprs: Vec<Term>,
    /// sh:defaultValue 默认值表达式（path 与 sh:values 均为空时求值，defaultValue-001/property-select-002）
    pub default_values: Vec<Term>,
    /// Shape 级 sh:condition 前置条件形状（condition-001..011 / condition-failure-001..002）
    pub conditions: Vec<Term>,
    /// sh:deactivated [ sh:select ... ] 动态失活查询（deactivated-select-001）
    pub deactivated_queries: Vec<String>,
}

impl Shape {
    /// 是否 property shape（有 sh:path 即）
    pub fn is_property_shape(&self) -> bool {
        self.path.is_some()
    }
}

/// 语句级注解（约束参数语句的 RDF 1.2 reifier 注解消费面，批 R T2，ADR-R4）：
/// `sh:datatype xsd:integer {| sh:severity sh:Warning |}` 的 `{| |}` 块内容
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StmtAnn {
    /// 注解 sh:severity（覆写该语句所产结果的 resultSeverity）
    pub severity: Option<NamedNode>,
    /// 注解 sh:message（覆写该语句所产结果的 resultMessage；空 = 不覆写）
    pub messages: Vec<Literal>,
}

/// 语句级注解索引（批 R T2，ADR-R4）：装载期扫 `rdf:reifies` 宾语 Triple 臂回溯建
/// key = 被引用三元组 (term_key(s), p IRI, term_key(o))；value = 注解谓宾对集
/// （reifier 节点上除 rdf:reifies 外的全部谓宾；多 reifier 聚合 + 排序确定性）。
/// 零注解图（无 rdf:reifies 语句）索引为空，全部查询走默认空注解——1.1 零扰动。
pub(crate) struct StmtAnnIndex {
    by_triple: HashMap<(String, String, String), Vec<(NamedNode, Term)>>,
}

impl StmtAnnIndex {
    pub(crate) fn build(by_subject: &HashMap<String, Vec<Quad>>) -> Self {
        let reifies = rdf_nn("reifies");
        let mut by_triple: HashMap<(String, String, String), Vec<(NamedNode, Term)>> =
            HashMap::new();
        for sq in by_subject.values() {
            for q in sq {
                if q.p != reifies {
                    continue;
                }
                let Term::Triple(tt) = &q.o else {
                    continue;
                };
                // reifier 节点（q.s）上的注解谓宾（rdf:reifies 自身除外）
                let Some(rq) = by_subject.get(&term_key(&q.s)) else {
                    continue;
                };
                let entry = by_triple
                    .entry((term_key(tt.s()), tt.p.0.clone(), term_key(tt.o())))
                    .or_default();
                for a in rq {
                    if a.p != reifies {
                        entry.push((a.p.clone(), a.o.clone()));
                    }
                }
            }
        }
        // 确定性：多 reifier 聚合的并序依赖 HashMap 遍历序——按 (谓语 IRI, 宾语键) 全序
        // 排序 + 去重，消逐进程随机（批 F 终审 C-1 同纪律）
        for v in by_triple.values_mut() {
            v.sort_by(|a, b| {
                (a.0 .0.as_str(), term_key(&a.1)).cmp(&(b.0 .0.as_str(), term_key(&b.1)))
            });
            v.dedup();
        }
        Self { by_triple }
    }

    fn anns(&self, s: &Term, p: &NamedNode, o: &Term) -> Option<&[(NamedNode, Term)]> {
        self.by_triple
            .get(&(term_key(s), p.0.clone(), term_key(o)))
            .map(Vec::as_slice)
    }

    /// 语句级 sh:deactivated true（任一 reifier 注解置位即失活，deactivated-003 实证）
    pub(crate) fn is_deactivated(&self, s: &Term, p: &NamedNode, o: &Term) -> bool {
        self.anns(s, p, o).is_some_and(|anns| {
            anns.iter()
                .any(|(ap, ao)| *ap == sh("deactivated") && bool_lexical(ao) == Some(true))
        })
    }

    /// 语句级 severity/message 注解（结果字段覆写面，severity-003/message-002 实证；
    /// 多 sh:severity 注解取排序后首个——spec 未定义多值语义，确定性兜底）
    pub(crate) fn stmt_ann(&self, s: &Term, p: &NamedNode, o: &Term) -> StmtAnn {
        let mut ann = StmtAnn::default();
        let severity_p = sh("severity");
        let message_p = sh("message");
        if let Some(anns) = self.anns(s, p, o) {
            for (ap, ao) in anns {
                if *ap == severity_p {
                    if let Term::NamedNode(n) = ao {
                        ann.severity.get_or_insert(n.clone());
                    }
                } else if *ap == message_p {
                    if let Term::Literal(l) = ao {
                        ann.messages.push(l.clone());
                    }
                }
            }
        }
        ann
    }
}

/// 自定义 ConstraintComponent 声明（批 N T2，Debt #14）：图级声明解析
/// （`rdf:type`/rdfs:subClassOf* 传递闭包归并 sh:ConstraintComponent——评审 I-3）
#[derive(Debug, Clone)]
pub struct ComponentDecl {
    /// 组件 IRI
    pub iri: NamedNode,
    /// sh:parameter 声明展开
    pub parameters: Vec<ParamDecl>,
    /// sh:validator/nodeValidator/propertyValidator 展开
    pub validators: Vec<ValidatorDecl>,
}

/// 参数声明（sh:parameter 引用节点）
#[derive(Debug, Clone)]
pub struct ParamDecl {
    /// 参数谓语 IRI（sh:path）
    pub path: NamedNode,
    /// 预绑定变量名（path IRI local name，评审 I-5）
    pub var_name: String,
    /// sh:optional true（缺席时变量真 unbound；非 optional 缺席 → 组件整体跳过）
    pub optional: bool,
}

/// validator 声明（SPARQLSelect/AskValidator；含 message 原文直通）
#[derive(Debug, Clone)]
pub struct ValidatorDecl {
    /// validator 节点（报告 sourceConstraint 字段）
    pub node: Term,
    pub kind: crate::constraint::ValidatorKind,
    /// 查询文本（PREFIX 头已展开）
    pub query: String,
    pub messages: Vec<Literal>,
    /// 作用域（sh:validator 通用 / nodeValidator / propertyValidator）
    pub scope: ValidatorScope,
}

/// validator 作用域
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidatorScope {
    Any,
    Node,
    Property,
}

/// ShapesGraph（解析期完成良构检查，详设 §3.3.8）
#[derive(Debug, Clone, Default)]
pub struct ShapesGraph {
    shapes: Vec<Shape>,
    by_id: HashMap<String, usize>,
    /// 解析期 WARN（未知 sh: 谓语忽略/strange path 多谓语并存；并入报告 warnings）
    warnings: Vec<String>,
    /// 自定义 ConstraintComponent 声明（批 N T2；无声明 = 空 Vec 现状保持）
    components: Vec<ComponentDecl>,
    /// 原始四元组留存（批 R T5，ADR-R6：约束位 sh:expression/sh:nodeByExpression
    /// 求值需表达式结构面——函数 bnode 谓宾/列表链经 nodeexpr 求值器消费；
    /// Default/空图 = 空切片）
    quads: Vec<Quad>,
}

impl ShapesGraph {
    /// RDF 图 → ShapesGraph（解析期良构检查，非法 → MalformedShape）
    pub fn from_quads(quads: &[Quad]) -> Result<Self, ShaclError> {
        let mut by_subject: HashMap<String, Vec<Quad>> = HashMap::new();
        for q in quads {
            by_subject
                .entry(term_key(&q.s))
                .or_default()
                .push(q.clone());
        }
        // 批 R T2（ADR-R4）：语句级注解索引前置（referenced 收集/形状解析共用；
        // 零注解图为空索引，查询恒默认——1.1 零扰动铁线）
        let ann_index = StmtAnnIndex::build(&by_subject);
        // 被形状引用谓语指向的节点也按 shape 解析（minCount-001 无类型属性形状实证）
        let mut referenced: HashSet<String> = HashSet::new();
        for q in quads {
            let p = q.p.0.as_str();
            // 语句级 deactivated 注解的引用语句不产生引用提升（deactivated-003 语义一致面）
            if p.starts_with(SH) && ann_index.is_deactivated(&q.s, &q.p, &q.o) {
                continue;
            }
            if p == sh("property").0
                || p == sh("node").0
                || p == sh("not").0
                || p == sh("qualifiedValueShape").0
                // 批 R T5（SHACL 1.2）：targetWhere/someValue/memberShape/condition 的内联 bnode
                // 形状提升（targetWhere-001 where 形状/someValue-001 [ sh:class … ]/condition-001 实证）
                || p == sh("targetWhere").0
                || p == sh("someValue").0
                || p == sh("memberShape").0
                || p == sh("condition").0
            {
                referenced.insert(term_key(&q.o));
            }
            if p == sh("and").0 || p == sh("or").0 || p == sh("xone").0 {
                for m in walk_list(&by_subject, &q.o)? {
                    referenced.insert(term_key(&m));
                }
            }
            // 批 R T3（ADR-R2）：shnex 表达式内联 shape 参数提升——matchAll/findFirst/
            // filterShape/nodesMatching 的 bnode shape 无类型声明直接挂约束
            // （matchAll-minInclusive-3 等实证）；conformsToShape 列表第二员 = shape
            if p == shnex("filterShape").0
                || p == shnex("matchAll").0
                || p == shnex("findFirst").0
                || p == shnex("nodesMatching").0
            {
                referenced.insert(term_key(&q.o));
            }
            if p == shnex("conformsToShape").0 {
                if let Ok(members) = walk_list(&by_subject, &q.o) {
                    if let Some(s) = members.get(1) {
                        referenced.insert(term_key(s));
                    }
                }
            }
        }
        // 批 N T2：自定义 ConstraintComponent 声明图级解析前置（形状解析消费）
        let components = sparql::parse_components(&by_subject)?;
        let mut warnings: Vec<String> = Vec::new();
        let mut shapes: Vec<Shape> = Vec::new();
        for (key, sq) in &by_subject {
            let is_shape = node_shape::has_shape_type(sq)
                || referenced.contains(key)
                || sq.iter().any(|q| {
                    let p = q.p.0.as_str();
                    p == sh("targetNode").0
                        || p == sh("targetClass").0
                        || p == sh("targetSubjectsOf").0
                        || p == sh("targetObjectsOf").0
                        || p == sh("path").0
                });
            if !is_shape {
                continue;
            }
            shapes.push(build_shape(
                &sq[0].s,
                sq,
                &by_subject,
                &mut warnings,
                &components,
                &ann_index,
            )?);
        }
        // 确定性形状迭代序：by_subject 为 HashMap，遍历序逐进程随机——按 term_key(id)
        // 排序后再建 by_id 索引，消除求值顺序随机性（校验结果本应顺序无关；
        // 批 F 终审 C-1：同输入多次运行报告条数不得漂移）。shapes 每 subject 一条，
        // id 键唯一，排序为全序
        shapes.sort_by_key(|s| term_key(&s.id));
        // 良构检查：sh:property 引用的形状必须有 sh:path（详设 §3.3.7①）
        let by_id: HashMap<String, usize> = shapes
            .iter()
            .enumerate()
            .map(|(i, s)| (term_key(&s.id), i))
            .collect();
        for s in &shapes {
            for ps in &s.property_shapes {
                if let Some(&i) = by_id.get(&term_key(ps)) {
                    if shapes[i].path.is_none() {
                        return Err(ShaclError::MalformedShape(format!(
                            "sh:property 引用的形状缺 sh:path: {}",
                            term_key(ps)
                        )));
                    }
                }
            }
        }
        Ok(Self {
            shapes,
            by_id,
            warnings,
            components,
            quads: quads.to_vec(),
        })
    }

    /// 全部形状（校验主循环迭代序）
    /// 自定义组件声明清单（批 N T2）
    pub fn components(&self) -> &[ComponentDecl] {
        &self.components
    }

    pub fn shapes(&self) -> &[Shape] {
        &self.shapes
    }
    /// 按 id 查形状（嵌套引用解析）
    pub fn get(&self, id: &Term) -> Option<&Shape> {
        self.by_id.get(&term_key(id)).map(|&i| &self.shapes[i])
    }
    /// 是否空 shapes 图（详设 §3.3.10：conforms=true 空报告）
    pub fn is_empty(&self) -> bool {
        self.shapes.is_empty()
    }
    /// 形状数
    pub fn len(&self) -> usize {
        self.shapes.len()
    }
    /// 解析期 WARN 通道
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
    /// 原始四元组（批 R T5：nodeexpr 约束位求值的表达式结构面，crate 内消费）
    pub(crate) fn raw_quads(&self) -> &[Quad] {
        &self.quads
    }
}

/// 取 subject 的某谓语全部宾语
pub(crate) fn objects(sq: &[Quad], pred: &NamedNode) -> Vec<Term> {
    sq.iter()
        .filter(|q| q.p == *pred)
        .map(|q| q.o.clone())
        .collect()
}

/// RDF 列表展开（rdf:first/rest 链；rdf:nil 终止；结构非法/成环 → MalformedShape）
pub(crate) fn walk_list(
    by_subject: &HashMap<String, Vec<Quad>>,
    head: &Term,
) -> Result<Vec<Term>, ShaclError> {
    let mut out = Vec::new();
    let mut cur = head.clone();
    let mut visited: HashSet<String> = HashSet::new(); // M2：环形列表防环
    loop {
        if cur == Term::NamedNode(rdf_nn("nil")) {
            return Ok(out);
        }
        if !visited.insert(term_key(&cur)) {
            return Err(ShaclError::MalformedShape(format!(
                "RDF 列表成环: {}",
                term_key(&cur)
            )));
        }
        let Some(sq) = by_subject.get(&term_key(&cur)) else {
            return Err(ShaclError::MalformedShape(format!(
                "RDF 列表节点无 first/rest 结构: {}",
                term_key(&cur)
            )));
        };
        let first = objects(sq, &rdf_nn("first"));
        let rest = objects(sq, &rdf_nn("rest"));
        if first.len() != 1 || rest.len() != 1 {
            return Err(ShaclError::MalformedShape(format!(
                "RDF 列表节点 first/rest 不唯一: {}",
                term_key(&cur)
            )));
        }
        out.push(first[0].clone());
        cur = rest[0].clone();
    }
}

/// 单个形状的字段解析（targets/path/constraints/deactivated/severity/messages）
fn build_shape(
    id: &Term,
    sq: &[Quad],
    by_subject: &HashMap<String, Vec<Quad>>,
    warnings: &mut Vec<String>,
    components: &[ComponentDecl],
    ann_index: &StmtAnnIndex,
) -> Result<Shape, ShaclError> {
    // targets（四种；隐式 class-as-shape 见下方 rdfs:Class 判定）
    let mut targets: Vec<Target> = Vec::new();
    for t in objects(sq, &sh("targetNode")) {
        // SHACL 1.2 SPARQL target（批 R T6，ADR-R9⑤）：bnode 恰一条 sh:select
        // 字面量 → Target::Select（targetNode-select-001 实证）；其余普通节点
        let mut sparql_target: Option<String> = None;
        if matches!(t, Term::BlankNode(_)) {
            if let Some(tsq) = by_subject.get(&term_key(&t)) {
                let selects = objects(tsq, &sh("select"));
                if let (1, Term::Literal(l)) = (selects.len(), &selects[0]) {
                    let header = sparql::resolve_prefix_header(by_subject, &t);
                    sparql_target = Some(format!("{header}{}", l.lexical));
                }
            }
        }
        match sparql_target {
            Some(q) => targets.push(Target::Select(q)),
            None => targets.push(Target::Node(t)),
        }
    }
    for t in objects(sq, &sh("targetClass")) {
        targets.push(Target::Class(Term::NamedNode(expect_iri(
            &t,
            "sh:targetClass",
        )?)));
    }
    for t in objects(sq, &sh("targetSubjectsOf")) {
        targets.push(Target::SubjectsOf(expect_iri(&t, "sh:targetSubjectsOf")?));
    }
    for t in objects(sq, &sh("targetObjectsOf")) {
        targets.push(Target::ObjectsOf(expect_iri(&t, "sh:targetObjectsOf")?));
    }
    // SHACL 1.2（批 R T5）：sh:targetWhere 表达式 target（where 形状节点；
    // targetWhere-001 实证）
    for t in objects(sq, &sh("targetWhere")) {
        targets.push(Target::Where(t));
    }
    // SHACL 1.2（批 R T6，ADR-R9④）：sh:values 支持三形态：
    // ① bnode sh:select → ValuesQuery
    // ② bnode sh:sparqlExpr → 合成 SELECT ValuesQuery（property-sparqlExpr-001）
    // ③ 其余（常量 IRI/字面量/列表/shnex 表达式）→ values_exprs（values-001 等）
    let mut values_queries: Vec<ValuesQuery> = Vec::new();
    let mut values_exprs: Vec<Term> = Vec::new();
    for v in objects(sq, &sh("values")) {
        if let Some(vsq) = matches!(v, Term::BlankNode(_))
            .then(|| by_subject.get(&term_key(&v)))
            .flatten()
        {
            let selects = objects(vsq, &sh("select"));
            if selects.len() > 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "sh:values 节点须恰一条 sh:select（{} 条）: {}",
                    selects.len(),
                    term_key(&v)
                )));
            }
            if selects.len() == 1 {
                let Term::Literal(l) = &selects[0] else {
                    return Err(ShaclError::MalformedShape(
                        "sh:values/sh:select 非字面量".into(),
                    ));
                };
                let header = sparql::resolve_prefix_header(by_subject, &v);
                values_queries.push(ValuesQuery {
                    node: v,
                    query: format!("{header}{}", l.lexical),
                });
                continue;
            }
            let sparql_exprs = objects(vsq, &sh("sparqlExpr"));
            if sparql_exprs.len() > 1 {
                return Err(ShaclError::MalformedShape(format!(
                    "sh:values 节点须恰一条 sh:sparqlExpr（{} 条）: {}",
                    sparql_exprs.len(),
                    term_key(&v)
                )));
            }
            if sparql_exprs.len() == 1 {
                let Term::Literal(l) = &sparql_exprs[0] else {
                    return Err(ShaclError::MalformedShape(
                        "sh:values/sh:sparqlExpr 非字面量".into(),
                    ));
                };
                let header = sparql::resolve_prefix_header(by_subject, &v);
                values_queries.push(ValuesQuery {
                    node: v,
                    query: crate::fnexpr::sparql_expr_as_select(&header, &l.lexical),
                });
                continue;
            }
        }
        values_exprs.push(v);
    }
    // 隐式 class-as-shape：形状同时是 rdfs:Class 实例 → 隐式 targetClass 自身
    // （targetClassImplicit-001 实证；SHACL 1.1 §2.1.2）；SHACL 1.2 增 sh:ShapeClass
    // 实例同口径（targetClassImplicit-002 实证，批 R T5）
    if node_shape::is_rdfs_class(sq) || node_shape::is_shape_class(sq) {
        targets.push(Target::ImplicitClass(id.clone()));
    }
    // path（至多一个；多 → MalformedShape）
    let path_objs = objects(sq, &sh("path"));
    if path_objs.len() > 1 {
        return Err(ShaclError::MalformedShape(format!(
            "同一形状多个 sh:path: {}",
            term_key(id)
        )));
    }
    let path = path_objs
        .first()
        .map(|t| parse_path(by_subject, t, warnings, &mut HashSet::new()))
        .transpose()?;
    // property 引用（语句级 deactivated 注解的引用语句跳过——deactivated-003 第二臂，
    // 与 shape 级 sh:deactivated 双轨并存，批 R T2/ADR-R4①）
    let property_shapes: Vec<Term> = sq
        .iter()
        .filter(|q| q.p == sh("property"))
        .filter(|q| !ann_index.is_deactivated(&q.s, &q.p, &q.o))
        .map(|q| q.o.clone())
        .collect();
    let conditions: Vec<Term> = sq
        .iter()
        .filter(|q| q.p == sh("condition"))
        .filter(|q| !ann_index.is_deactivated(&q.s, &q.p, &q.o))
        .map(|q| q.o.clone())
        .collect();
    let default_values: Vec<Term> = sq
        .iter()
        .filter(|q| q.p == sh("defaultValue"))
        .filter(|q| !ann_index.is_deactivated(&q.s, &q.p, &q.o))
        .map(|q| q.o.clone())
        .collect();
    // deactivated / deactivated_queries / severity / messages
    let mut deactivated = false;
    let mut deactivated_queries: Vec<String> = Vec::new();
    for t in objects(sq, &sh("deactivated")) {
        if bool_lexical(&t) == Some(true) {
            deactivated = true;
        } else if matches!(t, Term::BlankNode(_)) {
            if let Some(dsq) = by_subject.get(&term_key(&t)) {
                let selects = objects(dsq, &sh("select"));
                if let (1, Some(Term::Literal(l))) = (selects.len(), selects.first()) {
                    let header = sparql::resolve_prefix_header(by_subject, &t);
                    deactivated_queries.push(format!("{header}{}", l.lexical));
                }
            }
        }
    }
    let severity = match objects(sq, &sh("severity")).first() {
        Some(t) => expect_iri(t, "sh:severity")?,
        None => sh("Violation"),
    };
    // 非 Literal 的 sh:message 值（如 IRI）不再静默丢弃——记 WARN（ADR-F4「忽略即 WARN」）
    let mut messages: Vec<Literal> = Vec::new();
    for t in objects(sq, &sh("message")) {
        match t {
            Term::Literal(l) => messages.push(l),
            _ => warnings.push(format!("sh:message 非字面量忽略（WARN）: {}", term_key(&t))),
        }
    }
    let (constraints, constraint_anns) = parse_constraints(
        sq,
        by_subject,
        warnings,
        components,
        path.is_some(),
        ann_index,
    )?;
    debug_assert_eq!(
        constraints.len(),
        constraint_anns.len(),
        "constraints/constraint_anns 索引对齐不变量（解析期一次性构造）"
    );
    Ok(Shape {
        id: id.clone(),
        path,
        targets,
        constraints,
        constraint_anns,
        property_shapes,
        deactivated,
        severity,
        messages,
        values_queries,
        values_exprs,
        default_values,
        conditions,
        deactivated_queries,
    })
}

/// 约束参数解析（ADR-F4 组件全集；同谓语多值保留多份）。
/// 批 R T2（ADR-R4）：返回 (约束, 语句级注解) 对——语句级 sh:deactivated 注解的约束
/// 语句在循环首跳过（不产约束实例）；pattern/qualified/closed 合并位的注解取主语句
/// （pattern/qualifiedValueShape/closed 语句）携带。
fn parse_constraints(
    sq: &[Quad],
    by_subject: &HashMap<String, Vec<Quad>>,
    warnings: &mut Vec<String>,
    components: &[ComponentDecl],
    is_property_shape: bool,
    ann_index: &StmtAnnIndex,
) -> Result<(Vec<Constraint>, Vec<StmtAnn>), ShaclError> {
    let mut out: Vec<(Constraint, StmtAnn)> = Vec::new();
    // qualified 参数合并位（qualifiedValueShape + min/max + disjoint 单变体）
    let mut qvs: Option<Term> = None;
    let mut qvs_ann: StmtAnn = StmtAnn::default();
    let mut qmin: Option<u32> = None;
    let mut qmax: Option<u32> = None;
    let mut qdisjoint = false;
    let mut pattern: Option<String> = None;
    let mut pattern_ann: StmtAnn = StmtAnn::default();
    let mut flags: Option<String> = None;
    let mut closed = false;
    let mut closed_ann: StmtAnn = StmtAnn::default();
    let mut closed_by_types = false;
    let mut ignored: Vec<NamedNode> = Vec::new();
    // 批 R T2（ADR-R4③）：reifierShape 多值逐语句一约束实例；reificationRequired 为
    // 组件级第二参数（全部 reifierShape 实例共享）
    let mut reifier_shapes: Vec<(Term, StmtAnn)> = Vec::new();
    let mut reification_required = false;
    for q in sq {
        let pred = q.p.0.as_str();
        let local = match pred.strip_prefix(SH) {
            Some(l) => l,
            None => continue, // 非 sh: 谓语（rdf:type/rdfs:label 等）静默忽略
        };
        // 语句级 sh:deactivated true → 该条约束语句不产实例（批 R T2，ADR-R4①）
        if ann_index.is_deactivated(&q.s, &q.p, &q.o) {
            continue;
        }
        let ann = ann_index.stmt_ann(&q.s, &q.p, &q.o);
        match local {
            // 结构谓语（target/path/property/deactivated/severity/message/targetWhere/
            // values/condition/defaultValue/rule）已在 build_shape 或规则解析处理
            "targetNode" | "targetClass" | "targetSubjectsOf" | "targetObjectsOf"
            | "targetWhere" | "path" | "property" | "deactivated" | "severity" | "message"
            | "values" | "condition" | "defaultValue" | "rule" => {}
            "minCount" => out.push((Constraint::MinCount(parse_count(&q.o, pred)?), ann)),
            "maxCount" => out.push((Constraint::MaxCount(parse_count(&q.o, pred)?), ann)),
            "minInclusive" => {
                out.push((Constraint::MinInclusive(expect_literal(&q.o, pred)?), ann))
            }
            "maxInclusive" => {
                out.push((Constraint::MaxInclusive(expect_literal(&q.o, pred)?), ann))
            }
            "minExclusive" => {
                out.push((Constraint::MinExclusive(expect_literal(&q.o, pred)?), ann))
            }
            "maxExclusive" => {
                out.push((Constraint::MaxExclusive(expect_literal(&q.o, pred)?), ann))
            }
            "minLength" => out.push((Constraint::MinLength(parse_count(&q.o, pred)?), ann)),
            "maxLength" => out.push((Constraint::MaxLength(parse_count(&q.o, pred)?), ann)),
            "pattern" => {
                pattern = Some(parse_string(&q.o, pred)?);
                pattern_ann = ann;
            }
            "flags" => flags = Some(parse_string(&q.o, pred)?),
            "languageIn" => {
                let items = walk_list(by_subject, &q.o)?;
                let mut tags = Vec::new();
                for t in &items {
                    tags.push(parse_string(t, pred)?);
                }
                out.push((Constraint::LanguageIn(tags), ann));
            }
            "uniqueLang" => {
                // spec 文面仅词法 "true" 激活（uniqueLang-002 approved 原文注释背书：
                // "1"^^xsd:boolean 不激活约束——不按 xsd:boolean 值空间解释）
                if matches!(&q.o, Term::Literal(l) if l.lexical == "true") {
                    out.push((Constraint::UniqueLang(true), ann));
                }
            }
            "class" => out.push((
                Constraint::Class(parse_iri_list_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "datatype" => out.push((
                Constraint::Datatype(parse_iri_list_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "nodeKind" => out.push((
                Constraint::NodeKind(parse_node_kind_param(by_subject, &q.o)?),
                ann,
            )),
            "hasValue" => out.push((Constraint::HasValue(q.o.clone()), ann)),
            "in" => out.push((Constraint::In(walk_list(by_subject, &q.o)?), ann)),
            "equals" => out.push((
                Constraint::Equals(parse_path_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "disjoint" => out.push((
                Constraint::Disjoint(parse_path_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "lessThan" => out.push((
                Constraint::LessThan(parse_path_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "lessThanOrEquals" => out.push((
                Constraint::LessThanOrEquals(parse_path_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "node" => out.push((Constraint::Node(q.o.clone()), ann)),
            "qualifiedValueShape" => {
                if qvs.is_some() {
                    return Err(ShaclError::MalformedShape(
                        "多个 sh:qualifiedValueShape".into(),
                    ));
                }
                qvs = Some(q.o.clone());
                qvs_ann = ann;
            }
            "qualifiedMinCount" => qmin = Some(parse_count(&q.o, pred)?),
            "qualifiedMaxCount" => qmax = Some(parse_count(&q.o, pred)?),
            "qualifiedValueShapesDisjoint" => qdisjoint = bool_lexical(&q.o) == Some(true),
            "not" => out.push((Constraint::Not(q.o.clone()), ann)),
            "and" => out.push((Constraint::And(walk_list(by_subject, &q.o)?), ann)),
            "or" => out.push((Constraint::Or(walk_list(by_subject, &q.o)?), ann)),
            "xone" => out.push((Constraint::Xone(walk_list(by_subject, &q.o)?), ann)),
            "closed" => match &q.o {
                // SHACL 1.2（批 R T5）：sh:closed sh:ByTypes 按类型闭包形态
                // （closed-003/004 实证）；表外 IRI fail-closed（仅 ByTypes 收录）
                Term::NamedNode(n) if *n == sh("ByTypes") => {
                    closed_by_types = true;
                    closed_ann = ann;
                }
                Term::NamedNode(_) => {
                    return Err(ShaclError::MalformedShape(format!(
                        "sh:closed 表外 IRI（仅 sh:ByTypes 收录）: {}",
                        term_key(&q.o)
                    )))
                }
                _ => {
                    closed = bool_lexical(&q.o) == Some(true);
                    closed_ann = ann;
                }
            },
            "ignoredProperties" => {
                for t in walk_list(by_subject, &q.o)? {
                    ignored.push(expect_iri(&t, pred)?);
                }
            }
            // 批 R T2（ADR-R4③）：ReifierShapeConstraintComponent 参数
            "reifierShape" => reifier_shapes.push((q.o.clone(), ann)),
            "reificationRequired" => reification_required = bool_lexical(&q.o) == Some(true),
            // 批 R T2（ADR-R4 约束位）：Expression/NodeByExpression 组件解析落地——
            // 批 R T5 求值接通 nodeexpr 求值器（constraint/expression.rs）
            "expression" => out.push((Constraint::Expression(q.o.clone()), ann)),
            "nodeByExpression" => out.push((Constraint::NodeByExpression(q.o.clone()), ann)),
            // 批 R T5（SHACL 1.2 新组件族，ADR-R6）：list 族/singleLine/值族四件/someValue
            "minListLength" => out.push((Constraint::MinListLength(parse_count(&q.o, pred)?), ann)),
            "maxListLength" => out.push((Constraint::MaxListLength(parse_count(&q.o, pred)?), ann)),
            "memberShape" => out.push((Constraint::MemberShape(q.o.clone()), ann)),
            "uniqueMembers" => {
                if bool_lexical(&q.o) == Some(true) {
                    out.push((Constraint::UniqueMembers(true), ann));
                }
            }
            "singleLine" => {
                if bool_lexical(&q.o) == Some(true) {
                    out.push((Constraint::SingleLine(true), ann));
                }
            }
            "uniqueValuesFor" => out.push((
                Constraint::UniqueValuesFor(parse_iri_or_list(by_subject, &q.o, pred)?),
                ann,
            )),
            "subsetOf" => out.push((
                Constraint::SubsetOf(parse_iri_or_list(by_subject, &q.o, pred)?),
                ann,
            )),
            "rootClass" => out.push((
                Constraint::RootClass(parse_iri_list_param(by_subject, &q.o, pred)?),
                ann,
            )),
            "someValue" => out.push((Constraint::SomeValue(q.o.clone()), ann)),
            // 批 N T2（Debt #14）：sh:sparql 解析落地（引用 IRI/内联 bnode 两形态；
            // sh:prefixes 展开 PREFIX 头 + message 直通——I-2/M-7）
            "sparql" => out.push((sparql::parse_sparql_constraint(by_subject, &q.o)?, ann)),
            // sh:rule 维持忽略 + WARN（批 N 评审 M-5 收窄：Rules 归 rena-owl/ADR-012）
            // 未知 sh: 谓语（sh:rule/dash: 等）：按详设 §3.3.10 忽略 + WARN
            // （非错误，ADR-F4）
            other => warnings.push(format!(
                "未知 sh: 谓语忽略（WARN）: sh:{other}（subject {}）",
                term_key(&q.s)
            )),
        }
    }
    if let Some(p) = pattern {
        out.push((Constraint::Pattern { pattern: p, flags }, pattern_ann));
    }
    match (qvs, qmin, qmax) {
        (Some(shape), min, max) => out.push((
            Constraint::QualifiedValueShape {
                shape,
                min,
                max,
                disjoint: qdisjoint,
            },
            qvs_ann,
        )),
        (None, None, None) => {
            // qualifiedValueShapesDisjoint 单独出现同样静默不生效（spec §4.6）
            if qdisjoint {
                warnings.push(
                    "sh:qualifiedValueShapesDisjoint 无 sh:qualifiedValueShape，参数忽略不生效（WARN，spec §4.6/qualified-001 背书）"
                        .into(),
                );
            }
        }
        // C3：无 qualifiedValueShape 时 qualifiedMin/Max/Disjoint 参数忽略 + WARN——
        // 不产组件、不报错（qualified-001-shapes.ttl approved 正是此形态，
        // spec §4.6：静默不生效；不判 MalformedShape）
        (None, _, _) => {
            warnings.push(
                "qualifiedMin/Max/Disjoint 参数无 sh:qualifiedValueShape，忽略不生效（WARN，spec §4.6/qualified-001 背书）"
                    .into(),
            );
        }
    }
    if closed {
        out.push((Constraint::Closed { ignored }, closed_ann.clone()));
    }
    if closed_by_types {
        out.push((Constraint::ClosedByTypes, closed_ann));
    }
    for (rs, ann) in reifier_shapes {
        out.push((
            Constraint::ReifierShape {
                shape: rs,
                reification_required,
            },
            ann,
        ));
    }
    // 批 N T2：自定义组件调用（形状上的组件参数谓语 → 适用 validator 展开；
    // 非 optional 参数缺席 → 组件整体跳过，I-5）。语句注解面不穿透组件展开
    // （参数谓语注解语义 spec 未定义）——默认空注解
    out.extend(
        sparql::resolve_component_invocations(sq, components, is_property_shape)
            .into_iter()
            .map(|c| (c, StmtAnn::default())),
    );
    Ok(out.into_iter().unzip())
}

/// IRI 或 IRI 列表参数（批 R T5：sh:uniqueValuesFor/sh:subsetOf；单 IRI = 单元组，
/// 列表 = 复合键/路径序列——uniqueValuesFor-002/subsetOf-002 实证）
fn parse_iri_or_list(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
    pred: &str,
) -> Result<Vec<NamedNode>, ShaclError> {
    match t {
        Term::NamedNode(n) => Ok(vec![n.clone()]),
        Term::BlankNode(_) => walk_list(by_subject, t)?
            .iter()
            .map(|m| expect_iri(m, pred))
            .collect(),
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为 IRI 或 IRI 列表: {}",
            term_key(t)
        ))),
    }
}

/// 整数字面量参数（sh:minCount 等；datatype 须 xsd:integer 且词法可解析）
fn parse_count(t: &Term, pred: &str) -> Result<u32, ShaclError> {
    match t {
        Term::Literal(l) if l.datatype.as_ref() == Some(&xsd_nn("integer")) => {
            l.lexical.parse::<u32>().map_err(|_| {
                ShaclError::MalformedShape(format!("{pred} 词法非非负整数: {}", l.lexical))
            })
        }
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为 xsd:integer 字面量: {}",
            term_key(t)
        ))),
    }
}

/// 字符串字面量参数（sh:pattern/sh:flags/sh:languageIn 成员）
fn parse_string(t: &Term, pred: &str) -> Result<String, ShaclError> {
    match t {
        Term::Literal(l) => Ok(l.lexical.clone()),
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为字面量: {}",
            term_key(t)
        ))),
    }
}

/// 字面量参数（range 四值；非字面量 → MalformedShape）
fn expect_literal(t: &Term, pred: &str) -> Result<Term, ShaclError> {
    match t {
        Term::Literal(_) => Ok(t.clone()),
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为字面量: {}",
            term_key(t)
        ))),
    }
}

/// IRI 参数（sh:class/sh:datatype/sh:equals 等；非 IRI → MalformedShape）
/// 参数列表多值形态（批 R T6，ADR-R8）：IRI → 单员 Vec；列表 bnode → 逐成员
/// IRI 展开；成员非 IRI / 其它形态 → MalformedShape fail-closed（SHC-148 锁）
fn parse_iri_list_param(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
    pred: &str,
) -> Result<Vec<NamedNode>, ShaclError> {
    match t {
        Term::NamedNode(n) => Ok(vec![n.clone()]),
        Term::BlankNode(_) => {
            let members = walk_list(by_subject, t)?;
            members
                .iter()
                .map(|m| expect_iri(m, pred))
                .collect::<Result<Vec<_>, _>>()
        }
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为 IRI 或 IRI 列表: {}",
            term_key(t)
        ))),
    }
}

/// sh:nodeKind 参数（批 R T6）：IRI 或 IRI 列表（并集语义，nodeKind-002 实证）
fn parse_node_kind_param(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
) -> Result<Vec<NodeKind>, ShaclError> {
    match t {
        Term::BlankNode(_) => {
            let members = walk_list(by_subject, t)?;
            members
                .iter()
                .map(parse_node_kind)
                .collect::<Result<Vec<_>, _>>()
        }
        _ => Ok(vec![parse_node_kind(t)?]),
    }
}

/// property-pair 族参数（批 R T6，ADR-R8）：IRI → 谓语 path；列表 → sequence
/// path（成员须全 IRI——套件仅此形态，复合 path 成员 fail-closed 留档）
fn parse_path_param(
    by_subject: &HashMap<String, Vec<Quad>>,
    t: &Term,
    pred: &str,
) -> Result<PathExpr, ShaclError> {
    match t {
        Term::NamedNode(n) => Ok(PathExpr::Predicate(n.clone())),
        Term::BlankNode(_) => {
            let members = walk_list(by_subject, t)?;
            let mut steps = Vec::new();
            for m in &members {
                steps.push(PathExpr::Predicate(expect_iri(m, pred)?));
            }
            Ok(PathExpr::Sequence(steps))
        }
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为 IRI 或 path 列表: {}",
            term_key(t)
        ))),
    }
}

pub(crate) fn expect_iri(t: &Term, pred: &str) -> Result<NamedNode, ShaclError> {
    match t {
        Term::NamedNode(n) => Ok(n.clone()),
        _ => Err(ShaclError::MalformedShape(format!(
            "{pred} 须为 IRI: {}",
            term_key(t)
        ))),
    }
}

/// 布尔字面量（"true"/"false"/"1"/"0"，xsd:boolean 词法）
pub(crate) fn bool_lexical(t: &Term) -> Option<bool> {
    match t {
        Term::Literal(l) => match l.lexical.as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// sh:nodeKind 六枚举（SHACL 1.1 §4.2.3；表外 IRI → MalformedShape）
fn parse_node_kind(t: &Term) -> Result<NodeKind, ShaclError> {
    let Term::NamedNode(n) = t else {
        return Err(ShaclError::MalformedShape(format!(
            "sh:nodeKind 须为 IRI: {}",
            term_key(t)
        )));
    };
    match n.0.strip_prefix(SH) {
        Some("IRI") => Ok(NodeKind::Iri),
        Some("BlankNode") => Ok(NodeKind::BlankNode),
        Some("Literal") => Ok(NodeKind::Literal),
        Some("BlankNodeOrIRI") => Ok(NodeKind::BlankNodeOrIri),
        Some("BlankNodeOrLiteral") => Ok(NodeKind::BlankNodeOrLiteral),
        Some("IRIOrLiteral") => Ok(NodeKind::IriOrLiteral),
        Some("TripleTerm") => Ok(NodeKind::TripleTerm),
        _ => Err(ShaclError::MalformedShape(format!(
            "sh:nodeKind 表外 IRI: {}",
            n.0
        ))),
    }
}
