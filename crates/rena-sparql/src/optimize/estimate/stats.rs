//! 批 BA（ADR-BA2）：MemStatsProvider——StatisticsProvider 的内存实现。
//!
//! 一次全图扫描收集谓语级统计（三元组总数 / 不同主语数 / 不同宾语数）；
//! **批 BC（ADR-BC1）：命名图分桶**（默认图 + 全部命名图按图 IRI 分桶，
//! predicate_*_in 命名图查询命中分桶值）；pair_count 返回 None（共现统计
//! 归真实负载驱动）；epoch = 0（失效由 fuseki data_version touch 承担——
//! 批 BB 装配）。消费形态：`HeuristicEstimator { stats: Some(...) }` 时
//! estimate_pattern 用真实基数（见 heuristic.rs 统计驱动映射）；缺统计回退
//! 权重表。**收集成本 O(全库)**——查询级收集不划算，跨查询缓存装配
//! （批 BB 已装 data_version touch 世代）。

use super::StatisticsProvider;
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::{
    encode_inline_term_for_sketch, Graph, InlineRangeHistogram, ObjectMcvEntry,
    PredicateObjectSketch, RawInlineSketch, RawSpaceSaving, STATS_MCV_K,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// 按 ASCII 小写 `@lang` 规范化 `Term` 键（对齐 `exec/physical.rs::canonical_term_for_key`）。
fn canonical_lang_term(t: &Term) -> Term {
    match t {
        Term::Literal(l) => match &l.lang {
            Some(lang) if lang.bytes().any(|b| b.is_ascii_uppercase()) => Term::Literal(Literal {
                lexical: l.lexical.clone(),
                datatype: l.datatype.clone(),
                lang: Some(lang.to_ascii_lowercase()),
                dir: l.dir,
            }),
            _ => t.clone(),
        },
        Term::Triple(tt) => Term::Triple(Arc::new(TripleTerm::new(
            canonical_lang_term(tt.s()),
            tt.p.clone(),
            canonical_lang_term(tt.o()),
        ))),
        _ => t.clone(),
    }
}

fn normalize_mcv_entries(entries: Vec<ObjectMcvEntry>, total: u64) -> Vec<ObjectMcvEntry> {
    let mut merged: HashMap<Term, (u64, u64)> = HashMap::with_capacity(entries.len());
    for entry in entries {
        let key = canonical_lang_term(&entry.term);
        let slot = merged.entry(key).or_insert((0, 0));
        slot.0 = slot.0.saturating_add(entry.count);
        slot.1 = slot.1.saturating_add(entry.error);
    }
    let mut list: Vec<ObjectMcvEntry> = merged
        .into_iter()
        .map(|(term, (count, error))| ObjectMcvEntry { term, count, error })
        .collect();
    list.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.error.cmp(&b.error)));
    list.truncate(STATS_MCV_K);
    let mut rem = total;
    for entry in &mut list {
        entry.count = entry.count.min(rem);
        entry.error = entry.error.min(entry.count);
        rem = rem.saturating_sub(entry.count);
    }
    list.retain(|e| e.count > 0);
    list
}

/// 收集期累积形态（谓语 → 计数 / 不同主语集 / 不同宾语集）
#[derive(Debug, Default)]
struct PerGraphBuilder {
    total: HashMap<NamedNode, u64>,
    subs: HashMap<NamedNode, HashSet<Term>>,
    objs: HashMap<NamedNode, HashSet<Term>>,
    /// 批 BD（ADR-BD2）：主语 → 谓语集合（共现计数源）
    subj_preds: HashMap<Term, Vec<NamedNode>>,
    /// 批 BE（ADR-BE3）：宾语 → 谓语集合（宾语键共现计数源——o 侧 join 形态）
    obj_preds: HashMap<Term, Vec<NamedNode>>,
    mcvs: HashMap<NamedNode, RawSpaceSaving<Term>>,
    sketches: HashMap<NamedNode, RawInlineSketch>,
}

impl PerGraphBuilder {
    fn ingest(&mut self, q: &Quad) {
        *self.total.entry(q.p.clone()).or_insert(0) += 1;
        // 批 BD：同主语谓语集收集（去重——主语内同谓语多次出现计一）
        let preds = self.subj_preds.entry(q.s.clone()).or_default();
        if !preds.contains(&q.p) {
            preds.push(q.p.clone());
        }
        // 批 BE（ADR-BE3）：同宾语谓语集收集（宾语键共现源——同款去重）
        let opreds = self.obj_preds.entry(q.o.clone()).or_default();
        if !opreds.contains(&q.p) {
            opreds.push(q.p.clone());
        }
        self.subs
            .entry(q.p.clone())
            .or_default()
            .insert(q.s.clone());
        self.objs
            .entry(q.p.clone())
            .or_default()
            .insert(q.o.clone());
        self.mcvs
            .entry(q.p.clone())
            .or_default()
            .observe(canonical_lang_term(&q.o));
        if let Some(id) = encode_inline_term_for_sketch(&q.o) {
            self.sketches.entry(q.p.clone()).or_default().observe(id);
        }
    }

    fn finalize(mut self) -> PerGraphFinal {
        // 批 BD（ADR-BD2）+ 批 BE（ADR-BE3 宾语侧并入）：同实体（主语或宾语）
        // 谓语集 → 有序对计数（(p1,p2)/(p2,p1) 对称双计——(p1,p2) 共现不区分
        // 经 s 还是 o，同为「同实体共现」上界证据，合并计数）
        let mut pair_count: HashMap<(NamedNode, NamedNode), u64> = HashMap::new();
        let mut ingest_preds = |preds: &Vec<NamedNode>| {
            for (i, a) in preds.iter().enumerate() {
                for b in preds.iter().skip(i + 1) {
                    *pair_count.entry((a.clone(), b.clone())).or_insert(0) += 1;
                    *pair_count.entry((b.clone(), a.clone())).or_insert(0) += 1;
                }
            }
        };
        for preds in self.subj_preds.values() {
            ingest_preds(preds);
        }
        for preds in self.obj_preds.values() {
            ingest_preds(preds);
        }
        let mut object_sketches = HashMap::with_capacity(self.total.len());
        for (p, &total) in &self.total {
            let mcv = self
                .mcvs
                .remove(p)
                .map(|m| {
                    m.into_sorted_entries(total)
                        .into_iter()
                        .map(|(term, count, error)| ObjectMcvEntry { term, count, error })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mcv = normalize_mcv_entries(mcv, total);
            let inline_histograms = self
                .sketches
                .remove(p)
                .map(RawInlineSketch::finalize)
                .unwrap_or_default();
            if !mcv.is_empty() || !inline_histograms.is_empty() {
                object_sketches.insert(
                    p.clone(),
                    PredicateObjectSketch {
                        mcv,
                        inline_histograms,
                    },
                );
            }
        }
        PerGraphFinal {
            total: self.total,
            distinct_subject: self
                .subs
                .into_iter()
                .map(|(k, v)| (k, v.len() as u64))
                .collect(),
            distinct_object: self
                .objs
                .into_iter()
                .map(|(k, v)| (k, v.len() as u64))
                .collect(),
            pair_count,
            object_sketches,
        }
    }
}

/// 终态单图统计
#[derive(Debug, Default)]
struct PerGraphFinal {
    total: HashMap<NamedNode, u64>,
    distinct_subject: HashMap<NamedNode, u64>,
    distinct_object: HashMap<NamedNode, u64>,
    /// 批 BD（ADR-BD2）：谓语对共现计数（同主语有序对）
    pair_count: HashMap<(NamedNode, NamedNode), u64>,
    object_sketches: HashMap<NamedNode, PredicateObjectSketch>,
}

/// 内存统计提供者（批 BA / 批 BC 命名图分桶）：collect 一次扫描，之后只读。
/// `default_graph` = 默认图统计（既有谓语方法消费）；`named` = 命名图分桶
/// （批 BC predicate_*_in 消费，键 = 图 IRI）
#[derive(Debug, Default)]
pub struct MemStatsProvider {
    default_graph: PerGraphFinal,
    named: HashMap<String, PerGraphFinal>,
}

impl MemStatsProvider {
    /// 一次全库扫描收集（默认图 + 全部命名图分桶——批 BC ADR-BC1）
    pub fn collect<G: Graph>(graph: &G) -> Self {
        let mut default_b = PerGraphBuilder::default();
        for q in graph.quads(None, None, None) {
            default_b.ingest(&q);
        }
        let mut named: HashMap<String, PerGraphBuilder> = HashMap::new();
        for gn in graph.named_graphs() {
            let mut b = PerGraphBuilder::default();
            for q in graph.quads_in_graph(&gn, None, None, None) {
                b.ingest(&q);
            }
            named.insert(gn.0.clone(), b);
        }
        Self {
            default_graph: default_b.finalize(),
            named: named.into_iter().map(|(k, b)| (k, b.finalize())).collect(),
        }
    }

    /// 批 BJ（ADR-BJ2，R2）：从原始键快照构造（Graph::raw_stats 产出——
    /// DiskGraph 的 TermId 聚合路径，零 subject/object decode）。数值口径与
    /// collect 逐字一致（total/distinct_s/distinct_o + 同实体谓语共现对
    /// 对称双计——SPQ 侧对拍锁）。
    pub fn from_raw(raw: rena_storage::RawPredicateStats) -> Self {
        let conv = |g: rena_storage::GraphPredicateStats| -> PerGraphFinal {
            let mut total = HashMap::new();
            let mut distinct_subject = HashMap::new();
            let mut distinct_object = HashMap::new();
            for (p, st) in g.per_predicate {
                total.insert(p.clone(), st.total);
                distinct_subject.insert(p.clone(), st.distinct_subject);
                distinct_object.insert(p, st.distinct_object);
            }
            let mut object_sketches = HashMap::with_capacity(g.object_sketches.len());
            for (p, sk) in g.object_sketches {
                let pred_total = total.get(&p).copied().unwrap_or(u64::MAX);
                object_sketches.insert(
                    p,
                    PredicateObjectSketch {
                        mcv: normalize_mcv_entries(sk.mcv, pred_total),
                        inline_histograms: sk.inline_histograms,
                    },
                );
            }
            PerGraphFinal {
                total,
                distinct_subject,
                distinct_object,
                pair_count: g.pair_count,
                object_sketches,
            }
        };
        Self {
            default_graph: conv(raw.default_graph),
            named: raw.named.into_iter().map(|(k, g)| (k, conv(g))).collect(),
        }
    }

    /// Returns total triples across the default graph and all named graphs.
    pub fn total_triples(&self) -> u64 {
        self.default_graph.total.values().sum::<u64>()
            + self
                .named
                .values()
                .map(|g| g.total.values().sum::<u64>())
                .sum::<u64>()
    }

    /// `#148`（M1）：精确估算本 `MemStatsProvider` 持有的堆字节占用（含 3 张谓语映射、谓语对映射与命名图键）
    pub fn estimated_bytes(&self) -> usize {
        fn graph_bytes(g: &PerGraphFinal) -> usize {
            let mut b = 128usize;
            for p in g.total.keys() {
                // total + distinct_subject + distinct_object 三张表各存一份 NamedNode + u64 + 桶负载
                b = b.saturating_add(3 * (48 + p.0.len()));
            }
            for (a, c) in g.pair_count.keys() {
                b = b.saturating_add(64 + a.0.len() + c.0.len());
            }
            for (p, sk) in &g.object_sketches {
                b = b.saturating_add(48 + p.0.len());
                for m in &sk.mcv {
                    let term_len = match &m.term {
                        Term::NamedNode(n) => n.0.len(),
                        Term::BlankNode(bn) => bn.len(),
                        Term::Literal(l) => {
                            l.lexical.len()
                                + l.datatype.as_ref().map_or(0, |d| d.0.len())
                                + l.lang.as_ref().map_or(0, String::len)
                        }
                        Term::Triple(_) => 96,
                    };
                    b = b.saturating_add(48 + term_len);
                }
                for h in &sk.inline_histograms {
                    b = b.saturating_add(48 + h.quantiles.len() * 8);
                }
            }
            b
        }
        let mut total = graph_bytes(&self.default_graph);
        for (name, g) in &self.named {
            total = total.saturating_add(48 + name.len() + graph_bytes(g));
        }
        total
    }
}

impl StatisticsProvider for MemStatsProvider {
    fn predicate_total(&self, p: &NamedNode) -> Option<u64> {
        self.default_graph.total.get(p).copied()
    }

    fn predicate_distinct_subject(&self, p: &NamedNode) -> Option<u64> {
        self.default_graph.distinct_subject.get(p).copied()
    }

    fn predicate_distinct_object(&self, p: &NamedNode) -> Option<u64> {
        self.default_graph.distinct_object.get(p).copied()
    }

    fn pair_count(&self, p1: &NamedNode, p2: &NamedNode) -> Option<u64> {
        // 批 BD（ADR-BD2）：默认图共现（命名图 pair 分桶归后续按需——join
        // 消费当前仅默认图路径）
        self.default_graph
            .pair_count
            .get(&(p1.clone(), p2.clone()))
            .copied()
    }

    fn epoch(&self) -> u64 {
        0 // 无世代（收集后只读快照——fuseki data_version touch 承担失效）
    }

    fn predicate_total_in(&self, p: &NamedNode, g: &NamedNode) -> Option<u64> {
        self.named.get(g.0.as_str())?.total.get(p).copied()
    }

    fn predicate_distinct_subject_in(&self, p: &NamedNode, g: &NamedNode) -> Option<u64> {
        self.named
            .get(g.0.as_str())?
            .distinct_subject
            .get(p)
            .copied()
    }

    fn predicate_distinct_object_in(&self, p: &NamedNode, g: &NamedNode) -> Option<u64> {
        self.named
            .get(g.0.as_str())?
            .distinct_object
            .get(p)
            .copied()
    }

    fn predicate_pair_in(&self, p1: &NamedNode, p2: &NamedNode, g: &NamedNode) -> Option<u64> {
        // 批 BE（ADR-BE2）：命名图分桶 pair 兑现
        self.named
            .get(g.0.as_str())?
            .pair_count
            .get(&(p1.clone(), p2.clone()))
            .copied()
    }

    fn all_predicates(&self) -> Vec<NamedNode> {
        // 批 BF（ADR-BF2）：默认图 total 键集（变量谓语估计枚举源）
        self.default_graph.total.keys().cloned().collect()
    }

    fn all_predicates_in(&self, g: &NamedNode) -> Vec<NamedNode> {
        // #143：命名图分桶谓语键集（仅包含该命名图内实际出现的谓语）
        self.named
            .get(g.0.as_str())
            .map(|b| b.total.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn predicate_object_mcv_in(
        &self,
        p: &NamedNode,
        g: Option<&NamedNode>,
    ) -> Option<&[ObjectMcvEntry]> {
        let bucket = match g {
            None => &self.default_graph,
            Some(gn) => self.named.get(gn.0.as_str())?,
        };
        bucket.object_sketches.get(p).map(|s| s.mcv.as_slice())
    }

    fn predicate_inline_histograms_in(
        &self,
        p: &NamedNode,
        g: Option<&NamedNode>,
    ) -> Option<&[InlineRangeHistogram]> {
        let bucket = match g {
            None => &self.default_graph,
            Some(gn) => self.named.get(gn.0.as_str())?,
        };
        bucket
            .object_sketches
            .get(p)
            .map(|s| s.inline_histograms.as_slice())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rena_storage::{Dataset, MemoryDataset, WriteTx};

    /// 覆盖:测试设计批 BC 段（ADR-BC1 分桶：默认图与命名图独立统计 +
    /// predicate_*_in 命中/缺席）
    #[test]
    fn bc1_named_graph_buckets() {
        let ds = MemoryDataset::new(1);
        let mut tx = ds.begin_write().expect("tx");
        let p = NamedNode::new("https://ex.dev/p".to_string());
        let nn = |s: &str| Term::NamedNode(NamedNode::new(format!("https://ex.dev/{s}")));
        let g1 = NamedNode::new("urn:g1".to_string());
        // 默认图 2 条 + g1 3 条 + g2 1 条（同谓语）
        tx.insert(&Quad::triple(nn("d1"), p.clone(), nn("x")))
            .expect("i");
        tx.insert(&Quad::triple(nn("d2"), p.clone(), nn("x")))
            .expect("i");
        for s in ["a", "b", "c"] {
            tx.insert(&Quad {
                g: Some(g1.clone()),
                s: nn(s),
                p: p.clone(),
                o: nn("x"),
            })
            .expect("i");
        }
        let g2 = NamedNode::new("urn:g2".to_string());
        tx.insert(&Quad {
            g: Some(g2.clone()),
            s: nn("z"),
            p: p.clone(),
            o: nn("x"),
        })
        .expect("i");
        tx.commit().expect("commit");
        let graph = ds.default_graph().expect("g");
        let stats = MemStatsProvider::collect(&graph);

        // 默认图统计不变（2 条 / 2 主语 / 1 宾语）
        assert_eq!(stats.predicate_total(&p), Some(2));
        assert_eq!(stats.predicate_distinct_subject(&p), Some(2));
        // 命名图分桶：g1 = 3 条 / 3 主语；g2 = 1 条
        assert_eq!(stats.predicate_total_in(&p, &g1), Some(3));
        assert_eq!(stats.predicate_distinct_subject_in(&p, &g1), Some(3));
        assert_eq!(stats.predicate_total_in(&p, &g2), Some(1));
        // 缺席桶（g1 无该谓语的 absent 图）→ None
        let absent = NamedNode::new("urn:nope".to_string());
        assert_eq!(stats.predicate_total_in(&p, &absent), None);
    }
}
