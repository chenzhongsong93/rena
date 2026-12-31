//! MemoryDataset — 纯内存引擎
//!
//! 结构（批 L T2 定稿，ADR-L1 方案 A；批 BT Debt #61 清偿扩面）：per-graph
//! `HashMap<Option<NamedNode>, GraphStore>`，GraphStore = `BTreeMap<Term,
//! BTreeMap<NamedNode, BTreeSet<Term>>>`（s→p→o 三级嵌套 + quad 计数）
//! ——s 绑定点查 O(log n)（sp/spo 继续收窄）；**批 BT（ADR-BT1）双反向索引
//! by_p/by_o：p/o 起首形态路由点查化（原图段全扫留债 Debt #61 清偿——
//! 嵌入式 F1 12 常量绑定 ×图段扫 51.8ms 根治）**；单图迭代序 = (s,p,o)
//! 字典序（三索引键序一致保证，与批 L 前扁平 BTreeSet<QuadKey> 的单图相对
//! 序一致）。空图约定：remove 后内层空集逐级摘除、图段空即从 map 摘除
//! （非空记录索引与独立 named graph existence 目录分离，0.3.1）。
//! Node 表借 rena-rdf TermDictionary（term↔TermId 双向映射，实体模型.md TermId 位布局）。
//! 写事务为写集缓冲、提交时原子 apply——**批 L T2 起先编码后变更**：commit 第一遍
//! 纯编码校验全部插入项四位（EncodedTerm::encode 零副作用），任一失败 → Err 且 store
//! 零变更（修复批 L 前「先插后 intern」非原子缺陷：triple term 拒绝后 quad 残留可读，
//! 评审 I-1 / STO-081 锚）。

use crate::dataset::{
    Dataset, Graph, GraphPredicateStats, PredicateStat, RawPredicateStats, TenantId, WriteTx,
};
use crate::error::StorageError;
use rena_rdf::dict::{TermDictionary, TermId};
use rena_rdf::encoded::{tenant_salt, TenantSalt};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::EncodedTerm;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::tx::mvcc::WritePermit;

/// 逻辑 Term 级排序键：SPO 主序 + graph 末位（派生 Ord 按字段声明序比较）——
/// 写集缓冲专用（commit 确定性应用序；读路径已由 GraphStore 三级嵌套承载，批 L T2）
/// rdf:reifies 谓语 IRI（批 CE Wave 2a：disk.rs RDFS_REIFIES 同源口径）
const RDFS_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct QuadKey {
    s: Term,
    p: NamedNode,
    o: Term,
    g: Option<NamedNode>, // None = 默认图
}

impl QuadKey {
    fn of(q: &Quad) -> Self {
        Self {
            s: q.s.clone(),
            p: q.p.clone(),
            o: q.o.clone(),
            g: q.g.clone(),
        }
    }
}

/// 单图存储：s→p→o 三级嵌套（集合语义，同 (s,p,o) 去重）+ quad 计数 +
/// 批 BT（Debt #61 清偿，ADR-BT1）双反向索引——p/o 起首形态路由点查化
#[derive(Default, Clone)]
struct GraphStore {
    by_s: BTreeMap<Term, BTreeMap<NamedNode, BTreeSet<Term>>>,
    /// 批 BT：p → (s,o) 行集——p 起首路由；BTreeSet (s,o) 键序保证输出
    /// (s,p,o) 字典序不变量（批 L T2 单图迭代序约定不破）
    by_p: BTreeMap<NamedNode, BTreeSet<(Term, Term)>>,
    /// 批 BT：o → (s,p) 行集——o 起首路由；(s,p) 键序同理保证输出序不变量
    by_o: BTreeMap<Term, BTreeSet<(Term, NamedNode)>>,
    len: usize,
}

impl GraphStore {
    /// 插入；已存在返回 false（幂等无副作用）。批 BT：三索引同步维护
    /// （Term 克隆 ×~2/quad——内存引擎既有全克隆形态同源，代价实测见台账 V6）
    fn insert(&mut self, s: Term, p: NamedNode, o: Term) -> bool {
        if self
            .by_s
            .entry(s.clone())
            .or_default()
            .entry(p.clone())
            .or_default()
            .insert(o.clone())
        {
            self.by_p
                .entry(p.clone())
                .or_default()
                .insert((s.clone(), o.clone()));
            self.by_o.entry(o).or_default().insert((s, p));
            self.len += 1;
            true
        } else {
            false
        }
    }

    /// 删除；不存在返回 false。内层空集逐级摘除（by_o 空 → 摘 p；by_p 空 → 摘 s）
    /// ——批 BT：双反向索引同步摘除（同口径空集即摘，三索引一致性由
    /// 「by_s 臂确认存在 ⇔ 双索引必有条目」不变量保证——STO-116/117 锁）
    fn remove(&mut self, s: &Term, p: &NamedNode, o: &Term) -> bool {
        let Some(s_bucket) = self.by_s.get_mut(s) else {
            return false;
        };
        let Some(o_set) = s_bucket.get_mut(p) else {
            return false;
        };
        if !o_set.remove(o) {
            return false;
        }
        if let Some(rows) = self.by_p.get_mut(p) {
            rows.remove(&(s.clone(), o.clone()));
            if rows.is_empty() {
                self.by_p.remove(p);
            }
        }
        if let Some(rows) = self.by_o.get_mut(o) {
            rows.remove(&(s.clone(), p.clone()));
            if rows.is_empty() {
                self.by_o.remove(o);
            }
        }
        self.len -= 1;
        if o_set.is_empty() {
            s_bucket.remove(p);
        }
        if s_bucket.is_empty() {
            self.by_s.remove(s);
        }
        true
    }

    fn contains(&self, s: &Term, p: &NamedNode, o: &Term) -> bool {
        self.by_s
            .get(s)
            .and_then(|by_p| by_p.get(p))
            .is_some_and(|by_o| by_o.contains(o))
    }

    /// 模式扫描（批 BT ADR-BT2 路由）：s 绑定 → by_s 点查 O(log n)（最快路径
    /// 逐字不动）；s 自由 + p 绑定 → by_p 路由（p+o 双绑定时双桶取小）；
    /// s 自由 + p 自由 + o 绑定 → by_o 路由；全自由 → 全扫（合理形态）。
    /// 输出序恒 (s,p,o) 字典序（by_p 的 (s,o) 键序 / by_o 的 (s,p) 键序保证）
    fn scan(&self, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> Vec<QuadPart> {
        let mut out = Vec::new();
        match (s, p, o) {
            (Some(s), p, o) => {
                if let Some(by_p) = self.by_s.get(s) {
                    Self::scan_inner(&mut out, s, by_p, p, o);
                }
            }
            (None, Some(p), Some(o)) => {
                // p+o 双绑定：双桶取小（BTreeSet::len O(1)；两路产出同为
                // s 升序——序等价安全，ADR-BT2）
                let p_len = self.by_p.get(p).map_or(0, |r| r.len());
                if self.by_o.get(o).is_some_and(|r| r.len() < p_len) {
                    if let Some(rows) = self.by_o.get(o) {
                        for (ss, pp) in rows {
                            if pp == p {
                                out.push(QuadPart {
                                    s: ss.clone(),
                                    p: pp.clone(),
                                    o: o.clone(),
                                });
                            }
                        }
                    }
                } else if let Some(rows) = self.by_p.get(p) {
                    for (ss, oo) in rows {
                        if oo == o {
                            out.push(QuadPart {
                                s: ss.clone(),
                                p: p.clone(),
                                o: oo.clone(),
                            });
                        }
                    }
                }
            }
            (None, Some(p), None) => {
                if let Some(rows) = self.by_p.get(p) {
                    for (ss, oo) in rows {
                        out.push(QuadPart {
                            s: ss.clone(),
                            p: p.clone(),
                            o: oo.clone(),
                        });
                    }
                }
            }
            (None, None, Some(o)) => {
                if let Some(rows) = self.by_o.get(o) {
                    for (ss, pp) in rows {
                        out.push(QuadPart {
                            s: ss.clone(),
                            p: pp.clone(),
                            o: o.clone(),
                        });
                    }
                }
            }
            (None, None, None) => {
                for (ss, by_p) in &self.by_s {
                    Self::scan_inner(&mut out, ss, by_p, None, None);
                }
            }
        }
        out
    }

    fn scan_inner(
        out: &mut Vec<QuadPart>,
        s: &Term,
        by_p: &BTreeMap<NamedNode, BTreeSet<Term>>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) {
        match p {
            Some(p) => {
                if let Some(by_o) = by_p.get(p) {
                    Self::scan_o(out, s, p, by_o, o);
                }
            }
            None => {
                for (pp, by_o) in by_p {
                    Self::scan_o(out, s, pp, by_o, o);
                }
            }
        }
    }

    fn scan_o(
        out: &mut Vec<QuadPart>,
        s: &Term,
        p: &NamedNode,
        by_o: &BTreeSet<Term>,
        o: Option<&Term>,
    ) {
        match o {
            Some(o) => {
                if by_o.contains(o) {
                    out.push(QuadPart {
                        s: s.clone(),
                        p: p.clone(),
                        o: o.clone(),
                    });
                }
            }
            None => {
                out.extend(by_o.iter().map(|oo| QuadPart {
                    s: s.clone(),
                    p: p.clone(),
                    o: oo.clone(),
                }));
            }
        }
    }
}

/// scan 产出件（g 由调用侧补）
struct QuadPart {
    s: Term,
    p: NamedNode,
    o: Term,
}

#[derive(Default)]
struct MemoryDict {
    dict: TermDictionary,
    reverse: HashMap<TermId, Term>,
}

impl MemoryDict {
    fn intern(&mut self, term: &Term, salt: &TenantSalt) -> Result<TermId, StorageError> {
        let enc = EncodedTerm::encode(term, salt)?;
        let id = self.dict.encode(&enc);
        self.reverse.entry(id).or_insert_with(|| term.clone());
        Ok(id)
    }
}

#[derive(Default, Clone)]
struct MemorySnapshot {
    txid: u64,
    /// 按图 Arc 结构共享：单事务仅对变更图执行 Arc::make_mut，未触碰大图零拷贝
    graphs: BTreeMap<Option<NamedNode>, Arc<GraphStore>>,
    named_registry: BTreeSet<NamedNode>,
    graph_generations: BTreeMap<Option<NamedNode>, u64>,
    /// 批 CE Wave 2a（P3 #15）：reifier 反查索引——triple term → [reifier]
    reifier_ix: Arc<HashMap<Term, Vec<Term>>>,
}

impl MemorySnapshot {
    /// 图段模式查询（g 缺席 → 空；GraphStore::scan 语义见上）
    fn scan(
        &self,
        g: Option<&NamedNode>,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Vec<Quad> {
        let Some(gs) = self.graphs.get(&g.cloned()) else {
            return Vec::new();
        };
        gs.scan(s, p, o)
            .into_iter()
            .map(|part| Quad {
                g: g.cloned(),
                s: part.s,
                p: part.p,
                o: part.o,
            })
            .collect()
    }

    fn contains(&self, k: &QuadKey) -> bool {
        self.graphs
            .get(&k.g)
            .is_some_and(|gs| gs.contains(&k.s, &k.p, &k.o))
    }
}

fn read(
    committed: &RwLock<Arc<MemorySnapshot>>,
) -> Result<RwLockReadGuard<'_, Arc<MemorySnapshot>>, StorageError> {
    committed
        .read()
        .map_err(|_| StorageError::Corruption("store lock poisoned".into()))
}

fn write(
    committed: &RwLock<Arc<MemorySnapshot>>,
) -> Result<RwLockWriteGuard<'_, Arc<MemorySnapshot>>, StorageError> {
    committed
        .write()
        .map_err(|_| StorageError::Corruption("store lock poisoned".into()))
}

pub struct MemoryDataset {
    tenant: TenantId,
    /// 租户 salt（P1：真 TenantSalt 16B，由 tenant 确定性派生；v2 随机下发）
    salt: TenantSalt,
    committed: Arc<RwLock<Arc<MemorySnapshot>>>,
    /// Node 表：单调追加映射，独立锁避免每次提交整表克隆
    dict: Arc<RwLock<MemoryDict>>,
    /// 批 BO（Debt #74 清偿）：单写者门——与 DiskDataset 写门同语义
    write_gate: Arc<AtomicBool>,
    /// 批 BO：已提交纪元（每次成功 commit +1）——committed_version 验证锚
    commit_epoch: Arc<AtomicU64>,
}

impl MemoryDataset {
    pub fn new(tenant: TenantId) -> Self {
        Self {
            tenant,
            salt: tenant_salt(tenant),
            committed: Arc::new(RwLock::new(Arc::new(MemorySnapshot::default()))),
            dict: Arc::new(RwLock::new(MemoryDict::default())),
            write_gate: Arc::new(AtomicBool::new(false)),
            commit_epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    /// tenant_salt：EncodedTerm 编码混入租户盐（防跨租户碰撞，实体模型.md）
    fn salt(&self) -> &TenantSalt {
        &self.salt
    }

    /// Node 表前向查询：term → TermId（未注册返回 None；Triple 变体 v1 不可编码 → None）
    pub fn term_id(&self, term: &Term) -> Option<TermId> {
        let enc = EncodedTerm::encode(term, self.salt()).ok()?;
        self.dict.read().ok()?.dict.get(&enc)
    }

    /// Node 表反向查询：TermId → term
    pub fn resolve(&self, id: TermId) -> Option<Term> {
        self.dict.read().ok()?.reverse.get(&id).cloned()
    }
}

impl Default for MemoryDataset {
    fn default() -> Self {
        Self::new(0)
    }
}

/// 真 MVCC 不可变快照读视图（整个读生命周期零锁竞争、跨命名图零幻读撕裂）
pub struct MemoryGraph(Arc<MemorySnapshot>);

impl Graph for MemoryGraph {
    fn has_named_graph_registry(&self) -> bool {
        true
    }
    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        Some(self.0.named_registry.contains(graph))
    }
    fn inventory_complete(&self) -> bool {
        true
    }
    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let matched = self.0.scan(None, s, p, o);
        Box::new(matched.into_iter())
    }

    /// 命名图读视图（批 B/D 接口调和）：图段定位 + s 前缀收窄
    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let matched = self.0.scan(Some(g), s, p, o);
        Box::new(matched.into_iter())
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        let graphs: Vec<NamedNode> = self.0.named_registry.iter().cloned().collect();
        Box::new(graphs.into_iter())
    }

    /// 批 BJ（ADR-BJ1，R1）：图非空快探针——图段 len 点查 O(1)
    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        Some(self.0.graphs.get(&Some(g.clone())).map_or(0, |gs| gs.len) > 0)
    }

    fn len(&self) -> usize {
        self.0.graphs.get(&None).map_or(0, |gs| gs.len)
    }

    fn count_graph_triples(&self, graph: Option<&NamedNode>) -> Option<usize> {
        Some(match graph {
            None => self.len(),
            Some(g) => self.0.graphs.get(&Some(g.clone())).map_or(0, |gs| gs.len),
        })
    }

    fn count_all_triples(&self) -> Option<usize> {
        Some(self.0.graphs.values().map(|gs| gs.len).sum())
    }

    fn snapshot_txid(&self) -> Option<u64> {
        Some(self.0.txid)
    }

    fn graph_generation(&self, graph: Option<&NamedNode>) -> Option<u64> {
        Some(
            self.0
                .graph_generations
                .get(&graph.cloned())
                .copied()
                .unwrap_or(0),
        )
    }

    fn raw_stats(&self) -> Option<RawPredicateStats> {
        let mut stats = RawPredicateStats::default();
        if let Some(gs) = self.0.graphs.get(&None) {
            stats.default_graph = collect_graph_store_stats(gs);
        }
        for (graph_opt, gs) in &self.0.graphs {
            if let Some(gn) = graph_opt {
                stats
                    .named
                    .insert(gn.0.clone(), collect_graph_store_stats(gs));
            }
        }
        Some(stats)
    }
}

fn collect_graph_store_stats(gs: &GraphStore) -> GraphPredicateStats {
    let mut per_predicate = HashMap::with_capacity(gs.by_p.len());
    let mut object_sketches = HashMap::with_capacity(gs.by_p.len());
    for (p, rows) in &gs.by_p {
        let mut subs: HashSet<&Term> = HashSet::with_capacity(rows.len());
        let mut objs: HashSet<&Term> = HashSet::with_capacity(rows.len());
        let mut mcv_acc: crate::stats_sketch::RawSpaceSaving<&Term> =
            crate::stats_sketch::RawSpaceSaving::new();
        let mut sk_acc = crate::stats_sketch::RawInlineSketch::new();
        for (s, o) in rows {
            subs.insert(s);
            objs.insert(o);
            mcv_acc.observe(o);
            if let Some(inline_id) = crate::stats_sketch::encode_inline_term_for_sketch(o) {
                sk_acc.observe(inline_id);
            }
        }
        let total = rows.len() as u64;
        per_predicate.insert(
            p.clone(),
            PredicateStat {
                total,
                distinct_subject: subs.len() as u64,
                distinct_object: objs.len() as u64,
            },
        );
        let mcv: Vec<_> = mcv_acc
            .into_sorted_entries(total)
            .into_iter()
            .map(|(t, count, error)| crate::stats_sketch::ObjectMcvEntry {
                term: t.clone(),
                count,
                error,
            })
            .collect();
        let inline_histograms = sk_acc.finalize();
        if !mcv.is_empty() || !inline_histograms.is_empty() {
            object_sketches.insert(
                p.clone(),
                crate::stats_sketch::PredicateObjectSketch {
                    mcv,
                    inline_histograms,
                },
            );
        }
    }
    let mut pair_count: HashMap<(NamedNode, NamedNode), u64> = HashMap::new();
    for by_p in gs.by_s.values() {
        if by_p.len() <= 1 {
            continue;
        }
        let preds: Vec<&NamedNode> = by_p.keys().collect();
        for (i, &pa) in preds.iter().enumerate() {
            for &pb in preds.iter().skip(i + 1) {
                *pair_count.entry((pa.clone(), pb.clone())).or_insert(0) += 1;
                *pair_count.entry((pb.clone(), pa.clone())).or_insert(0) += 1;
            }
        }
    }
    for rows in gs.by_o.values() {
        if rows.len() <= 1 {
            continue;
        }
        let preds: BTreeSet<&NamedNode> = rows.iter().map(|(_, p)| p).collect();
        if preds.len() <= 1 {
            continue;
        }
        let preds_vec: Vec<&NamedNode> = preds.into_iter().collect();
        for (i, &pa) in preds_vec.iter().enumerate() {
            for &pb in preds_vec.iter().skip(i + 1) {
                *pair_count.entry((pa.clone(), pb.clone())).or_insert(0) += 1;
                *pair_count.entry((pb.clone(), pa.clone())).or_insert(0) += 1;
            }
        }
    }
    GraphPredicateStats {
        per_predicate,
        pair_count,
        object_sketches,
    }
}

/// 写事务：写集缓冲，commit 时单批 CoW 原子发布新 `Arc<MemorySnapshot>`
pub struct MemoryTx {
    committed: Arc<RwLock<Arc<MemorySnapshot>>>,
    base: Arc<MemorySnapshot>,
    dict: Arc<RwLock<MemoryDict>>,
    salt: TenantSalt,
    inserts: BTreeSet<QuadKey>,
    removes: BTreeSet<QuadKey>,
    graph_states: HashMap<NamedNode, bool>,
    epoch: Arc<AtomicU64>,
    _permit: WritePermit,
}

impl WriteTx for MemoryTx {
    fn create_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let exists = self
            .graph_states
            .get(graph)
            .copied()
            .unwrap_or_else(|| self.base.named_registry.contains(graph));
        self.graph_states.insert(graph.clone(), true);
        Ok(!exists)
    }
    fn drop_graph(&mut self, graph: &NamedNode) -> Result<bool, StorageError> {
        let exists = self
            .graph_states
            .get(graph)
            .copied()
            .unwrap_or_else(|| self.base.named_registry.contains(graph));
        if !exists {
            return Ok(false);
        }
        let quads = self.base.scan(Some(graph), None, None, None);
        for q in quads {
            self.remove(&q)?;
        }
        self.inserts.retain(|q| q.g.as_ref() != Some(graph));
        self.graph_states.insert(graph.clone(), false);
        Ok(true)
    }

    fn insert(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        let k = QuadKey::of(quad);
        if let Some(g) = &quad.g {
            self.graph_states.insert(g.clone(), true);
        }
        self.removes.remove(&k);
        if self.inserts.contains(&k) {
            return Ok(false);
        }
        if self.base.contains(&k) {
            return Ok(false);
        }
        self.inserts.insert(k);
        Ok(true)
    }

    fn remove(&mut self, quad: &Quad) -> Result<bool, StorageError> {
        let k = QuadKey::of(quad);
        if self.inserts.remove(&k) {
            return Ok(true);
        }
        if self.base.contains(&k) {
            return Ok(self.removes.insert(k));
        }
        Ok(false)
    }

    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        // 第一遍（批 L T2，评审 I-1）：全部插入项四位纯编码校验——EncodedTerm::encode 零副作用
        for k in &self.inserts {
            EncodedTerm::encode(&k.s, &self.salt)?;
            EncodedTerm::encode(&Term::NamedNode(k.p.clone()), &self.salt)?;
            EncodedTerm::encode(&k.o, &self.salt)?;
            if let Some(g) = &k.g {
                EncodedTerm::encode(&Term::NamedNode(g.clone()), &self.salt)?;
            }
        }

        let mut next = (*self.base).clone();
        let next_txid = self.epoch.load(Ordering::SeqCst) + 1;
        next.txid = next_txid;
        let mut touched_graphs: BTreeSet<Option<NamedNode>> = BTreeSet::new();

        // 第二遍：removes 应用（仅对被改图执行 Arc::make_mut）
        for k in &self.removes {
            if let Some(arc_gs) = next.graphs.get_mut(&k.g) {
                let removed = Arc::make_mut(arc_gs).remove(&k.s, &k.p, &k.o);
                if removed {
                    touched_graphs.insert(k.g.clone());
                }
                if arc_gs.len == 0 {
                    next.graphs.remove(&k.g);
                }
            }
        }

        // 第三遍：inserts 应用 + Node 表 intern（独立锁，避免克隆整表）
        let mut newly_interned = Vec::new();
        for k in &self.inserts {
            let arc_gs = next
                .graphs
                .entry(k.g.clone())
                .or_insert_with(|| Arc::new(GraphStore::default()));
            if Arc::make_mut(arc_gs).insert(k.s.clone(), k.p.clone(), k.o.clone()) {
                touched_graphs.insert(k.g.clone());
                newly_interned.push(k.s.clone());
                newly_interned.push(Term::NamedNode(k.p.clone()));
                newly_interned.push(k.o.clone());
                if let Some(g) = &k.g {
                    newly_interned.push(Term::NamedNode(g.clone()));
                }
            }
        }
        if !newly_interned.is_empty() {
            let mut dguard = self
                .dict
                .write()
                .map_err(|_| StorageError::Corruption("dict lock poisoned".into()))?;
            for term in &newly_interned {
                dguard.intern(term, &self.salt)?;
            }
        }

        // 批 CE Wave 2a：reifier 反查挂/摘
        for k in &self.inserts {
            if k.p.0 == RDFS_REIFIES && matches!(k.o, Term::Triple(_)) {
                let rix = Arc::make_mut(&mut next.reifier_ix);
                let v = rix.entry(k.o.clone()).or_default();
                if !v.contains(&k.s) {
                    v.push(k.s.clone());
                }
            }
        }
        for k in &self.removes {
            if k.p.0 == RDFS_REIFIES && next.reifier_ix.contains_key(&k.o) {
                let rix = Arc::make_mut(&mut next.reifier_ix);
                let mut empty = false;
                if let Some(v) = rix.get_mut(&k.o) {
                    v.retain(|r| *r != k.s);
                    empty = v.is_empty();
                }
                if empty {
                    rix.remove(&k.o);
                }
            }
        }

        for (graph, exists) in &self.graph_states {
            let changed = if *exists {
                next.named_registry.insert(graph.clone())
            } else {
                next.named_registry.remove(graph)
            };
            if changed {
                touched_graphs.insert(Some(graph.clone()));
            }
        }
        for g in touched_graphs {
            next.graph_generations.insert(g, next_txid);
        }

        let mut guard = write(&self.committed)?;
        *guard = Arc::new(next);
        self.epoch.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn pending_txid(&self) -> Option<u64> {
        Some(self.epoch.load(Ordering::SeqCst) + 1)
    }
}

impl Dataset for MemoryDataset {
    /// 批 CE Wave 2a（P3 #15）：内存引擎 reifier 反查（Term 级直挂）
    fn reifiers_of(&self, tt: &Term) -> Option<Vec<Term>> {
        let snap = read(&self.committed).ok()?;
        Some(snap.reifier_ix.get(tt).cloned().unwrap_or_default())
    }

    type G = MemoryGraph;
    type Tx = MemoryTx;

    fn tenant(&self) -> TenantId {
        self.tenant
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        let snap = read(&self.committed)?;
        Ok(MemoryGraph(Arc::clone(&snap)))
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        let permit = acquire_write_permit(&self.write_gate)?;
        let base = {
            let guard = read(&self.committed)?;
            Arc::clone(&guard)
        };
        Ok(Box::new(MemoryTx {
            committed: Arc::clone(&self.committed),
            base,
            dict: Arc::clone(&self.dict),
            salt: self.salt,
            inserts: BTreeSet::new(),
            removes: BTreeSet::new(),
            graph_states: HashMap::new(),
            epoch: Arc::clone(&self.commit_epoch),
            _permit: permit,
        }))
    }

    fn committed_version(&self) -> Option<u64> {
        Some(self.commit_epoch.load(Ordering::SeqCst))
    }
}

/// 批 BO：写门占用（compare_exchange 失败 → WriteConflict——与
/// MvccCore::acquire_writer 同语义，抽公共 fn 供两引擎单源）
fn acquire_write_permit(gate: &Arc<AtomicBool>) -> Result<WritePermit, StorageError> {
    WritePermit::acquire(gate)
}
