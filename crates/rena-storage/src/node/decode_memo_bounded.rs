//! Pure positive memo: FIFO lookup retains the original read lock path.
//! Eviction drops only cached Terms, never dictionary IDs/history/read roots.
use super::CachePadded;
use rena_rdf::{dict::TermId, term::Term, triple_term::TripleTerm};
use std::{
    collections::{HashMap, VecDeque},
    mem::size_of,
    sync::{Arc, RwLock},
};
const MAX_ENTRIES: usize = 8192;
const MAX_PAYLOAD_BYTES: usize = 16 * 1024 * 1024;
const SHARDS: usize = 64;
const SHARD_MAX_ENTRIES: usize = MAX_ENTRIES / SHARDS;
const SHARD_MAX_PAYLOAD_BYTES: usize = MAX_PAYLOAD_BYTES / SHARDS;
const MAX_WEIGHT_DEPTH: usize = 64;
const ARC_HEADER_BYTES: usize = 2 * size_of::<usize>();
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Id(TermId),
    Ordinal(u32),
}
struct Entry {
    value: Arc<Term>,
    payload_bytes: usize,
}
pub(super) struct DecodeMemo {
    entries: HashMap<Key, Entry>,
    order: VecDeque<Key>,
    payload_bytes: usize,
    max_entries: usize,
    max_payload_bytes: usize,
}
impl Default for DecodeMemo {
    fn default() -> Self {
        Self::with_limits(MAX_ENTRIES, MAX_PAYLOAD_BYTES)
    }
}
impl DecodeMemo {
    fn with_limits(max_entries: usize, max_payload_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            payload_bytes: 0,
            max_entries,
            max_payload_bytes,
        }
    }
    pub(super) fn get_id(&self, id: TermId) -> Option<&Arc<Term>> {
        self.entries.get(&Key::Id(id)).map(|e| &e.value)
    }
    pub(super) fn get_ordinal(&self, ordinal: u32) -> Option<&Arc<Term>> {
        self.entries.get(&Key::Ordinal(ordinal)).map(|e| &e.value)
    }
    pub(super) fn insert_id(&mut self, id: TermId, term: &Term) {
        self.insert(Key::Id(id), term);
    }
    pub(super) fn insert_ordinal(&mut self, ordinal: u32, term: &Term) {
        self.insert(Key::Ordinal(ordinal), term);
    }
    pub(super) fn resources(&self) -> (usize, usize, usize, usize) {
        (
            self.entries.len(),
            self.payload_bytes,
            self.max_entries,
            self.max_payload_bytes,
        )
    }
    pub(super) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.payload_bytes = 0;
    }
    fn insert(&mut self, key: Key, term: &Term) {
        if self.entries.contains_key(&key) || self.max_entries == 0 {
            return;
        }
        // Deep/oversized terms skip optional retention before a large clone;
        // their authoritative decode and returned value are never rejected.
        let Some(lower) = term_min_bytes(term, 0) else {
            return;
        };
        if lower > self.max_payload_bytes {
            return;
        }
        let value = Arc::new(term.clone());
        // Actual cloned String capacities, not len or a serialized guess.
        // Shared triple children may be counted repeatedly, conservatively.
        let Some(bytes) = payload_bytes(value.as_ref()) else {
            return;
        };
        if bytes > self.max_payload_bytes {
            return;
        }
        while self.entries.len() >= self.max_entries
            || self
                .payload_bytes
                .checked_add(bytes)
                .is_none_or(|n| n > self.max_payload_bytes)
        {
            let Some(old) = self.order.pop_front() else {
                return;
            };
            if let Some(entry) = self.entries.remove(&old) {
                self.payload_bytes -= entry.payload_bytes;
            }
        }
        self.payload_bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                value,
                payload_bytes: bytes,
            },
        );
        self.order.push_back(key);
    }
}

/// 64-shard cache-line-padded decode memo retaining exact aggregate entry/byte
/// bounds (8192 / 16 MiB) while eliminating RwLock contention and false sharing.
pub(super) struct ShardedDecodeMemo {
    shards: Box<[CachePadded<RwLock<DecodeMemo>>; SHARDS]>,
}

impl Default for ShardedDecodeMemo {
    fn default() -> Self {
        Self::new()
    }
}

impl ShardedDecodeMemo {
    pub(super) fn new() -> Self {
        Self {
            shards: Box::new(std::array::from_fn(|_| {
                CachePadded(RwLock::new(DecodeMemo::with_limits(
                    SHARD_MAX_ENTRIES,
                    SHARD_MAX_PAYLOAD_BYTES,
                )))
            })),
        }
    }

    #[inline]
    pub(super) fn shard_for_id(&self, id: TermId) -> &RwLock<DecodeMemo> {
        let idx = ((id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize) & (SHARDS - 1);
        &self.shards[idx].0
    }

    #[inline]
    pub(super) fn shard_for_ordinal(&self, ordinal: u32) -> &RwLock<DecodeMemo> {
        let idx =
            (((ordinal as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) as usize) & (SHARDS - 1);
        &self.shards[idx].0
    }

    #[inline]
    pub(super) fn shards(&self) -> &[CachePadded<RwLock<DecodeMemo>>; SHARDS] {
        &self.shards
    }
}

#[inline]
fn term_min_bytes(term: &Term, depth: usize) -> Option<usize> {
    size_of::<Term>()
        .checked_add(ARC_HEADER_BYTES)?
        .checked_add(term_min_heap(term, depth)?)
}

fn term_min_heap(term: &Term, depth: usize) -> Option<usize> {
    if depth > MAX_WEIGHT_DEPTH {
        return None;
    }
    match term {
        Term::NamedNode(n) => Some(n.0.len()),
        Term::BlankNode(s) => Some(s.len()),
        Term::Literal(l) => l
            .lexical
            .len()
            .checked_add(l.datatype.as_ref().map_or(0, |n| n.0.len()))?
            .checked_add(l.lang.as_ref().map_or(0, |s| s.len())),
        Term::Triple(t) => size_of::<TripleTerm>()
            .checked_add(ARC_HEADER_BYTES)?
            .checked_add(2 * size_of::<Term>())?
            .checked_add(t.p.0.len())?
            .checked_add(term_min_heap(&t.s, depth + 1)?)?
            .checked_add(term_min_heap(&t.o, depth + 1)?),
    }
}
fn payload_bytes(term: &Term) -> Option<usize> {
    size_of::<Term>()
        .checked_add(ARC_HEADER_BYTES)?
        .checked_add(term_heap(term, 0)?)
}
fn term_heap(term: &Term, depth: usize) -> Option<usize> {
    if depth > MAX_WEIGHT_DEPTH {
        return None;
    }
    match term {
        Term::NamedNode(n) => Some(n.0.capacity()),
        Term::BlankNode(s) => Some(s.capacity()),
        Term::Literal(l) => l
            .lexical
            .capacity()
            .checked_add(l.datatype.as_ref().map_or(0, |n| n.0.capacity()))?
            .checked_add(l.lang.as_ref().map_or(0, |s| s.capacity())),
        Term::Triple(t) => size_of::<TripleTerm>()
            .checked_add(ARC_HEADER_BYTES)?
            .checked_add(2 * size_of::<Term>())?
            .checked_add(t.p.0.capacity())?
            .checked_add(term_heap(&t.s, depth + 1)?)?
            .checked_add(term_heap(&t.o, depth + 1)?),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use rena_rdf::{Literal, NamedNode};
    #[test]
    fn actual_capacity_and_cache_arc_retirement_under_combined_entry_and_payload_bounds() {
        let mut text = String::with_capacity(4096);
        text.push_str("short");
        let term = Term::Literal(Literal {
            lexical: text,
            datatype: Some(NamedNode::new("urn:datatype")),
            lang: Some("en".into()),
            dir: None,
        });
        assert!(payload_bytes(&term).unwrap() >= 4096 + size_of::<Term>());
        let mut exact = DecodeMemo::with_limits(2, 8192);
        exact.insert_id(99, &term);
        let actual = exact.get_id(99).unwrap();
        assert_eq!(exact.resources().1, payload_bytes(actual.as_ref()).unwrap());
        let mut memo = DecodeMemo::with_limits(2, 4096);
        memo.insert_id(1, &Term::BlankNode("original".into()));
        let weak = Arc::downgrade(memo.get_id(1).unwrap());
        memo.insert_ordinal(1, &Term::BlankNode("ordinal-domain".into()));
        assert!(memo.get_id(1).is_some() && memo.get_ordinal(1).is_some());
        memo.insert_id(2, &Term::BlankNode("next".into()));
        assert!(memo.get_id(1).is_none() && weak.upgrade().is_none());
        assert!(memo.get_ordinal(1).is_some());
        for id in 3..100 {
            memo.insert_id(id, &Term::BlankNode("x".repeat(1000)));
        }
        let (entries, bytes, entry_cap, byte_cap) = memo.resources();
        assert!(entries <= entry_cap && bytes <= byte_cap && memo.order.len() == entries);
    }
    #[test]
    fn oversized_deep_and_repeated_keys_never_grow_retention_or_change_existing_values() {
        let mut memo = DecodeMemo::with_limits(3, 1024);
        let term = Term::BlankNode("kept".into());
        memo.insert_id(7, &term);
        let kept = Arc::downgrade(memo.get_id(7).unwrap());
        for _ in 0..100 {
            memo.insert_id(7, &term);
        }
        memo.insert_id(8, &Term::BlankNode("x".repeat(2048)));
        let mut deep = Term::BlankNode("leaf".into());
        for _ in 0..MAX_WEIGHT_DEPTH + 2 {
            deep = Term::Triple(Arc::new(TripleTerm::new(
                Term::BlankNode("s".into()),
                NamedNode::new("urn:p"),
                deep,
            )));
        }
        memo.insert_id(9, &deep);
        assert!(memo.get_id(8).is_none() && memo.get_id(9).is_none());
        assert!(memo.get_id(7).unwrap().as_ref() == &term && kept.upgrade().is_some());
        assert_eq!(memo.entries.len(), 1);
        assert_eq!(memo.order.len(), 1);
    }
}
