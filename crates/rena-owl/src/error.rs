//! 推理引擎错误契约（详设 §3.4.8 错误契约段落地：注册期 fail-fast，求值期不重抛分层错误）

/// 推理/规则引擎错误
#[derive(Debug, thiserror::Error)]
pub enum ReasonerError {
    /// SRL 文本解析（v1 裁剪：SrlText 变体注册即 Unsupported，ADR-G8；变体为 v2 留位）
    #[error("SRL 解析错误：{0}")]
    SrlParse(String),
    /// SRL 良构性违例（批 S T3，ADR-S3：变量流序列 V_i 三条件逐字实现）
    #[error("SRL 良构性违例：{0}")]
    SrlWellformed(String),
    /// 不可分层：closed 边环（注册期拒绝，详设 §3.4.6；含环上规则清单，接口文档 422 语义）
    #[error("不可分层：closed 边环上规则 {cycle:?}")]
    StratificationError { cycle: Vec<String> },
    /// 不安全规则：头部/负原子/内建变量未在正体原子绑定（详设 §3.4.7 well-formedness）
    #[error("不安全规则 {rule}：变量 {var} 未在正体原子绑定")]
    UnsafeRule { rule: String, var: String },
    /// 物化冲突（RlConfig::fail_on_conflict=true 时升级；ADR-G1）
    #[error("物化冲突：{0}")]
    MaterializeConflict(String),
    /// 物化熔断（深查 07 §10.1 MaterializeLimits：每轮 checked，带已派生计数详情）
    #[error("物化熔断：{what} 已 {actual} 超上限 {max}")]
    QuotaExceeded {
        what: &'static str,
        actual: u64,
        max: u64,
    },
    /// 非派生 quad 的 explain 请求（批 AS ADR-AS2 fail-closed 语义门：断言/未知/
    /// 未同步/记录缺失均明确报错，绝不静默返回空证明——不变量 8）
    #[error("证明链不可用：{0}")]
    NotDerived(String),
    /// v1 不支持（不静默错义，不变量 8）
    #[error("v1 不支持：{0}")]
    Unsupported(String),
    /// Event Calculus 构建错误（批 BS，ADR-BS1：事件/声明数据病态的
    /// fail-closed 指认——缺 happensAt、fluent 声明不完整、时间 datatype
    /// 不支持、形态混合等；不静默假值）
    #[error("Event Calculus 构建错误：{0}")]
    EcBuild(String),
    /// 存储层错误
    #[error("存储错误：{0}")]
    Storage(String),
}

/// OWL 本体语法解析错误（批 CE，P2 #11：OWL/XML 与 Manchester Syntax 双解析器
/// 统一公开错误面）。带行/列定位；不识别构造 fail-closed 指认（不静默跳过）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwlSyntaxError {
    /// 1 起行号（XML 事件流按 buffer_position 折算；Manchester 按行扫描）
    pub line: u32,
    /// 1 起列号（尽力定位；未知 = 1）
    pub column: u32,
    pub message: String,
}

impl OwlSyntaxError {
    pub fn new(line: u32, column: u32, message: impl Into<String>) -> Self {
        Self {
            line,
            column,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for OwlSyntaxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OWL 语法错误（{}:{}）：{}",
            self.line, self.column, self.message
        )
    }
}

impl std::error::Error for OwlSyntaxError {}
