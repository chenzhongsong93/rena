use super::*;
use crate::cold::format::{read_and_validate_rcic_meta, RcicWriteParams};
use crate::cold::region::ColdRegion;
use crate::cold::writer::write_rcic_from_sorted;
use crate::cold::ColdReadMode;
use tempfile::tempdir;

#[test]
fn view_multi_block_point_count_asc_desc_and_crc_corruption() {
    let dir = tempdir().unwrap();
    let tmp = dir.path().join("v1.rci.tmp");
    let dst = dir.path().join("v1.rci");
    let mut spo = Vec::new();
    for i in 0u64..300 {
        spo.push(Rec24::new(i / 3 + 1, (i % 5) + 1, 1000 + i));
    }
    spo.sort_unstable();
    spo.dedup();
    let mut pos = spo
        .iter()
        .map(|r| Rec24::new(r.b, r.c, r.a))
        .collect::<Vec<_>>();
    pos.sort_unstable();
    let mut osp = spo
        .iter()
        .map(|r| Rec24::new(r.c, r.a, r.b))
        .collect::<Vec<_>>();
    osp.sort_unstable();

    let params = RcicWriteParams {
        flags: 0,
        tenant: 1,
        super_gen: 0,
        last_ckpt_txid: 1,
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };
    write_rcic_from_sorted(
        &tmp,
        &dst,
        &params,
        spo.len() as u64,
        0,
        &[],
        spo.iter().copied().map(Ok),
        pos.into_iter().map(Ok),
        osp.into_iter().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
    )
    .unwrap();

    let reg = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    let handle = Arc::new(ColdSegmentHandle::new(
        dst.clone(),
        reg,
        std::fs::metadata(&dst).unwrap().len(),
        false,
        0,
        1,
        false,
    ));
    let sec = ColdSection24::new(handle, meta.sections[0], Arc::new(AtomicU64::new(0)));
    assert!(sec.contains(&spo[0]).unwrap());
    assert!(sec.contains(&spo[128]).unwrap());
    assert!(sec.contains(&spo[299]).unwrap());
    assert!(!sec.contains(&Rec24::new(9999, 1, 1)).unwrap());
    assert_eq!(sec.count_range(spo[10], spo[270]).unwrap(), 261);
    let fwd: Vec<Rec24> = sec
        .iter_range(spo[125], spo[132], false)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(fwd, spo[125..=132]);
    let rev: Vec<Rec24> = sec
        .iter_range(spo[125], spo[132], true)
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    let mut exp_rev = spo[125..=132].to_vec();
    exp_rev.reverse();
    assert_eq!(rev, exp_rev);

    let mut bad_bytes = std::fs::read(&dst).unwrap();
    let corrupt_off = meta.data_start_off as usize + 2;
    bad_bytes[corrupt_off] ^= 0xFF;
    std::fs::write(&dst, &bad_bytes).unwrap();
    let reg2 = ColdRegion::open(&dst, ColdReadMode::InMemory, 0).unwrap();
    let meta2 = read_and_validate_rcic_meta(&reg2).unwrap();
    let h2 = Arc::new(ColdSegmentHandle::new(
        dst,
        reg2,
        bad_bytes.len() as u64,
        false,
        0,
        2,
        false,
    ));
    let sec2 = ColdSection24::new(h2, meta2.sections[0], Arc::new(AtomicU64::new(0)));
    let res: Result<Vec<Rec24>, _> = sec2
        .iter_range(
            Rec24::new(0, 0, 0),
            Rec24::new(u64::MAX, u64::MAX, u64::MAX),
            false,
        )
        .collect();
    assert!(matches!(res, Err(StorageError::Corruption(_))));
}
