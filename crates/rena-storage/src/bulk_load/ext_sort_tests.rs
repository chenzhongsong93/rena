//! `ext_sort` 四分支 `BinSortStream`（`InMem` / `SingleFile` / `TwoWay` / `External`）与批量二进制 I/O 单元测试。

use super::{
    external_sort_to_stream, open_merged_stream, reassemble_shard_to_runs, spill_sorted_run_par,
    BatchedBinReader, BatchedBinWriter, BinSortStream,
};
use crate::bulk_load::pred_table::{write_chunk_preds_frame, PRED_ID_OVERFLOW};
use crate::error::StorageError;
use crate::index::{Rec24, Rec32, DEFAULT_GRAPH};
use rena_rdf::dict::make_dict_term_id;
use std::path::Path;

#[test]
fn bin_sort_stream_four_variants_and_dedup() {
    let dir = tempfile::tempdir().unwrap();
    let r = |a: u64| Rec24::new(a, a + 1, a + 2);

    // 1. InMem（<= run_cap 零盘往返）
    let in_path = dir.path().join("in.bin");
    {
        let mut w = BatchedBinWriter::<Rec24>::open(&in_path, 64 * 1024).unwrap();
        for v in [5u64, 1, 3, 2, 4] {
            w.write_rec(&r(v)).unwrap();
        }
        w.flush().unwrap();
    }
    let st = external_sort_to_stream::<Rec24>(&[&in_path], dir.path(), "im", 100, 2).unwrap();
    assert!(matches!(st, BinSortStream::InMem(_)));
    let got: Vec<Rec24> = st.map(Result::unwrap).collect();
    assert_eq!(got, vec![r(1), r(2), r(3), r(4), r(5)]);

    // 准备 3 个有序 run（含重复元素）
    let p0 = dir.path().join("r0.bin");
    let p1 = dir.path().join("r1.bin");
    let p2 = dir.path().join("r2.bin");
    spill_sorted_run_par(&mut vec![r(1), r(3), r(3), r(5)], false, &p0, 1).unwrap();
    spill_sorted_run_par(&mut vec![r(2), r(3), r(6)], false, &p1, 1).unwrap();
    spill_sorted_run_par(&mut vec![r(0), r(4), r(6)], false, &p2, 1).unwrap();

    // 2. SingleFile
    let s1 = open_merged_stream::<Rec24>(std::slice::from_ref(&p0), true, 64 * 1024).unwrap();
    assert!(matches!(s1, BinSortStream::SingleFile { .. }));
    assert_eq!(
        s1.map(Result::unwrap).collect::<Vec<_>>(),
        vec![r(1), r(3), r(5)]
    );

    // 3. TwoWay
    let s2 = open_merged_stream::<Rec24>(&[p0.clone(), p1.clone()], true, 64 * 1024).unwrap();
    assert!(matches!(s2, BinSortStream::TwoWay { .. }));
    assert_eq!(
        s2.map(Result::unwrap).collect::<Vec<_>>(),
        vec![r(1), r(2), r(3), r(5), r(6)]
    );

    // 4. External
    let s3 = open_merged_stream::<Rec24>(&[p0, p1, p2], true, 64 * 1024).unwrap();
    assert!(matches!(s3, BinSortStream::External(_)));
    assert_eq!(
        s3.map(Result::unwrap).collect::<Vec<_>>(),
        vec![r(0), r(1), r(2), r(3), r(4), r(5), r(6)]
    );

    // 截断记录应报 Corruption
    let bad = dir.path().join("bad.bin");
    std::fs::write(&bad, [1u8; 5]).unwrap();
    let mut br = BatchedBinReader::<Rec24>::open(&bad, 64 * 1024).unwrap();
    assert!(br.next_rec().is_err());
}

fn write_shard_fixture(
    dir: &Path,
    dup_subject: bool,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    Vec<u64>,
) {
    let join_p = dir.join("join.bin");
    let inline_p = dir.join("inline.bin");
    let reifier_p = dir.join("reifier.bin");
    let cp_p = dir.join("chunk_preds.bin");
    let id = |ord: u32| make_dict_term_id(0, 0, ord).unwrap();
    let p_fast0 = id(101);
    let p_fast1 = id(102);
    let p_ov0 = id(103);
    let p_ov1 = id(104);
    let pred_id_table = vec![p_fast0, p_fast1];

    // cseq=0: 4 条 [0, 1, OVERFLOW, 0]; cseq=8 (稀疏跳号): 2 条 [1, OVERFLOW]
    let mut cp_buf = Vec::new();
    write_chunk_preds_frame(&mut cp_buf, 0, &[0, 1, PRED_ID_OVERFLOW, 0]).unwrap();
    write_chunk_preds_frame(&mut cp_buf, 8, &[1, PRED_ID_OVERFLOW]).unwrap();
    std::fs::write(&cp_p, cp_buf).unwrap();

    let t = |cseq: u64, lidx: u64| (cseq << 32) | lidx;
    let inline_o1 = 0xB000_0000_0000_0001u64;
    let inline_o2 = 0xB000_0000_0000_0002u64;
    let (s1, s2, s3, s4, s5, s6) = (id(1), id(2), id(3), id(4), id(5), id(6));
    let (o1, o3, o4, o6) = (id(201), id(202), id(203), id(204));
    let (g1, g2) = (id(500), id(501));

    // 故意打乱 quad_join 顺序
    let mut joins = vec![
        (t(8, 1), 3u8, g1),
        (t(0, 2), 1u8, p_ov0),
        (t(0, 0), 2u8, o1),
        (t(0, 3), 0u8, s4),
        (t(0, 1), 3u8, g1),
        (t(8, 0), 0u8, s5),
        (t(0, 2), 0u8, s3),
        (t(0, 0), 0u8, s1),
        (t(8, 1), 1u8, p_ov1),
        (t(0, 3), 2u8, o4),
        (t(0, 1), 0u8, s2),
        (t(0, 2), 2u8, o3),
        (t(8, 1), 0u8, s6),
        (t(0, 3), 3u8, g2),
        (t(8, 1), 2u8, o6),
    ];
    if dup_subject {
        joins.push((t(0, 0), 0u8, id(999)));
    }
    let mut jw = BatchedBinWriter::<(u64, u8, u64)>::open(&join_p, 64 * 1024).unwrap();
    for rec in joins {
        jw.write_rec(&rec).unwrap();
    }
    jw.flush().unwrap();

    let mut iw = BatchedBinWriter::<(u64, u8, u64)>::open(&inline_p, 64 * 1024).unwrap();
    iw.write_rec(&(t(8, 0), 2u8, inline_o2)).unwrap();
    iw.write_rec(&(t(0, 1), 2u8, inline_o1)).unwrap();
    iw.flush().unwrap();

    let mut rw = BatchedBinWriter::<(u64, u128)>::open(&reifier_p, 64 * 1024).unwrap();
    rw.write_rec(&(t(0, 3), 1002u128)).unwrap();
    rw.write_rec(&(t(0, 0), 1001u128)).unwrap();
    rw.flush().unwrap();

    (join_p, inline_p, reifier_p, cp_p, pred_id_table)
}

#[test]
fn flat_scatter_vs_fallback_pred_slots_and_dup_slot_parity() {
    let tmp = tempfile::tempdir().unwrap();
    let d_fast = tmp.path().join("fast");
    let d_fb = tmp.path().join("fallback");
    let d_dup_fast = tmp.path().join("dup_fast");
    let d_dup_fb = tmp.path().join("dup_fb");
    for d in [&d_fast, &d_fb, &d_dup_fast, &d_dup_fb] {
        std::fs::create_dir_all(d).unwrap();
    }

    let (jf, inf, rf, cpf, ptab) = write_shard_fixture(&d_fast, false);
    let (f_spo_r, f_gspo_r, mut f_rix) = reassemble_shard_to_runs(
        0,
        &jf,
        &inf,
        &rf,
        &cpf,
        &ptab,
        1024 * 1024,
        &d_fast,
        64,
        64,
        64,
    )
    .unwrap();
    let (jb, inb, rb, cpb, ptab2) = write_shard_fixture(&d_fb, false);
    let (b_spo_r, b_gspo_r, mut b_rix) =
        reassemble_shard_to_runs(0, &jb, &inb, &rb, &cpb, &ptab2, 0, &d_fb, 64, 64, 64).unwrap();
    assert!(
        !d_fb.join("pred_fb_0.bin").exists(),
        "pred_fb_0.bin must be removed after fallback merge"
    );

    let f_spo: Vec<Rec24> = open_merged_stream::<Rec24>(&f_spo_r, true, 64 * 1024)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let b_spo: Vec<Rec24> = open_merged_stream::<Rec24>(&b_spo_r, true, 64 * 1024)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(f_spo.len(), 3);
    assert_eq!(f_spo, b_spo);

    let f_gspo: Vec<Rec32> = open_merged_stream::<Rec32>(&f_gspo_r, true, 64 * 1024)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let b_gspo: Vec<Rec32> = open_merged_stream::<Rec32>(&b_gspo_r, true, 64 * 1024)
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(f_gspo.len(), 3);
    assert_eq!(f_gspo, b_gspo);

    f_rix.sort_unstable();
    b_rix.sort_unstable();
    assert_eq!(f_rix.len(), 2);
    assert_eq!(f_rix, b_rix);
    assert_eq!(
        f_rix[0],
        (1001, make_dict_term_id(0, 0, 1).unwrap(), DEFAULT_GRAPH)
    );
    assert_eq!(
        f_rix[1],
        (
            1002,
            make_dict_term_id(0, 0, 4).unwrap(),
            make_dict_term_id(0, 0, 501).unwrap()
        )
    );

    // 重复 role 槽：快路径与回退路径均须 Fail-Closed 拒收
    let (jdf, indf, rdf, cpdf, ptab_df) = write_shard_fixture(&d_dup_fast, true);
    assert!(matches!(
        reassemble_shard_to_runs(
            0,
            &jdf,
            &indf,
            &rdf,
            &cpdf,
            &ptab_df,
            1024 * 1024,
            &d_dup_fast,
            64,
            64,
            64,
        ),
        Err(StorageError::Corruption(_))
    ));
    let (jdb, indb, rdb, cpdb, ptab_db) = write_shard_fixture(&d_dup_fb, true);
    assert!(matches!(
        reassemble_shard_to_runs(0, &jdb, &indb, &rdb, &cpdb, &ptab_db, 0, &d_dup_fb, 64, 64, 64),
        Err(StorageError::Corruption(_))
    ));
}
