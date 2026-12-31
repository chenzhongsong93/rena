//! EditSet —— 声明式与编程式 Action 的统一编译中间表示（批 AN，ADR-AN1；深查 01 §4/核心结论 3）。
//!
//! 两路径合流点（深查 §7 论证 1）：模板路径（参数驱动实例化）与函数路径
//! （Function 产出）都先全量收集为 EditSet → 统一校验 → 单事务批量应用——
//! 与 Jena DataBag 三段式同构（深查 §2.2-rena 借鉴②），但 rena 编辑集带
//! `EditProvenance`（哪个路径/哪条参数产生）供审计（对应 Palantir Edits provenance）。
//!
//! 深查 §6.1 边界 case 两条硬约束：
//! - 非法 quad（literal 主语等）→ 校验器拒绝 `ActionError::IllegalEdit`——
//!   **不静默丢弃**（对比 Jena 静默 drop，深查 §2.2-4）；
//! - 超大编辑集 → 硬上限拒绝（对标 Palantir 10,000 对象限制，深查 §8.1 外推）。

use crate::error::ActionError;
use rena_rdf::term::{Quad, Term};

/// 编辑集硬上限（深查 §6.1/§8.1：Palantir 单 Action 10,000 对象 × ~1:10
/// 三元组换算 → 100,000 三元组；超限拒绝并提示拆分，v3 流式编辑集）
pub const MAX_EDIT_SET: usize = 100_000;

/// 单条 quad 编辑。`Delete(Quad)` 捕获 before 值 = 被删 quad 本身
/// （审计 `rena:before` quoted triple 的数据源，深查 §4.2）
#[derive(Debug, Clone, PartialEq)]
pub enum QuadEdit {
    Insert(Quad),
    Delete(Quad),
}

/// 编辑来源（审计溯源：哪条路径产出）
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditSource {
    /// 模板路径（rena:updateTemplate 参数驱动实例化）
    Template,
    /// 函数路径（rena:functionRule 的函数 IRI）
    Function(String),
}

/// 单条编辑的溯源（深查 §2.2-rena 借鉴③：编辑集带 provenance 供审计）
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditProvenance {
    /// 产出路径
    pub source: EditSource,
    /// 驱动该编辑的参数名集（模板路径 = 实例化该 QuadPat 的参数；函数路径可空）
    pub params: Vec<String>,
}

/// 编辑集（声明式/编程式合流 IR，深查 §10.2）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditSet {
    pub edits: Vec<QuadEdit>,
    /// 与 `edits` 等长对齐（`push` 维持不变量；`validate` 校验）
    pub provenance: Vec<EditProvenance>,
}

impl EditSet {
    pub fn new() -> Self {
        Self::default()
    }

    /// 编辑条数（Insert + Delete 合计）
    pub fn len(&self) -> usize {
        self.edits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.edits.is_empty()
    }

    /// 追加一条编辑（维持 provenance 对齐不变量）
    pub fn push(&mut self, edit: QuadEdit, provenance: EditProvenance) {
        self.edits.push(edit);
        self.provenance.push(provenance);
    }

    /// 校验（执行管线第 ⑤ 阶段消费）：上限 + provenance 对齐 + quad 合法性。
    ///
    /// 合法性口径（Jena `isLegalAsData` 对齐 + 显式拒绝）：
    /// - 主语不得为字面量（RDF 三元组主语 = IRI/bnode/triple term）；
    /// - 谓语 IRI、图名 `Option<NamedNode>` 由类型系统保证，无需运行期检查；
    /// - quoted triple（`Term::Triple`）内部成员不递归查——RDF 1.2 triple term
    ///   成员无 literal 主语限制（quoted ≠ asserted）。
    pub fn validate(&self) -> Result<(), ActionError> {
        if self.edits.len() > MAX_EDIT_SET {
            return Err(ActionError::EditSetTooLarge {
                size: self.edits.len(),
                cap: MAX_EDIT_SET,
            });
        }
        if self.provenance.len() != self.edits.len() {
            return Err(ActionError::IllegalEdit(format!(
                "provenance 与 edits 长度失配: {} vs {}",
                self.provenance.len(),
                self.edits.len()
            )));
        }
        for (i, e) in self.edits.iter().enumerate() {
            let q = match e {
                QuadEdit::Insert(q) | QuadEdit::Delete(q) => q,
            };
            if matches!(q.s, Term::Literal(_)) {
                return Err(ActionError::IllegalEdit(format!(
                    "第 {i} 条编辑主语为字面量（literal 主语非法）: {:?}",
                    q.s
                )));
            }
        }
        Ok(())
    }
}
