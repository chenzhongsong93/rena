//! ConstraintComponent 注册表 + 求值分派（详设 §2.2.3）。
//! T1：Constraint/NodeKind 枚举 + component()；T2：ConstraintInput + eval_constraint 分派；
//! T3：五族求值整臂替换 + sh:closed 求值。

use crate::shape::sh;
use rena_rdf::term::{Literal, NamedNode, Term};

/// sh:nodeKind 七枚举（SHACL 1.1 §4.2.3 + SHACL 1.2 sh:TripleTerm）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    Iri,
    BlankNode,
    Literal,
    BlankNodeOrIri,
    BlankNodeOrLiteral,
    IriOrLiteral,
    TripleTerm,
}

/// 约束组件参数（ADR-F4：SHACL 1.1 Core 全集，套件 core/ 子树 approved 用例驱动）
#[derive(Debug, Clone, PartialEq)]
pub enum Constraint {
    MinCount(u32),
    MaxCount(u32),
    MinInclusive(Term),
    MaxInclusive(Term),
    MinExclusive(Term),
    MaxExclusive(Term),
    MinLength(u32),
    MaxLength(u32),
    /// sh:pattern + sh:flags（XPath flags：s/m/i/x/q，pattern-002 实证）
    Pattern {
        pattern: String,
        flags: Option<String>,
    },
    LanguageIn(Vec<String>),
    UniqueLang(bool),
    /// sh:class（批 R T6 起 Vec——ADR-R8 参数列表多值形态：列表 = 并集，
    /// 值须命中任一成员；单 IRI = 单员 Vec，class-002(property) 实证）
    Class(Vec<NamedNode>),
    /// sh:datatype（Vec 同上——datatype-003/004 实证）
    Datatype(Vec<NamedNode>),
    /// sh:nodeKind（Vec 同上——nodeKind-002 实证）
    NodeKind(Vec<NodeKind>),
    HasValue(Term),
    In(Vec<Term>),
    /// property-pair 族（详设模块树未列，套件 property/ 实证为 Core，ADR-F4）；
    /// 批 R T6 起参数泛化为 PathExpr（ADR-R8：IRI = 谓语 path；列表 = sequence
    /// path——equals-002/disjoint-002/lessThan-003 实证）
    Equals(PathExpr),
    Disjoint(PathExpr),
    LessThan(PathExpr),
    LessThanOrEquals(PathExpr),
    /// sh:node 递归（嵌套形状违例不进报告，只消费 conforms 信号，node-001 实证）
    Node(Term),
    /// sh:qualifiedValueShape + qualifiedMin/MaxCount + qualifiedValueShapesDisjoint（解析期合并）
    QualifiedValueShape {
        shape: Term,
        min: Option<u32>,
        max: Option<u32>,
        disjoint: bool,
    },
    Not(Term),
    And(Vec<Term>),
    Or(Vec<Term>),
    Xone(Vec<Term>),
    /// sh:closed true（ignored = sh:ignoredProperties 列表；false 解析期不产变体）
    Closed {
        ignored: Vec<NamedNode>,
    },
    /// sh:closed sh:ByTypes（SHACL 1.2，批 R T5，closed-003/004 实证）：允许谓语 =
    /// 按类型适用于 focus 的全部形状声明 path 并集（+ sh:node 链穿透 + rdf:type 恒豁免）
    ClosedByTypes,
    /// sh:SPARQLConstraint（批 N T2，Debt #14，F-SHC-2）：sh:select 查询文本
    /// （sh:prefixes 已展开为 PREFIX 头）+ sourceConstraint 节点 + message 直通
    SparqlSelect {
        node: Term,
        query: String,
        messages: Vec<Literal>,
        /// 约束节点级 sh:severity（SHACL 1.2，批 R T6，ADR-R9①）：覆写结果
        /// severity（sparql-001 sh:Warning 实证）；None = 形状级 severity
        severity: Option<NamedNode>,
    },
    /// sh:reifierShape（SHACL 1.2 ReifierShapeConstraintComponent，批 R T2，ADR-R4③）：
    /// 对每个值三元组 (focus, path 谓语, value) 的数据图 reifier 节点应用内嵌形状
    /// conforms 判定；reification_required=true 且值三元组无 reifier → 值本身违例
    ReifierShape {
        shape: Term,
        reification_required: bool,
    },
    /// sh:expression（SHACL 1.2 ExpressionConstraintComponent，批 R T2 解析落地、
    /// 批 R T5 求值接通 ADR-R6）：表达式以值节点为 focus 求值，结果不含 true → 违例
    Expression(Term),
    /// sh:nodeByExpression（SHACL 1.2 NodeByExpressionConstraintComponent；同 T5 接通）：
    /// 表达式结果解释为形状，值节点须逐 conforms
    NodeByExpression(Term),
    /// sh:singleLine true（SHACL 1.2，批 R T5）：字面量词法不得含 [\f\r\n\v]
    /// （spec 正则原文；仅字面量受检；singleLine-001 实证）
    SingleLine(bool),
    /// sh:minListLength / sh:maxListLength（SHACL 1.2，批 R T5）：值须为良构 RDF 表
    /// 且长度在界内（非表/畸形/成环 = 违例；min/maxListLength-001 实证）
    MinListLength(u32),
    MaxListLength(u32),
    /// sh:memberShape（SHACL 1.2，批 R T5）：值须为良构表且成员逐个 conforms 内嵌
    /// 形状；成员违例携带 sh:detail 内层结果（memberShape-001 实证）
    MemberShape(Term),
    /// sh:uniqueMembers true（SHACL 1.2，批 R T5）：表成员 term 相等去重；
    /// 重复值各产一条 sh:detail 明细（uniqueMembers-001 实证）
    UniqueMembers(bool),
    /// sh:uniqueValuesFor（SHACL 1.2，批 R T5）：属性值（列表参数 = 复合键）跨形状
    /// 全部 focus 全局唯一；重复键双方各一违例（无 sh:value；uniqueValuesFor-001~005 实证）
    UniqueValuesFor(Vec<NamedNode>),
    /// sh:subsetOf（SHACL 1.2，批 R T5）：值集须 ⊆ focus 上指定属性/路径序列可达
    /// 值集（列表参数 = 序列路径；subsetOf-001/002 实证）
    SubsetOf(Vec<NamedNode>),
    /// sh:rootClass（SHACL 1.2，批 R T5）：值节点（类）须在任一 root 的 rdfs:subClassOf
    /// 子孙闭包内（含自反；rootClass-001 列表形态实证）
    RootClass(Vec<NamedNode>),
    /// sh:someValue（SHACL 1.2，批 R T5）：至少一个值节点 conforms 内嵌形状，
    /// 否则一条违例（无 sh:value；someValue-001 实证）
    SomeValue(Term),
    /// 自定义 ConstraintComponent 调用（批 N T2）：形状上出现组件参数谓语 →
    /// 组件适用 validator 逐一展开（nodeValidator/propertyValidator 作用域过滤后）；
    /// params = 参数变量绑定（变量名 = 参数 sh:path IRI local name；optional 缺席
    /// 参数不在内——真 unbound 面）；非 optional 参数缺席 → 解析期不产本变体
    /// （组件整体跳过，I-5）
    SparqlComponent {
        /// 组件 IRI（报告 sourceConstraintComponent 字段）
        component: NamedNode,
        /// validator 节点（报告 sourceConstraint 字段）
        node: Term,
        kind: ValidatorKind,
        /// sh:select/sh:ask 查询文本（PREFIX 头已展开）
        query: String,
        messages: Vec<Literal>,
        /// (参数变量名, 值)
        params: Vec<(String, Term)>,
    },
}

/// SPARQL validator 形态（sh:SPARQLSelectValidator / sh:SPARQLAskValidator——
/// 含 subClassOf* 传递闭包归并，批 N T2 评审 I-3）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidatorKind {
    Select,
    Ask,
}

impl Constraint {
    /// sh:XxxConstraintComponent IRI（报告 sourceConstraintComponent 字段）。
    /// 注：QualifiedValueShape 的计数违例由求值侧细化为
    /// sh:QualifiedMinCountConstraintComponent / sh:QualifiedMaxCountConstraintComponent。
    pub fn component(&self) -> NamedNode {
        if let Constraint::SparqlComponent { component, .. } = self {
            return component.clone();
        }
        let local = match self {
            Constraint::MinCount(_) => "MinCountConstraintComponent",
            Constraint::MaxCount(_) => "MaxCountConstraintComponent",
            Constraint::MinInclusive(_) => "MinInclusiveConstraintComponent",
            Constraint::MaxInclusive(_) => "MaxInclusiveConstraintComponent",
            Constraint::MinExclusive(_) => "MinExclusiveConstraintComponent",
            Constraint::MaxExclusive(_) => "MaxExclusiveConstraintComponent",
            Constraint::MinLength(_) => "MinLengthConstraintComponent",
            Constraint::MaxLength(_) => "MaxLengthConstraintComponent",
            Constraint::Pattern { .. } => "PatternConstraintComponent",
            Constraint::LanguageIn(_) => "LanguageInConstraintComponent",
            Constraint::UniqueLang(_) => "UniqueLangConstraintComponent",
            Constraint::Class(_) => "ClassConstraintComponent",
            Constraint::Datatype(_) => "DatatypeConstraintComponent",
            Constraint::NodeKind(_) => "NodeKindConstraintComponent",
            Constraint::HasValue(_) => "HasValueConstraintComponent",
            Constraint::In(_) => "InConstraintComponent",
            Constraint::Equals(_) => "EqualsConstraintComponent",
            Constraint::Disjoint(_) => "DisjointConstraintComponent",
            Constraint::LessThan(_) => "LessThanConstraintComponent",
            Constraint::LessThanOrEquals(_) => "LessThanOrEqualsConstraintComponent",
            Constraint::Node(_) => "NodeConstraintComponent",
            Constraint::QualifiedValueShape { .. } => "QualifiedValueShapeConstraintComponent",
            Constraint::Not(_) => "NotConstraintComponent",
            Constraint::And(_) => "AndConstraintComponent",
            Constraint::Or(_) => "OrConstraintComponent",
            Constraint::Xone(_) => "XoneConstraintComponent",
            Constraint::Closed { .. } => "ClosedConstraintComponent",
            Constraint::ClosedByTypes => "ClosedConstraintComponent",
            Constraint::SparqlSelect { .. } => "SPARQLConstraintComponent",
            Constraint::ReifierShape { .. } => "ReifierShapeConstraintComponent",
            Constraint::Expression(_) => "ExpressionConstraintComponent",
            Constraint::NodeByExpression(_) => "NodeByExpressionConstraintComponent",
            Constraint::SingleLine(_) => "SingleLineConstraintComponent",
            Constraint::MinListLength(_) => "MinListLengthConstraintComponent",
            Constraint::MaxListLength(_) => "MaxListLengthConstraintComponent",
            Constraint::MemberShape(_) => "MemberShapeConstraintComponent",
            Constraint::UniqueMembers(_) => "UniqueMembersConstraintComponent",
            Constraint::UniqueValuesFor(_) => "UniqueValuesForConstraintComponent",
            Constraint::SubsetOf(_) => "SubsetOfConstraintComponent",
            Constraint::RootClass(_) => "RootClassConstraintComponent",
            Constraint::SomeValue(_) => "SomeValueConstraintComponent",
            // 自定义组件：报告 component 字段 = 组件 IRI 本身（调用方不走 sh() 命名空间）
            Constraint::SparqlComponent { .. } => "",
        };
        sh(local)
    }
}

// ---------------------------------------------------------------------------
// 求值分派（T2 value 族接线；T3 五族整臂替换完成 + sh:closed 求值）
// ---------------------------------------------------------------------------

pub(crate) mod cardinality;
pub(crate) mod expression;
pub(crate) mod list;
pub(crate) mod logical;
pub(crate) mod range;
pub(crate) mod shape_based;
pub(crate) mod sparql_based;
pub(crate) mod string;
pub(crate) mod value;

use crate::engine::EvalCx;
use crate::report::ValidationResult;
use crate::shape::property_shape::PathExpr;
use crate::shape::target::Target;
use crate::shape::{term_key, Shape};
use std::collections::HashSet;

/// 约束求值输入（focus + value nodes + 源形状 + 父形状上下文）
pub(crate) struct ConstraintInput<'a> {
    /// 当前 focus node
    pub focus: &'a Term,
    /// value nodes（property shape = path 求值结果；node shape = [focus]）
    pub value_nodes: &'a [Term],
    /// 约束所属形状（severity/messages/result_path 上下文）
    pub shape: &'a Shape,
    /// 父形状（property shape 的宿主；qualified disjoint 计数用）
    pub parent: Option<&'a Shape>,
}

/// 约束求值分派（详设 §3.3.6：每个 (focus node, constraint component) 求值）
pub(crate) fn eval_constraint(
    c: &Constraint,
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    use Constraint::*;
    match c {
        MinCount(_) | MaxCount(_) => cardinality::eval(c, input),
        MinInclusive(_) | MaxInclusive(_) | MinExclusive(_) | MaxExclusive(_) => {
            range::eval(c, input, cx)
        }
        MinLength(_)
        | MaxLength(_)
        | Pattern { .. }
        | LanguageIn(_)
        | UniqueLang(_)
        | SingleLine(_) => string::eval(c, input, cx),
        Class(_) | Datatype(_) | NodeKind(_) | HasValue(_) | In(_) | Equals(_) | Disjoint(_)
        | LessThan(_) | LessThanOrEquals(_) | SubsetOf(_) | RootClass(_) | UniqueValuesFor(_) => {
            value::eval(c, input, cx)
        }
        Not(_) | And(_) | Or(_) | Xone(_) => logical::eval(c, input, cx),
        Node(_) | QualifiedValueShape { .. } | ReifierShape { .. } | SomeValue(_) => {
            shape_based::eval(c, input, cx)
        }
        // 批 R T5（SHACL 1.2 list 族）：minListLength/maxListLength/memberShape/uniqueMembers
        MinListLength(_) | MaxListLength(_) | MemberShape(_) | UniqueMembers(_) => {
            list::eval(c, input, cx)
        }
        Closed { ignored } => eval_closed(ignored, input, cx),
        ClosedByTypes => eval_closed_by_types(input, cx),
        // 批 N T3：SPARQL 变体求值转接 sparql_based（ADR-N4 无注入 WARN 面在内）
        SparqlSelect { .. } | SparqlComponent { .. } => sparql_based::eval(c, input, cx),
        // 批 R T5（ADR-R6）：约束位表达式组件求值接通 nodeexpr 求值器
        // （T2 解析落地以来的 fail-closed 臂退役）
        Expression(_) | NodeByExpression(_) => expression::eval(c, input, cx),
    }
}

/// sh:closed 求值（详设模块树未列，closed-001/002/005 实证为 Core，ADR-F4）：
/// 允许谓语 = {宿主各 sh:property 的 Predicate path} ∪ {ignoredProperties}
/// （SHACL 1.2 closed-005：逆路径等复杂路径不开启谓语）；
/// 对每个 value node（NodeShape=[focus]，PropertyShape=属性值节点集——property/closed-001）
/// 上越权谓语的每个三元组产一条违例（focusNode=input.focus，value=宾语，sh:resultPath=违例谓语）。
fn eval_closed(
    ignored: &[NamedNode],
    input: &ConstraintInput,
    cx: &mut EvalCx,
) -> Vec<ValidationResult> {
    let mut allowed: HashSet<&str> = ignored.iter().map(|n| n.0.as_str()).collect();
    for ps_id in &input.shape.property_shapes {
        if let Some(ps) = cx.shapes.get(ps_id) {
            if let Some(PathExpr::Predicate(p)) = &ps.path {
                allowed.insert(p.0.as_str());
            }
        }
    }
    let mut out = Vec::new();
    for v in input.value_nodes {
        for q in cx.data.quads(Some(v), None, None) {
            if !allowed.contains(q.p.0.as_str()) {
                let mut r = ValidationResult::for_shape(
                    input.shape,
                    input.focus,
                    Some(q.o),
                    sh("ClosedConstraintComponent"),
                );
                // closed-001/002/personexample 实证：违例须带 sh:resultPath = 违例谓语（I2）
                r.result_path = Some(PathExpr::Predicate(q.p.clone()));
                out.push(r);
            }
        }
    }
    out
}

/// sh:closed sh:ByTypes 求值（SHACL 1.2，批 R T5，closed-003/004 实证）：
/// 允许谓语 = {rdf:type} ∪ 按类型适用于 focus 的全部形状（Target::Class/ImplicitClass
/// 且 focus 类型 ∈ subClassOf 闭包）声明的 path（谓语/逆路径内层）并集，再沿 sh:node
/// 链传递穿透（closed-004 SuperShape 锚）；越权三元组逐条违例（报告形态同 eval_closed）。
fn eval_closed_by_types(input: &ConstraintInput, cx: &mut EvalCx) -> Vec<ValidationResult> {
    let data = cx.data;
    let shapes = cx.shapes;
    let mut allowed: HashSet<String> = HashSet::new();
    // ByTypes 语义面：类型声明三元组自身恒豁免（closed-003/004 期望报告实证——
    // focus 的 rdf:type 不产违例）
    allowed.insert(crate::shape::rdf_nn("type").0);
    let focus_types: HashSet<String> = data
        .quads(Some(input.focus), Some(&crate::shape::rdf_nn("type")), None)
        .map(|q| term_key(&q.o))
        .collect();
    // 按类型适用的形状种子集
    let mut queue: Vec<Term> = Vec::new();
    for s in shapes.shapes() {
        let applies = s.targets.iter().any(|t| match t {
            Target::Class(c) | Target::ImplicitClass(c) => {
                let closure = crate::engine::subclass_closure(data, c);
                focus_types.iter().any(|ft| closure.contains(ft))
            }
            _ => false,
        });
        if applies {
            queue.push(s.id.clone());
        }
    }
    // BFS：声明 path 并集 + sh:node 链传递穿透
    let mut visited: HashSet<String> = HashSet::new();
    while let Some(sid) = queue.pop() {
        if !visited.insert(term_key(&sid)) {
            continue;
        }
        let Some(s) = shapes.get(&sid) else {
            continue;
        };
        for ps_id in &s.property_shapes {
            if let Some(ps) = shapes.get(ps_id) {
                match &ps.path {
                    Some(PathExpr::Predicate(p)) => {
                        allowed.insert(p.0.clone());
                    }
                    // 与 eval_closed 同口径：逆路径内层谓语同样算允许谓语
                    Some(PathExpr::Inverse(inner)) => {
                        if let PathExpr::Predicate(p) = inner.as_ref() {
                            allowed.insert(p.0.clone());
                        }
                    }
                    _ => {}
                }
            }
        }
        for c in &s.constraints {
            if let Constraint::Node(n) = c {
                queue.push(n.clone());
            }
        }
    }
    let mut out = Vec::new();
    for q in data.quads(Some(input.focus), None, None) {
        if !allowed.contains(q.p.0.as_str()) {
            let mut r = ValidationResult::for_shape(
                input.shape,
                input.focus,
                Some(q.o),
                sh("ClosedConstraintComponent"),
            );
            r.result_path = Some(PathExpr::Predicate(q.p.clone()));
            out.push(r);
        }
    }
    out
}
