//! 外部有界排序原语、`BinSortStream`（零单 run 溢写）、`64 KiB` 批量二进制 I/O 与分片 Quad 组装流（Issue `#214`）。

use super::open_buf_writer;
use super::par_sort::par_sort_unstable;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, DEFAULT_GRAPH};
use rena_rdf::dict::term_id_ordinal;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const DEFAULT_BATCH_IO_BYTES: usize = 64 * 1024;

pub(crate) trait BinRec: Copy + Ord {
    const REC_SIZE: usize;
    fn decode_rec(b: &[u8]) -> Self;
    fn encode_rec(&self, b: &mut [u8]);
}

impl BinRec for (u64, u8, u64) {
    const REC_SIZE: usize = 17;
    #[inline]
    fn decode_rec(b: &[u8]) -> Self {
        (
            u64::from_le_bytes(b[0..8].try_into().unwrap()),
            b[8],
            u64::from_le_bytes(b[9..17].try_into().unwrap()),
        )
    }
    #[inline]
    fn encode_rec(&self, b: &mut [u8]) {
        b[0..8].copy_from_slice(&self.0.to_le_bytes());
        b[8] = self.1;
        b[9..17].copy_from_slice(&self.2.to_le_bytes());
    }
}

impl BinRec for (u64, u128) {
    const REC_SIZE: usize = 24;
    #[inline]
    fn decode_rec(b: &[u8]) -> Self {
        (
            u64::from_le_bytes(b[0..8].try_into().unwrap()),
            u128::from_le_bytes(b[8..24].try_into().unwrap()),
        )
    }
    #[inline]
    fn encode_rec(&self, b: &mut [u8]) {
        b[0..8].copy_from_slice(&self.0.to_le_bytes());
        b[8..24].copy_from_slice(&self.1.to_le_bytes());
    }
}

impl BinRec for Rec24 {
    const REC_SIZE: usize = 24;
    #[inline]
    fn decode_rec(b: &[u8]) -> Self {
        Rec24::new(
            u64::from_le_bytes(b[0..8].try_into().unwrap()),
            u64::from_le_bytes(b[8..16].try_into().unwrap()),
            u64::from_le_bytes(b[16..24].try_into().unwrap()),
        )
    }
    #[inline]
    fn encode_rec(&self, b: &mut [u8]) {
        b[0..8].copy_from_slice(&self.a.to_le_bytes());
        b[8..16].copy_from_slice(&self.b.to_le_bytes());
        b[16..24].copy_from_slice(&self.c.to_le_bytes());
    }
}

impl BinRec for Rec32 {
    const REC_SIZE: usize = 32;
    #[inline]
    fn decode_rec(b: &[u8]) -> Self {
        Rec32::new(
            u64::from_le_bytes(b[0..8].try_into().unwrap()),
            u64::from_le_bytes(b[8..16].try_into().unwrap()),
            u64::from_le_bytes(b[16..24].try_into().unwrap()),
            u64::from_le_bytes(b[24..32].try_into().unwrap()),
        )
    }
    #[inline]
    fn encode_rec(&self, b: &mut [u8]) {
        b[0..8].copy_from_slice(&self.g.to_le_bytes());
        b[8..16].copy_from_slice(&self.a.to_le_bytes());
        b[16..24].copy_from_slice(&self.b.to_le_bytes());
        b[24..32].copy_from_slice(&self.c.to_le_bytes());
    }
}

/// 固定批量字节缓冲二进制读取器（默认 `>= 64 KiB`，消除逐条 `read_exact` 系统调用）。
pub(crate) struct BatchedBinReader<T: BinRec> {
    file: File,
    buf: Vec<u8>,
    pos: usize,
    filled: usize,
    _marker: std::marker::PhantomData<T>,
}

impl<T: BinRec> BatchedBinReader<T> {
    pub(crate) fn open(path: &Path, buf_cap: usize) -> Result<Self, StorageError> {
        let cap = buf_cap.max(DEFAULT_BATCH_IO_BYTES);
        let aligned = (cap / T::REC_SIZE).max(1) * T::REC_SIZE;
        Ok(Self {
            file: File::open(path)?,
            buf: vec![0u8; aligned],
            pos: 0,
            filled: 0,
            _marker: std::marker::PhantomData,
        })
    }

    #[inline]
    pub(crate) fn next_rec(&mut self) -> Result<Option<T>, StorageError> {
        if self.pos + T::REC_SIZE > self.filled {
            let rem = self.filled - self.pos;
            if rem > 0 {
                self.buf.copy_within(self.pos..self.filled, 0);
            }
            self.pos = 0;
            self.filled = rem;
            while self.filled < T::REC_SIZE {
                let n = self.file.read(&mut self.buf[self.filled..])?;
                if n == 0 {
                    if self.filled == 0 {
                        return Ok(None);
                    }
                    return Err(StorageError::Corruption(
                        "truncated binary record in bulk-load stream".into(),
                    ));
                }
                self.filled += n;
            }
        }
        let rec = T::decode_rec(&self.buf[self.pos..self.pos + T::REC_SIZE]);
        self.pos += T::REC_SIZE;
        Ok(Some(rec))
    }
}

/// 固定批量字节缓冲二进制写入器。
pub(crate) struct BatchedBinWriter<T: BinRec> {
    file: File,
    buf: Vec<u8>,
    cap: usize,
    _marker: std::marker::PhantomData<T>,
}

impl<T: BinRec> BatchedBinWriter<T> {
    pub(crate) fn open(path: &Path, buf_cap: usize) -> Result<Self, StorageError> {
        let cap = buf_cap.max(DEFAULT_BATCH_IO_BYTES);
        let aligned = (cap / T::REC_SIZE).max(1) * T::REC_SIZE;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        Ok(Self {
            file,
            buf: Vec::with_capacity(aligned),
            cap: aligned,
            _marker: std::marker::PhantomData,
        })
    }

    #[inline]
    pub(crate) fn write_rec(&mut self, item: &T) -> Result<(), StorageError> {
        let start = self.buf.len();
        self.buf.resize(start + T::REC_SIZE, 0);
        item.encode_rec(&mut self.buf[start..start + T::REC_SIZE]);
        if self.buf.len() >= self.cap {
            self.file.write_all(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    pub(crate) fn flush(&mut self) -> Result<(), StorageError> {
        if !self.buf.is_empty() {
            self.file.write_all(&self.buf)?;
            self.buf.clear();
        }
        self.file.flush()?;
        Ok(())
    }
}

struct HeapNode<T: Ord>(T, usize);
impl<T: Ord> PartialEq for HeapNode<T> {
    fn eq(&self, o: &Self) -> bool {
        self.0 == o.0
    }
}
impl<T: Ord> Eq for HeapNode<T> {}
impl<T: Ord> PartialOrd for HeapNode<T> {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl<T: Ord> Ord for HeapNode<T> {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        o.0.cmp(&self.0)
    }
}

pub(crate) struct BinRunMerger<T: BinRec> {
    readers: Vec<BatchedBinReader<T>>,
    heap: BinaryHeap<HeapNode<T>>,
    prev: Option<T>,
    dedup: bool,
}

impl<T: BinRec> BinRunMerger<T> {
    pub(crate) fn open(
        paths: &[PathBuf],
        dedup: bool,
        buf_cap: usize,
    ) -> Result<Self, StorageError> {
        let mut readers = Vec::with_capacity(paths.len());
        let mut heap = BinaryHeap::with_capacity(paths.len());
        for p in paths {
            if std::fs::metadata(p).map_or(0, |m| m.len()) == 0 {
                continue;
            }
            let mut r = BatchedBinReader::<T>::open(p, buf_cap)?;
            if let Some(first) = r.next_rec()? {
                let idx = readers.len();
                readers.push(r);
                heap.push(HeapNode(first, idx));
            }
        }
        Ok(Self {
            readers,
            heap,
            prev: None,
            dedup,
        })
    }
}

impl<T: BinRec> Iterator for BinRunMerger<T> {
    type Item = Result<T, StorageError>;
    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let HeapNode(val, idx) = self.heap.pop()?;
            match self.readers[idx].next_rec() {
                Ok(Some(nv)) => self.heap.push(HeapNode(nv, idx)),
                Ok(None) => {}
                Err(e) => return Some(Err(e)),
            }
            if self.dedup && self.prev == Some(val) {
                continue;
            }
            self.prev = Some(val);
            return Some(Ok(val));
        }
    }
}

/// 统一归并输出流（消除单 run 写盘与 1/2 路堆开销）。
pub(crate) enum BinSortStream<T: BinRec> {
    InMem(std::vec::IntoIter<T>),
    SingleFile {
        rdr: BatchedBinReader<T>,
        dedup: bool,
        prev: Option<T>,
    },
    TwoWay {
        a: BatchedBinReader<T>,
        b: BatchedBinReader<T>,
        cur_a: Option<T>,
        cur_b: Option<T>,
        dedup: bool,
        prev: Option<T>,
    },
    External(BinRunMerger<T>),
}

impl<T: BinRec> Iterator for BinSortStream<T> {
    type Item = Result<T, StorageError>;
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::InMem(it) => it.next().map(Ok),
            Self::SingleFile { rdr, dedup, prev } => loop {
                match rdr.next_rec() {
                    Ok(Some(v)) => {
                        if *dedup && *prev == Some(v) {
                            continue;
                        }
                        *prev = Some(v);
                        return Some(Ok(v));
                    }
                    Ok(None) => return None,
                    Err(e) => return Some(Err(e)),
                }
            },
            Self::TwoWay {
                a,
                b,
                cur_a,
                cur_b,
                dedup,
                prev,
            } => loop {
                let take_a = match (*cur_a, *cur_b) {
                    (Some(va), Some(vb)) => va <= vb,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (None, None) => return None,
                };
                let v = if take_a {
                    let out = cur_a.take().unwrap();
                    match a.next_rec() {
                        Ok(nv) => *cur_a = nv,
                        Err(e) => return Some(Err(e)),
                    }
                    out
                } else {
                    let out = cur_b.take().unwrap();
                    match b.next_rec() {
                        Ok(nv) => *cur_b = nv,
                        Err(e) => return Some(Err(e)),
                    }
                    out
                };
                if *dedup && *prev == Some(v) {
                    continue;
                }
                *prev = Some(v);
                return Some(Ok(v));
            },
            Self::External(m) => m.next(),
        }
    }
}

pub(crate) fn open_merged_stream<T: BinRec>(
    paths: &[PathBuf],
    dedup: bool,
    buf_cap: usize,
) -> Result<BinSortStream<T>, StorageError> {
    let non_empty: Vec<PathBuf> = paths
        .iter()
        .filter(|p| std::fs::metadata(p).map_or(0, |m| m.len()) > 0)
        .cloned()
        .collect();
    match non_empty.len() {
        0 => Ok(BinSortStream::InMem(Vec::new().into_iter())),
        1 => Ok(BinSortStream::SingleFile {
            rdr: BatchedBinReader::open(&non_empty[0], buf_cap)?,
            dedup,
            prev: None,
        }),
        2 => {
            let mut a = BatchedBinReader::open(&non_empty[0], buf_cap)?;
            let mut b = BatchedBinReader::open(&non_empty[1], buf_cap)?;
            let cur_a = a.next_rec()?;
            let cur_b = b.next_rec()?;
            Ok(BinSortStream::TwoWay {
                a,
                b,
                cur_a,
                cur_b,
                dedup,
                prev: None,
            })
        }
        _ => Ok(BinSortStream::External(BinRunMerger::open(
            &non_empty, dedup, buf_cap,
        )?)),
    }
}

pub(crate) fn spill_sorted_run_par<T: BinRec + Send>(
    vec: &mut Vec<T>,
    dedup: bool,
    run_path: &Path,
    threads: usize,
) -> Result<(), StorageError> {
    if vec.is_empty() {
        return Ok(());
    }
    par_sort_unstable(vec, threads);
    if dedup {
        vec.dedup();
    }
    let mut w = open_buf_writer(run_path, 512 * 1024)?;
    let mut batch = vec![0u8; DEFAULT_BATCH_IO_BYTES];
    let recs_per_batch = (batch.len() / T::REC_SIZE).max(1);
    for chunk in vec.chunks(recs_per_batch) {
        let byte_len = chunk.len() * T::REC_SIZE;
        for (i, item) in chunk.iter().enumerate() {
            item.encode_rec(&mut batch[i * T::REC_SIZE..(i + 1) * T::REC_SIZE]);
        }
        w.write_all(&batch[..byte_len])?;
    }
    w.flush()?;
    vec.clear();
    Ok(())
}

pub(crate) fn external_sort_to_stream<T: BinRec + Send>(
    inputs: &[&Path],
    tmp_dir: &Path,
    tag: &str,
    run_cap: usize,
    threads: usize,
) -> Result<BinSortStream<T>, StorageError> {
    let mut buf: Vec<T> = Vec::with_capacity(run_cap.min(65_536));
    let mut runs = Vec::new();
    for p in inputs {
        if std::fs::metadata(p).map_or(0, |m| m.len()) == 0 {
            continue;
        }
        let mut r = BatchedBinReader::<T>::open(p, 256 * 1024)?;
        while let Some(rec) = r.next_rec()? {
            buf.push(rec);
            if buf.len() >= run_cap {
                let rp = tmp_dir.join(format!("{tag}_sort_{}.bin", runs.len()));
                spill_sorted_run_par(&mut buf, false, &rp, threads)?;
                runs.push(rp);
            }
        }
    }
    if runs.is_empty() {
        if !buf.is_empty() {
            par_sort_unstable(&mut buf, threads);
        }
        return Ok(BinSortStream::InMem(buf.into_iter()));
    }
    if !buf.is_empty() {
        let rp = tmp_dir.join(format!("{tag}_sort_{}.bin", runs.len()));
        spill_sorted_run_par(&mut buf, false, &rp, threads)?;
        runs.push(rp);
    }
    open_merged_stream(&runs, false, DEFAULT_BATCH_IO_BYTES)
}

pub(crate) type ShardRunsOutput = (Vec<PathBuf>, Vec<PathBuf>, Vec<(u128, u64, u64)>);

#[allow(clippy::too_many_arguments)]
pub(crate) fn reassemble_shard_to_runs(
    shard: usize,
    join_path: &Path,
    inline_path: &Path,
    reifier_path: &Path,
    chunk_pred_path: &Path,
    pred_id_table: &[u64],
    flat_scatter_budget_bytes: usize,
    tmp_dir: &Path,
    sort_cap_24: usize,
    sort_cap_32: usize,
    slot_run_cap: usize,
) -> Result<ShardRunsOutput, StorageError> {
    let fb_path = match super::pred_table::dispatch_or_emit_fallback(
        shard,
        join_path,
        inline_path,
        reifier_path,
        chunk_pred_path,
        pred_id_table,
        flat_scatter_budget_bytes,
        tmp_dir,
        sort_cap_24,
        sort_cap_32,
    )? {
        Ok(out) => return Ok(out),
        Err(fb) => fb,
    };
    let slot_inputs = [join_path, inline_path, fb_path.as_path()];
    let mut slot_merger = external_sort_to_stream::<(u64, u8, u64)>(
        &slot_inputs,
        tmp_dir,
        &format!("j{shard}"),
        slot_run_cap,
        1,
    )?;
    for p in [join_path, inline_path, fb_path.as_path()] {
        let _ = std::fs::remove_file(p);
    }

    let mut reifier_merger = external_sort_to_stream::<(u64, u128)>(
        &[reifier_path],
        tmp_dir,
        &format!("rx{shard}"),
        16_384,
        1,
    )?;
    let _ = std::fs::remove_file(reifier_path);
    let mut next_reifier = reifier_merger.next().transpose()?;

    let mut spo_buf = Vec::<Rec24>::with_capacity(sort_cap_24.min(65_536));
    let mut gspo_buf = Vec::<Rec32>::with_capacity(sort_cap_32.min(16_384));
    let mut spo_runs = Vec::new();
    let mut gspo_runs = Vec::new();
    let mut rix_list = Vec::new();

    let mut cur_tidx: Option<u64> = None;
    let (mut s_id, mut p_id, mut o_id, mut g_id) = (None, None, None, None);

    let mut flush_triple = |tidx: u64,
                            s_opt: Option<u64>,
                            p_opt: Option<u64>,
                            o_opt: Option<u64>,
                            g_opt: Option<u64>|
     -> Result<(), StorageError> {
        let s = s_opt.ok_or_else(|| StorageError::Corruption("missing subject slot".into()))?;
        let pid = p_opt.ok_or_else(|| StorageError::Corruption("missing pred slot".into()))?;
        let o = o_opt.ok_or_else(|| StorageError::Corruption("missing object slot".into()))?;
        let p_ord = u64::from(term_id_ordinal(pid));
        match g_opt {
            None => {
                spo_buf.push(Rec24::new(s, p_ord, o));
                if spo_buf.len() >= sort_cap_24 {
                    let rp = tmp_dir.join(format!("spo_s{shard}_r{}.bin", spo_runs.len()));
                    spill_sorted_run_par(&mut spo_buf, true, &rp, 1)?;
                    spo_runs.push(rp);
                }
            }
            Some(g) => {
                gspo_buf.push(Rec32::new(g, s, p_ord, o));
                if gspo_buf.len() >= sort_cap_32 {
                    let rp = tmp_dir.join(format!("gspo_s{shard}_r{}.bin", gspo_runs.len()));
                    spill_sorted_run_par(&mut gspo_buf, true, &rp, 1)?;
                    gspo_runs.push(rp);
                }
            }
        }
        while let Some((rt, th)) = next_reifier {
            if rt < tidx {
                next_reifier = reifier_merger.next().transpose()?;
            } else if rt == tidx {
                rix_list.push((th, s, g_opt.unwrap_or(DEFAULT_GRAPH)));
                next_reifier = reifier_merger.next().transpose()?;
            } else {
                break;
            }
        }
        Ok(())
    };

    while let Some((tidx, role, id)) = slot_merger.next().transpose()? {
        if let Some(prev) = cur_tidx {
            if tidx != prev {
                flush_triple(prev, s_id, p_id, o_id, g_id)?;
                s_id = None;
                p_id = None;
                o_id = None;
                g_id = None;
            }
        }
        cur_tidx = Some(tidx);
        let dup = match role {
            0 => s_id.replace(id).is_some(),
            1 => p_id.replace(id).is_some(),
            2 => o_id.replace(id).is_some(),
            3 => g_id.replace(id).is_some(),
            r => return Err(StorageError::Corruption(format!("invalid slot role {r}"))),
        };
        if dup {
            return Err(StorageError::Corruption(format!(
                "duplicate role {role} slot"
            )));
        }
    }
    if let Some(prev) = cur_tidx {
        flush_triple(prev, s_id, p_id, o_id, g_id)?;
    }

    if !spo_buf.is_empty() {
        let rp = tmp_dir.join(format!("spo_s{shard}_r{}.bin", spo_runs.len()));
        spill_sorted_run_par(&mut spo_buf, true, &rp, 1)?;
        spo_runs.push(rp);
    }
    if !gspo_buf.is_empty() {
        let rp = tmp_dir.join(format!("gspo_s{shard}_r{}.bin", gspo_runs.len()));
        spill_sorted_run_par(&mut gspo_buf, true, &rp, 1)?;
        gspo_runs.push(rp);
    }
    Ok((spo_runs, gspo_runs, rix_list))
}

#[cfg(test)]
#[path = "ext_sort_tests.rs"]
mod tests;
