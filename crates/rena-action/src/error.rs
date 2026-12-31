//! ActionError（批 AN 错误契约）。
//!
//! 两层语义对齐深查 §6.2 失败模式表：
//! - **定义/编译期**（InvalidDefinition/Unsupported）：加载即拒，ActionType 不入缓存；
//! - **执行期**（其余）：任一阶段失败 → 不 commit（事务丢弃），数据与审计零残留。
//!
//! 状态码映射约定（协议层归后续批，本 crate 无 HTTP 面）：
//! ParamValidation/CriteriaFailed → 422；EditSetTooLarge → 413；
//! InvalidDefinition/Unsupported/UnknownParam → 400；Storage/Sparql → 5xx。

use rena_rdf::term::Quad;
use rena_shacl::report::ValidationReport;

/// Action 层错误
#[derive(Debug, thiserror::Error)]
pub enum ActionError {
    /// ActionType 定义非法（解析/编译期拒绝：坏模板/互斥冲突/缺 version 等）
    #[error("ActionType 定义非法（解析/编译期拒绝）: {0}")]
    InvalidDefinition(String),
    /// 本批不支持的能力（fail-closed：sh:rule 声明式路径、模板非参数驱动形态等）
    #[error("本批不支持的能力（fail-closed）: {0}")]
    Unsupported(String),
    /// 参数 SHACL 校验失败（结构化 violations 传播——ValidationReport 即
    /// sh:ValidationReport 标准形态，HTTP 422 级，深查 §6.2）
    #[error("参数 SHACL 校验失败（结构化 violations 见 report 字段）")]
    ParamValidation {
        /// SHACL 标准验证报告（focusNode/resultPath/value/message 逐条可查）
        report: ValidationReport,
    },
    /// 提交准则失败（sh:message 传播，对齐 Palantir failure message UX，深查 §2.4.2）
    #[error("提交准则失败: {message}")]
    CriteriaFailed { message: String },
    /// 模板变量未绑定参数（v2 模板路径限化为参数驱动编辑——深查 §9.2 形态的
    /// WHERE 绑定物化归后续批，fail-closed 不静默跳过）
    #[error("模板变量 ?{var} 未绑定参数（v2 模板路径 = 参数驱动编辑，全变量须有参数）")]
    TemplateUnbound { var: String },
    /// 未注册的 Action type（注册表未命中）
    #[error("未注册的 Action type: {0}")]
    UnknownActionType(String),
    /// 未注册的函数（rena:functionRule 引用的 IRI 在注册表未命中）
    #[error("未注册的函数: {0}")]
    UnknownFunction(String),
    /// 参数未在 parameterShape 声明（fail-closed：不接受未声明参数）
    #[error("参数 {0} 未在 parameterShape 声明")]
    UnknownParam(String),
    /// 非法编辑（literal 主语等——**不静默丢弃**，对齐深查 §6.1 设计决策，
    /// 对比 Jena UpdateEngineWorker 静默 drop，深查 §2.2-4）
    #[error("非法编辑（回滚不丢弃）: {0}")]
    IllegalEdit(String),
    /// 编辑集超硬上限（深查 §6.1/§8.1：对标 Palantir 单 Action 万级对象限制；
    /// HTTP 层映射 413 语义——本 crate 无 HTTP 面，映射归协议层后续批）
    #[error("编辑集超上限（413 语义）: size={size} cap={cap}")]
    EditSetTooLarge { size: usize, cap: usize },
    /// 存储层错误（begin_write/insert/remove/commit 失败）
    #[error("存储层错误: {0}")]
    Storage(String),
    /// SPARQL 解析/执行错误（准则查询/模板预解析等）
    #[error("SPARQL 解析/执行错误: {0}")]
    Sparql(String),
    /// 批 CE（P3 #11 回拉③）：revert 目标审计条目缺失/不可解析（404 语义）
    #[error("revert 目标审计条目不存在或不完整: {0}")]
    AuditEntryNotFound(String),
    /// 批 CE（P3 #11 回拉③）：revert 链一致性冲突——after-quad 已不在 /
    /// before-quad 已复现（409 语义，携带逐条冲突 quad 清单，HTTP 层结构化输出）
    #[error("revert 链一致性冲突（{} 条——数据自原执行后已被他者改动）", conflicts.len())]
    RevertConflict {
        /// 冲突 quad 清单（after 缺失 / before 复现逐条）
        conflicts: Vec<Quad>,
    },
    /// 批 CE（P3 #11 回拉④）：函数版本钉版冲突——钉版非最新（409 语义，
    /// 报 latest 供调用方决策；缺省（不钉）恒解析最新版零冲突面）
    #[error("函数版本钉版冲突（functionVersionConflict）: {function} 钉 v{requested} 而最新为 v{latest}")]
    FunctionVersionConflict {
        /// 函数 IRI
        function: String,
        /// 请求钉版
        requested: u64,
        /// 注册表最新版
        latest: u64,
    },
}
