//! 多模态词汇（批 CE Wave 2b，P3 #14 移门回拉——引用层/对齐层词汇单源）。
//!
//! 命名空间 `https://rena.dev/mm#`（rena.dev 词表家族：ns#/fn#/oag#/ec# 同族）。
//! - 引用层：`MediaObject` / `mediaUrl` / `mediaType` / `fieldOf`——媒体对象以
//!   **引用**入库（blob 永不入库，验收原文钉版）；
//! - 对齐层：`alignedTo` / `alignmentConfidence`——跨模态对齐结果以 reifier
//!   注解承载（`<<a mm:alignedTo b>> mm:alignmentConfidence c`——RDF 1.2
//!   annotation 通路，批 Q1 既有面消费）。

/// 命名空间根
pub const MM: &str = "https://rena.dev/mm#";
/// 媒体对象类（引用层实体类型）
pub const MM_MEDIA_OBJECT: &str = "https://rena.dev/mm#MediaObject";
/// 媒体 URL（引用——外部存储定位符，内容不入库）
pub const MM_MEDIA_URL: &str = "https://rena.dev/mm#mediaUrl";
/// 媒体 MIME 类型
pub const MM_MEDIA_TYPE: &str = "https://rena.dev/mm#mediaType";
/// 媒体字段归属（该媒体对象挂载的向量字段 IRI——复合向量键 FieldId 的
/// 引用层声明面）
pub const MM_FIELD_OF: &str = "https://rena.dev/mm#fieldOf";
/// 对齐谓语（对齐层：`a mm:alignedTo b`）
pub const MM_ALIGNED_TO: &str = "https://rena.dev/mm#alignedTo";
/// 对齐置信度注解（reifier 注解位）
pub const MM_ALIGNMENT_CONFIDENCE: &str = "https://rena.dev/mm#alignmentConfidence";
/// 对齐来源注解（reifier 注解位——模型/人工/规则）
pub const MM_ALIGNMENT_PROVENANCE: &str = "https://rena.dev/mm#alignmentProvenance";
