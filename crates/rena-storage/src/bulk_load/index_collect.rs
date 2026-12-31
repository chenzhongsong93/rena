//! `#224` Stage 3 单缓冲 `SPO`/`GSPO` 归并收集器与无缝外部溢写切换（从 `index_emit.rs` 拆分）。

use super::ext_sort::{open_merged_stream, spill_sorted_run_par, BatchedBinWriter, BinRec};
use crate::error::StorageError;
use crate::ifa::EDGE_PAGE_THRESHOLD;
use crate::index::{Rec24, Rec32};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) enum DefaultMode {
    Empty,
    InMem(Vec<Rec24>),
    External {
        spo_dedup: PathBuf,
        pos_runs: Vec<PathBuf>,
        osp_runs: Vec<PathBuf>,
    },
}

pub(crate) enum NamedMode {
    Empty,
    InMem(Vec<Rec32>),
    External {
        gspo_dedup: PathBuf,
        gosp_runs: Vec<PathBuf>,
        gpos_runs: Vec<PathBuf>,
    },
}

fn spill_pair_parallel<T: BinRec + Send>(
    left: &mut Vec<T>,
    right: &mut Vec<T>,
    left_path: &Path,
    right_path: &Path,
    threads: usize,
) -> Result<(), StorageError> {
    let left_t = (threads / 2).max(1);
    let right_t = threads.saturating_sub(left_t).max(1);
    std::thread::scope(|s| {
        let h_left = s.spawn(|| spill_sorted_run_par(left, false, left_path, left_t));
        let res_right = spill_sorted_run_par(right, false, right_path, right_t);
        let res_left = h_left.join().map_err(|_| {
            StorageError::Corruption("bulk-load parallel spill worker panicked".into())
        })?;
        res_left?;
        res_right
    })
}

type ExtState24 = (
    BatchedBinWriter<Rec24>,
    PathBuf,
    Vec<Rec24>,
    Vec<Rec24>,
    Vec<PathBuf>,
    Vec<PathBuf>,
);

type ExtState32 = (
    BatchedBinWriter<Rec32>,
    PathBuf,
    Vec<Rec32>,
    Vec<Rec32>,
    Vec<PathBuf>,
    Vec<PathBuf>,
);

#[inline]
fn push_capped<T>(buf: &mut Vec<T>, rec: T, cap: usize) {
    if buf.len() == buf.capacity() {
        let add = cap.saturating_sub(buf.len()).min(buf.capacity().max(1));
        buf.reserve_exact(add);
    }
    buf.push(rec);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_default_spo(
    all_spo_runs: Vec<PathBuf>,
    tmp_dir: &Path,
    single_cap_24: usize,
    ext_run_cap_24: usize,
    enable_ifa: bool,
    threads: usize,
) -> Result<(DefaultMode, Vec<u64>, u64), StorageError> {
    if all_spo_runs.is_empty() {
        return Ok((DefaultMode::Empty, Vec::new(), 0));
    }
    let mut spo_merger = open_merged_stream::<Rec24>(&all_spo_runs, true, 256 * 1024)?;
    let mut single_buf = Vec::<Rec24>::with_capacity(single_cap_24.min(65_536));
    let mut dense_subjs = Vec::<u64>::new();
    let (mut cur_s, mut cur_deg, mut emitted_s) = (None, 0usize, false);
    let mut default_count = 0u64;
    let mut ext_state: Option<ExtState24> = None;

    while let Some(rec) = spo_merger.next().transpose()? {
        default_count += 1;
        if cur_s == Some(rec.a) {
            cur_deg += 1;
            if enable_ifa && !emitted_s && cur_deg == EDGE_PAGE_THRESHOLD + 1 {
                emitted_s = true;
                dense_subjs.push(rec.a);
            }
        } else {
            cur_s = Some(rec.a);
            cur_deg = 1;
            emitted_s = false;
        }
        if ext_state.is_none() {
            if single_buf.len() < single_cap_24 {
                push_capped(&mut single_buf, rec, single_cap_24);
                continue;
            }
            let dedup_p = tmp_dir.join("spo_dedup.bin");
            let mut sw = BatchedBinWriter::<Rec24>::open(&dedup_p, 1024 * 1024)?;
            let mut pos_buf = Vec::<Rec24>::with_capacity(ext_run_cap_24.min(65_536));
            let mut osp_buf = Vec::<Rec24>::with_capacity(ext_run_cap_24.min(65_536));
            let mut pos_runs = Vec::new();
            let mut osp_runs = Vec::new();
            for r in single_buf.drain(..) {
                sw.write_rec(&r)?;
                pos_buf.push(Rec24::new(r.b, r.c, r.a));
                osp_buf.push(Rec24::new(r.c, r.a, r.b));
                if pos_buf.len() >= ext_run_cap_24 {
                    let p_rp = tmp_dir.join(format!("pos_r{}.bin", pos_runs.len()));
                    let o_rp = tmp_dir.join(format!("osp_r{}.bin", osp_runs.len()));
                    spill_pair_parallel(&mut pos_buf, &mut osp_buf, &p_rp, &o_rp, threads)?;
                    pos_runs.push(p_rp);
                    osp_runs.push(o_rp);
                }
            }
            single_buf = Vec::new();
            ext_state = Some((sw, dedup_p, pos_buf, osp_buf, pos_runs, osp_runs));
        }
        if let Some((sw, _, pos_buf, osp_buf, pos_runs, osp_runs)) = ext_state.as_mut() {
            sw.write_rec(&rec)?;
            pos_buf.push(Rec24::new(rec.b, rec.c, rec.a));
            osp_buf.push(Rec24::new(rec.c, rec.a, rec.b));
            if pos_buf.len() >= ext_run_cap_24 {
                let p_rp = tmp_dir.join(format!("pos_r{}.bin", pos_runs.len()));
                let o_rp = tmp_dir.join(format!("osp_r{}.bin", osp_runs.len()));
                spill_pair_parallel(pos_buf, osp_buf, &p_rp, &o_rp, threads)?;
                pos_runs.push(p_rp);
                osp_runs.push(o_rp);
            }
        }
    }
    for p in all_spo_runs {
        let _ = std::fs::remove_file(p);
    }
    if let Some((mut sw, spo_dedup, mut pos_buf, mut osp_buf, mut pos_runs, mut osp_runs)) =
        ext_state
    {
        sw.flush()?;
        if !pos_buf.is_empty() || !osp_buf.is_empty() {
            let p_rp = tmp_dir.join(format!("pos_r{}.bin", pos_runs.len()));
            let o_rp = tmp_dir.join(format!("osp_r{}.bin", osp_runs.len()));
            spill_pair_parallel(&mut pos_buf, &mut osp_buf, &p_rp, &o_rp, threads)?;
            pos_runs.push(p_rp);
            osp_runs.push(o_rp);
        }
        Ok((
            DefaultMode::External {
                spo_dedup,
                pos_runs,
                osp_runs,
            },
            dense_subjs,
            default_count,
        ))
    } else if single_buf.is_empty() {
        Ok((DefaultMode::Empty, dense_subjs, 0))
    } else {
        Ok((DefaultMode::InMem(single_buf), dense_subjs, default_count))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn collect_named_gspo(
    all_gspo_runs: Vec<PathBuf>,
    tmp_dir: &Path,
    single_cap_32: usize,
    ext_run_cap_32: usize,
    threads: usize,
    named_registry: &mut im::OrdSet<u64>,
    graph_counts: &mut BTreeMap<u64, u64>,
) -> Result<(NamedMode, u64), StorageError> {
    if all_gspo_runs.is_empty() {
        return Ok((NamedMode::Empty, 0));
    }
    let mut gspo_merger = open_merged_stream::<Rec32>(&all_gspo_runs, true, 128 * 1024)?;
    let mut single_buf = Vec::<Rec32>::with_capacity(single_cap_32.min(32_768));
    let mut named_count = 0u64;
    let mut ext_state: Option<ExtState32> = None;

    while let Some(rec) = gspo_merger.next().transpose()? {
        named_count += 1;
        *graph_counts.entry(rec.g).or_insert(0) += 1;
        named_registry.insert(rec.g);
        if ext_state.is_none() {
            if single_buf.len() < single_cap_32 {
                push_capped(&mut single_buf, rec, single_cap_32);
                continue;
            }
            let dedup_p = tmp_dir.join("gspo_dedup.bin");
            let mut gw = BatchedBinWriter::<Rec32>::open(&dedup_p, 1024 * 1024)?;
            let mut gosp_buf = Vec::<Rec32>::with_capacity(ext_run_cap_32.min(32_768));
            let mut gpos_buf = Vec::<Rec32>::with_capacity(ext_run_cap_32.min(32_768));
            let mut gosp_runs = Vec::new();
            let mut gpos_runs = Vec::new();
            for r in single_buf.drain(..) {
                gw.write_rec(&r)?;
                gosp_buf.push(Rec32::new(r.g, r.c, r.a, r.b));
                gpos_buf.push(Rec32::new(r.g, r.b, r.c, r.a));
                if gosp_buf.len() >= ext_run_cap_32 {
                    let go_rp = tmp_dir.join(format!("gosp_r{}.bin", gosp_runs.len()));
                    let gp_rp = tmp_dir.join(format!("gpos_r{}.bin", gpos_runs.len()));
                    spill_pair_parallel(&mut gosp_buf, &mut gpos_buf, &go_rp, &gp_rp, threads)?;
                    gosp_runs.push(go_rp);
                    gpos_runs.push(gp_rp);
                }
            }
            single_buf = Vec::new();
            ext_state = Some((gw, dedup_p, gosp_buf, gpos_buf, gosp_runs, gpos_runs));
        }
        if let Some((gw, _, gosp_buf, gpos_buf, gosp_runs, gpos_runs)) = ext_state.as_mut() {
            gw.write_rec(&rec)?;
            gosp_buf.push(Rec32::new(rec.g, rec.c, rec.a, rec.b));
            gpos_buf.push(Rec32::new(rec.g, rec.b, rec.c, rec.a));
            if gosp_buf.len() >= ext_run_cap_32 {
                let go_rp = tmp_dir.join(format!("gosp_r{}.bin", gosp_runs.len()));
                let gp_rp = tmp_dir.join(format!("gpos_r{}.bin", gpos_runs.len()));
                spill_pair_parallel(gosp_buf, gpos_buf, &go_rp, &gp_rp, threads)?;
                gosp_runs.push(go_rp);
                gpos_runs.push(gp_rp);
            }
        }
    }
    for p in all_gspo_runs {
        let _ = std::fs::remove_file(p);
    }
    if let Some((mut gw, gspo_dedup, mut gosp_buf, mut gpos_buf, mut gosp_runs, mut gpos_runs)) =
        ext_state
    {
        gw.flush()?;
        if !gosp_buf.is_empty() || !gpos_buf.is_empty() {
            let go_rp = tmp_dir.join(format!("gosp_r{}.bin", gosp_runs.len()));
            let gp_rp = tmp_dir.join(format!("gpos_r{}.bin", gpos_runs.len()));
            spill_pair_parallel(&mut gosp_buf, &mut gpos_buf, &go_rp, &gp_rp, threads)?;
            gosp_runs.push(go_rp);
            gpos_runs.push(gp_rp);
        }
        Ok((
            NamedMode::External {
                gspo_dedup,
                gosp_runs,
                gpos_runs,
            },
            named_count,
        ))
    } else if single_buf.is_empty() {
        Ok((NamedMode::Empty, 0))
    } else {
        Ok((NamedMode::InMem(single_buf), named_count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn write_runs<T: BinRec + Ord + Send>(
        dir: &Path,
        prefix: &str,
        runs: &[Vec<T>],
    ) -> Vec<PathBuf> {
        let mut paths = Vec::with_capacity(runs.len());
        for (i, recs) in runs.iter().enumerate() {
            let mut sorted = recs.clone();
            sorted.sort_unstable();
            let p = dir.join(format!("{prefix}_{i}.bin"));
            spill_sorted_run_par(&mut sorted, false, &p, 1).unwrap();
            paths.push(p);
        }
        paths
    }

    #[test]
    fn collect_default_spo_inmem_vs_external_parity_with_dense_subject() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_mem = tmp.path().join("mem");
        let dir_ext = tmp.path().join("ext");
        std::fs::create_dir_all(&dir_mem).unwrap();
        std::fs::create_dir_all(&dir_ext).unwrap();

        let mut r0 = Vec::new();
        let mut r1 = Vec::new();
        for i in 0..55u64 {
            let rec = Rec24::new(10, 1 + (i % 5), 100 + i);
            if i < 30 {
                r0.push(rec);
            } else {
                r1.push(rec);
            }
            if i == 10 || i == 25 {
                r1.push(rec); // 跨 run 重复
            }
        }
        for i in 0..15u64 {
            let rec = Rec24::new(20, 2, 500 + i);
            if i < 7 {
                r0.push(rec);
            } else {
                r1.push(rec);
            }
        }
        let runs_mem = write_runs(&dir_mem, "spo", &[r0.clone(), r1.clone()]);
        let runs_ext = write_runs(&dir_ext, "spo", &[r0, r1]);

        let (m_mode, m_dense, m_cnt) =
            collect_default_spo(runs_mem, &dir_mem, 256, 128, true, 2).unwrap();
        let (e_mode, e_dense, e_cnt) =
            collect_default_spo(runs_ext, &dir_ext, 20, 9, true, 2).unwrap();
        assert_eq!(m_cnt, 70);
        assert_eq!(e_cnt, 70);
        assert_eq!(m_dense, vec![10]);
        assert_eq!(e_dense, vec![10]);

        let mut m_spo = match m_mode {
            DefaultMode::InMem(v) => {
                assert!(v.capacity() <= 256);
                v
            }
            _ => panic!("expected InMem"),
        };
        let (e_spo_p, e_pos_p, e_osp_p) = match e_mode {
            DefaultMode::External {
                spo_dedup,
                pos_runs,
                osp_runs,
            } => {
                assert!(pos_runs.len() >= 2 && osp_runs.len() >= 2);
                (spo_dedup, pos_runs, osp_runs)
            }
            _ => panic!("expected External"),
        };

        let e_spo: Vec<Rec24> = open_merged_stream::<Rec24>(&[e_spo_p], false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_spo, e_spo);

        for r in &mut m_spo {
            *r = Rec24::new(r.b, r.c, r.a);
        }
        m_spo.sort_unstable();
        let e_pos: Vec<Rec24> = open_merged_stream::<Rec24>(&e_pos_p, false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_spo, e_pos);

        for r in &mut m_spo {
            *r = Rec24::new(r.b, r.c, r.a);
        }
        m_spo.sort_unstable();
        let e_osp: Vec<Rec24> = open_merged_stream::<Rec24>(&e_osp_p, false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_spo, e_osp);
    }

    #[test]
    fn collect_named_gspo_inmem_vs_external_parity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir_mem = tmp.path().join("mem");
        let dir_ext = tmp.path().join("ext");
        std::fs::create_dir_all(&dir_mem).unwrap();
        std::fs::create_dir_all(&dir_ext).unwrap();

        let mut r0 = Vec::new();
        let mut r1 = Vec::new();
        let graphs = [100u64, 200, 300];
        for i in 0..40u64 {
            let rec = Rec32::new(graphs[(i % 3) as usize], 1 + (i % 7), 1 + (i % 4), 1000 + i);
            if i < 20 {
                r0.push(rec);
            } else {
                r1.push(rec);
            }
            if i % 11 == 0 {
                r1.push(rec);
            }
        }
        let runs_mem = write_runs(&dir_mem, "gspo", &[r0.clone(), r1.clone()]);
        let runs_ext = write_runs(&dir_ext, "gspo", &[r0, r1]);

        let (mut m_reg, mut m_gc) = (im::OrdSet::new(), BTreeMap::new());
        let (mut e_reg, mut e_gc) = (im::OrdSet::new(), BTreeMap::new());
        let (m_mode, m_cnt) =
            collect_named_gspo(runs_mem, &dir_mem, 128, 64, 2, &mut m_reg, &mut m_gc).unwrap();
        let (e_mode, e_cnt) =
            collect_named_gspo(runs_ext, &dir_ext, 12, 7, 2, &mut e_reg, &mut e_gc).unwrap();
        assert_eq!(m_cnt, 40);
        assert_eq!(e_cnt, 40);
        assert_eq!(m_reg, e_reg);
        assert_eq!(m_gc, e_gc);
        assert_eq!(
            m_reg.iter().copied().collect::<BTreeSet<_>>(),
            graphs.into_iter().collect::<BTreeSet<_>>()
        );

        let mut m_gspo = match m_mode {
            NamedMode::InMem(v) => {
                assert!(v.capacity() <= 128);
                v
            }
            _ => panic!("expected InMem"),
        };
        let (e_gspo_p, e_gosp_p, e_gpos_p) = match e_mode {
            NamedMode::External {
                gspo_dedup,
                gosp_runs,
                gpos_runs,
            } => {
                assert!(gosp_runs.len() >= 2 && gpos_runs.len() >= 2);
                (gspo_dedup, gosp_runs, gpos_runs)
            }
            _ => panic!("expected External"),
        };

        let e_gspo: Vec<Rec32> = open_merged_stream::<Rec32>(&[e_gspo_p], false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_gspo, e_gspo);

        for r in &mut m_gspo {
            *r = Rec32::new(r.g, r.c, r.a, r.b);
        }
        m_gspo.sort_unstable();
        let e_gosp: Vec<Rec32> = open_merged_stream::<Rec32>(&e_gosp_p, false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_gspo, e_gosp);

        for r in &mut m_gspo {
            *r = Rec32::new(r.g, r.c, r.a, r.b);
        }
        m_gspo.sort_unstable();
        let e_gpos: Vec<Rec32> = open_merged_stream::<Rec32>(&e_gpos_p, false, 64 * 1024)
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(m_gspo, e_gpos);
    }
}
