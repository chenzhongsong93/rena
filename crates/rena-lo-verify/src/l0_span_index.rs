//! L0 零 LLM 多位置原文跨度倒排索引（`T-FINAL-09`：一键多位置保留重复历史，严格隔离授权作用域）。

use crate::verdict::VerifyError;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// 跨度词法与结构极性线索（通用领域无关分类）
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanPolarityCue {
    Assertion,
    Revocation,
    Reversal,
    Restoration,
    Annotation,
    Unresolved,
}

/// 不可变原文跨度记录
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct L0SpanRecord {
    pub span_id: u64,
    pub source_id: String,
    pub doc_version: String,
    pub byte_start: u64,
    pub byte_end: u64,
    pub chapter: u64,
    pub cursor: u64,
    pub auth_scope: String,
    pub sha256: String,
    pub text: String,
    #[serde(default)]
    pub entity_keys: BTreeSet<String>,
    #[serde(default)]
    pub event_tags: BTreeSet<String>,
    #[serde(default)]
    pub alias_bindings: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_window: Option<String>,
    #[serde(default)]
    pub descriptors: BTreeSet<String>,
    #[serde(default)]
    pub numeric_tokens: BTreeSet<String>,
    pub polarity: SpanPolarityCue,
    #[serde(default)]
    pub unresolved: bool,
    pub confidence_bps: u16,
}

/// 调用方授权与游标上下文
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerAuthContext {
    pub caller_id: String,
    pub allowed_scopes: BTreeSet<String>,
    pub max_cursor: u64,
}

impl CallerAuthContext {
    /// 判断调用方是否有权在当前游标下读取指定跨度
    pub fn can_read(&self, span: &L0SpanRecord) -> bool {
        span.cursor <= self.max_cursor && self.allowed_scopes.contains(&span.auth_scope)
    }
}

/// 从原文提取 ASCII 词元与 CJK 2/3-gram（零 LLM 词法切分）
pub(crate) fn extract_tokens_and_ngrams(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut ascii_buf = String::new();
    let mut non_ascii_seq: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, dest: &mut BTreeSet<String>| {
        if buf.len() >= 2 {
            dest.insert(buf.to_ascii_lowercase());
        }
        buf.clear();
    };
    let flush_non_ascii = |seq: &mut Vec<char>, dest: &mut BTreeSet<String>| {
        for n in [2usize, 3usize] {
            if seq.len() >= n {
                for w in seq.windows(n) {
                    let g: String = w.iter().collect();
                    dest.insert(g);
                }
            }
        }
        seq.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_non_ascii(&mut non_ascii_seq, &mut out);
            ascii_buf.push(ch);
        } else if !ch.is_whitespace() && !ch.is_ascii_punctuation() && !is_cjk_punct(ch) {
            flush_ascii(&mut ascii_buf, &mut out);
            non_ascii_seq.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut out);
            flush_non_ascii(&mut non_ascii_seq, &mut out);
        }
    }
    flush_ascii(&mut ascii_buf, &mut out);
    flush_non_ascii(&mut non_ascii_seq, &mut out);
    out
}

fn is_cjk_punct(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '？'
            | '！'
            | '“'
            | '”'
            | '‘'
            | '’'
            | '（'
            | '）'
            | '【'
            | '】'
            | '《'
            | '》'
    )
}

fn push_unique_id(map: &mut BTreeMap<String, Vec<u64>>, key: &str, span_id: u64) {
    let list = map.entry(key.to_string()).or_default();
    if list.last() != Some(&span_id) {
        list.push(span_id);
    }
}

/// L0 零 LLM 一键多位置倒排索引
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct L0SpanIndex {
    spans: BTreeMap<u64, L0SpanRecord>,
    by_entity_event: BTreeMap<(String, String), Vec<u64>>,
    by_entity: BTreeMap<String, Vec<u64>>,
    by_ngram: BTreeMap<String, Vec<u64>>,
    by_numeric: BTreeMap<String, Vec<u64>>,
    by_handler: BTreeMap<String, Vec<u64>>,
    by_time_window: BTreeMap<String, Vec<u64>>,
    by_descriptor: BTreeMap<String, Vec<u64>>,
    by_polarity: BTreeMap<SpanPolarityCue, Vec<u64>>,
    alias_establishments: Vec<(u64, String, String)>,
    unresolved_spans: Vec<u64>,
}

impl L0SpanIndex {
    /// 创建空索引
    pub fn new() -> Self {
        Self::default()
    }

    /// 索引中是否没有任何已摄取跨度
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// 摄取不可变原文跨度（采用一键多位置倒排保留全部历史事件，绝不最后写入覆盖）
    pub fn ingest_span(&mut self, record: L0SpanRecord) -> Result<(), VerifyError> {
        if record.span_id == 0 {
            return Err(VerifyError::InvalidInput {
                pointer: "span.span_id".to_string(),
                message: "span_id must be positive".to_string(),
            });
        }
        if self.spans.contains_key(&record.span_id) {
            return Err(VerifyError::DuplicateId {
                kind: "span",
                id: record.span_id.to_string(),
            });
        }
        if record.source_id.trim().is_empty() || record.auth_scope.trim().is_empty() {
            return Err(VerifyError::InvalidInput {
                pointer: format!("span.{}", record.span_id),
                message: "source_id and auth_scope must be non-empty".to_string(),
            });
        }
        if record.byte_end < record.byte_start || record.confidence_bps > 10_000 {
            return Err(VerifyError::InvalidInput {
                pointer: format!("span.{}", record.span_id),
                message: "invalid byte range or confidence_bps > 10000".to_string(),
            });
        }

        let sid = record.span_id;
        for entity in &record.entity_keys {
            push_unique_id(&mut self.by_entity, entity, sid);
            for ev in &record.event_tags {
                let list = self
                    .by_entity_event
                    .entry((entity.clone(), ev.clone()))
                    .or_default();
                if list.last() != Some(&sid) {
                    list.push(sid);
                }
            }
        }
        for (alias, canonical) in &record.alias_bindings {
            self.alias_establishments
                .push((sid, alias.clone(), canonical.clone()));
            for gram in extract_tokens_and_ngrams(alias) {
                push_unique_id(&mut self.by_ngram, &gram, sid);
            }
        }
        for gram in extract_tokens_and_ngrams(&record.text) {
            push_unique_id(&mut self.by_ngram, &gram, sid);
        }
        for num in &record.numeric_tokens {
            push_unique_id(&mut self.by_numeric, num, sid);
        }
        if let Some(handler) = &record.handler {
            push_unique_id(&mut self.by_handler, handler, sid);
        }
        if let Some(tw) = &record.time_window {
            push_unique_id(&mut self.by_time_window, tw, sid);
        }
        for desc in &record.descriptors {
            push_unique_id(&mut self.by_descriptor, desc, sid);
        }
        self.by_polarity
            .entry(record.polarity)
            .or_default()
            .push(sid);

        if record.unresolved
            || record.polarity == SpanPolarityCue::Unresolved
            || record.confidence_bps < 5_000
        {
            self.unresolved_spans.push(sid);
        }

        self.spans.insert(sid, record);
        Ok(())
    }

    fn filter_authorized(&self, raw_ids: &[u64], auth: &CallerAuthContext) -> Vec<u64> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for &id in raw_ids {
            if let Some(span) = self.spans.get(&id) {
                if auth.can_read(span) && seen.insert(id) {
                    out.push(id);
                }
            }
        }
        out
    }

    /// 精确键 `(entity, event)` 多位置查询（受调用方权限与游标严格裁剪）
    pub fn lookup_entity_event(
        &self,
        entity: &str,
        event: &str,
        auth: &CallerAuthContext,
    ) -> Vec<u64> {
        self.by_entity_event
            .get(&(entity.to_string(), event.to_string()))
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 实体极性无关全生命周期跨度查询
    pub fn lookup_entity_all(&self, entity: &str, auth: &CallerAuthContext) -> Vec<u64> {
        self.by_entity
            .get(entity)
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 查询当前调用方有权可见的实体别名集合（防止越权偷窥未授权作用域建立的别名）
    pub fn authorized_aliases_for(
        &self,
        entity: &str,
        auth: &CallerAuthContext,
    ) -> BTreeSet<String> {
        let mut aliases = BTreeSet::new();
        for (sid, alias, canonical) in &self.alias_establishments {
            if canonical == entity {
                if let Some(span) = self.spans.get(sid) {
                    if auth.can_read(span) {
                        aliases.insert(alias.clone());
                    }
                }
            }
        }
        aliases
    }

    /// 按经办主体查询授权跨度
    pub fn lookup_by_handler(&self, handler: &str, auth: &CallerAuthContext) -> Vec<u64> {
        self.by_handler
            .get(handler)
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 按时间窗查询授权跨度
    pub fn lookup_by_time_window(&self, time_window: &str, auth: &CallerAuthContext) -> Vec<u64> {
        self.by_time_window
            .get(time_window)
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 按特征描述符查询授权跨度
    pub fn lookup_by_descriptor(&self, descriptor: &str, auth: &CallerAuthContext) -> Vec<u64> {
        self.by_descriptor
            .get(descriptor)
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 按字符 n-gram / 词元查询授权跨度
    pub fn lookup_by_ngram(&self, gram: &str, auth: &CallerAuthContext) -> Vec<u64> {
        self.by_ngram
            .get(gram)
            .map(|ids| self.filter_authorized(ids, auth))
            .unwrap_or_default()
    }

    /// 查询授权范围内的未解析/低置信跨度
    pub fn lookup_unresolved(&self, auth: &CallerAuthContext) -> Vec<u64> {
        self.filter_authorized(&self.unresolved_spans, auth)
    }

    /// 按授权读取跨度元数据
    pub fn get_span(&self, span_id: u64, auth: &CallerAuthContext) -> Option<&L0SpanRecord> {
        self.spans.get(&span_id).filter(|s| auth.can_read(s))
    }

    /// 总存储跨度数（仅做诊断元数统计，不可对受限调用方按通道明文返回未授权 ID）
    pub fn total_span_count(&self) -> usize {
        self.spans.len()
    }
}
