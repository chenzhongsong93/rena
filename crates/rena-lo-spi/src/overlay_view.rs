//! 纯基于 `LoSnapshotView` 的无锁隔离覆盖视图 `OverlaySnapshotView`（L5a 通用契约层）。

use crate::lo_contract::{AuthorityMode, LoRef, LoSnapshotView};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

type TripleKey = (Term, NamedNode, Term);
const LINEAR_THRESHOLD: usize = 32;

fn quad_matches(q: &Quad, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> bool {
    s.is_none_or(|sv| &q.s == sv) && p.is_none_or(|pv| &q.p == pv) && o.is_none_or(|ov| &q.o == ov)
}

/// 在任意已捕获只读快照 `Arc<dyn LoSnapshotView>` 之上无锁叠加隔离覆盖层（风洞 / Overlay 专用）
#[derive(Clone)]
pub struct OverlaySnapshotView {
    base: Arc<dyn LoSnapshotView>,
    resolved_ref: LoRef,
    adds: Vec<Quad>,
    add_set: HashSet<TripleKey>,
    deletes: Vec<TripleKey>,
    delete_set: HashSet<TripleKey>,
    cursor: u64,
}

impl OverlaySnapshotView {
    pub fn new(
        base: Arc<dyn LoSnapshotView>,
        overlay_id: impl Into<String>,
        adds: Vec<Quad>,
        deletes: &[Quad],
        cursor_override: Option<u64>,
    ) -> Self {
        let (mut del_vec, mut del_set) = (Vec::new(), HashSet::new());
        if deletes.len() > LINEAR_THRESHOLD {
            del_set = deletes
                .iter()
                .map(|d| (d.s.clone(), d.p.clone(), d.o.clone()))
                .collect();
        } else {
            for d in deletes {
                let k = (d.s.clone(), d.p.clone(), d.o.clone());
                if !del_vec.contains(&k) {
                    del_vec.push(k);
                }
            }
        }
        let (mut norm_adds, mut add_set) = (Vec::with_capacity(adds.len()), HashSet::new());
        let use_add_set = adds.len() > LINEAR_THRESHOLD;
        for q in adds {
            if use_add_set {
                let key = (q.s, q.p, q.o);
                if add_set.insert(key.clone()) {
                    norm_adds.push(Quad::triple(key.0, key.1, key.2));
                }
            } else if !norm_adds
                .iter()
                .any(|a| a.s == q.s && a.p == q.p && a.o == q.o)
            {
                norm_adds.push(Quad::triple(q.s, q.p, q.o));
            }
        }
        Self {
            cursor: cursor_override.unwrap_or_else(|| base.cursor()),
            base,
            resolved_ref: LoRef::Overlay {
                id: overlay_id.into(),
            },
            adds: norm_adds,
            add_set,
            deletes: del_vec,
            delete_set: del_set,
        }
    }

    fn is_del(&self, s: &Term, p: &NamedNode, o: &Term) -> bool {
        if !self.delete_set.is_empty() {
            self.delete_set.contains(&(s.clone(), p.clone(), o.clone()))
        } else {
            self.deletes
                .iter()
                .any(|(a, b, c)| a == s && b == p && c == o)
        }
    }

    fn is_add(&self, s: &Term, p: &NamedNode, o: &Term) -> bool {
        if !self.add_set.is_empty() {
            self.add_set.contains(&(s.clone(), p.clone(), o.clone()))
        } else {
            self.adds
                .iter()
                .any(|a| &a.s == s && &a.p == p && &a.o == o)
        }
    }
}

impl LoSnapshotView for OverlaySnapshotView {
    fn dataset_name(&self) -> &str {
        self.base.dataset_name()
    }
    fn resolved_ref(&self) -> &LoRef {
        &self.resolved_ref
    }
    fn dataset_incarnation(&self) -> usize {
        self.base.dataset_incarnation()
    }
    fn dataset_generation(&self) -> u64 {
        self.base.dataset_generation()
    }
    fn effective_state_generation(&self) -> u64 {
        self.base.effective_state_generation()
    }
    fn graph_generations(&self) -> &BTreeMap<String, u64> {
        self.base.graph_generations()
    }
    fn authority_mode(&self) -> AuthorityMode {
        self.base.authority_mode()
    }
    fn cursor(&self) -> u64 {
        self.cursor
    }
    fn active_epoch(&self) -> u64 {
        self.base.active_epoch()
    }
    fn visit_merged_quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
        include_open_facts: bool,
        visitor: &mut dyn FnMut(&Quad) -> bool,
    ) {
        let mut stopped = false;
        self.base
            .visit_merged_quads(s, p, o, include_open_facts, &mut |q| {
                self.is_del(&q.s, &q.p, &q.o) || self.is_add(&q.s, &q.p, &q.o) || {
                    stopped = !visitor(q);
                    !stopped
                }
            });
        for q in self.adds.iter().take_while(|_| !stopped) {
            if quad_matches(q, s, p, o) && !visitor(q) {
                return;
            }
        }
    }
    fn visit_open_facts(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.base
            .visit_open_facts(&mut |q| self.is_del(&q.s, &q.p, &q.o) || visitor(q));
    }
    fn visit_open_slots(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        self.base.visit_open_slots(visitor);
    }
    fn visit_delta_adds(&self, visitor: &mut dyn FnMut(&Quad) -> bool) {
        let mut stopped = false;
        self.base.visit_delta_adds(&mut |q| {
            self.is_del(&q.s, &q.p, &q.o) || {
                stopped = !visitor(q);
                !stopped
            }
        });
        for q in self.adds.iter().take_while(|_| !stopped) {
            if !visitor(q) {
                return;
            }
        }
    }
    fn contains_triple(&self, s: &Term, p: &NamedNode, o: &Term, include_open_facts: bool) -> bool {
        self.is_add(s, p, o)
            || (!self.is_del(s, p, o) && self.base.contains_triple(s, p, o, include_open_facts))
    }
}
