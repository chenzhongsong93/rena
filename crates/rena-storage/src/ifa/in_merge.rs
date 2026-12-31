#![cfg_attr(target_arch = "wasm32", allow(dead_code, unused_imports))]
//! `#192` 超节点 `ifa_in` 有界扇入（`<= 64` 句柄）多趟外部 K 路归并与 RAII 临时文件清理

use crate::error::StorageError;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

pub(crate) const IFA_IN_MERGE_FANIN: usize = 64;
static TEMP_RUN_SEQ: AtomicU64 = AtomicU64::new(1);

/// RAII 外部归并临时 run 清理守卫（任一出错/提前返回亦保证磁盘零残留）
pub(crate) struct TempRunFilesGuard(pub(crate) Vec<PathBuf>);

impl Drop for TempRunFilesGuard {
    fn drop(&mut self) {
        for p in self.0.drain(..) {
            let _ = std::fs::remove_file(p);
        }
    }
}

struct HeapRunRec(u32, u64, usize);
impl PartialEq for HeapRunRec {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0 && self.1 == o.1
    }
}
impl Eq for HeapRunRec {}
impl PartialOrd for HeapRunRec {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for HeapRunRec {
    fn cmp(&self, o: &Self) -> Ordering {
        o.0.cmp(&self.0).then_with(|| o.1.cmp(&self.1))
    }
}

fn read_run_pair(r: &mut BufReader<File>) -> Result<Option<(u32, u64)>, StorageError> {
    let mut buf = [0u8; 12];
    match r.read_exact(&mut buf) {
        Ok(()) => Ok(Some((
            u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            u64::from_le_bytes(buf[4..12].try_into().unwrap()),
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(e) => Err(StorageError::Io(e)),
    }
}

pub(crate) fn spill_sorted_ps_run(
    scratch_dir: &Path,
    guard: &mut TempRunFilesGuard,
    chunk: &mut Vec<(u32, u64)>,
) -> Result<PathBuf, StorageError> {
    chunk.sort_unstable();
    let seq = TEMP_RUN_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let path = scratch_dir.join(format!("ifa_in_merge_{seq}.run.tmp"));
    guard.0.push(path.clone());
    let f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&path)?;
    let mut w = BufWriter::with_capacity(64 * 1024, f);
    for &(p, s) in chunk.iter() {
        w.write_all(&p.to_le_bytes())?;
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()?;
    chunk.clear();
    Ok(path)
}

fn merge_fanin_slice(
    run_paths: &[PathBuf],
    mut on_pair: impl FnMut(u32, u64) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut readers: Vec<BufReader<File>> = run_paths
        .iter()
        .map(|p| Ok(BufReader::with_capacity(64 * 1024, File::open(p)?)))
        .collect::<Result<Vec<_>, StorageError>>()?;
    let mut heap = BinaryHeap::with_capacity(readers.len());
    for (idx, r) in readers.iter_mut().enumerate() {
        if let Some((p, s)) = read_run_pair(r)? {
            heap.push(HeapRunRec(p, s, idx));
        }
    }
    let mut prev: Option<(u32, u64)> = None;
    while let Some(HeapRunRec(p, s, idx)) = heap.pop() {
        if prev != Some((p, s)) {
            on_pair(p, s)?;
            prev = Some((p, s));
        }
        if let Some((np, ns)) = read_run_pair(&mut readers[idx])? {
            heap.push(HeapRunRec(np, ns, idx));
        }
    }
    drop(readers);
    Ok(())
}

/// 有界扇入（每次至多打开 `<= 64` 句柄）多趟归并排序后的 `(p, s)` 临时 run 并及时释放已消费临时文件
pub(crate) fn merge_ps_runs_bounded(
    scratch_dir: &Path,
    guard: &mut TempRunFilesGuard,
    mut run_paths: Vec<PathBuf>,
    on_pair: impl FnMut(u32, u64) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    while run_paths.len() > IFA_IN_MERGE_FANIN {
        let mut next_pass = Vec::with_capacity(run_paths.len().div_ceil(IFA_IN_MERGE_FANIN));
        let mut consumed = HashSet::new();
        for chunk in run_paths.chunks(IFA_IN_MERGE_FANIN) {
            if chunk.len() == 1 {
                next_pass.push(chunk[0].clone());
                continue;
            }
            let seq = TEMP_RUN_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let out_path = scratch_dir.join(format!("ifa_in_merge_{seq}.run.tmp"));
            guard.0.push(out_path.clone());
            let f = OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&out_path)?;
            let mut w = BufWriter::with_capacity(64 * 1024, f);
            merge_fanin_slice(chunk, |p, s| {
                w.write_all(&p.to_le_bytes())?;
                w.write_all(&s.to_le_bytes())?;
                Ok(())
            })?;
            w.flush()?;
            drop(w);
            for p in chunk {
                let _ = std::fs::remove_file(p);
                consumed.insert(p.clone());
            }
            next_pass.push(out_path);
        }
        guard.0.retain(|p| !consumed.contains(p));
        run_paths = next_pass;
    }
    merge_fanin_slice(&run_paths, on_pair)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_pass_fanin_merges_130_runs_deduped_and_cleans_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let mut guard = TempRunFilesGuard(Vec::new());
        let mut runs = Vec::new();
        for i in (0..130u64).rev() {
            let mut buf = vec![((i % 7) as u32, i), ((i % 7) as u32, i + 1)];
            runs.push(spill_sorted_ps_run(dir.path(), &mut guard, &mut buf).unwrap());
        }
        let mut out = Vec::new();
        merge_ps_runs_bounded(dir.path(), &mut guard, runs, |p, s| {
            out.push((p, s));
            Ok(())
        })
        .unwrap();
        drop(guard);
        assert!(
            out.windows(2).all(|w| w[0] < w[1]),
            "output must be strictly ascending"
        );
        assert_eq!(out.len(), 260);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
