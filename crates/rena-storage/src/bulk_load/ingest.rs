//! Stage 1 并发/流式解析调度（`.nt/.nq` 并行字节分块 + `.ttl/.trig` + `VERSION "1.2-basic"` 守卫）。

use super::pred_table::SharedPredTable;
use super::prefix_sketch::{
    PFX_FILTER_SLOTS_STD, PFX_FILTER_SLOTS_TIGHT, PFX_SAMPLE_CAP_STD, PFX_SAMPLE_CAP_TIGHT,
};
use super::worker::{
    SharedSinks, WorkerState, HOT_CACHE_SLOTS_LARGE, HOT_CACHE_SLOTS_MED, HOT_CACHE_SLOTS_SMALL,
    OBJ_CACHE_SLOTS_LARGE, OBJ_CACHE_SLOTS_SMALL, PRED_CACHE_SLOTS,
};
use super::worker_cache::SinkWriter;
use super::{
    into_inner_or_corrupt, lock_or_corrupt, open_buf_writer, BulkLoadConfig, BulkLoadFormat,
};
use crate::error::StorageError;
use rena_rdf::encoded::TenantSalt;
use rena_rdf::parser::nt_fast::{
    count_newlines_swar, parse_star_byte_chunk_borrowed, BorrowedQuad,
};
use rena_rdf::parser::{
    new_bnode_session, trig::TriGStarParser, turtle_star::TurtleStarParser, RdfParser,
};
use rena_rdf::term::Quad;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Mutex};

const CHUNK_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineFmt {
    NTriples,
    NQuads,
    Turtle,
    TriG,
}

fn resolve_input_fmt(path: &Path, cfg: BulkLoadFormat) -> Result<LineFmt, StorageError> {
    match cfg {
        BulkLoadFormat::NTriples => Ok(LineFmt::NTriples),
        BulkLoadFormat::NQuads => Ok(LineFmt::NQuads),
        BulkLoadFormat::Turtle => Ok(LineFmt::Turtle),
        BulkLoadFormat::TriG => Ok(LineFmt::TriG),
        BulkLoadFormat::Auto => {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            match ext.as_str() {
                "nt" => Ok(LineFmt::NTriples),
                "nq" => Ok(LineFmt::NQuads),
                "ttl" => Ok(LineFmt::Turtle),
                "trig" => Ok(LineFmt::TriG),
                _ => Err(StorageError::Corruption(format!(
                    "bulk-load 无法从扩展名识别格式（请传 --format）：{}",
                    path.display()
                ))),
            }
        }
    }
}

pub(crate) struct IngestOutput {
    pub(crate) input_quads: u64,
    pub(crate) term_def_paths: Vec<PathBuf>,
    pub(crate) slot_ref_paths: Vec<PathBuf>,
    pub(crate) inline_slot_paths: Vec<PathBuf>,
    pub(crate) reifier_ref_paths: Vec<PathBuf>,
    pub(crate) chunk_pred_paths: Vec<PathBuf>,
    pub(crate) fast_pred_entries: Vec<([u8; 23], usize)>,
    pub(crate) tt_defs_path: PathBuf,
    pub(crate) tt_leaves_path: PathBuf,
    pub(crate) has_triple_terms: bool,
    pub(crate) extra_named_graph_keys: Vec<(u8, [u8; 22])>,
    pub(crate) prefix_counts: HashMap<String, u64>,
}

pub(crate) fn run_ingest(
    config: &BulkLoadConfig,
    tmp_dir: &Path,
    salt: &TenantSalt,
    buckets: usize,
    join_shards: usize,
) -> Result<IngestOutput, StorageError> {
    let budget_bytes = (config.memory_budget_mb as u64) * 1024 * 1024;
    let worker_bucket_cap = if config.memory_budget_mb <= 96 {
        8 * 1024
    } else if (buckets >= 128 && budget_bytes < 2 * 1024 * 1024 * 1024)
        || (buckets >= 64 && budget_bytes < 512 * 1024 * 1024)
    {
        32 * 1024
    } else if budget_bytes >= 2 * 1024 * 1024 * 1024 {
        128 * 1024
    } else {
        64 * 1024
    };
    let direct_sinks = worker_bucket_cap >= 32 * 1024;
    let io_cap = 32 * 1024;
    let pfx_cap = if budget_bytes < 1024 * 1024 * 1024 {
        PFX_SAMPLE_CAP_TIGHT
    } else {
        PFX_SAMPLE_CAP_STD
    };
    let pfx_filter_slots = if budget_bytes <= 128 * 1024 * 1024 {
        PFX_FILTER_SLOTS_TIGHT
    } else {
        PFX_FILTER_SLOTS_STD
    };
    let obj_cache_slots = if budget_bytes >= 512 * 1024 * 1024 {
        OBJ_CACHE_SLOTS_LARGE
    } else {
        OBJ_CACHE_SLOTS_SMALL
    };
    let term_def_paths: Vec<PathBuf> = (0..buckets)
        .map(|b| tmp_dir.join(format!("term_defs_{b}.bin")))
        .collect();
    let slot_ref_paths: Vec<PathBuf> = (0..buckets)
        .map(|b| tmp_dir.join(format!("slot_refs_{b}.bin")))
        .collect();
    let inline_slot_paths: Vec<PathBuf> = (0..join_shards)
        .map(|j| tmp_dir.join(format!("inline_slots_{j}.bin")))
        .collect();
    let reifier_ref_paths: Vec<PathBuf> = (0..join_shards)
        .map(|j| tmp_dir.join(format!("reifier_refs_{j}.bin")))
        .collect();
    let chunk_pred_paths: Vec<PathBuf> = (0..join_shards)
        .map(|j| tmp_dir.join(format!("chunk_preds_{j}.bin")))
        .collect();
    let tt_defs_path = tmp_dir.join("tt_defs.bin");
    let tt_leaves_path = tmp_dir.join("tt_leaves.bin");

    let mk_sink = |paths: &[PathBuf]| -> Result<Vec<Mutex<SinkWriter>>, StorageError> {
        paths
            .iter()
            .map(|p| SinkWriter::open(p, direct_sinks, io_cap).map(Mutex::new))
            .collect()
    };
    let mk = |paths: &[PathBuf], cap: usize| -> Result<Vec<Mutex<BufWriter<File>>>, StorageError> {
        paths
            .iter()
            .map(|p| open_buf_writer(p, cap).map(Mutex::new))
            .collect()
    };
    let sinks = SharedSinks {
        term_defs: mk_sink(&term_def_paths)?,
        slot_refs: mk_sink(&slot_ref_paths)?,
        inline_slots: mk(&inline_slot_paths, 64 * 1024)?,
        reifier_refs: mk(&reifier_ref_paths, 16 * 1024)?,
        chunk_preds: mk(&chunk_pred_paths, 64 * 1024)?,
        pred_table: Mutex::new(SharedPredTable::new()),
        tt_defs: Mutex::new(open_buf_writer(&tt_defs_path, 64 * 1024)?),
        tt_leaves: Mutex::new(open_buf_writer(&tt_leaves_path, 64 * 1024)?),
        extra_graphs: Mutex::new(Vec::new()),
        prefix_counts: Mutex::new(HashMap::new()),
    };

    let next_chunk_seq = AtomicU64::new(0);
    let total_input_quads = AtomicU64::new(0);
    let any_tt = AtomicBool::new(false);

    let resolved: Vec<(&Path, LineFmt)> = config
        .inputs
        .iter()
        .map(|p| Ok((p.as_path(), resolve_input_fmt(p, config.format)?)))
        .collect::<Result<Vec<_>, StorageError>>()?;
    let mut ri = 0usize;
    while ri < resolved.len() {
        let (path, fmt) = resolved[ri];
        if matches!(fmt, LineFmt::NTriples | LineFmt::NQuads) {
            let start = ri;
            while ri < resolved.len()
                && matches!(resolved[ri].1, LineFmt::NTriples | LineFmt::NQuads)
            {
                ri += 1;
            }
            ingest_line_files(
                &resolved[start..ri],
                config.threads,
                buckets,
                join_shards,
                worker_bucket_cap,
                obj_cache_slots,
                pfx_cap,
                pfx_filter_slots,
                budget_bytes,
                *salt,
                config.inline_scalars,
                &next_chunk_seq,
                &total_input_quads,
                &any_tt,
                &sinks,
            )?;
        } else {
            ingest_doc_file(
                path,
                fmt,
                buckets,
                join_shards,
                worker_bucket_cap,
                obj_cache_slots,
                pfx_cap,
                pfx_filter_slots,
                *salt,
                config.inline_scalars,
                &next_chunk_seq,
                &total_input_quads,
                &any_tt,
                &sinks,
            )?;
            ri += 1;
        }
    }

    for list in [&sinks.term_defs, &sinks.slot_refs] {
        for m in list {
            lock_or_corrupt(m, "ingest sink flush")?.flush()?;
        }
    }
    for list in [&sinks.inline_slots, &sinks.reifier_refs, &sinks.chunk_preds] {
        for m in list {
            lock_or_corrupt(m, "ingest sink flush")?.flush()?;
        }
    }
    lock_or_corrupt(&sinks.tt_defs, "tt_defs")?.flush()?;
    lock_or_corrupt(&sinks.tt_leaves, "tt_leaves")?.flush()?;
    let extra_named_graph_keys = lock_or_corrupt(&sinks.extra_graphs, "extra_graphs")?.clone();
    let prefix_counts = into_inner_or_corrupt(sinks.prefix_counts, "prefix_counts")?;
    let fast_pred_entries = into_inner_or_corrupt(sinks.pred_table, "pred_table")?.into_entries();

    Ok(IngestOutput {
        input_quads: total_input_quads.load(Ordering::Acquire),
        term_def_paths,
        slot_ref_paths,
        inline_slot_paths,
        reifier_ref_paths,
        chunk_pred_paths,
        fast_pred_entries,
        tt_defs_path,
        tt_leaves_path,
        has_triple_terms: any_tt.load(Ordering::Acquire),
        extra_named_graph_keys,
        prefix_counts,
    })
}

struct LineChunk {
    data: Vec<u8>,
    seq: u64,
    start_line: usize,
    file_idx: usize,
    bnode_session: u64,
    allow_graph: bool,
}

#[allow(clippy::too_many_arguments)]
fn ingest_line_files(
    files: &[(&Path, LineFmt)],
    threads: usize,
    buckets: usize,
    join_shards: usize,
    worker_bucket_cap: usize,
    obj_cache_slots: usize,
    pfx_cap: usize,
    pfx_filter_slots: usize,
    budget_bytes: u64,
    salt: TenantSalt,
    inline_scalars: bool,
    next_chunk_seq: &AtomicU64,
    total_input_quads: &AtomicU64,
    any_tt: &AtomicBool,
    sinks: &SharedSinks,
) -> Result<(), StorageError> {
    let chunk_bytes = if budget_bytes <= 96 * 1024 * 1024 {
        1024 * 1024
    } else {
        CHUNK_BYTES
    };
    let hot_cache_slots = if budget_bytes >= 4 * 1024 * 1024 * 1024 {
        HOT_CACHE_SLOTS_LARGE
    } else if budget_bytes >= 256 * 1024 * 1024 {
        HOT_CACHE_SLOTS_MED
    } else {
        HOT_CACHE_SLOTS_SMALL
    };
    let hot_cache_bytes = (hot_cache_slots as u64) * 32;
    let obj_cache_bytes = (obj_cache_slots as u64) * 352;
    let pred_cache_bytes = (PRED_CACHE_SLOTS as u64) * 600;
    let pfx_bytes = (pfx_filter_slots as u64) * 8 + (pfx_cap as u64) * 2 * 128;
    let wbc = (worker_bucket_cap as u64) + 64;
    let per_worker_est = ((buckets as u64) * 2 * wbc)
        .saturating_add(((join_shards as u64) * 2 + 2).saturating_mul(wbc))
        .saturating_add(3 * (chunk_bytes as u64))
        .saturating_add(hot_cache_bytes)
        .saturating_add(obj_cache_bytes)
        .saturating_add(pred_cache_bytes)
        .saturating_add(pfx_bytes)
        .saturating_add(256 * 1024);
    let max_workers_by_budget = ((budget_bytes / 2) / per_worker_est.max(1)).clamp(1, 16) as usize;
    let n_workers = threads.clamp(1, 16).min(max_workers_by_budget);
    let (tx, rx) = mpsc::sync_channel::<LineChunk>(n_workers * 2);
    let (free_tx, free_rx) = mpsc::sync_channel::<Vec<u8>>(n_workers * 2 + 2);
    let rx = Mutex::new(rx);
    let first_err: Mutex<Option<StorageError>> = Mutex::new(None);
    // 跨分片复用热缓存池的同时，逐文件严格隔离 bnode_session、VERSION 与 tripleTerm 守卫
    let file_sessions: Vec<u64> = (0..files.len()).map(|_| new_bnode_session()).collect();
    let file_versions: Vec<Mutex<Option<(usize, bool)>>> =
        (0..files.len()).map(|_| Mutex::new(None)).collect();
    let file_has_tt: Vec<AtomicBool> = (0..files.len()).map(|_| AtomicBool::new(false)).collect();
    let (rx_ref, first_err_ref) = (&rx, &first_err);
    let (file_versions_ref, file_has_tt_ref) = (&file_versions, &file_has_tt);
    std::thread::scope(|scope| {
        for _ in 0..n_workers {
            let free_tx = free_tx.clone();
            scope.spawn(move || {
                let mut w = WorkerState::new(
                    buckets,
                    join_shards,
                    salt,
                    inline_scalars,
                    worker_bucket_cap,
                    hot_cache_slots,
                    obj_cache_slots,
                    pfx_cap,
                    pfx_filter_slots,
                );
                loop {
                    let item = match rx_ref.lock() {
                        Ok(g) => g.recv().ok(),
                        Err(_) => None,
                    };
                    let Some(chunk) = item else {
                        break;
                    };
                    if first_err_ref.lock().map_or(true, |g| g.is_some()) {
                        let _ = free_tx.try_send(chunk.data);
                        continue;
                    }
                    let res = (|| -> Result<(), StorageError> {
                        let local_idx = std::cell::Cell::new(0u64);
                        let mut chunk_tt = false;
                        let mut best_ver: Option<(usize, bool)> = None;
                        let w_cell = std::cell::RefCell::new(&mut w);
                        let on_version = |ln: usize, is_basic: bool| -> Result<(), StorageError> {
                            if best_ver.is_none_or(|(prev, _)| ln > prev) {
                                best_ver = Some((ln, is_basic));
                            }
                            Ok(())
                        };
                        let on_borrowed = |bq: BorrowedQuad<'_>| -> Result<(), StorageError> {
                            let idx = local_idx.get();
                            local_idx.set(idx + 1);
                            let tidx = (chunk.seq << 32) | idx;
                            w_cell.borrow_mut().ingest_borrowed_quad(
                                bq,
                                tidx,
                                chunk.bnode_session,
                                sinks,
                            )
                        };
                        let on_owned = |q: Quad| -> Result<(), StorageError> {
                            let idx = local_idx.get();
                            local_idx.set(idx + 1);
                            let tidx = (chunk.seq << 32) | idx;
                            w_cell
                                .borrow_mut()
                                .ingest_quad(&q, tidx, &mut chunk_tt, sinks)
                        };
                        parse_star_byte_chunk_borrowed(
                            &chunk.data,
                            chunk.start_line,
                            chunk.allow_graph,
                            chunk.bnode_session,
                            false,
                            on_version,
                            on_borrowed,
                            on_owned,
                        )?;
                        w_cell.borrow_mut().flush_chunk_preds(chunk.seq, sinks)?;
                        if let Some(vinfo) = best_ver {
                            let mut gv = lock_or_corrupt(
                                &file_versions_ref[chunk.file_idx],
                                "file_version",
                            )?;
                            if gv.is_none_or(|(ln, _)| vinfo.0 > ln) {
                                *gv = Some(vinfo);
                            }
                        }
                        if chunk_tt {
                            file_has_tt_ref[chunk.file_idx].store(true, Ordering::Release);
                            any_tt.store(true, Ordering::Release);
                        }
                        total_input_quads.fetch_add(local_idx.get(), Ordering::Relaxed);
                        Ok(())
                    })();
                    let _ = free_tx.try_send(chunk.data);
                    if let Err(e) = res {
                        w.clear_chunk_preds();
                        if let Ok(mut g) = first_err_ref.lock() {
                            if g.is_none() {
                                *g = Some(e);
                            }
                        }
                    }
                }
                if let Err(e) = w.flush_to(sinks) {
                    if let Ok(mut g) = first_err_ref.lock() {
                        if g.is_none() {
                            *g = Some(e);
                        }
                    }
                }
            });
        }
        drop(free_tx);

        let read_res = (|| -> Result<(), StorageError> {
            for (file_idx, &(path, fmt)) in files.iter().enumerate() {
                if first_err.lock().map_or(true, |g| g.is_some()) {
                    break;
                }
                let mut f = OpenOptions::new().read(true).open(path)?;
                let mut cur = free_rx
                    .try_recv()
                    .unwrap_or_else(|_| Vec::with_capacity(chunk_bytes + 64 * 1024));
                cur.clear();
                let mut cur_line = 1usize;
                let (bnode_session, allow_graph) =
                    (file_sessions[file_idx], matches!(fmt, LineFmt::NQuads));
                loop {
                    if first_err.lock().map_or(true, |g| g.is_some()) {
                        break;
                    }
                    let start = cur.len();
                    cur.resize(start + chunk_bytes, 0);
                    let n = f.read(&mut cur[start..])?;
                    cur.truncate(start + n);
                    if n == 0 {
                        if !cur.is_empty() {
                            let seq = next_chunk_seq.fetch_add(1, Ordering::Relaxed);
                            let _ = tx.send(LineChunk {
                                data: cur,
                                seq,
                                start_line: cur_line,
                                file_idx,
                                bnode_session,
                                allow_graph,
                            });
                        }
                        break;
                    }
                    if let Some(last_nl) = cur.iter().rposition(|&b| b == b'\n') {
                        let rem_start = last_nl + 1;
                        let mut next_buf = free_rx
                            .try_recv()
                            .unwrap_or_else(|_| Vec::with_capacity(chunk_bytes + 64 * 1024));
                        next_buf.clear();
                        if rem_start < cur.len() {
                            next_buf.extend_from_slice(&cur[rem_start..]);
                        }
                        cur.truncate(rem_start);
                        let data = std::mem::replace(&mut cur, next_buf);
                        let lines = count_newlines_swar(&data);
                        let seq = next_chunk_seq.fetch_add(1, Ordering::Relaxed);
                        if tx
                            .send(LineChunk {
                                data,
                                seq,
                                start_line: cur_line,
                                file_idx,
                                bnode_session,
                                allow_graph,
                            })
                            .is_err()
                        {
                            break;
                        }
                        cur_line += lines;
                    }
                }
            }
            Ok(())
        })();
        drop(tx);
        if let Err(e) = read_res {
            if let Ok(mut g) = first_err.lock() {
                if g.is_none() {
                    *g = Some(e);
                }
            }
        }
    });

    if let Some(e) = into_inner_or_corrupt(first_err, "first_err")? {
        return Err(e);
    }
    for (file_idx, ver_m) in file_versions.into_iter().enumerate() {
        if matches!(
            into_inner_or_corrupt(ver_m, "file_version")?,
            Some((_, true))
        ) && file_has_tt[file_idx].load(Ordering::Acquire)
        {
            return Err(StorageError::Corruption(format!(
                "RDF 1.2 Basic (VERSION \"1.2-basic\") 禁止 tripleTerm：{}",
                files[file_idx].0.display()
            )));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn ingest_doc_file(
    path: &Path,
    fmt: LineFmt,
    buckets: usize,
    join_shards: usize,
    worker_bucket_cap: usize,
    obj_cache_slots: usize,
    pfx_cap: usize,
    pfx_filter_slots: usize,
    salt: TenantSalt,
    inline_scalars: bool,
    next_chunk_seq: &AtomicU64,
    total_input_quads: &AtomicU64,
    any_tt: &AtomicBool,
    sinks: &SharedSinks,
) -> Result<(), StorageError> {
    let bytes = std::fs::read(path)?;
    let mut w = WorkerState::new(
        buckets,
        join_shards,
        salt,
        inline_scalars,
        worker_bucket_cap,
        HOT_CACHE_SLOTS_SMALL,
        obj_cache_slots,
        pfx_cap,
        pfx_filter_slots,
    );
    let mut chunk_seq = next_chunk_seq.fetch_add(1, Ordering::Relaxed);
    let mut local_idx = 0u64;
    let mut has_tt = false;
    let items: Box<dyn Iterator<Item = _>> = match fmt {
        LineFmt::Turtle => TurtleStarParser.parse(&bytes),
        LineFmt::TriG => {
            let (declared, parsed) = TriGStarParser::parse_with_declared_graphs(&bytes, None);
            for dg in declared {
                w.intern_empty_graph(&dg, sinks)?;
            }
            Box::new(parsed.into_iter())
        }
        _ => unreachable!(),
    };
    let label = if matches!(fmt, LineFmt::Turtle) {
        "Turtle"
    } else {
        "TriG"
    };
    for res in items {
        let q = res.map_err(|e| StorageError::Corruption(format!("{label} parse: {e}")))?;
        w.ingest_quad(&q, (chunk_seq << 32) | local_idx, &mut has_tt, sinks)?;
        local_idx += 1;
        if local_idx >= 65_536 {
            w.flush_chunk_preds(chunk_seq, sinks)?;
            chunk_seq = next_chunk_seq.fetch_add(1, Ordering::Relaxed);
            total_input_quads.fetch_add(local_idx, Ordering::Relaxed);
            local_idx = 0;
        }
    }
    if local_idx > 0 {
        w.flush_chunk_preds(chunk_seq, sinks)?;
        total_input_quads.fetch_add(local_idx, Ordering::Relaxed);
    }
    if has_tt {
        any_tt.store(true, Ordering::Release);
    }
    w.flush_to(sinks)?;
    Ok(())
}
