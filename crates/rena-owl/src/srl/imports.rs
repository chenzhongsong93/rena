//! SRL IMPORTS 安全策略（批 S2 T4，ADR-S2-5）——shacl12-rules「Processing
//! Imports」逐字映射 + 沙箱护栏：
//!
//! - **引擎永不触网/盘**：抓取面完全由调用方供给的 [`SrlImportResolver`] 承担
//!   （map 白名单/测试夹具/未来网关——resolver 实现方自证安全）；
//! - **默认拒绝**：「A processor MUST signal an error if any import is not
//!   acceptable to the processor」——resolver 返回 None（不在白名单）即 Err；
//! - **递归合并**：导入规则集自身 imports 递归处理；「A rule set is imported
//!   only once; cycles in the import statements graph do not lead to infinite
//!   loops」——visited 集件级去重，环安全；
//! - **限量护栏**：件数/字节双上限（默认 64 件 / 8MiB——规范授权实现自限，
//!   批 S RuleLimits 先例同口径）；
//! - 解析失败/委托错误**穿透**（不静默降级）。
//!
//! 合并语义：导入集块前置（解析序）、本集块随后——执行序由分层决定（规范），
//! 文档序仅确定性呈现。各导入文本独立解析（各自 prologue 前缀在本集解析期已
//! 展开为绝对 IRI——AST 块合并零串味）。

use std::collections::HashSet;

use super::ast::SrlRuleSet;
use super::parse::parse_ruleset;
use crate::error::ReasonerError;

/// IMPORTS 限量护栏（件数/字节）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SrlImportLimits {
    /// 递归导入规则集总件数上界
    pub max_imports: u64,
    /// 递归导入文本总字节上界
    pub max_import_bytes: u64,
}

impl Default for SrlImportLimits {
    fn default() -> Self {
        Self {
            max_imports: 64,
            max_import_bytes: 8 << 20,
        }
    }
}

/// IMPORTS 抓取委托（调用方供给沙箱——引擎侧零网络/零文件 IO）。
///
/// 返回：`Ok(Some(text))` = 白名单内规则集文本；`Ok(None)` = 不可接受（不在
/// 白名单）→ 调用侧按规范 MUST signal error；`Err` = 抓取面故障（穿透）。
pub trait SrlImportResolver: Send + Sync {
    fn resolve(&self, iri: &str) -> Result<Option<String>, ReasonerError>;
}

/// IMPORTS 递归解析合并（规范 Processing Imports 逐字）：返回 imports 已清空的
/// 合并规则集（良构/分层由调用方对**合并产物**重跑三关）。
///
/// 空 imports 恒等直通（零 resolver 调用）。环/重复经 visited 件级去重。
pub fn resolve_imports(
    rs: &SrlRuleSet,
    resolver: &dyn SrlImportResolver,
    limits: &SrlImportLimits,
) -> Result<SrlRuleSet, ReasonerError> {
    if rs.imports.is_empty() {
        return Ok(rs.clone());
    }
    let mut visited: HashSet<String> = HashSet::new();
    let mut stack: Vec<String> = rs.imports.clone();
    let mut imported_blocks = Vec::new();
    let mut n_imports = 0u64;
    let mut n_bytes = 0u64;
    while let Some(iri) = stack.pop() {
        // 「A rule set is imported only once」——环/重复跳过重取
        if !visited.insert(iri.clone()) {
            continue;
        }
        let text = match resolver.resolve(&iri)? {
            Some(t) => t,
            None => {
                return Err(ReasonerError::Unsupported(format!(
                    "IMPORT <{iri}> 不可接受（不在调用方白名单——规范 MUST signal error，默认拒绝）"
                )))
            }
        };
        n_imports += 1;
        n_bytes += text.len() as u64;
        if n_imports > limits.max_imports {
            return Err(ReasonerError::QuotaExceeded {
                what: "SRL IMPORTS 件数",
                actual: n_imports,
                max: limits.max_imports,
            });
        }
        if n_bytes > limits.max_import_bytes {
            return Err(ReasonerError::QuotaExceeded {
                what: "SRL IMPORTS 字节",
                actual: n_bytes,
                max: limits.max_import_bytes,
            });
        }
        let sub = parse_ruleset(&text)?;
        stack.extend(sub.imports.iter().cloned());
        imported_blocks.extend(sub.blocks);
    }
    let mut out = rs.clone();
    out.imports.clear();
    imported_blocks.extend(out.blocks);
    out.blocks = imported_blocks;
    Ok(out)
}
