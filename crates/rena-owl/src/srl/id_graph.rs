//! SRL 1.2 紧凑整数内核存储、词项驻留与栈上槽位绑定（Issue #152 `T-01`, `T-02`）

use rena_rdf::dict::{is_dict_term_id, term_id_type};
use rena_rdf::encoded::TAG_TRIPLE_TERM;
use rena_rdf::term::{NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{Graph, ResolvedTermId, StorageError};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::eval::{Solution, SrlGraph, SrlTriple};
use crate::error::ReasonerError;

/// 请求或单增量会话周期内的紧凑 32-bit 词项标识
pub type SrlId = u32;

/// 未绑定槽位哨兵值
pub const UNBOUND_ID: SrlId = u32::MAX;

#[derive(Clone, Debug)]
enum TermSlot {
    NativeLazy { nid: u64, decoded: Option<Term> },
    Decoded { term: Term, nid: Option<u64> },
}

/// 词项 <-> NodeId <-> SrlId(u32) 单射维护器（H5 Fail-Closed）
#[derive(Clone, Debug, Default)]
pub struct SrlTermInterner {
    slots: Vec<TermSlot>,
    native_to_local: HashMap<u64, SrlId>,
    term_to_local: HashMap<Term, SrlId>,
    p_ord_to_local: HashMap<u32, SrlId>,
}

impl SrlTermInterner {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[inline]
    pub fn native_id(&self, id: SrlId) -> Option<u64> {
        match self.slots.get(id as usize)? {
            TermSlot::NativeLazy { nid, .. } => Some(*nid),
            TermSlot::Decoded { nid, .. } => *nid,
        }
    }

    #[inline]
    pub fn is_possible_triple_term(&self, id: SrlId) -> bool {
        match self.slots.get(id as usize) {
            Some(TermSlot::NativeLazy {
                decoded: Some(t), ..
            })
            | Some(TermSlot::Decoded { term: t, .. }) => matches!(t, Term::Triple(_)),
            Some(TermSlot::NativeLazy { nid, decoded: None }) => {
                is_dict_term_id(*nid) && term_id_type(*nid) == TAG_TRIPLE_TERM
            }
            None => false,
        }
    }

    #[inline]
    pub fn intern_native(&mut self, nid: u64) -> SrlId {
        if let Some(&id) = self.native_to_local.get(&nid) {
            return id;
        }
        let id = self.slots.len() as SrlId;
        self.slots.push(TermSlot::NativeLazy { nid, decoded: None });
        self.native_to_local.insert(nid, id);
        id
    }

    pub fn intern_native_pred(
        &mut self,
        p_ord: u32,
        graph: &dyn Graph,
    ) -> Result<SrlId, ReasonerError> {
        if let Some(&id) = self.p_ord_to_local.get(&p_ord) {
            return Ok(id);
        }
        let res = graph.pred_ord_to_term_id(p_ord);
        if let Some(e) = graph.take_scan_error() {
            return Err(ReasonerError::Storage(e.to_string()));
        }
        let nid = match res {
            Ok(Some(nid)) => nid,
            Ok(None) => {
                return Err(ReasonerError::Storage(
                    StorageError::Corruption(format!("SRL 原生谓词 ordinal={p_ord} 解析为空"))
                        .to_string(),
                ));
            }
            Err(e) => return Err(ReasonerError::Storage(e.to_string())),
        };
        let id = self.intern_native(nid);
        self.p_ord_to_local.insert(p_ord, id);
        Ok(id)
    }

    /// 驻留完整 RDF Term；若提供了原生图视口，必须先经 `resolve_term_id` 与磁盘 NodeId 对齐，
    /// 并严格复核 `take_scan_error()`（H5 Fail-Closed）
    pub fn intern_term(
        &mut self,
        term: &Term,
        graph: Option<&dyn Graph>,
    ) -> Result<SrlId, ReasonerError> {
        if let Some(&id) = self.term_to_local.get(term) {
            return Ok(id);
        }
        let mut aligned_nid = None;
        if let Some(g) = graph {
            if g.supports_native_term_ids() {
                let res = g.resolve_term_id(term);
                if let Some(e) = g.take_scan_error() {
                    return Err(ReasonerError::Storage(e.to_string()));
                }
                if let ResolvedTermId::Found(nid) = res {
                    aligned_nid = Some(nid);
                    if let Some(&existing_id) = self.native_to_local.get(&nid) {
                        if let TermSlot::NativeLazy { decoded, .. } =
                            &mut self.slots[existing_id as usize]
                        {
                            if decoded.is_none() {
                                *decoded = Some(term.clone());
                            }
                        }
                        self.term_to_local.insert(term.clone(), existing_id);
                        return Ok(existing_id);
                    }
                }
            }
        }
        let id = self.slots.len() as SrlId;
        self.slots.push(TermSlot::Decoded {
            term: term.clone(),
            nid: aligned_nid,
        });
        self.term_to_local.insert(term.clone(), id);
        if let Some(nid) = aligned_nid {
            self.native_to_local.insert(nid, id);
        }
        Ok(id)
    }

    /// 非破坏只读查找已有图节点：用于 GROUND 模式判定无须污染 slots 表
    pub fn try_lookup_term(
        &mut self,
        term: &Term,
        graph: Option<&dyn Graph>,
    ) -> Result<Option<SrlId>, ReasonerError> {
        if let Some(&id) = self.term_to_local.get(term) {
            return Ok(Some(id));
        }
        if let Some(g) = graph {
            if g.supports_native_term_ids() {
                let res = g.resolve_term_id(term);
                if let Some(e) = g.take_scan_error() {
                    return Err(ReasonerError::Storage(e.to_string()));
                }
                if let ResolvedTermId::Found(nid) = res {
                    if let Some(&existing_id) = self.native_to_local.get(&nid) {
                        if let TermSlot::NativeLazy { decoded, .. } =
                            &mut self.slots[existing_id as usize]
                        {
                            if decoded.is_none() {
                                *decoded = Some(term.clone());
                            }
                        }
                        self.term_to_local.insert(term.clone(), existing_id);
                        return Ok(Some(existing_id));
                    }
                }
            }
        }
        Ok(None)
    }

    /// 懒解码并借用 `Term`（首次冷解码同时反填 `term_to_local` 并严守 H5 错误检查）
    pub fn resolve_term(
        &mut self,
        id: SrlId,
        graph: Option<&dyn Graph>,
    ) -> Result<&Term, ReasonerError> {
        let need_decode = match self.slots.get(id as usize) {
            Some(TermSlot::NativeLazy { nid, decoded: None }) => Some(*nid),
            Some(_) => None,
            None => {
                return Err(ReasonerError::Storage(
                    StorageError::Corruption(format!("SRL 越界词项 id={id}")).to_string(),
                ));
            }
        };
        if let Some(nid) = need_decode {
            let g = graph.ok_or_else(|| {
                ReasonerError::Storage(
                    StorageError::Corruption(format!("缺少图句柄以解码原生 NodeId={nid:#x}"))
                        .to_string(),
                )
            })?;
            let decoded_res = g.decode_term_id(nid);
            if let Some(e) = g.take_scan_error() {
                return Err(ReasonerError::Storage(e.to_string()));
            }
            let term = match decoded_res {
                Ok(Some(t)) => t,
                Ok(None) => {
                    return Err(ReasonerError::Storage(
                        StorageError::Corruption(format!("SRL 原生 NodeId={nid:#x} 解码为空"))
                            .to_string(),
                    ));
                }
                Err(e) => return Err(ReasonerError::Storage(e.to_string())),
            };
            self.term_to_local.entry(term.clone()).or_insert(id);
            if let TermSlot::NativeLazy { decoded, .. } = &mut self.slots[id as usize] {
                *decoded = Some(term);
            }
        }
        match &self.slots[id as usize] {
            TermSlot::NativeLazy {
                decoded: Some(t), ..
            }
            | TermSlot::Decoded { term: t, .. } => Ok(t),
            TermSlot::NativeLazy { decoded: None, .. } => unreachable!("刚完成解码"),
        }
    }

    pub fn clone_term(
        &mut self,
        id: SrlId,
        graph: Option<&dyn Graph>,
    ) -> Result<Term, ReasonerError> {
        Ok(self.resolve_term(id, graph)?.clone())
    }

    pub fn resolve_pred(
        &mut self,
        id: SrlId,
        graph: Option<&dyn Graph>,
    ) -> Result<NamedNode, ReasonerError> {
        match self.resolve_term(id, graph)? {
            Term::NamedNode(nn) => Ok(nn.clone()),
            _ => Err(ReasonerError::Unsupported(
                "SRL 三元组谓词位期望 NamedNode".into(),
            )),
        }
    }

    pub fn resolve_triple(
        &mut self,
        t: IdTriple,
        graph: Option<&dyn Graph>,
    ) -> Result<SrlTriple, ReasonerError> {
        let s = self.clone_term(t.s, graph)?;
        let p = self.resolve_pred(t.p, graph)?;
        let o = self.clone_term(t.o, graph)?;
        Ok((s, p, o))
    }

    /// 构造标准化的 RDF 1.2 TripleTerm 并与既有磁盘 ID 对齐
    pub fn intern_triple_term(
        &mut self,
        s: SrlId,
        p: SrlId,
        o: SrlId,
        graph: Option<&dyn Graph>,
    ) -> Result<SrlId, ReasonerError> {
        let st = self.clone_term(s, graph)?;
        let pn = self.resolve_pred(p, graph)?;
        let ot = self.clone_term(o, graph)?;
        let term = Term::Triple(Arc::new(TripleTerm::new(st, pn, ot)));
        self.intern_term(&term, graph)
    }
}

/// 12 字节紧凑三元组
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct IdTriple {
    pub s: SrlId,
    pub p: SrlId,
    pub o: SrlId,
}

pub enum IdBucket<'a> {
    Empty,
    Single(u32),
    Indices(&'a [u32]),
    All,
}

/// 单表统一图存储：
/// - 单次只读评价中：`triples[0..base_len]` 严格对应 G0，`[base_len..]` 为 DATA + 派生；
/// - 长期 `SrlIncrementalSession` 开启显式 `is_alive`/`is_ground` 掩码，兼顾逻辑撤回与后增基图对齐。
#[derive(Clone, Debug, Default)]
pub struct SrlIdGraph {
    base_len: usize,
    triples: Vec<IdTriple>,
    dedup: HashMap<IdTriple, u32>,
    is_alive: Option<Vec<bool>>,
    is_ground: Option<Vec<bool>>,
    by_pred: HashMap<SrlId, Vec<u32>>,
    by_pred_subj: HashMap<(SrlId, SrlId), Vec<u32>>,
    by_pred_obj: HashMap<(SrlId, SrlId), Vec<u32>>,
    by_subj_lazy: Option<HashMap<SrlId, Vec<u32>>>,
    by_obj_lazy: Option<HashMap<SrlId, Vec<u32>>>,
    live_ground_count: usize,
    live_derived_count: usize,
}

impl SrlIdGraph {
    pub fn new(enable_incremental_masks: bool) -> Self {
        Self {
            base_len: 0,
            triples: Vec::new(),
            dedup: HashMap::new(),
            is_alive: enable_incremental_masks.then(Vec::new),
            is_ground: enable_incremental_masks.then(Vec::new),
            by_pred: HashMap::new(),
            by_pred_subj: HashMap::new(),
            by_pred_obj: HashMap::new(),
            by_subj_lazy: None,
            by_obj_lazy: None,
            live_ground_count: 0,
            live_derived_count: 0,
        }
    }

    pub fn reserve_hint(&mut self, additional: usize) {
        self.triples.reserve(additional);
        self.dedup.reserve(additional);
        if let Some(a) = &mut self.is_alive {
            a.reserve(additional);
        }
        if let Some(g) = &mut self.is_ground {
            g.reserve(additional);
        }
    }

    pub fn base_len(&self) -> usize {
        self.base_len
    }

    pub fn total_slots(&self) -> usize {
        self.triples.len()
    }

    pub fn live_total_len(&self) -> usize {
        if self.is_alive.is_some() {
            self.live_ground_count + self.live_derived_count
        } else {
            self.triples.len()
        }
    }

    pub fn live_ground_len(&self) -> usize {
        if self.is_ground.is_some() {
            self.live_ground_count
        } else {
            self.base_len
        }
    }

    pub fn live_derived_len(&self) -> usize {
        if self.is_alive.is_some() {
            self.live_derived_count
        } else {
            self.triples.len().saturating_sub(self.base_len)
        }
    }

    /// 结束基准图加载并固定 `G0` 分区上界（单次只读模式下此后新插入均属 DATA/派生）
    pub fn seal_base(&mut self) {
        self.base_len = self.triples.len();
        if self.is_alive.is_none() {
            self.live_ground_count = self.base_len;
        }
    }

    #[inline]
    pub fn triple(&self, fact_idx: u32) -> IdTriple {
        self.triples[fact_idx as usize]
    }

    #[inline]
    pub fn is_alive_idx(&self, fact_idx: u32) -> bool {
        match &self.is_alive {
            None => true,
            Some(a) => a[fact_idx as usize],
        }
    }

    #[inline]
    pub fn is_ground_idx(&self, fact_idx: u32) -> bool {
        match &self.is_ground {
            None => (fact_idx as usize) < self.base_len,
            Some(g) => self.is_alive_idx(fact_idx) && g[fact_idx as usize],
        }
    }

    #[inline]
    pub fn is_derived_idx(&self, fact_idx: u32) -> bool {
        self.is_alive_idx(fact_idx) && !self.is_ground_idx(fact_idx)
    }

    #[inline]
    pub fn matches_view(&self, fact_idx: u32, ground_only: bool) -> bool {
        if ground_only {
            self.is_ground_idx(fact_idx)
        } else {
            self.is_alive_idx(fact_idx)
        }
    }

    #[inline]
    pub fn fact_idx_if_alive(&self, t: &IdTriple) -> Option<u32> {
        let &idx = self.dedup.get(t)?;
        self.is_alive_idx(idx).then_some(idx)
    }

    #[inline]
    pub fn contains_id(&self, t: &IdTriple, ground_only: bool) -> bool {
        let Some(&idx) = self.dedup.get(t) else {
            return false;
        };
        self.matches_view(idx, ground_only)
    }

    /// 插入记录并自动更新主/辅/按需索引；若三元组已在 `triples` 中则复活/返回既有下标 `(idx, became_alive)`
    pub fn insert_fact(&mut self, t: IdTriple, as_ground: bool) -> (u32, bool) {
        if let Some(&idx) = self.dedup.get(&t) {
            let ui = idx as usize;
            let Some(alive_vec) = &mut self.is_alive else {
                return (idx, false);
            };
            let ground_vec = self.is_ground.as_mut().expect("ground mask paired");
            let was_alive = alive_vec[ui];
            let was_ground = was_alive && ground_vec[ui];
            if !was_alive {
                alive_vec[ui] = true;
                ground_vec[ui] = as_ground;
                if as_ground {
                    self.live_ground_count += 1;
                } else {
                    self.live_derived_count += 1;
                }
                return (idx, true);
            }
            if as_ground && !was_ground {
                ground_vec[ui] = true;
                self.live_ground_count += 1;
                self.live_derived_count -= 1;
            }
            return (idx, false);
        }

        let idx = self.triples.len() as u32;
        self.triples.push(t);
        self.dedup.insert(t, idx);
        if let (Some(a), Some(g)) = (&mut self.is_alive, &mut self.is_ground) {
            a.push(true);
            g.push(as_ground);
            if as_ground {
                self.live_ground_count += 1;
            } else {
                self.live_derived_count += 1;
            }
        } else if !as_ground {
            self.live_derived_count += 1;
        }
        self.by_pred.entry(t.p).or_default().push(idx);
        self.by_pred_subj.entry((t.p, t.s)).or_default().push(idx);
        self.by_pred_obj.entry((t.p, t.o)).or_default().push(idx);
        if let Some(ref mut by_s) = self.by_subj_lazy {
            by_s.entry(t.s).or_default().push(idx);
        }
        if let Some(ref mut by_o) = self.by_obj_lazy {
            by_o.entry(t.o).or_default().push(idx);
        }
        (idx, true)
    }

    /// 增量维护：将存在事实标记为逻辑死节点
    pub fn deactivate_fact(&mut self, idx: u32) -> bool {
        let Some(alive_vec) = &mut self.is_alive else {
            return false;
        };
        let ui = idx as usize;
        if !alive_vec[ui] {
            return false;
        }
        let ground_vec = self.is_ground.as_mut().expect("ground mask paired");
        alive_vec[ui] = false;
        if ground_vec[ui] {
            ground_vec[ui] = false;
            self.live_ground_count -= 1;
        } else {
            self.live_derived_count -= 1;
        }
        true
    }

    /// 增量维护：将一条活派生转为基断言 (`gi -> G0`)
    pub fn promote_to_ground(&mut self, idx: u32) -> bool {
        let (Some(alive_vec), Some(ground_vec)) = (&self.is_alive, &mut self.is_ground) else {
            return false;
        };
        let ui = idx as usize;
        if !alive_vec[ui] || ground_vec[ui] {
            return false;
        }
        ground_vec[ui] = true;
        self.live_derived_count -= 1;
        self.live_ground_count += 1;
        true
    }

    /// 增量维护：删除基断言标志但保留（或待重推导验证）其存活状态
    pub fn demote_ground(&mut self, idx: u32) -> bool {
        let (Some(alive_vec), Some(ground_vec)) = (&self.is_alive, &mut self.is_ground) else {
            return false;
        };
        let ui = idx as usize;
        if !alive_vec[ui] || !ground_vec[ui] {
            return false;
        }
        ground_vec[ui] = false;
        self.live_ground_count -= 1;
        self.live_derived_count += 1;
        true
    }

    pub fn ensure_wildcard_indexes(&mut self) {
        if self.by_subj_lazy.is_none() {
            let mut by_s: HashMap<SrlId, Vec<u32>> = HashMap::new();
            for (idx, t) in self.triples.iter().enumerate() {
                by_s.entry(t.s).or_default().push(idx as u32);
            }
            self.by_subj_lazy = Some(by_s);
        }
        if self.by_obj_lazy.is_none() {
            let mut by_o: HashMap<SrlId, Vec<u32>> = HashMap::new();
            for (idx, t) in self.triples.iter().enumerate() {
                by_o.entry(t.o).or_default().push(idx as u32);
            }
            self.by_obj_lazy = Some(by_o);
        }
    }

    /// 当主/宾固定但谓词通配时，先确保 `by_subj_lazy`/`by_obj_lazy` 已按需构建
    pub fn prepare_for_wildcard_pred(&mut self, s: Option<SrlId>, o: Option<SrlId>) {
        if s.is_some() && self.by_subj_lazy.is_none() {
            let mut by_s: HashMap<SrlId, Vec<u32>> = HashMap::new();
            for (idx, t) in self.triples.iter().enumerate() {
                by_s.entry(t.s).or_default().push(idx as u32);
            }
            self.by_subj_lazy = Some(by_s);
        }
        if o.is_some() && self.by_obj_lazy.is_none() {
            let mut by_o: HashMap<SrlId, Vec<u32>> = HashMap::new();
            for (idx, t) in self.triples.iter().enumerate() {
                by_o.entry(t.o).or_default().push(idx as u32);
            }
            self.by_obj_lazy = Some(by_o);
        }
    }

    pub fn lookup_bucket(
        &self,
        s: Option<SrlId>,
        p: Option<SrlId>,
        o: Option<SrlId>,
        ground_only: bool,
    ) -> IdBucket<'_> {
        match (s, p, o) {
            (Some(sv), Some(pv), Some(ov)) => {
                let Some(&idx) = self.dedup.get(&IdTriple {
                    s: sv,
                    p: pv,
                    o: ov,
                }) else {
                    return IdBucket::Empty;
                };
                if self.matches_view(idx, ground_only) {
                    IdBucket::Single(idx)
                } else {
                    IdBucket::Empty
                }
            }
            (Some(sv), Some(pv), None) => self
                .by_pred_subj
                .get(&(pv, sv))
                .map_or(IdBucket::Empty, |v| IdBucket::Indices(v)),
            (None, Some(pv), Some(ov)) => self
                .by_pred_obj
                .get(&(pv, ov))
                .map_or(IdBucket::Empty, |v| IdBucket::Indices(v)),
            (None, Some(pv), None) => self
                .by_pred
                .get(&pv)
                .map_or(IdBucket::Empty, |v| IdBucket::Indices(v)),
            (Some(sv), None, Some(ov)) => match (&self.by_subj_lazy, &self.by_obj_lazy) {
                (Some(bs), Some(bo)) => match (bs.get(&sv), bo.get(&ov)) {
                    (Some(sb), Some(ob)) => {
                        IdBucket::Indices(if sb.len() <= ob.len() { sb } else { ob })
                    }
                    _ => IdBucket::Empty,
                },
                (Some(bs), None) => bs
                    .get(&sv)
                    .map_or(IdBucket::Empty, |v| IdBucket::Indices(v)),
                (None, Some(bo)) => bo
                    .get(&ov)
                    .map_or(IdBucket::Empty, |v| IdBucket::Indices(v)),
                (None, None) => {
                    if self.triples.is_empty() {
                        IdBucket::Empty
                    } else {
                        IdBucket::All
                    }
                }
            },
            (Some(sv), None, None) => self
                .by_subj_lazy
                .as_ref()
                .and_then(|bs| bs.get(&sv))
                .map_or_else(
                    || {
                        if self.by_subj_lazy.is_none() && !self.triples.is_empty() {
                            IdBucket::All
                        } else {
                            IdBucket::Empty
                        }
                    },
                    |v| IdBucket::Indices(v),
                ),
            (None, None, Some(ov)) => self
                .by_obj_lazy
                .as_ref()
                .and_then(|bo| bo.get(&ov))
                .map_or_else(
                    || {
                        if self.by_obj_lazy.is_none() && !self.triples.is_empty() {
                            IdBucket::All
                        } else {
                            IdBucket::Empty
                        }
                    },
                    |v| IdBucket::Indices(v),
                ),
            (None, None, None) => {
                if self.triples.is_empty() {
                    IdBucket::Empty
                } else {
                    IdBucket::All
                }
            }
        }
    }

    pub fn estimate_bucket(&self, s: Option<SrlId>, p: Option<SrlId>, o: Option<SrlId>) -> usize {
        match (s, p, o) {
            (Some(sv), Some(pv), Some(ov)) => usize::from(
                self.dedup
                    .get(&IdTriple {
                        s: sv,
                        p: pv,
                        o: ov,
                    })
                    .is_some_and(|&idx| self.is_alive_idx(idx)),
            ),
            (Some(sv), Some(pv), None) => self.by_pred_subj.get(&(pv, sv)).map_or(0, Vec::len),
            (None, Some(pv), Some(ov)) => self.by_pred_obj.get(&(pv, ov)).map_or(0, Vec::len),
            (None, Some(pv), None) => self.by_pred.get(&pv).map_or(0, Vec::len),
            (Some(sv), None, _) if self.by_subj_lazy.is_some() => self
                .by_subj_lazy
                .as_ref()
                .and_then(|m| m.get(&sv))
                .map_or(0, Vec::len),
            (None, None, Some(ov)) if self.by_obj_lazy.is_some() => self
                .by_obj_lazy
                .as_ref()
                .and_then(|m| m.get(&ov))
                .map_or(0, Vec::len),
            _ => self.live_total_len(),
        }
    }

    pub fn iter_derived_indices(&self) -> impl Iterator<Item = u32> + '_ {
        let start = if self.is_alive.is_some() {
            0
        } else {
            self.base_len
        };
        (start..self.triples.len()).filter_map(|i| {
            let idx = i as u32;
            self.is_derived_idx(idx).then_some(idx)
        })
    }

    pub fn materialize_derived(
        &self,
        interner: &mut SrlTermInterner,
        graph: Option<&dyn Graph>,
    ) -> Result<SrlGraph, ReasonerError> {
        let mut out = SrlGraph::default();
        for idx in self.iter_derived_indices() {
            let t = self.triples[idx as usize];
            let tr = interner.resolve_triple(t, graph)?;
            out.insert(tr);
        }
        Ok(out)
    }

    pub fn predicate_fact_counts(&self) -> &HashMap<SrlId, Vec<u32>> {
        &self.by_pred
    }
}

/// 规则内变量名 <-> 紧凑槽位映射
#[derive(Clone, Debug, Default)]
pub struct CompiledRuleVars {
    names: Vec<String>,
    is_internal: Vec<bool>,
    name_to_slot: HashMap<String, u16>,
}

impl CompiledRuleVars {
    pub fn intern_var(&mut self, name: &str) -> u16 {
        if let Some(&slot) = self.name_to_slot.get(name) {
            return slot;
        }
        let slot = self.names.len() as u16;
        let internal = name.starts_with("__srlb_") || name.starts_with("__srlf");
        self.names.push(name.to_string());
        self.is_internal.push(internal);
        self.name_to_slot.insert(name.to_string(), slot);
        slot
    }

    #[inline]
    pub fn get_slot(&self, name: &str) -> Option<u16> {
        self.name_to_slot.get(name).copied()
    }

    #[inline]
    pub fn num_vars(&self) -> usize {
        self.names.len()
    }

    #[inline]
    pub fn name(&self, slot: u16) -> &str {
        &self.names[slot as usize]
    }

    #[inline]
    pub fn is_internal(&self, slot: u16) -> bool {
        self.is_internal[slot as usize]
    }

    pub fn to_solution(
        &self,
        slots: &SmallSlots,
        interner: &mut SrlTermInterner,
        graph: Option<&dyn Graph>,
    ) -> Result<Solution, ReasonerError> {
        let mut sol = Solution::with_capacity(self.names.len());
        for i in 0..self.names.len() {
            let v = slots.get(i as u16);
            if v != UNBOUND_ID {
                let term = interner.clone_term(v, graph)?;
                sol.insert(self.names[i].clone(), term);
            }
        }
        Ok(sol)
    }
}

/// 8 槽内联 + 超长规则溢出表（零堆分配常规路径）
#[derive(Clone, Debug)]
pub struct SmallSlots {
    inline: [SrlId; 8],
    spill: Vec<SrlId>,
}

impl SmallSlots {
    pub fn with_len(num_vars: usize) -> Self {
        let spill_len = num_vars.saturating_sub(8);
        Self {
            inline: [UNBOUND_ID; 8],
            spill: if spill_len == 0 {
                Vec::new()
            } else {
                vec![UNBOUND_ID; spill_len]
            },
        }
    }

    #[inline]
    pub fn get(&self, slot: u16) -> SrlId {
        let idx = slot as usize;
        if idx < 8 {
            self.inline[idx]
        } else {
            self.spill.get(idx - 8).copied().unwrap_or(UNBOUND_ID)
        }
    }

    #[inline]
    pub fn set(&mut self, slot: u16, val: SrlId) {
        let idx = slot as usize;
        if idx < 8 {
            self.inline[idx] = val;
        } else {
            let sidx = idx - 8;
            if sidx >= self.spill.len() {
                self.spill.resize(sidx + 1, UNBOUND_ID);
            }
            self.spill[sidx] = val;
        }
    }

    pub fn ensure_len(&mut self, num_vars: usize) {
        let need_spill = num_vars.saturating_sub(8);
        if self.spill.len() < need_spill {
            self.spill.resize(need_spill, UNBOUND_ID);
        }
    }

    pub fn retained_keys(&self, vars: &CompiledRuleVars, keep_slots: &[u16]) -> Self {
        let mut out = Self::with_len(vars.num_vars());
        for &k in keep_slots {
            let v = self.get(k);
            if v != UNBOUND_ID {
                out.set(k, v);
            }
        }
        out
    }

    pub fn common_bound_slots(seq: &[Self], num_vars: usize) -> Vec<bool> {
        let mut bound = vec![false; num_vars];
        if let Some(first) = seq.first() {
            for (i, flag) in bound.iter_mut().enumerate() {
                let slot = i as u16;
                *flag = first.get(slot) != UNBOUND_ID
                    && seq[1..].iter().all(|r| r.get(slot) != UNBOUND_ID);
            }
        }
        bound
    }

    pub fn collect_assigned_all(&self, vars: &CompiledRuleVars) -> Vec<(u16, SrlId)> {
        (0..vars.num_vars())
            .filter_map(|i| {
                let slot = i as u16;
                let val = self.get(slot);
                (val != UNBOUND_ID).then_some((slot, val))
            })
            .collect()
    }

    pub fn collect_assigned_public(&self, vars: &CompiledRuleVars) -> Vec<(u16, SrlId)> {
        let mut out: Vec<(u16, SrlId)> = (0..vars.num_vars())
            .filter_map(|i| {
                let slot = i as u16;
                if vars.is_internal(slot) {
                    return None;
                }
                let val = self.get(slot);
                (val != UNBOUND_ID).then_some((slot, val))
            })
            .collect();
        out.sort_by(|a, b| vars.name(a.0).cmp(vars.name(b.0)));
        out
    }

    pub fn retain_subset(&self, var_slots: &[u16]) -> Vec<(u16, SrlId)> {
        let mut seen = HashSet::with_capacity(var_slots.len());
        let mut out = Vec::with_capacity(var_slots.len());
        for &slot in var_slots {
            if seen.insert(slot) {
                let v = self.get(slot);
                if v != UNBOUND_ID {
                    out.push((slot, v));
                }
            }
        }
        out
    }
}
