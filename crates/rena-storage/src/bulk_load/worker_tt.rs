//! Stage 1 `TripleTerm` 叶子/定义递归采集与前缀预采样助手（从 `worker.rs` 拆分保持职责聚焦）。

use super::worker::{SharedSinks, WorkerState};
use crate::error::StorageError;
use crate::node::tt_store::{
    TtRecord, TT_MEMBER_BN, TT_MEMBER_LIT, TT_MEMBER_NN, TT_MEMBER_TRIPLE,
};
use rena_rdf::encoded::{frame_text, hash_frame_text, EncodedTerm};
use rena_rdf::term::Term;
use rena_rdf::triple_term::TripleTerm;

const WORKER_CACHE_LIMIT: usize = 8_192;
const MAX_TT_DEPTH: usize = 64;

impl WorkerState {
    #[inline]
    pub(super) fn sample_prefix(&mut self, text: &str) {
        self.prefix_sketch.observe(text);
    }

    fn record_leaf(
        &mut self,
        hash: u128,
        text: &str,
        sinks: &SharedSinks,
    ) -> Result<(), StorageError> {
        if self.seen_leaf_hashes.len() >= WORKER_CACHE_LIMIT {
            self.seen_leaf_hashes.clear();
        }
        if !self.seen_leaf_hashes.insert(hash) {
            return Ok(());
        }
        let b = text.as_bytes();
        Self::ensure_buf_room(
            &mut self.tt_leaf_buf,
            20 + b.len(),
            &sinks.tt_leaves,
            self.worker_bucket_cap,
        )?;
        self.tt_leaf_buf.extend_from_slice(&hash.to_le_bytes());
        self.tt_leaf_buf
            .extend_from_slice(&(b.len() as u32).to_le_bytes());
        self.tt_leaf_buf.extend_from_slice(b);
        Ok(())
    }

    fn collect_tt_member(
        &mut self,
        t: &Term,
        depth: usize,
        sinks: &SharedSinks,
    ) -> Result<(u128, u64), StorageError> {
        let enc = EncodedTerm::encode_for_format(t, &self.salt, self.inline_scalars)
            .map_err(|e| StorageError::Corruption(format!("encode tt member failed: {e}")))?;
        match t {
            Term::Triple(inner) => Ok((
                self.collect_triple_term(inner, depth + 1, sinks)?,
                TT_MEMBER_TRIPLE,
            )),
            Term::NamedNode(nn) => {
                let h = enc.payload_hash();
                self.record_leaf(h, &nn.0, sinks)?;
                Ok((h, TT_MEMBER_NN))
            }
            Term::BlankNode(b) => {
                let h = enc.payload_hash();
                self.record_leaf(h, b, sinks)?;
                Ok((h, TT_MEMBER_BN))
            }
            Term::Literal(_) => {
                let ft = frame_text(t);
                let h = hash_frame_text(&ft, &self.salt);
                self.record_leaf(h, &ft, sinks)?;
                Ok((h, TT_MEMBER_LIT))
            }
        }
    }

    pub(super) fn collect_triple_term(
        &mut self,
        tt: &TripleTerm,
        depth: usize,
        sinks: &SharedSinks,
    ) -> Result<u128, StorageError> {
        if depth > MAX_TT_DEPTH {
            return Err(StorageError::Corruption(
                "bulk-load TripleTerm 嵌套深度超过 64".into(),
            ));
        }
        let term = Term::Triple(std::sync::Arc::new(tt.clone()));
        let enc = EncodedTerm::encode_for_format(&term, &self.salt, self.inline_scalars)
            .map_err(|e| StorageError::Corruption(format!("encode triple term failed: {e}")))?;
        let tt_hash = enc.payload_hash();
        if self.seen_tt_hashes.len() >= WORKER_CACHE_LIMIT {
            self.seen_tt_hashes.clear();
        }
        if self.seen_tt_hashes.contains(&tt_hash) {
            return Ok(tt_hash);
        }
        let (s_hash, s_kind) = self.collect_tt_member(tt.s(), depth, sinks)?;
        let p_hash = EncodedTerm::encode_named_node(&tt.p.0, &self.salt).payload_hash();
        self.record_leaf(p_hash, &tt.p.0, sinks)?;
        let (o_hash, o_kind) = self.collect_tt_member(tt.o(), depth, sinks)?;
        let rec = TtRecord {
            s_hash,
            p_hash,
            o_hash,
            flags: (s_kind << 8) | (o_kind << 10),
        };
        self.seen_tt_hashes.insert(tt_hash);
        Self::ensure_buf_room(
            &mut self.tt_def_buf,
            72,
            &sinks.tt_defs,
            self.worker_bucket_cap,
        )?;
        self.tt_def_buf.extend_from_slice(&tt_hash.to_le_bytes());
        self.tt_def_buf.extend_from_slice(&rec.to_bytes());
        Ok(tt_hash)
    }
}
