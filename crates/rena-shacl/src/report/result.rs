//! ValidationResult（详设 §3.3.5：focusNode/resultPath/severity/message/sourceShape）

use crate::shape::property_shape::PathExpr;
use crate::shape::Shape;
use rena_rdf::term::{Literal, NamedNode, Term};

/// 验证结果条目（每违例一条；与套件 mf:result 期望条目字段对齐，ADR-F2 取证 6）
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationResult {
    /// sh:focusNode
    pub focus_node: Term,
    /// sh:resultPath（源为 property shape 时存在；复合 path 保留结构）
    pub result_path: Option<PathExpr>,
    /// sh:value（违规值；minCount/maxCount/qualified 计数等无单值语义的组件为 None）
    pub value: Option<Term>,
    /// sh:sourceShape
    pub source_shape: Term,
    /// sh:sourceConstraintComponent
    pub source_constraint_component: NamedNode,
    /// sh:sourceConstraint（SHACL 1.2 约束位表达式组件消费面，批 R T5：
    /// sh:expression=表达式项本身 / sh:nodeByExpression=派生形状节点——
    /// expression-001/nodeByExpression-001 期望报告实证）
    pub source_constraint: Option<Term>,
    /// sh:detail（SHACL 1.2 明细面，批 R T5：memberShape/uniqueMembers 违例携带
    /// 内层校验结果/重复值明细——memberShape-001/uniqueMembers-001 实证）
    pub detail: Vec<ValidationResult>,
    /// sh:resultSeverity（默认 sh:Violation，severity-001 语义）
    pub severity: NamedNode,
    /// sh:resultMessage（形状 sh:message 传递，message-001 实证）
    pub messages: Vec<Literal>,
}

impl ValidationResult {
    /// 以源形状上下文构造（result_path/severity/messages 取自形状）。
    /// pub：T5 conf_shacl_006 外部测试（tests/ 目录）构造比对样本需要（评审 I5）。
    pub fn for_shape(
        shape: &Shape,
        focus: &Term,
        value: Option<Term>,
        component: NamedNode,
    ) -> Self {
        Self {
            focus_node: focus.clone(),
            result_path: shape.path.clone(),
            value,
            source_shape: shape.id.clone(),
            source_constraint_component: component,
            source_constraint: None,
            detail: Vec::new(),
            severity: shape.severity.clone(),
            messages: shape.messages.clone(),
        }
    }
}
