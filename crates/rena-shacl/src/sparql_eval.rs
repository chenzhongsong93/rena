//! SHACL-SPARQL 委托求值通路（批 N T1，Debt #14，F-SHC-2，ADR-N1）
//!
//! 详设红线：rena-shacl lib 不依赖 rena-sparql——SPARQL 求值经 `SparqlEvaluator`
//! trait 装配注入（`CoreValidator::with_sparql_evaluator`）；装配方 = rena-fuseki
//! 生产桥（/shacl 端点）/ 测试 dev-dep 桥（w3c runner）。未注入时 sh:sparql 等
//! SPARQL 组件维持「忽略 + WARN」现状（ADR-N4 向后兼容）。
//!
//! 本模块同时承载 `SnapshotDataset` shim：`&dyn ReadOnlySnapshot` → `Dataset`
//! trait 适配（委托方 rena-sparql 的 `execute_algebra<D: Dataset>` 泛型签名桥接；
//! 写通道 Unsupported——SHACL 校验只读）。

/// $shapesGraph 预绑定 IRI（批 N T3，评审 M-2 装配定案）：SHACL 规范将
/// $shapesGraph 绑定为「调用方提供的 shapes 图 IRI」——rena 口径 = 本常量，
/// 数据装配侧（w3c runner / 生产桥）把 shapes 三元组物化为同名命名图后即可达
/// （`GRAPH $shapesGraph { ... }` 查询形态，shapesGraph-001 实证）
pub const SHAPES_GRAPH_IRI: &str = "urn:rena:shacl:shapes-graph";

use crate::error::ShaclError;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::ReadOnlySnapshot;
use rena_storage::{Dataset, Graph, StorageError, TenantId, WriteTx};
use std::collections::HashMap;

/// SPARQL 求值委托 trait（F-SHC-2）。实现方负责：解析查询文本（含 sh:prefixes
/// 展开的 PREFIX 头由调用侧拼好）、按 prebound 种子执行（§6.4.1 pre-binding）、
/// 返回绑定行/布尔。任何解析/执行/形态错误 → `Err(ShaclError::EvalError)`——
/// 调用侧按 ADR-N3 映射 sht:Failure 形态。
pub trait SparqlEvaluator: Send + Sync {
    /// SELECT 求值：data 快照 + 查询文本 + prebound 种子（$this/$currentShape/
    /// $PATH/$value/$shapesGraph/组件参数变量）→ 绑定行集（变量名 → Term）
    fn select(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<HashMap<String, Term>>, ShaclError>;

    /// ASK 求值（SPARQLAskValidator 面）
    fn ask(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<bool, ShaclError>;

    /// shnex-sparql 单函数求值（批 R T4 / ADR-R3 修订①）：SHACL 1.2 node
    /// expression 的 `sparql:FN` 谓语委托——`fn_local` = sparql: 命名空间本地名
    /// （"abs"/"logical-and"/"sameValue"…），`args` = 已求值参数项（None =
    /// unbound——参数表达式空结果语义，bound/coalesce 消费面）。
    /// 返回：Ok(Some)=单值；Ok(None)=SPARQL 值类型/求值错误（shnex 空结果语义）；
    /// Err=未知函数名/形态越界（fail-closed）。
    /// **默认实现 = Err Unsupported**：无桥装配时 sparql: 函数面 fail-closed——
    /// 批 N 双桥本批同步补实现，存量装配零行为变化（默认臂仅在新调用点触发）。
    /// CONSTRUCT 求值（批 S T5，ADR-S4）：SHACL 1.2 sh:SPARQLRule 执行面——
    /// 查询文本（sh:prefixes 已由调用侧展开为 PREFIX 头）+ prebound $this 种子 →
    /// 构造出的三元组集（g=None 默认图四元组）。形态不一致（非 CONSTRUCT 文本）
    /// → Err（与 select/ask 深审 M-2 同口径）。
    /// **默认实现 = Err Unsupported**：无桥装配时规则执行面 fail-closed——
    /// 双桥本批同步补实现，存量装配零行为变化。
    fn construct(
        &self,
        data: &dyn ReadOnlySnapshot,
        query: &str,
        prebound: &HashMap<String, Term>,
    ) -> Result<Vec<Quad>, ShaclError> {
        let _ = (data, query, prebound);
        Err(ShaclError::EvalError(
            "sh:SPARQLRule CONSTRUCT 求值委托未实现（SparqlEvaluator::construct 默认 Unsupported——批 S T5 桥装配点）".into(),
        ))
    }

    fn eval_fn(
        &self,
        data: &dyn ReadOnlySnapshot,
        fn_local: &str,
        args: &[Option<Term>],
    ) -> Result<Option<Term>, ShaclError> {
        let _ = (data, args);
        Err(ShaclError::EvalError(format!(
            "sparql:{fn_local} 求值委托未实现（SparqlEvaluator::eval_fn 默认 Unsupported——批 R T4 桥装配点）"
        )))
    }
}

/// `&dyn ReadOnlySnapshot` → Dataset 适配 shim（委托方泛型签名桥接）。
/// 读方法全委托；写通道 Unsupported（校验只读语义，ADR-N1）
pub struct SnapshotDataset<'a> {
    inner: &'a dyn ReadOnlySnapshot,
    tenant: TenantId,
}

impl<'a> SnapshotDataset<'a> {
    pub fn new(inner: &'a dyn ReadOnlySnapshot, tenant: TenantId) -> Self {
        Self { inner, tenant }
    }
}

/// shim 读视图（直接持有 trait 对象引用，全委托）
pub struct SnapshotGraph<'a>(&'a dyn ReadOnlySnapshot);

impl Graph for SnapshotGraph<'_> {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.0.quads(s, p, o)
    }
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.0.quads_in_graph(g, s, p, o)
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.0.named_graphs()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
}

/// `&dyn Graph` → Graph 委托 shim（批 R T6-A3，ADR-R10）：自定义函数钩
/// （CustomFnResolver.call）收到的图视图 → ReadOnlySnapshot 适配（blanket impl
/// 经本 shim 生效），供桥递归跑函数体查询/shnex 体求值。
pub struct GraphViewShim<'a>(pub &'a dyn Graph);

impl Graph for GraphViewShim<'_> {
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.0.quads(s, p, o)
    }
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        self.0.quads_in_graph(g, s, p, o)
    }
    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        self.0.named_graphs()
    }
    fn len(&self) -> usize {
        self.0.len()
    }
}

/// 写事务桩（永不可达：begin_write 直接 Err）
pub struct UnsupportedTx;

impl WriteTx for UnsupportedTx {
    fn insert(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn remove(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

impl<'a> Dataset for SnapshotDataset<'a> {
    type G = SnapshotGraph<'a>;
    type Tx = UnsupportedTx;

    fn tenant(&self) -> TenantId {
        self.tenant
    }
    fn default_graph(&self) -> Result<Self::G, StorageError> {
        Ok(SnapshotGraph(self.inner))
    }
    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }
}
