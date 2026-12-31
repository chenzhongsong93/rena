//! ActionFunction —— 编程式路径（批 AN；深查 01 §2.3/§10.2）。
//!
//! 形态裁决（深查 §2.3-rena 借鉴）：取 **RDF4J 值语义**（参数 = 已求值 `Term`，
//! 不做 Jena 表达式级接口——深查 §2.1.2 避免）+ **TripleSource 式只读图访问**
//! （`FunctionCx.graph`，函数内可读图不可写——写一律经 EditSet 缓冲，深查 §7
//! 论证 2：自由写则无法统一校验/审计/上限控制）。
//!
//! **超时口径（v2 降级决策，ADR-AN3 台账落档）**：v2 同步签名——std 线程无从
//! 强杀用户代码，超时不进引擎；护栏 = 编辑集硬上限（`MAX_EDIT_SET`）阻断无界
//! 产出 + SPARQL 侧既有 60s 墙钟（批 L）不适用于本面；真超时（tokio spawn +
//! CancellationToken，对应 Jena cancelSignal 深查 §2.2-5）归 v3 tokio 化。
//!
//! **函数内 read-after-write（v2 不支持）**：函数读的是事务开启时的已提交态
//! 读视图，**看不到本函数产出的编辑**（编辑集在 commit 前不落图）——对应
//! Palantir staged writes 的差异点，深查 §7 论证 2 PoC 项 3 已在册，v3 视需求
//! 补「EditSet + 快照叠加读视图」。

use crate::edit::EditSet;
use crate::error::ActionError;
use rena_rdf::term::Term;
use rena_storage::{Graph, TenantId};

/// 参数集：参数名 → Term 的**有序** map（插入序保确定性——焦点节点装配序与
/// 审计 param quoted triple 序稳定，消除 HashMap 遍历随机性，批 F 终审 C-1 同纪律）
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Params {
    entries: Vec<(String, Term)>,
}

impl Params {
    pub fn new() -> Self {
        Self::default()
    }

    /// 插入/覆写参数（同名覆写保持原位次——有序 map 语义）
    pub fn insert(&mut self, name: impl Into<String>, term: Term) {
        let name = name.into();
        if let Some(slot) = self.entries.iter_mut().find(|(n, _)| *n == name) {
            slot.1 = term;
        } else {
            self.entries.push((name, term));
        }
    }

    pub fn get(&self, name: &str) -> Option<&Term> {
        self.entries.iter().find(|(n, _)| n == name).map(|(_, t)| t)
    }

    /// 按插入序迭代（`(&str, &Term)`）
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Term)> {
        self.entries.iter().map(|(n, t)| (n.as_str(), t))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// 函数执行上下文（深查 §10.1 FunctionCx 的 v2 同步裁剪：
/// 只读图访问 + 租户 + 用户；取消令牌归 v3 tokio 化）
pub struct FunctionCx<'a> {
    /// 只读图视图（事务读视图 = 提交前已提交态；函数内无 read-after-write，见模块注释）
    pub graph: &'a dyn Graph,
    /// 租户（不变量 5：租户上下文全链路）
    pub tenant: TenantId,
    /// 提交者（ActionContext.submitted_by 透传；None = 匿名）
    pub submitted_by: Option<Term>,
}

/// Action 函数（编程式路径独占规则体——Palantir Function rule 独占语义，
/// 深查 §2.4.1：函数存在时 ActionType 不得再配 updateTemplate/sh:rule，
/// 编译期互斥校验见 action_type.rs）
pub trait ActionFunction: Send + Sync {
    /// 函数 IRI（`rena:functionRule` 引用目标；注册表主键）
    fn iri(&self) -> &str;
    /// 函数版本（对齐 Palantir type version 语义——审计可按版本解读历史）
    fn version(&self) -> u64;
    /// 编辑集生成：产出先全量收集后统一校验/应用（staged writes 同构，深查 §2.4.5
    /// ——函数成功结束才提交、失败整体丢弃）；任何 Err → 整个 Action 回滚
    fn generate(&self, params: &Params, cx: &FunctionCx<'_>) -> Result<EditSet, ActionError>;
}
