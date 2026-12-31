//! OWL RL/RDFS/EL 紧凑整数 `IdFactStore` 与 CoW `HotIdFacts`（Issue #152 `T-08`, `T-09`）
//!
//! 职责边界：
//! - 将 `Term` 全量双射驻留为 32-bit `u32` ID（`0` 保留为默认图 / 未绑定槽哨兵 `NONE_ID`）；
//! - 四元组压缩为 16-byte `IdQuad { g, s, p, o }` (`Copy + Eq + Hash`)，消除 `FactStore` 四份堆克隆；
//! - 为 `Literal` 节点惰性缓存规范值与数据类型元信息，`dt-eq` / `dt-diff` / `LiteralType` 一次解析多次复用；
//! - 提供不可变 CoW `HotIdFacts` 全图宇宙快照（default + named graphs），多操作事务失败不污染已提交快照。

use crate::engine::literal_value::{canonical_value, is_well_typed, values_equal, CanonicalValue};
use crate::provenance::{Derivation, DerivationLog};
use crate::rule::{vocab, LiteralCheck};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub(crate) const NONE_ID: u32 = 0;

/// 16-byte 紧凑四元组（`g == 0` 恒代表默认图 `None`）
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct IdQuad {
    pub g: u32,
    pub s: u32,
    pub p: u32,
    pub o: u32,
}

#[derive(Clone, Debug)]
struct LitCacheMeta {
    supported_dt_id: Option<u32>,
    well_typed: bool,
    canonical: Option<CanonicalValue>,
}

#[derive(Clone, Debug)]
struct OwlTermSlot {
    term: Term,
    is_literal: bool,
    is_named_node: bool,
    lit_meta: Option<LitCacheMeta>,
}

/// 词项 <-> `u32` 双射驻留器（ID 从 `1` 起分配；`0` 恒为 `NONE_ID`）
#[derive(Clone, Debug)]
pub struct OwlTermInterner {
    slots: Vec<OwlTermSlot>,
    term_to_id: HashMap<Term, u32>,
    term_bytes: usize,
    pub(crate) rdf_type_id: u32,
    pub(crate) owl_nothing_id: u32,
    pub(crate) rdf_first_id: u32,
    pub(crate) rdf_rest_id: u32,
    pub(crate) rdf_nil_id: u32,
}

impl Default for OwlTermInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl OwlTermInterner {
    pub fn new() -> Self {
        let mut me = Self {
            slots: Vec::with_capacity(64),
            term_to_id: HashMap::with_capacity(64),
            term_bytes: 0,
            rdf_type_id: NONE_ID,
            owl_nothing_id: NONE_ID,
            rdf_first_id: NONE_ID,
            rdf_rest_id: NONE_ID,
            rdf_nil_id: NONE_ID,
        };
        me.rdf_type_id = me.intern_named(&vocab::nn(vocab::RDF_TYPE));
        me.owl_nothing_id = me.intern_named(&vocab::nn(vocab::OWL_NOTHING));
        me.rdf_first_id = me.intern_named(&vocab::nn(vocab::RDF_FIRST));
        me.rdf_rest_id = me.intern_named(&vocab::nn(vocab::RDF_REST));
        me.rdf_nil_id = me.intern_named(&vocab::nn(vocab::RDF_NIL));
        me
    }

    pub fn intern_term(&mut self, term: &Term) -> u32 {
        if let Some(&id) = self.term_to_id.get(term) {
            return id;
        }
        let id = (self.slots.len() as u32) + 1;
        let approx = estimate_term_bytes(term);
        self.term_bytes = self.term_bytes.saturating_add(approx);
        self.slots.push(OwlTermSlot {
            term: term.clone(),
            is_literal: matches!(term, Term::Literal(_)),
            is_named_node: matches!(term, Term::NamedNode(_)),
            lit_meta: None,
        });
        self.term_to_id.insert(term.clone(), id);
        id
    }

    pub fn intern_named(&mut self, nn: &NamedNode) -> u32 {
        let term = Term::NamedNode(nn.clone());
        self.intern_term(&term)
    }

    pub fn intern_quad(&mut self, q: &Quad) -> IdQuad {
        let g = match &q.g {
            Some(ng) => self.intern_named(ng),
            None => NONE_ID,
        };
        let s = self.intern_term(&q.s);
        let p = self.intern_named(&q.p);
        let o = self.intern_term(&q.o);
        IdQuad { g, s, p, o }
    }

    pub fn try_lookup_term(&self, term: &Term) -> Option<u32> {
        self.term_to_id.get(term).copied()
    }

    pub fn try_lookup_named(&self, nn: &NamedNode) -> Option<u32> {
        // 先查找已驻留映射，无堆开销仅在构造临时 Term 时触发
        self.term_to_id.get(&Term::NamedNode(nn.clone())).copied()
    }

    pub fn try_lookup_quad(&self, q: &Quad) -> Option<IdQuad> {
        let g = match &q.g {
            Some(ng) => self.try_lookup_named(ng)?,
            None => NONE_ID,
        };
        let s = self.try_lookup_term(&q.s)?;
        let p = self.try_lookup_named(&q.p)?;
        let o = self.try_lookup_term(&q.o)?;
        Some(IdQuad { g, s, p, o })
    }

    #[inline]
    pub fn term(&self, id: u32) -> &Term {
        debug_assert!(id != NONE_ID);
        &self.slots[(id - 1) as usize].term
    }

    #[inline]
    pub fn named_node(&self, id: u32) -> &NamedNode {
        match self.term(id) {
            Term::NamedNode(nn) => nn,
            _ => unreachable!("predicate/graph id must refer to NamedNode"),
        }
    }

    pub fn quad(&self, iq: IdQuad) -> Quad {
        Quad {
            g: (iq.g != NONE_ID).then(|| self.named_node(iq.g).clone()),
            s: self.term(iq.s).clone(),
            p: self.named_node(iq.p).clone(),
            o: self.term(iq.o).clone(),
        }
    }

    #[inline]
    pub fn is_literal(&self, id: u32) -> bool {
        id != NONE_ID && self.slots[(id - 1) as usize].is_literal
    }

    #[inline]
    pub fn is_named_node(&self, id: u32) -> bool {
        id != NONE_ID && self.slots[(id - 1) as usize].is_named_node
    }

    pub(crate) fn eval_literal_type(&mut self, lit_id: u32, check: LiteralCheck) -> Option<u32> {
        self.ensure_lit_meta(lit_id);
        let meta = self.slots[(lit_id - 1) as usize].lit_meta.as_ref()?;
        let dt_id = meta.supported_dt_id?;
        let ok = match check {
            LiteralCheck::WellTyped => meta.well_typed,
            LiteralCheck::IllTyped => !meta.well_typed,
        };
        ok.then_some(dt_id)
    }

    pub(crate) fn eval_same_diff(&mut self, a_id: u32, b_id: u32, expect_equal: bool) -> bool {
        if !self.is_literal(a_id) || !self.is_literal(b_id) {
            return false;
        }
        self.ensure_lit_meta(a_id);
        self.ensure_lit_meta(b_id);
        let ca = self.slots[(a_id - 1) as usize]
            .lit_meta
            .as_ref()
            .and_then(|m| m.canonical.as_ref());
        let cb = self.slots[(b_id - 1) as usize]
            .lit_meta
            .as_ref()
            .and_then(|m| m.canonical.as_ref());
        match (ca, cb) {
            (Some(x), Some(y)) => values_equal(x, y) == expect_equal,
            _ => false,
        }
    }

    fn ensure_lit_meta(&mut self, id: u32) {
        if id == NONE_ID || self.slots[(id - 1) as usize].lit_meta.is_some() {
            return;
        }
        let lit_opt: Option<Literal> = match &self.slots[(id - 1) as usize].term {
            Term::Literal(l) => Some(l.clone()),
            _ => None,
        };
        let meta = match lit_opt {
            None => LitCacheMeta {
                supported_dt_id: None,
                well_typed: false,
                canonical: None,
            },
            Some(ref l) => {
                let dt_str: Option<String> = match (&l.datatype, &l.lang) {
                    (Some(d), _) => Some(d.0.clone()),
                    (None, Some(_)) => {
                        Some("http://www.w3.org/1999/02/22-rdf-syntax-ns#langString".to_string())
                    }
                    (None, None) => None,
                };
                let supported_dt_id = dt_str.as_deref().and_then(|dt| {
                    vocab::SUPPORTED_DATATYPES
                        .contains(&dt)
                        .then(|| self.intern_named(&vocab::nn(dt)))
                });
                let well_typed = is_well_typed(l);
                let canonical = canonical_value(l);
                LitCacheMeta {
                    supported_dt_id,
                    well_typed,
                    canonical,
                }
            }
        };
        self.slots[(id - 1) as usize].lit_meta = Some(meta);
    }

    pub fn estimated_bytes(&self) -> usize {
        self.term_bytes
            .saturating_add(self.slots.len() * std::mem::size_of::<OwlTermSlot>())
            .saturating_add(self.term_to_id.len() * 64)
    }
}

fn estimate_term_bytes(t: &Term) -> usize {
    match t {
        Term::NamedNode(n) => 32 + n.0.len(),
        Term::BlankNode(b) => 32 + b.len(),
        Term::Literal(l) => {
            48 + l.lexical.len()
                + l.datatype.as_ref().map_or(0, |d| d.0.len())
                + l.lang.as_ref().map_or(0, |s| s.len())
                + l.dir.as_ref().map_or(0, |d| d.as_str().len())
        }
        Term::Triple(_) => 128,
    }
}

/// 紧凑整数事实库（全索引仅存 16-byte `IdQuad`）
#[derive(Clone, Debug)]
pub struct IdFactStore {
    pub(crate) all: HashSet<IdQuad>,
    pub(crate) ordered: Vec<IdQuad>,
    pub(crate) by_pred: HashMap<u32, Vec<IdQuad>>,
    pub(crate) by_pred_s: HashMap<(u32, u32), Vec<IdQuad>>,
    pub(crate) by_pred_o: HashMap<(u32, u32), Vec<IdQuad>>,
    pub(crate) by_s: HashMap<u32, Vec<IdQuad>>,
    pub(crate) by_o: HashMap<u32, Vec<IdQuad>>,
    pub(crate) lit_objs: Vec<IdQuad>,
    /// 所有写入均通过 `insert_with_lit` 分类时为 true；任一盲写 `insert` 会将其置 false 并回退全扫描
    pub(crate) lit_complete: bool,
}

impl Default for IdFactStore {
    fn default() -> Self {
        Self {
            all: HashSet::new(),
            ordered: Vec::new(),
            by_pred: HashMap::new(),
            by_pred_s: HashMap::new(),
            by_pred_o: HashMap::new(),
            by_s: HashMap::new(),
            by_o: HashMap::new(),
            lit_objs: Vec::new(),
            lit_complete: true,
        }
    }
}

impl FromIterator<IdQuad> for IdFactStore {
    fn from_iter<T: IntoIterator<Item = IdQuad>>(iter: T) -> Self {
        let mut store = Self::default();
        for iq in iter {
            store.insert(iq);
        }
        store
    }
}

impl IdFactStore {
    fn insert_inner(&mut self, iq: IdQuad, is_lit_obj: bool) -> bool {
        if self.all.insert(iq) {
            self.ordered.push(iq);
            self.by_pred.entry(iq.p).or_default().push(iq);
            self.by_pred_s.entry((iq.p, iq.s)).or_default().push(iq);
            self.by_pred_o.entry((iq.p, iq.o)).or_default().push(iq);
            self.by_s.entry(iq.s).or_default().push(iq);
            self.by_o.entry(iq.o).or_default().push(iq);
            if is_lit_obj {
                self.lit_objs.push(iq);
            }
            true
        } else {
            false
        }
    }

    pub fn insert(&mut self, iq: IdQuad) -> bool {
        self.lit_complete = false;
        self.insert_inner(iq, false)
    }

    pub fn insert_with_lit(&mut self, iq: IdQuad, is_lit_obj: bool) -> bool {
        self.insert_inner(iq, is_lit_obj)
    }

    #[inline]
    pub fn contains(&self, iq: &IdQuad) -> bool {
        self.all.contains(iq)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.all.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    #[inline]
    pub fn as_slice(&self) -> &[IdQuad] {
        &self.ordered
    }

    pub fn estimated_bytes(&self) -> usize {
        // ordered + all + 5 组桶（16B/项 + 桶开销估算） + lit_objs
        self.ordered.len().saturating_mul(128)
            + self.lit_objs.len().saturating_mul(16)
            + (self.by_pred.len()
                + self.by_pred_s.len()
                + self.by_pred_o.len()
                + self.by_s.len()
                + self.by_o.len())
            .saturating_mul(32)
    }
}

/// 分层 CoW 整数事实库：`Arc<IdFactStore>`（只读基线）+ `overlay: IdFactStore`（严格与基线不相交）
#[derive(Clone, Debug, Default)]
pub struct LayeredIdFactStore {
    pub(crate) base: Arc<IdFactStore>,
    pub(crate) overlay: IdFactStore,
}

impl LayeredIdFactStore {
    pub fn from_base(store: IdFactStore) -> Self {
        Self {
            base: Arc::new(store),
            overlay: IdFactStore::default(),
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.base.len() + self.overlay.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.base.is_empty() && self.overlay.is_empty()
    }

    #[inline]
    pub fn contains(&self, iq: &IdQuad) -> bool {
        self.base.contains(iq) || self.overlay.contains(iq)
    }

    #[inline]
    pub(crate) fn has_pred(&self, p: u32) -> bool {
        self.base.by_pred.contains_key(&p) || self.overlay.by_pred.contains_key(&p)
    }

    #[inline]
    pub fn insert_with_lit(&mut self, iq: IdQuad, is_lit_obj: bool) -> bool {
        if self.base.contains(&iq) {
            false
        } else {
            self.overlay.insert_with_lit(iq, is_lit_obj)
        }
    }

    pub fn maybe_compact(&mut self) {
        let ov_len = self.overlay.len();
        if ov_len == 0 {
            return;
        }
        let should_compact =
            (ov_len >= 1024 && ov_len.saturating_mul(8) >= self.base.len()) || ov_len >= 4096;
        if !should_compact {
            return;
        }
        if self.base.is_empty() {
            let promoted = std::mem::take(&mut self.overlay);
            self.base = Arc::new(promoted);
            return;
        }
        let mut merged = (*self.base).clone();
        if merged.lit_complete && self.overlay.lit_complete {
            let ov_lits: HashSet<IdQuad> = self.overlay.lit_objs.iter().copied().collect();
            for &iq in self.overlay.as_slice() {
                merged.insert_with_lit(iq, ov_lits.contains(&iq));
            }
        } else {
            for &iq in self.overlay.as_slice() {
                merged.insert(iq);
            }
        }
        self.base = Arc::new(merged);
        self.overlay = IdFactStore::default();
    }

    pub fn estimated_bytes(&self) -> usize {
        self.base
            .estimated_bytes()
            .saturating_add(self.overlay.estimated_bytes())
    }

    pub fn iter_all(&self) -> impl Iterator<Item = IdQuad> + '_ {
        self.base
            .as_slice()
            .iter()
            .chain(self.overlay.as_slice().iter())
            .copied()
    }

    pub fn iter_by_pred(&self, p: u32) -> impl Iterator<Item = &IdQuad> + '_ {
        let a = self.base.by_pred.get(&p).map_or(&[][..], Vec::as_slice);
        let b = self.overlay.by_pred.get(&p).map_or(&[][..], Vec::as_slice);
        a.iter().chain(b.iter())
    }

    pub fn iter_by_pred_s(&self, p: u32, s: u32) -> impl Iterator<Item = &IdQuad> + '_ {
        let a = self
            .base
            .by_pred_s
            .get(&(p, s))
            .map_or(&[][..], Vec::as_slice);
        let b = self
            .overlay
            .by_pred_s
            .get(&(p, s))
            .map_or(&[][..], Vec::as_slice);
        a.iter().chain(b.iter())
    }

    pub fn iter_by_pred_o(&self, p: u32, o: u32) -> impl Iterator<Item = &IdQuad> + '_ {
        let a = self
            .base
            .by_pred_o
            .get(&(p, o))
            .map_or(&[][..], Vec::as_slice);
        let b = self
            .overlay
            .by_pred_o
            .get(&(p, o))
            .map_or(&[][..], Vec::as_slice);
        a.iter().chain(b.iter())
    }
}

/// 整数空间的推理证明日志（关闭态 `max_records == 0` 零分配）
#[derive(Clone, Default, Debug)]
pub(crate) struct IdDerivationLog {
    seen: HashSet<IdQuad>,
    records: Vec<(IdQuad, &'static str, Vec<IdQuad>)>,
    pub truncated: bool,
}

impl IdDerivationLog {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record(
        &mut self,
        q: IdQuad,
        rule: &'static str,
        premises: Vec<IdQuad>,
        max_records: u64,
    ) {
        if max_records == 0 {
            return;
        }
        if self.records.len() as u64 >= max_records {
            self.truncated = true;
            return;
        }
        if self.seen.insert(q) {
            self.records.push((q, rule, premises));
        }
    }

    pub(crate) fn into_derivation_log(self, interner: &OwlTermInterner) -> DerivationLog {
        let mut out = DerivationLog::new();
        out.truncated = self.truncated;
        let max_records = (self.records.len() as u64).max(1);
        for (iq, rule, prems) in self.records {
            let quad = interner.quad(iq);
            let prem_quads: Vec<Quad> = prems.into_iter().map(|p| interner.quad(p)).collect();
            out.record(quad, rule, prem_quads, max_records);
        }
        out
    }

    pub(crate) fn into_map(self, interner: &OwlTermInterner) -> HashMap<Quad, Derivation> {
        self.into_derivation_log(interner).into_map()
    }
}

/// 不可变 CoW 全图提交宇宙快照（同时跟踪默认图与全部命名图）
#[derive(Clone, Debug, Default)]
pub struct HotIdFacts {
    pub(crate) store: LayeredIdFactStore,
    pub(crate) interner: OwlTermInterner,
}

impl HotIdFacts {
    pub fn from_quads(quads: &[Quad]) -> Arc<Self> {
        let mut interner = OwlTermInterner::new();
        let mut store = IdFactStore::default();
        for q in quads {
            let iq = interner.intern_quad(q);
            store.insert_with_lit(iq, interner.is_literal(iq.o));
        }
        Arc::new(Self {
            store: LayeredIdFactStore::from_base(store),
            interner,
        })
    }

    #[allow(dead_code)]
    pub(crate) fn from_parts(store: IdFactStore, interner: OwlTermInterner) -> Arc<Self> {
        Self::from_layered(LayeredIdFactStore::from_base(store), interner)
    }

    pub(crate) fn from_layered(store: LayeredIdFactStore, interner: OwlTermInterner) -> Arc<Self> {
        Arc::new(Self { store, interner })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.store.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.store.is_empty()
    }

    pub fn estimated_bytes(&self) -> usize {
        self.store
            .estimated_bytes()
            .saturating_add(self.interner.estimated_bytes())
    }

    pub fn contains(&self, q: &Quad) -> bool {
        self.interner
            .try_lookup_quad(q)
            .is_some_and(|iq| self.store.contains(&iq))
    }

    /// 不可变 CoW：先应用 `del` 再应用 `ins`，返回新快照而不改变 `&self`
    pub fn with_delta(&self, del: &[Quad], ins: &[Quad]) -> Arc<Self> {
        self.with_tx_sequence(del, ins, &[], &[])
    }

    /// 严格按事务写顺序更新：user_del -> user_ins -> derived_del -> derived_ins
    pub(crate) fn with_tx_sequence(
        &self,
        user_del: &[Quad],
        user_ins: &[Quad],
        derived_del: &[Quad],
        derived_ins: &[Quad],
    ) -> Arc<Self> {
        if user_del.is_empty()
            && user_ins.is_empty()
            && derived_del.is_empty()
            && derived_ins.is_empty()
        {
            return Arc::new(self.clone());
        }
        let mut interner = self.interner.clone();
        // Fast path: 仅插入且无任何删除时直接 O(1) 克隆基线 Arc + 增量追加至 overlay
        if user_del.is_empty() && derived_del.is_empty() {
            let mut store = self.store.clone();
            for q in user_ins.iter().chain(derived_ins.iter()) {
                let iq = interner.intern_quad(q);
                store.insert_with_lit(iq, interner.is_literal(iq.o));
            }
            store.maybe_compact();
            return Arc::new(Self { store, interner });
        }
        // 含删除：精确在集合语义上依序执行 4 阶段，保持与 tx 操作逐字一致
        let mut live: HashSet<IdQuad> = HashSet::with_capacity(self.store.len());
        live.extend(self.store.iter_all());
        for q in user_del {
            if let Some(iq) = interner.try_lookup_quad(q) {
                live.remove(&iq);
            }
        }
        let mut ordered_tail: Vec<IdQuad> = Vec::with_capacity(user_ins.len() + derived_ins.len());
        for q in user_ins {
            let iq = interner.intern_quad(q);
            if live.insert(iq) {
                ordered_tail.push(iq);
            }
        }
        for q in derived_del {
            if let Some(iq) = interner.try_lookup_quad(q) {
                live.remove(&iq);
            }
        }
        for q in derived_ins {
            let iq = interner.intern_quad(q);
            if live.insert(iq) {
                ordered_tail.push(iq);
            }
        }
        let mut store = IdFactStore::default();
        for iq in self.store.iter_all() {
            if live.contains(&iq) {
                store.insert_with_lit(iq, interner.is_literal(iq.o));
            }
        }
        for iq in ordered_tail {
            if live.contains(&iq) {
                store.insert_with_lit(iq, interner.is_literal(iq.o));
            }
        }
        Arc::new(Self {
            store: LayeredIdFactStore::from_base(store),
            interner,
        })
    }
}
