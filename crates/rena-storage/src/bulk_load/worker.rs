//! Stage 1 线程局部写缓冲：`hot_term_cache`、复用 `String` 热缓存、`25 B` `slot_refs` 与零分配前缀预采样。

use super::pred_table::{write_chunk_preds_frame, SharedPredTable, PRED_ID_OVERFLOW};
use super::prefix_sketch::PrefixSketch;
use super::slot_codec::{encode_slot_ref_into, encode_term_def_into, MAX_SLOT_REF_WIRE_BYTES};
use super::worker_cache::{IriCache, LastSubjCache, SinkWriter};
use super::{bucket_for_tag_key22, fast_hash_tag_key22};
use crate::error::StorageError;
use rena_rdf::dict::TermId;
use rena_rdf::encoded::{
    frame_text, EncodedTerm, TenantSalt, TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE,
    TAG_NAMED_NODE, TAG_TRIPLE_TERM,
};
use rena_rdf::inline_term::{encode_inline_literal, encode_inline_term_id};
use rena_rdf::parser::nt_fast::{BorrowedQuad, BorrowedTerm};
use rena_rdf::parser::write_scoped_bnode_label;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::Mutex;

pub(crate) const HOT_CACHE_SLOTS_SMALL: usize = 16_384;
pub(crate) const HOT_CACHE_SLOTS_MED: usize = 65_536;
pub(crate) const HOT_CACHE_SLOTS_LARGE: usize = 262_144;
pub(crate) const OBJ_CACHE_SLOTS_SMALL: usize = 256;
pub(crate) const OBJ_CACHE_SLOTS_LARGE: usize = 2_048;
pub(crate) const GLOBAL_PFX_MERGE_CAP: usize = 65_536;
pub(crate) const PRED_CACHE_SLOTS: usize = 256;
const MAX_PRED_SUBJ_STR_BYTES: usize = 512;
const MAX_OBJ_IRI_STR_BYTES: usize = 256;
const RDFS_REIFIES: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

pub(crate) struct SharedSinks {
    pub(crate) term_defs: Vec<Mutex<SinkWriter>>,
    pub(crate) slot_refs: Vec<Mutex<SinkWriter>>,
    pub(crate) inline_slots: Vec<Mutex<BufWriter<File>>>,
    pub(crate) reifier_refs: Vec<Mutex<BufWriter<File>>>,
    pub(crate) chunk_preds: Vec<Mutex<BufWriter<File>>>,
    pub(crate) pred_table: Mutex<SharedPredTable>,
    pub(crate) tt_defs: Mutex<BufWriter<File>>,
    pub(crate) tt_leaves: Mutex<BufWriter<File>>,
    pub(crate) extra_graphs: Mutex<Vec<(u8, [u8; 22])>>,
    pub(crate) prefix_counts: Mutex<HashMap<String, u64>>,
}

pub(crate) struct WorkerState {
    buckets: usize,
    join_shards: usize,
    pub(super) worker_bucket_cap: usize,
    pub(super) salt: TenantSalt,
    pub(super) inline_scalars: bool,
    hot_term_cache: Vec<(u8, [u8; 22], bool)>,
    hot_cache_mask: usize,
    pred_cache: IriCache,
    obj_iri_cache: IriCache,
    last_subj: LastSubjCache,
    frame_scratch: String,
    bnode_scratch: String,
    pub(super) seen_tt_hashes: HashSet<u128>,
    pub(super) seen_leaf_hashes: HashSet<u128>,
    pub(super) prefix_sketch: PrefixSketch,
    chunk_lpids: Vec<u16>,
    term_bufs: Vec<Vec<u8>>,
    slot_bufs: Vec<Vec<u8>>,
    inline_bufs: Vec<Vec<u8>>,
    reifier_bufs: Vec<Vec<u8>>,
    pub(super) tt_def_buf: Vec<u8>,
    pub(super) tt_leaf_buf: Vec<u8>,
    extra_graph_buf: Vec<(u8, [u8; 22])>,
}

impl WorkerState {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        buckets: usize,
        join_shards: usize,
        salt: TenantSalt,
        inline_scalars: bool,
        bucket_cap: usize,
        hot_cache_slots: usize,
        obj_cache_slots: usize,
        pfx_cap: usize,
        pfx_filter_slots: usize,
    ) -> Self {
        let b_cap = bucket_cap.clamp(8 * 1024, 128 * 1024);
        let slots = hot_cache_slots.next_power_of_two().max(1024);
        Self {
            buckets,
            join_shards,
            worker_bucket_cap: b_cap,
            salt,
            inline_scalars,
            hot_term_cache: vec![(0xFF, [0u8; 22], false); slots],
            hot_cache_mask: slots - 1,
            pred_cache: IriCache::new(PRED_CACHE_SLOTS, MAX_PRED_SUBJ_STR_BYTES),
            obj_iri_cache: IriCache::new(obj_cache_slots, MAX_OBJ_IRI_STR_BYTES),
            last_subj: LastSubjCache::new(MAX_PRED_SUBJ_STR_BYTES),
            frame_scratch: String::with_capacity(256),
            bnode_scratch: String::with_capacity(64),
            seen_tt_hashes: HashSet::with_capacity(512),
            seen_leaf_hashes: HashSet::with_capacity(1024),
            prefix_sketch: PrefixSketch::new(pfx_cap, pfx_filter_slots),
            chunk_lpids: Vec::new(),
            term_bufs: (0..buckets)
                .map(|_| Vec::with_capacity(b_cap + 64))
                .collect(),
            slot_bufs: (0..buckets)
                .map(|_| Vec::with_capacity(b_cap + MAX_SLOT_REF_WIRE_BYTES))
                .collect(),
            inline_bufs: (0..join_shards)
                .map(|_| Vec::with_capacity(b_cap.min(16 * 1024) + 32))
                .collect(),
            reifier_bufs: (0..join_shards).map(|_| Vec::new()).collect(),
            tt_def_buf: Vec::new(),
            tt_leaf_buf: Vec::new(),
            extra_graph_buf: Vec::new(),
        }
    }

    pub(crate) fn flush_to(&mut self, sinks: &SharedSinks) -> Result<(), StorageError> {
        for (idx, buf) in self.term_bufs.iter_mut().enumerate() {
            Self::flush_one_sink(buf, &sinks.term_defs[idx])?;
        }
        for (idx, buf) in self.slot_bufs.iter_mut().enumerate() {
            Self::flush_one_sink(buf, &sinks.slot_refs[idx])?;
        }
        for (idx, buf) in self.inline_bufs.iter_mut().enumerate() {
            Self::flush_one_buf(buf, &sinks.inline_slots[idx])?;
        }
        for (idx, buf) in self.reifier_bufs.iter_mut().enumerate() {
            Self::flush_one_buf(buf, &sinks.reifier_refs[idx])?;
        }
        Self::flush_one_buf(&mut self.tt_def_buf, &sinks.tt_defs)?;
        Self::flush_one_buf(&mut self.tt_leaf_buf, &sinks.tt_leaves)?;
        if !self.extra_graph_buf.is_empty() {
            sinks
                .extra_graphs
                .lock()
                .map_err(|_| StorageError::Corruption("extra_graphs lock poisoned".into()))?
                .append(&mut self.extra_graph_buf);
        }
        let mut gp = sinks
            .prefix_counts
            .lock()
            .map_err(|_| StorageError::Corruption("prefix_counts lock poisoned".into()))?;
        self.prefix_sketch.merge_into(&mut gp, GLOBAL_PFX_MERGE_CAP);
        Ok(())
    }

    pub(crate) fn flush_chunk_preds(
        &mut self,
        cseq: u64,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        if self.chunk_lpids.is_empty() {
            return Ok(());
        }
        let shard = (cseq as usize) & (self.join_shards - 1);
        let mut w = sinks.chunk_preds[shard]
            .lock()
            .map_err(|_| StorageError::Corruption("chunk_preds lock poisoned".into()))?;
        let res = write_chunk_preds_frame(&mut *w, cseq, &self.chunk_lpids);
        self.chunk_lpids.clear();
        res
    }

    #[inline]
    pub(crate) fn clear_chunk_preds(&mut self) {
        self.chunk_lpids.clear();
    }

    #[inline]
    fn flush_one_sink(buf: &mut Vec<u8>, dest: &Mutex<SinkWriter>) -> Result<(), StorageError> {
        if !buf.is_empty() {
            dest.lock()
                .map_err(|_| StorageError::Corruption("ingest sink lock poisoned".into()))?
                .write_all(buf)?;
            buf.clear();
        }
        Ok(())
    }

    #[inline]
    fn flush_one_buf(buf: &mut Vec<u8>, dest: &Mutex<BufWriter<File>>) -> Result<(), StorageError> {
        if !buf.is_empty() {
            dest.lock()
                .map_err(|_| StorageError::Corruption("ingest sink lock poisoned".into()))?
                .write_all(buf)?;
            buf.clear();
        }
        Ok(())
    }

    #[inline]
    fn ensure_sink_room(
        buf: &mut Vec<u8>,
        inc: usize,
        dst: &Mutex<SinkWriter>,
        cap: usize,
    ) -> Result<(), StorageError> {
        if !buf.is_empty() && buf.len().saturating_add(inc) > cap {
            dst.lock()
                .map_err(|_| StorageError::Corruption("ingest sink lock poisoned".into()))?
                .write_all(buf)?;
            buf.clear();
        }
        Ok(())
    }

    #[inline]
    pub(super) fn ensure_buf_room(
        buf: &mut Vec<u8>,
        inc: usize,
        dst: &Mutex<BufWriter<File>>,
        cap: usize,
    ) -> Result<(), StorageError> {
        if !buf.is_empty() && buf.len().saturating_add(inc) > cap {
            dst.lock()
                .map_err(|_| StorageError::Corruption("ingest sink lock poisoned".into()))?
                .write_all(buf)?;
            buf.clear();
        }
        Ok(())
    }

    #[inline]
    fn push_slot(
        &mut self,
        bucket: usize,
        triple_idx: u64,
        role: u8,
        eb: &[u8; 40],
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let sbuf = &mut self.slot_bufs[bucket];
        Self::ensure_sink_room(
            sbuf,
            MAX_SLOT_REF_WIRE_BYTES,
            &sinks.slot_refs[bucket],
            self.worker_bucket_cap,
        )?;
        encode_slot_ref_into(sbuf, triple_idx, role, eb)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn emit_def_with_str(
        &mut self,
        eb: &[u8; 40],
        hash22: u64,
        bucket: usize,
        text_opt: Option<&str>,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let tag = eb[0];
        let key22: &[u8; 22] = eb[8..30].try_into().unwrap();
        let slot_idx = (hash22 as usize) & self.hot_cache_mask;
        let slot = self.hot_term_cache[slot_idx];
        if slot.2 && slot.0 == tag && slot.1 == *key22 {
            return Ok(());
        }
        let payload = if matches!(tag, TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH) {
            text_opt.map_or(&[][..], |s| s.as_bytes())
        } else {
            debug_assert!(matches!(tag, TAG_LITERAL_INLINE | TAG_TRIPLE_TERM));
            &[][..]
        };
        let incoming = if tag == TAG_LITERAL_INLINE {
            23usize
        } else {
            21usize.saturating_add(payload.len())
        };
        let dst = &mut self.term_bufs[bucket];
        Self::ensure_sink_room(
            dst,
            incoming,
            &sinks.term_defs[bucket],
            self.worker_bucket_cap,
        )?;
        encode_term_def_into(dst, eb, payload)?;
        self.hot_term_cache[slot_idx] = (tag, *key22, true);
        if matches!(tag, TAG_NAMED_NODE | TAG_BLANK_NODE | TAG_LITERAL_HASH) {
            if let Some(txt) = text_opt {
                self.sample_prefix(txt);
            }
        }
        Ok(())
    }

    #[inline]
    fn encode_emit_named(
        &mut self,
        iri: &str,
        sinks: &SharedSinks,
    ) -> Result<([u8; 40], usize), StorageError> {
        let eb = EncodedTerm::encode_named_node(iri, &self.salt).to_bytes();
        let key22: &[u8; 22] = eb[8..30].try_into().unwrap();
        let bucket = bucket_for_tag_key22(eb[0], key22, self.buckets);
        let hash22 = fast_hash_tag_key22(eb[0], key22);
        self.emit_def_with_str(&eb, hash22, bucket, Some(iri), sinks)?;
        Ok((eb, bucket))
    }

    #[inline]
    fn process_pred(
        &mut self,
        iri: &str,
        triple_idx: u64,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let (eb, bucket, lpid) = match self.pred_cache.get_pred(iri) {
            Some(hit) => hit,
            None => {
                let (eb, bucket) = self.encode_emit_named(iri, sinks)?;
                let lpid = sinks
                    .pred_table
                    .lock()
                    .map_err(|_| StorageError::Corruption("pred_table lock poisoned".into()))?
                    .intern(iri, &eb, bucket);
                self.pred_cache.put_pred(iri, eb, bucket, lpid);
                (eb, bucket, lpid)
            }
        };
        self.chunk_lpids.push(lpid);
        if lpid == PRED_ID_OVERFLOW {
            self.push_slot(bucket, triple_idx, 1, &eb, sinks)?;
        }
        Ok(())
    }

    #[inline]
    fn process_named(
        &mut self,
        iri: &str,
        role: u8,
        triple_idx: u64,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let hit = if role == 0 {
            self.last_subj.get(iri)
        } else {
            self.obj_iri_cache.get(iri).map(|(_, eb, b)| (eb, b))
        };
        let (eb, bucket) = match hit {
            Some(pair) => pair,
            None => {
                let pair = self.encode_emit_named(iri, sinks)?;
                if role == 0 {
                    self.last_subj.put(iri, pair.0, pair.1);
                } else {
                    self.obj_iri_cache.put(iri, pair.0, pair.1);
                }
                pair
            }
        };
        self.push_slot(bucket, triple_idx, role, &eb, sinks)
    }

    #[inline]
    fn process_borrowed_term(
        &mut self,
        term: BorrowedTerm<'_>,
        role: u8,
        triple_idx: u64,
        shard: usize,
        bnode_session: u64,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        match term {
            BorrowedTerm::NamedNode(iri) => self.process_named(iri, role, triple_idx, sinks),
            BorrowedTerm::BlankNode(raw) => {
                let mut bn = std::mem::take(&mut self.bnode_scratch);
                write_scoped_bnode_label(&mut bn, bnode_session, raw);
                let eb = EncodedTerm::encode_blank_node(&bn, &self.salt).to_bytes();
                let key22: &[u8; 22] = eb[8..30].try_into().unwrap();
                let bucket = bucket_for_tag_key22(eb[0], key22, self.buckets);
                let hash22 = fast_hash_tag_key22(eb[0], key22);
                let res = self.emit_def_with_str(&eb, hash22, bucket, Some(&bn), sinks);
                self.bnode_scratch = bn;
                res?;
                self.push_slot(bucket, triple_idx, role, &eb, sinks)
            }
            BorrowedTerm::Literal {
                lexical,
                datatype,
                lang,
            } => {
                if self.inline_scalars && lang.is_none() {
                    if let Some(inline_id) =
                        datatype.and_then(|dt| encode_inline_literal(lexical, dt))
                    {
                        let b = &mut self.inline_bufs[shard];
                        Self::ensure_buf_room(
                            b,
                            17,
                            &sinks.inline_slots[shard],
                            self.worker_bucket_cap,
                        )?;
                        b.extend_from_slice(&triple_idx.to_le_bytes());
                        b.push(role);
                        b.extend_from_slice(&inline_id.to_le_bytes());
                        return Ok(());
                    }
                }
                let mut fs = std::mem::take(&mut self.frame_scratch);
                let eb_res = EncodedTerm::encode_literal_borrowed(
                    lexical,
                    datatype,
                    lang,
                    None,
                    &self.salt,
                    self.inline_scalars,
                    &mut fs,
                );
                let eb = match eb_res {
                    Ok(e) => e.to_bytes(),
                    Err(e) => {
                        self.frame_scratch = fs;
                        return Err(StorageError::Corruption(format!(
                            "encode literal failed: {e}"
                        )));
                    }
                };
                let key22: &[u8; 22] = eb[8..30].try_into().unwrap();
                let bucket = bucket_for_tag_key22(eb[0], key22, self.buckets);
                let hash22 = fast_hash_tag_key22(eb[0], key22);
                let txt = (eb[0] == TAG_LITERAL_HASH).then_some(fs.as_str());
                let res = self.emit_def_with_str(&eb, hash22, bucket, txt, sinks);
                self.frame_scratch = fs;
                res?;
                self.push_slot(bucket, triple_idx, role, &eb, sinks)
            }
        }
    }

    pub(crate) fn ingest_borrowed_quad(
        &mut self,
        q: BorrowedQuad<'_>,
        triple_idx: u64,
        bnode_session: u64,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let shard = ((triple_idx >> 32) as usize) & (self.join_shards - 1);
        self.process_borrowed_term(q.s, 0, triple_idx, shard, bnode_session, sinks)?;
        self.process_pred(q.p, triple_idx, sinks)?;
        self.process_borrowed_term(q.o, 2, triple_idx, shard, bnode_session, sinks)?;
        if let Some(g) = q.g {
            self.process_named(g, 3, triple_idx, sinks)?;
        }
        Ok(())
    }

    fn process_term(
        &mut self,
        term: &Term,
        role: u8,
        triple_idx: u64,
        shard: usize,
        sinks: &SharedSinks,
    ) -> Result<Option<(u128, TermId)>, StorageError> {
        if self.inline_scalars {
            if let Some(inline_id) = encode_inline_term_id(term) {
                let b = &mut self.inline_bufs[shard];
                Self::ensure_buf_room(b, 17, &sinks.inline_slots[shard], self.worker_bucket_cap)?;
                b.extend_from_slice(&triple_idx.to_le_bytes());
                b.push(role);
                b.extend_from_slice(&inline_id.to_le_bytes());
                return Ok(None);
            }
        }
        if let Term::NamedNode(nn) = term {
            self.process_named(&nn.0, role, triple_idx, sinks)?;
            return Ok(None);
        }
        let eb = EncodedTerm::encode_for_format(term, &self.salt, self.inline_scalars)
            .map_err(|e| StorageError::Corruption(format!("encode term failed: {e}")))?
            .to_bytes();
        let key22: &[u8; 22] = eb[8..30].try_into().unwrap();
        let bucket = bucket_for_tag_key22(eb[0], key22, self.buckets);
        let hash22 = fast_hash_tag_key22(eb[0], key22);
        let owned_ft: String;
        let txt: Option<&str> = match term {
            Term::BlankNode(bn) => Some(bn.as_str()),
            Term::Literal(_) if eb[0] == TAG_LITERAL_HASH => {
                owned_ft = frame_text(term);
                Some(owned_ft.as_str())
            }
            _ => None,
        };
        self.emit_def_with_str(&eb, hash22, bucket, txt, sinks)?;
        self.push_slot(bucket, triple_idx, role, &eb, sinks)?;
        if let Term::Triple(tt) = term {
            return Ok(Some((self.collect_triple_term(tt, 0, sinks)?, 0)));
        }
        Ok(None)
    }

    pub(crate) fn ingest_quad(
        &mut self,
        q: &Quad,
        triple_idx: u64,
        has_tt: &mut bool,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let shard = ((triple_idx >> 32) as usize) & (self.join_shards - 1);
        if matches!(q.s, Term::Triple(_)) || matches!(q.o, Term::Triple(_)) {
            *has_tt = true;
        }
        self.process_term(&q.s, 0, triple_idx, shard, sinks)?;
        self.process_pred(&q.p.0, triple_idx, sinks)?;
        let o_tt = self.process_term(&q.o, 2, triple_idx, shard, sinks)?;
        if let Some(ref g) = q.g {
            self.process_named(&g.0, 3, triple_idx, sinks)?;
        }
        if q.p.0 == RDFS_REIFIES {
            if let Some((tt_hash, _)) = o_tt {
                let rbuf = &mut self.reifier_bufs[shard];
                Self::ensure_buf_room(
                    rbuf,
                    24,
                    &sinks.reifier_refs[shard],
                    self.worker_bucket_cap,
                )?;
                rbuf.extend_from_slice(&triple_idx.to_le_bytes());
                rbuf.extend_from_slice(&tt_hash.to_le_bytes());
            }
        }
        Ok(())
    }

    pub(crate) fn intern_empty_graph(
        &mut self,
        g: &NamedNode,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        let (eb, _) = self.encode_emit_named(&g.0, sinks)?;
        self.extra_graph_buf
            .push((eb[0], eb[8..30].try_into().unwrap()));
        Ok(())
    }
}
