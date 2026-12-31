//! sh:targetClass/targetNode/targetSubjectsOf/targetObjectsOf（详设 §2.2.3）+ 隐式 class-as-shape

use rena_rdf::term::{NamedNode, Term};

/// target 声明（SHACL 1.1 §2.1 四种 + 隐式 class-as-shape，targetClassImplicit-001 实证）
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// sh:targetNode
    Node(Term),
    /// sh:targetClass（实例集经 rdfs:subClassOf 传递闭包，ADR-F5）
    Class(Term),
    /// sh:targetSubjectsOf
    SubjectsOf(NamedNode),
    /// sh:targetObjectsOf
    ObjectsOf(NamedNode),
    /// 隐式 class-as-shape（形状同时是 rdfs:Class 实例 → 隐式 targetClass 自身；
    /// SHACL 1.2 增 sh:ShapeClass 实例同口径，targetClassImplicit-002 实证）
    ImplicitClass(Term),
    /// sh:targetWhere（SHACL 1.2，批 R T5）：目标 = 数据图中对 where 形状 conforms
    /// 的节点（候选全图逐滤——spec 实现定义面；targetWhere-001 实证）
    Where(Term),
    /// sh:targetNode [ sh:select ]（SHACL 1.2 SPARQL target，批 R T6，ADR-R9⑤）：
    /// SELECT 产出行非预绑变量绑定 = target 节点（无 $this 预绑；
    /// targetNode-select-001 实证）；查询文本 sh:prefixes 已展开
    Select(String),
}
