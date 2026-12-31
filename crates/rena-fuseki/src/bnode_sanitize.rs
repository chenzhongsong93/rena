//! 历史保留空白节点（`__` 前缀）无冲突重映射与别名冲突校验（Issue #107）。
//!
//! 物理导出（`dataset_export`）与 RDF 协议响应（`rdf_response`）共用此实现，
//! 确保 `0.10.1`/`0.10.2` 历史已落盘的 `_:__upd_*` 节点在导出时映射为合法
//! 且不与现有空白节点冲突的 `exp_bn_{n}`，同时保持原始别名冲突 fail-closed。

use rena_rdf::term::{Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_rdf::RdfError;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) fn strip_bnode_prefix(raw: &str) -> &str {
    raw.strip_prefix("_:").unwrap_or(raw)
}

pub(crate) fn is_reserved_bnode_raw(raw: &str) -> bool {
    strip_bnode_prefix(raw).starts_with("__")
}

pub(crate) fn term_has_reserved_bnode(term: &Term) -> bool {
    let mut stack = vec![term];
    while let Some(cur) = stack.pop() {
        match cur {
            Term::BlankNode(raw) => {
                if is_reserved_bnode_raw(raw) {
                    return true;
                }
            }
            Term::Triple(tt) => {
                stack.push(tt.s());
                stack.push(tt.o());
            }
            _ => {}
        }
    }
    false
}

/// 验证单次响应的空白节点别名语义，并跟踪已占用的非保留标签及待重映射保留标签。
#[derive(Default)]
pub(crate) struct BlankNodeSanitizer {
    scope: HashMap<String, String>,
    used_labels: HashSet<String>,
    reserved_seen: HashSet<String>,
    reserved_order: Vec<String>,
}

impl BlankNodeSanitizer {
    pub(crate) fn observe_term(&mut self, term: &Term) -> Result<bool, RdfError> {
        let mut saw_reserved = false;
        let mut stack = vec![term];
        while let Some(cur) = stack.pop() {
            match cur {
                Term::BlankNode(raw) => {
                    let label = strip_bnode_prefix(raw);
                    if let Some(previous) = self.scope.get(label) {
                        if previous != raw {
                            return Err(RdfError::Serialize("ambiguous blank node aliases".into()));
                        }
                    } else {
                        self.scope.insert(label.to_string(), raw.clone());
                    }
                    if label.starts_with("__") {
                        saw_reserved = true;
                        if self.reserved_seen.insert(label.to_string()) {
                            self.reserved_order.push(label.to_string());
                        }
                    } else if !self.used_labels.contains(label) {
                        self.used_labels.insert(label.to_string());
                    }
                }
                Term::Triple(tt) => {
                    stack.push(tt.s());
                    stack.push(tt.o());
                }
                _ => {}
            }
        }
        Ok(saw_reserved)
    }

    pub(crate) fn build_remap(&mut self) -> HashMap<String, String> {
        let mut remap = HashMap::with_capacity(self.reserved_order.len());
        let mut next_idx = 0usize;
        for reserved in &self.reserved_order {
            let candidate = loop {
                let c = format!("exp_bn_{next_idx}");
                next_idx += 1;
                if !self.used_labels.contains(&c) {
                    break c;
                }
            };
            self.used_labels.insert(candidate.clone());
            remap.insert(reserved.clone(), candidate);
        }
        remap
    }
}

pub(crate) fn rewrite_term_bnodes(term: &Term, remap: &HashMap<String, String>) -> Term {
    match term {
        Term::BlankNode(raw) => {
            let label = strip_bnode_prefix(raw);
            if let Some(mapped) = remap.get(label) {
                Term::BlankNode(mapped.clone())
            } else {
                term.clone()
            }
        }
        Term::Triple(tt) => Term::Triple(Arc::new(TripleTerm::new(
            rewrite_term_bnodes(tt.s(), remap),
            tt.p.clone(),
            rewrite_term_bnodes(tt.o(), remap),
        ))),
        _ => term.clone(),
    }
}

pub(crate) fn sanitize_quads_if_needed(quads: &[Quad]) -> Result<Cow<'_, [Quad]>, RdfError> {
    if !quads
        .iter()
        .any(|q| term_has_reserved_bnode(&q.s) || term_has_reserved_bnode(&q.o))
    {
        return Ok(Cow::Borrowed(quads));
    }
    let mut sanitizer = BlankNodeSanitizer::default();
    for q in quads {
        sanitizer.observe_term(&q.s)?;
        sanitizer.observe_term(&q.o)?;
    }
    let remap = sanitizer.build_remap();
    let out = quads
        .iter()
        .map(|q| Quad {
            g: q.g.clone(),
            s: rewrite_term_bnodes(&q.s, &remap),
            p: q.p.clone(),
            o: rewrite_term_bnodes(&q.o, &remap),
        })
        .collect();
    Ok(Cow::Owned(out))
}
