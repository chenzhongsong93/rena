use super::*;
use std::io::Write;
use tempfile::tempdir;

#[test]
fn region_paged_inmemory_and_oob_fail_closed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("seg.rci");
    let payload: Vec<u8> = (0u8..=255).cycle().take(10_000).collect();
    std::fs::File::create(&path)
        .unwrap()
        .write_all(&payload)
        .unwrap();

    for mode in [
        ColdReadMode::Auto,
        ColdReadMode::Paged,
        ColdReadMode::InMemory,
    ] {
        let reg = ColdRegion::open(&path, mode, 64 * 1024).unwrap();
        assert_eq!(reg.len(), 10_000);
        let mut out = [0u8; 512];
        reg.read_into(4000, &mut out).unwrap();
        assert_eq!(&out[..], &payload[4000..4512]);
        let mut scratch = Vec::new();
        let s = reg.read_slice_or(8190, 200, &mut scratch).unwrap();
        assert_eq!(s, &payload[8190..8390]);
        let err = reg.read_into(9900, &mut out).unwrap_err();
        assert!(matches!(err, StorageError::Corruption(_)));
    }

    #[cfg(not(unix))]
    {
        let err = ColdRegion::open(&path, ColdReadMode::Mmap, 4096);
        assert!(matches!(err, Err(StorageError::Unsupported)));
    }
}

#[test]
fn handle_drop_unlinks_only_when_retired_and_allowed() {
    let dir = tempdir().unwrap();
    let p_e = dir.path().join("e1.rci");
    let p_c = dir.path().join("c1_1.rci");
    std::fs::write(&p_e, b"abcd").unwrap();
    std::fs::write(&p_c, b"efgh").unwrap();

    let h_e = Arc::new(ColdSegmentHandle::new(
        p_e.clone(),
        ColdRegion::open(&p_e, ColdReadMode::Paged, 4096).unwrap(),
        4,
        false,
        0,
        1,
        true,
    ));
    let h_e2 = Arc::clone(&h_e);
    h_e.mark_retired();
    drop(h_e);
    assert!(
        p_e.exists(),
        "active Arc clone must prevent premature delete"
    );
    drop(h_e2);
    assert!(
        !p_e.exists(),
        "last Drop of retired e-handle must unlink cleanly"
    );

    let h_c = ColdSegmentHandle::new(
        p_c.clone(),
        ColdRegion::open(&p_c, ColdReadMode::Paged, 4096).unwrap(),
        4,
        true,
        1,
        1,
        false,
    );
    h_c.mark_retired();
    drop(h_c);
    assert!(
        p_c.exists(),
        "retire_on_drop=false must preserve c<gen> checkpoint file"
    );
}
