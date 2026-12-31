use super::*;
use crate::cold::format::{
    read_and_validate_rcic_meta, RcicWriteParams, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE,
};
use crate::cold::region::{ColdRegion, ColdSegmentHandle};
use crate::cold::view::ColdSection24;
use crate::cold::writer::write_rcic_from_sorted;
use crate::cold::ColdReadMode;
use crate::index::recset_insert;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

#[test]
fn seek_cursor_merges_cold_blocks_hot_inserts_hot_del_and_resets_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let tmp_path = dir.path().join("cold_seek.rcic.tmp");
    let seg_path = dir.path().join("cold_seek.rcic");
    let (mut cold_spo, mut cold_pos, mut cold_osp) = (Vec::new(), Vec::new(), Vec::new());
    for i in 1u64..=300 {
        let (s, p, o) = (i * 10, if i % 2 == 0 { 20 } else { 10 }, 1000 + i);
        cold_spo.push(Rec24::new(s, p, o));
        cold_pos.push(Rec24::new(p, o, s));
        cold_osp.push(Rec24::new(o, s, p));
    }
    cold_spo.sort_unstable();
    cold_pos.sort_unstable();
    cold_osp.sort_unstable();
    let params = RcicWriteParams {
        flags: FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE,
        tenant: 1,
        super_gen: 1,
        last_ckpt_txid: 1,
        spo_pages: 0,
        gspo_pages: 0,
        spo_digest: 0,
        gspo_digest: 0,
    };
    let file_len = write_rcic_from_sorted(
        &tmp_path,
        &seg_path,
        &params,
        cold_spo.len() as u64,
        0,
        &[],
        cold_spo.iter().copied().map(Ok),
        cold_pos.iter().copied().map(Ok),
        cold_osp.iter().copied().map(Ok),
        std::iter::empty(),
        std::iter::empty(),
        std::iter::empty(),
    )
    .unwrap();
    let region = ColdRegion::open(&seg_path, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&region).unwrap();
    let handle = Arc::new(ColdSegmentHandle::new(
        seg_path.clone(),
        region,
        file_len,
        false,
        0,
        2,
        false,
    ));
    let cnt = Arc::new(AtomicU64::new(0));
    let spo_sec = ColdSection24::new(Arc::clone(&handle), meta.sections[0], Arc::clone(&cnt));

    let (mut hot_ins, mut hot_del) = (RecSet::new(), RecSet::new());
    recset_insert(&mut hot_ins, Rec24::new(55, 10, 2001));
    recset_insert(&mut hot_ins, Rec24::new(100, 10, 1010));
    recset_insert(&mut hot_del, Rec24::new(60, 20, 1006));
    recset_insert(&mut hot_del, Rec24::new(100, 10, 1010));

    let mut cursor = TieredSeekCursor::<Rec24>::new(
        DEFAULT_GRAPH,
        vec![spo_sec],
        hot_ins,
        hot_del,
        [0; 3],
        [u64::MAX; 3],
    );
    assert_eq!(cursor.seek_ge([50, 0, 0]).unwrap(), Some([50, 10, 1005]));
    assert_eq!(
        cursor.seek_ge([50, 10, 1005]).unwrap(),
        Some([50, 10, 1005])
    );
    assert_eq!(cursor.next_key().unwrap(), Some([55, 10, 2001]));
    assert_eq!(cursor.next_key().unwrap(), Some([70, 10, 1007]));
    assert_eq!(
        cursor.seek_ge([2800, 20, 0]).unwrap(),
        Some([2800, 20, 1280])
    );
    cursor.reset_bounds([20, 0, 0], [40, u64::MAX, u64::MAX]);
    let mut collected = Vec::new();
    while let Some(k) = cursor.next_key().unwrap() {
        collected.push(k);
    }
    assert_eq!(
        collected,
        vec![[20, 20, 1002], [30, 10, 1003], [40, 20, 1004]]
    );
    assert!(cursor.count_range_hint([20, 0, 0], [60, 0, 0]).unwrap() >= 3);

    drop(cursor);
    drop(handle);
    let mut tampered = std::fs::read(&seg_path).unwrap();
    tampered[meta.data_start_off as usize + 2] ^= 0xFF;
    std::fs::write(&seg_path, &tampered).unwrap();
    let bad_region = ColdRegion::open(&seg_path, ColdReadMode::Paged, 0).unwrap();
    let bad_meta = read_and_validate_rcic_meta(&bad_region).unwrap();
    let bad_handle = Arc::new(ColdSegmentHandle::new(
        seg_path,
        bad_region,
        tampered.len() as u64,
        false,
        0,
        2,
        false,
    ));
    let bad_sec = ColdSection24::new(bad_handle, bad_meta.sections[0], Arc::clone(&cnt));
    let mut bad_cur = TieredSeekCursor::<Rec24>::new(
        DEFAULT_GRAPH,
        vec![bad_sec],
        RecSet::new(),
        RecSet::new(),
        [0; 3],
        [u64::MAX; 3],
    );
    assert!(matches!(
        bad_cur.seek_ge([100, 0, 0]),
        Err(StorageError::Corruption(_))
    ));
}
