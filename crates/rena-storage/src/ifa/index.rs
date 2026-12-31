//! IFA 复合体（T1-T5 独立测试路径）：`IfaSnapshot`（内存查询权威）+ `Option<IfaStore>`。
//! T6 起装配路径（`DiskDataset`）直接使用 `IfaSnapshot` + `IfaStore`。

use crate::error::StorageError;
use crate::ifa::edge_page::EdgePageStore;
use crate::ifa::{Direction, IfaSnapshot, IfaStore};
use crate::index::{EdgeKey, Rec48, RecSet};
use crate::page::PageStore;
use crate::wal::QuadRec;
use std::path::Path;

#[derive(Default)]
pub struct IfaIndex {
    pub(super) snap: IfaSnapshot,
    store: Option<IfaStore>,
}

impl IfaIndex {
    /// 带 Edge Page 存储打开（T4 阈值切换独立测试用；直写正式路径仅为独立测试用）
    pub fn open_with_edge_page(dir: &Path) -> Result<Self, StorageError> {
        Ok(Self {
            snap: IfaSnapshot::default(),
            store: Some(IfaStore {
                edge: EdgePageStore::create(&dir.join("edge_page"))?,
            }),
        })
    }

    pub fn insert_out(&mut self, s: u64, p: u32, o: u64) -> bool {
        let was_dense = self.snap.is_edge_page(s);
        let inserted = self.snap.insert_out(s, p, o);
        if inserted && self.snap.is_edge_page(s) {
            if let Some(store) = self.store.as_mut() {
                if !was_dense {
                    for r in self.snap.out_edges(s) {
                        let _ = store.edge.insert_edge(EdgeKey::new(
                            s,
                            Direction::Out,
                            r.predicate,
                            r.object,
                            0,
                        ));
                    }
                } else {
                    let _ = store
                        .edge
                        .insert_edge(EdgeKey::new(s, Direction::Out, p, o, 0));
                }
                let _ = store.edge.flush();
            }
        }
        inserted
    }

    pub fn remove_out(&mut self, s: u64, p: u32, o: u64) -> bool {
        let was_dense = self.snap.is_edge_page(s);
        let removed = self.snap.remove_out(s, p, o);
        if removed && was_dense {
            if let Some(store) = self.store.as_mut() {
                let _ = store
                    .edge
                    .remove_edge(EdgeKey::new(s, Direction::Out, p, o, 0));
                let _ = store.edge.flush();
            }
        }
        removed
    }

    pub fn neighbors_out(&self, s: u64, p: Option<u32>) -> Vec<u64> {
        self.snap.neighbors_out(s, p)
    }

    pub fn neighbors_in(&self, o: u64, p: Option<u32>) -> Vec<u64> {
        self.snap.neighbors_in(o, p)
    }

    pub fn out_degree(&self, s: u64) -> usize {
        self.snap.out_degree(s)
    }

    pub fn in_degree(&self, o: u64) -> usize {
        self.snap.in_degree(o)
    }

    pub fn is_edge_page(&self, s: u64) -> bool {
        self.snap.is_edge_page(s)
    }

    pub fn contains_out(&self, s: u64, p: u32, o: u64) -> bool {
        self.snap.contains_out(s, p, o)
    }

    pub fn write_out_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        self.snap.write_out_pages(ps)
    }

    pub fn write_in_pages(&self, ps: &PageStore) -> Result<u32, StorageError> {
        self.snap.write_in_pages(ps)
    }

    pub fn load_out_pages(ps: &PageStore, n: u32) -> Result<Self, StorageError> {
        Ok(Self {
            snap: IfaSnapshot::load_out_pages(ps, n)?,
            store: None,
        })
    }

    pub fn load_in_pages(ps: &PageStore, n: u32) -> Result<RecSet<Rec48>, StorageError> {
        IfaSnapshot::load_in_pages(ps, n)
    }

    pub fn apply_insert_batch(&mut self, qs: &[QuadRec]) {
        self.snap.apply_insert_batch(qs)
    }

    pub fn apply_remove_batch(&mut self, qs: &[QuadRec]) {
        self.snap.apply_remove_batch(qs)
    }
}
