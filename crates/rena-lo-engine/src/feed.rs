//! Living Ontology v2 单调变化 Feed 账本（`/lo/feed`）与按需 SPARQL Update 追赶探测。

use crate::schema_epoch::CompiledEpochEntry;
use crate::schema_epoch_io::{non_neg_int_lit, str_lit_plain};
use crate::{
    canonical_named_graphs, is_reserved_system_graph, tx_insert_quad, tx_replace_control_prop,
    CONTROL_SUBJECT,
};
pub use rena_lo_ops::FeedPageResult;
use rena_lo_ops::{
    decode_persisted_feed_events, feed_event_kind_name, lo_parse_uint, paginate_feed_events,
    parse_feed_cursor, FeedPageInput,
};
use rena_lo_spi::{
    lo_bad_req, LoError, LoFeedEventDto, LoFeedEventPayload, LoResult, LO_CONTROL_GRAPH,
    LO_FEED_GRAPH, LO_SYS_FEED_CURSOR, LO_SYS_FEED_EVENT_KIND, LO_SYS_FEED_GENERATION,
    LO_SYS_FEED_PAYLOAD_JSON, LO_SYS_FEED_TS_MS, LO_SYS_LAST_PERSISTED_FEED_GEN,
    LO_SYS_LAST_PERSISTED_TXID, LO_SYS_MIN_RETAINED_FEED_GEN, LO_SYS_NS, RMETA_NS,
};
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::{Dataset, Graph, WriteTx};
use std::collections::BTreeMap;
use std::sync::RwLock;

const FEED_EVENT_SUBJECT_PREFIX: &str = "urn:rena:lo:feed/event/";

pub const FEED_RETENTION_CAP: usize = 4096;
pub const FEED_MAX_LIMIT: usize = 512;
pub const FEED_PAGE_MAX_BYTES: usize = 512 * 1024;
const SCHEMA_GROWTH_MIN_OBSERVED: u64 = 3;

/// Per-dataset 单调高水位与 Mode U 只读追赶缓存（严禁持锁执行存储读写）
#[derive(Debug, Clone, Default)]
pub struct FeedCatchupMemo {
    pub high_water: u64,
    pub cached_key: (usize, u64, u64, u64),
    pub cached_touched_graphs: BTreeMap<String, u64>,
    pub cached_events: Vec<LoFeedEventDto>,
}

pub fn append_feed_events_in_tx<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    txid: u64,
    cursor: Option<u64>,
    timestamp_ms: u64,
    payloads: &[LoFeedEventPayload],
) -> LoResult<Vec<u64>> {
    append_feed_events_in_tx_with_floor(tx, live_snap, txid, cursor, timestamp_ms, payloads, 0)
}

pub fn append_feed_events_in_tx_with_floor<G: Graph>(
    tx: &mut dyn WriteTx,
    live_snap: &G,
    txid: u64,
    cursor: Option<u64>,
    timestamp_ms: u64,
    payloads: &[LoFeedEventPayload],
    min_gen_floor: u64,
) -> LoResult<Vec<u64>> {
    if payloads.is_empty() {
        return Ok(Vec::new());
    }
    let (min_retained_opt, last_opt, last_txid_opt) = read_feed_watermarks_v2(live_snap);
    let base_gen = last_opt.unwrap_or(0).max(min_gen_floor).saturating_add(1);
    let feed_g = NamedNode::new(LO_FEED_GRAPH);
    let p_gen = NamedNode::new(LO_SYS_FEED_GENERATION);
    let p_kind = NamedNode::new(LO_SYS_FEED_EVENT_KIND);
    let p_ts = NamedNode::new(LO_SYS_FEED_TS_MS);
    let p_cur = NamedNode::new(LO_SYS_FEED_CURSOR);
    let p_json = NamedNode::new(LO_SYS_FEED_PAYLOAD_JSON);

    let mut emitted_gens = Vec::with_capacity(payloads.len());
    for (idx, payload) in payloads.iter().enumerate() {
        let gen = base_gen.saturating_add(idx as u64);
        let subj = Term::NamedNode(NamedNode::new(format!(
            "{FEED_EVENT_SUBJECT_PREFIX}{gen:020}"
        )));
        let json_s =
            serde_json::to_string(payload).map_err(|e| LoError::Internal(e.to_string()))?;
        let kind_s = feed_event_kind_name(payload);
        tx_insert_quad(tx, &feed_g, &subj, &p_gen, non_neg_int_lit(gen))?;
        tx_insert_quad(tx, &feed_g, &subj, &p_kind, str_lit_plain(kind_s))?;
        tx_insert_quad(tx, &feed_g, &subj, &p_ts, non_neg_int_lit(timestamp_ms))?;
        tx_insert_quad(tx, &feed_g, &subj, &p_json, str_lit_plain(&json_s))?;
        if let Some(c) = cursor {
            tx_insert_quad(tx, &feed_g, &subj, &p_cur, non_neg_int_lit(c))?;
        }
        emitted_gens.push(gen);
    }

    let mut existing: Vec<(u64, Term)> = live_snap
        .quads_in_graph(&feed_g, None, Some(&p_gen), None)
        .filter_map(|q| lo_parse_uint(&q.o).map(|g| (g, q.s)))
        .collect();
    existing.sort_by_key(|(g, _)| *g);
    for &g in &emitted_gens {
        let iri = format!("{FEED_EVENT_SUBJECT_PREFIX}{g:020}");
        existing.push((g, Term::NamedNode(NamedNode::new(iri))));
    }

    let mut new_min = min_retained_opt
        .or_else(|| emitted_gens.first().copied())
        .unwrap_or(0);
    if existing.len() > FEED_RETENTION_CAP {
        let drop_n = existing.len() - FEED_RETENTION_CAP;
        for (_, subj) in &existing[..drop_n] {
            for oq in live_snap.quads_in_graph(&feed_g, Some(subj), None, None) {
                let q = Quad {
                    g: Some(feed_g.clone()),
                    ..oq
                };
                tx.remove(&q).map_err(|e| LoError::Storage(e.to_string()))?;
            }
        }
        if let Some((oldest_kept, _)) = existing.get(drop_n) {
            new_min = *oldest_kept;
        }
    }
    let new_last = *emitted_gens.last().unwrap_or(&base_gen);
    let mut updates = vec![
        (LO_SYS_MIN_RETAINED_FEED_GEN, new_min),
        (LO_SYS_LAST_PERSISTED_FEED_GEN, new_last),
    ];
    let touches_canonical = payloads.iter().any(|p| {
        matches!(
            p,
            LoFeedEventPayload::CanonicalUpdated { .. }
                | LoFeedEventPayload::AssertionsReclassified { .. }
        )
    });
    if touches_canonical {
        updates.push((
            LO_SYS_LAST_PERSISTED_TXID,
            last_txid_opt.unwrap_or(0).max(txid),
        ));
    }
    for (pred, val) in updates {
        tx_replace_control_prop(tx, live_snap, pred, non_neg_int_lit(val))?;
    }
    Ok(emitted_gens)
}

#[allow(clippy::too_many_arguments)]
pub fn query_feed_snapshot<D: Dataset>(
    dataset: &D,
    incarnation: usize,
    since_gen: Option<u64>,
    limit: usize,
    cursor: Option<&str>,
    canonical_graphs: &[String],
    epoch_entry: Option<&CompiledEpochEntry>,
    memo_guard: &RwLock<FeedCatchupMemo>,
    timestamp_ms: u64,
) -> LoResult<FeedPageResult> {
    let parsed_cursor = cursor.map(parse_feed_cursor).transpose()?;
    if let (Some(exp), Some((_, tok))) = (since_gen, parsed_cursor) {
        if exp != tok[5] {
            let msg = format!(
                "explicit since ({exp}) conflicts with cursor after_gen ({})",
                tok[5]
            );
            return Err(lo_bad_req(
                "/cursor",
                "invalid_feed_cursor",
                msg,
                "matching cursor and since",
            ));
        }
    }
    let effective_since = since_gen
        .or_else(|| parsed_cursor.map(|(_, t)| t[5]))
        .unwrap_or(0);
    let snap = dataset
        .default_graph()
        .map_err(|e| LoError::Storage(e.to_string()))?;
    let (min_retained_opt, last_opt, last_txid_opt) = read_feed_watermarks_v2(&snap);
    let (last_gen, last_txid) = (last_opt.unwrap_or(0), last_txid_opt.unwrap_or(0));
    let active_epoch = epoch_entry.map(|e| e.snapshot.epoch).unwrap_or(0);

    let mut events = read_persisted_events(&snap)?;
    let key = (incarnation, last_gen, last_txid, active_epoch);
    let (catchup, max_txid) = collect_synthetic_catchup_events(
        &snap,
        key,
        canonical_graphs,
        epoch_entry,
        memo_guard,
        timestamp_ms,
    );
    events.extend(catchup);
    events.sort_by_key(|e| e.generation);
    events.dedup_by_key(|e| e.generation);

    let min_ret = min_retained_opt
        .or_else(|| events.first().map(|e| e.generation))
        .unwrap_or(0);
    Ok(paginate_feed_events(FeedPageInput {
        events,
        parsed_cursor,
        incarnation,
        effective_since,
        last_gen,
        last_txid,
        active_epoch,
        max_txid,
        min_retained_opt,
        min_ret,
        limit,
        max_limit: FEED_MAX_LIMIT,
        max_bytes: FEED_PAGE_MAX_BYTES,
        timestamp_ms,
    }))
}

fn read_persisted_events<G: Graph>(snap: &G) -> LoResult<Vec<LoFeedEventDto>> {
    Ok(decode_persisted_feed_events(snap.quads_in_graph(
        &NamedNode::new(LO_FEED_GRAPH),
        None,
        None,
        None,
    )))
}

fn collect_synthetic_catchup_events<G: Graph>(
    snap: &G,
    cache_key: (usize, u64, u64, u64),
    declared_graphs: &[String],
    epoch_entry: Option<&CompiledEpochEntry>,
    memo_guard: &RwLock<FeedCatchupMemo>,
    timestamp_ms: u64,
) -> (Vec<LoFeedEventDto>, u64) {
    let last_txid = cache_key.2;
    let mut touched_graphs = BTreeMap::new();
    let def_gen = snap.graph_generation(None).unwrap_or(0);
    if def_gen > last_txid && def_gen > 0 {
        touched_graphs.insert("default".to_string(), def_gen);
    }
    let candidate_names = canonical_named_graphs(snap, declared_graphs);
    for gn in &candidate_names {
        let gg = snap.graph_generation(Some(gn)).unwrap_or(0);
        if gg > last_txid && gg > 0 {
            touched_graphs.insert(gn.0.clone(), gg);
        }
    }
    let Some(&max_touched_txid) = touched_graphs.values().max() else {
        return (Vec::new(), 0);
    };

    if let Ok(guard) = memo_guard.read() {
        if guard.cached_key == cache_key && guard.cached_touched_graphs == touched_graphs {
            return (guard.cached_events.clone(), max_touched_txid);
        }
    }

    // 锁外构造纯数据变更事件（仅 CanonicalUpdated 与 SchemaGrowthCandidate，绝不合成伪 SlotForced）
    let mut payloads = vec![LoFeedEventPayload::CanonicalUpdated {
        touched_graphs: touched_graphs.clone(),
    }];
    if let Some(stats) = snap.raw_stats() {
        let mut counts: BTreeMap<String, u64> = BTreeMap::new();
        for (p, st) in stats.default_graph.per_predicate.iter().chain(
            candidate_names
                .iter()
                .filter_map(|gn| stats.named.get(&gn.0))
                .flat_map(|gs| gs.per_predicate.iter()),
        ) {
            *counts.entry(p.0.clone()).or_insert(0) += st.total;
        }
        for (predicate_iri, observed_count) in counts {
            if observed_count >= SCHEMA_GROWTH_MIN_OBSERVED
                && is_unknown_schema_predicate(&predicate_iri, epoch_entry)
            {
                payloads.push(LoFeedEventPayload::SchemaGrowthCandidate {
                    predicate_iri,
                    observed_count,
                });
            }
        }
    }

    let Ok(mut guard) = memo_guard.write() else {
        return (Vec::new(), max_touched_txid);
    };
    if guard.cached_key == cache_key && guard.cached_touched_graphs == touched_graphs {
        return (guard.cached_events.clone(), max_touched_txid);
    }
    let base_gen = cache_key.1.max(guard.high_water).saturating_add(1);
    let out: Vec<LoFeedEventDto> = payloads
        .into_iter()
        .enumerate()
        .map(|(idx, payload)| LoFeedEventDto {
            generation: base_gen.saturating_add(idx as u64),
            timestamp_ms,
            cursor: None,
            payload,
        })
        .collect();
    if let Some(last) = out.last() {
        guard.high_water = guard.high_water.max(last.generation);
    }
    guard.cached_key = cache_key;
    guard.cached_touched_graphs = touched_graphs;
    guard.cached_events = out.clone();
    (out, max_touched_txid)
}

fn is_unknown_schema_predicate(pred: &str, epoch_entry: Option<&CompiledEpochEntry>) -> bool {
    if pred.starts_with("http://www.w3.org/")
        || pred.starts_with(RMETA_NS)
        || pred.starts_with(LO_SYS_NS)
        || is_reserved_system_graph(pred)
    {
        return false;
    }
    let Some(ep) = epoch_entry else {
        return true;
    };
    let b = &ep.snapshot.bindings;
    !(b.signal_dimensions.contains_key(pred)
        || b.salience_map.contains_key(pred)
        || b.functional_properties.contains(pred)
        || b.is_exposure_prop(pred)
        || b.perspectival_targets.contains(pred))
}

pub fn read_feed_watermarks<G: Graph>(snap: &G) -> (Option<u64>, Option<u64>) {
    let (min_gen, last_gen, _) = read_feed_watermarks_v2(snap);
    (min_gen, last_gen)
}

pub fn read_feed_watermarks_v2<G: Graph>(snap: &G) -> (Option<u64>, Option<u64>, Option<u64>) {
    let ctrl_g = NamedNode::new(LO_CONTROL_GRAPH);
    let ctrl_s = Term::NamedNode(NamedNode::new(CONTROL_SUBJECT));
    let read_u = |p: &str| {
        snap.quads_in_graph(&ctrl_g, Some(&ctrl_s), Some(&NamedNode::new(p)), None)
            .find_map(|q| lo_parse_uint(&q.o))
    };
    (
        read_u(LO_SYS_MIN_RETAINED_FEED_GEN),
        read_u(LO_SYS_LAST_PERSISTED_FEED_GEN),
        read_u(LO_SYS_LAST_PERSISTED_TXID),
    )
}
