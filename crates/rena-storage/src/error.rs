//! rena-storage 错误类型（thiserror，不变量 8；错误契约见功能详细设计 §3.5.8）

use thiserror::Error;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("physical export limit exceeded: {0}")]
    ExportLimitExceeded(&'static str),
    #[error("physical export cancelled")]
    ExportCancelled,
    #[error("physical export deadline exceeded")]
    ExportTimeout,
    #[error("write conflict")]
    WriteConflict,
    #[error("dataset not found: {0}")]
    DatasetNotFound(String),
    #[error("unsupported capability")]
    Unsupported,
    #[error("corruption: {0}")]
    Corruption(String),
    /// 底层 IO 错误（页层/字符串仓/WAL 文件操作）
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// sip128 撞库：同 hash 不同原文，拒绝静默覆盖（ADR-A3）
    #[error("hash collision")]
    HashCollision,
    /// 字典反查缺失：hash 变体解码时 strings 中无原文
    #[error("dict miss: {0}")]
    DictMiss(String),
    /// rena-rdf 编码/解码错误（批 C T7：EncodedTerm::encode Result 化后，Triple 变体拒绝编码）
    #[error("rdf error: {0}")]
    Rdf(#[from] rena_rdf::RdfError),
    /// IFA→Edge Page 迁移/恢复不一致（批 B T6：稠密节点标记与 Edge Page 页状态分歧）
    #[error("ifa migration: {0}")]
    IfaMigration(String),
    /// 批 BZ（ADR-BZ1）：快照钉扎注册表容量上限（fail-closed——钉扎泄露防线的
    /// 硬拒绝面；载荷 = 上限值）。HTTP 装配面映射 429/409 由装配层裁决
    #[error("pinned snapshot limit exceeded: {0}")]
    PinLimitExceeded(usize),
    /// 批 BZ（ADR-BZ1）：钉扎票不存在/已释放（HTTP 装配面映射 410 Gone +
    /// 「历史版本读 = 备份 PITR 面」引导文案；未钉扎历史不可得是诚实语义）
    #[error("pinned snapshot ticket not found: {0}")]
    PinnedTicketNotFound(u64),
    /// 问题：参数非法（如总内存预算 `< 64 MiB` 启动拒绝）
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// 问题：已提交 Raft 共识（或超时/降级/停服），结果不可逆转确认时返回不确定错并锁闭当前任期写门
    #[error("write outcome uncertain: {0}")]
    WriteOutcomeUncertain(String),
}
