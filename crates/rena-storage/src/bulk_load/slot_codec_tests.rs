//! `#223` / `#226` `slot_codec` 编解码与零拷贝 `TermDefSliceReader` 单元测试。

use super::*;
use rena_rdf::encoded::{
    TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE, TAG_TRIPLE_TERM,
};

fn make_eb(tag: u8, key22: [u8; 22]) -> [u8; 40] {
    let mut eb = [0u8; 40];
    eb[0] = tag;
    eb[8..30].copy_from_slice(&key22);
    eb
}

fn collect_range(p: &Path, s: u64, e: u64) -> Vec<(u64, u8, [u8; 23])> {
    let mut r = SlotRefSliceReader::open_range(p, s, e, 25 * 4).unwrap();
    let mut out = Vec::new();
    while let Some(v) = r.next_slot().unwrap() {
        out.push(v);
    }
    out
}

#[test]
fn roundtrip_all_tags_and_cross_slice_continuation() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("slots.bin");
    let mut buf = Vec::new();
    let mut expected = Vec::new();
    let samples = [
        (
            10u64,
            0u8,
            make_eb(TAG_NAMED_NODE, {
                let mut k = [0; 22];
                k[..16].copy_from_slice(&[0x11; 16]);
                k
            }),
        ),
        (
            11,
            1,
            make_eb(TAG_BLANK_NODE, {
                let mut k = [0; 22];
                k[..16].copy_from_slice(&[0x22; 16]);
                k
            }),
        ),
        (
            12,
            2,
            make_eb(TAG_LITERAL_INLINE, {
                let mut k = [0; 22];
                k[..16].copy_from_slice(b"0123456789abcdef");
                k
            }),
        ),
        (
            13,
            2,
            make_eb(TAG_LITERAL_INLINE, *b"0123456789abcdefUVWXYZ"),
        ),
        (
            14,
            3,
            make_eb(TAG_LITERAL_HASH, {
                let mut k = [0; 22];
                k[..16].copy_from_slice(&[0x44; 16]);
                k
            }),
        ),
        (
            15,
            0,
            make_eb(TAG_TRIPLE_TERM, {
                let mut k = [0; 22];
                k[..16].copy_from_slice(&[0x55; 16]);
                k
            }),
        ),
    ];
    for (tidx, role, eb) in samples {
        encode_slot_ref_into(&mut buf, tidx, role, &eb).unwrap();
        let mut k23 = [0u8; 23];
        k23[0] = eb[0];
        k23[1..23].copy_from_slice(&eb[8..30]);
        expected.push((tidx, role, k23));
    }
    assert_eq!(buf.len(), 7 * SLOT_REF_REC_SIZE);
    std::fs::write(&p, &buf).unwrap();

    assert_eq!(collect_range(&p, 0, 7), expected);
    let mut joined = collect_range(&p, 0, 4);
    joined.extend(collect_range(&p, 4, 7));
    assert_eq!(joined, expected);
    assert!(collect_range(&p, 3, 3).is_empty());
}

#[test]
fn rejects_orphan_cont_bad_bits_and_misaligned_file() {
    let dir = tempfile::tempdir().unwrap();
    let p_bad_len = dir.path().join("bad_len.bin");
    std::fs::write(&p_bad_len, [0u8; 26]).unwrap();
    assert!(matches!(
        SlotRefSliceReader::open_all(&p_bad_len, 256),
        Err(StorageError::Corruption(_))
    ));
    let p_start = dir.path().join("start_cont.bin");
    let mut c0 = [0u8; SLOT_REF_REC_SIZE];
    c0[8] = RT_IS_CONT;
    std::fs::write(&p_start, c0).unwrap();
    assert!(matches!(
        SlotRefSliceReader::open_range(&p_start, 0, 1, 256),
        Err(StorageError::Corruption(_))
    ));
    let p_fake = dir.path().join("fake_cont.bin");
    let mut pair = Vec::new();
    let mut m = [0u8; SLOT_REF_REC_SIZE];
    m[8] = TAG_NAMED_NODE;
    pair.extend_from_slice(&m);
    pair.extend_from_slice(&c0);
    std::fs::write(&p_fake, pair).unwrap();
    assert!(matches!(
        SlotRefSliceReader::open_range(&p_fake, 1, 2, 256),
        Err(StorageError::Corruption(_))
    ));
    let mut tmp = Vec::new();
    assert!(encode_slot_ref_into(&mut tmp, 1, 4, &[0u8; 40]).is_err());
    assert!(encode_slot_ref_into(&mut tmp, 1, 0, &make_eb(5, [0; 22])).is_err());
    assert!(encode_slot_ref_into(&mut tmp, 1, 0, &make_eb(TAG_NAMED_NODE, [1; 22])).is_err());
    let mut bad_cont = Vec::new();
    let mut eb = make_eb(TAG_LITERAL_INLINE, *b"0123456789abcdefUVWXYZ");
    eb[0] = TAG_LITERAL_INLINE;
    encode_slot_ref_into(&mut bad_cont, 1, 2, &eb).unwrap();
    bad_cont[SLOT_REF_REC_SIZE + 10] = 1;
    let p_res = dir.path().join("bad_res.bin");
    std::fs::write(&p_res, bad_cont).unwrap();
    let mut r = SlotRefSliceReader::open_all(&p_res, 256).unwrap();
    assert!(matches!(r.next_slot(), Err(StorageError::Corruption(_))));
    let mut trunc_cont = [0u8; SLOT_REF_REC_SIZE];
    trunc_cont[8] = RT_HAS_CONT | TAG_LITERAL_INLINE;
    let p_trunc = dir.path().join("trunc_cont.bin");
    std::fs::write(&p_trunc, trunc_cont).unwrap();
    let mut rt = SlotRefSliceReader::open_all(&p_trunc, 256).unwrap();
    assert!(matches!(rt.next_slot(), Err(StorageError::Corruption(_))));
}

#[test]
fn compact_term_def_roundtrip_all_tags_and_fail_closed() {
    let k = |b: u8| {
        let mut x = [0u8; 22];
        x[..16].copy_from_slice(&[b; 16]);
        x
    };
    let mut buf = Vec::new();
    let cases: &[(u8, [u8; 22], &[u8])] = &[
        (TAG_NAMED_NODE, k(0x11), b"http://ex.org/a"),
        (TAG_BLANK_NODE, k(0x22), b"b0"),
        (TAG_LITERAL_INLINE, *b"0123456789abcdefUVWXYZ", b""),
        (TAG_LITERAL_HASH, k(0x44), b"long-literal"),
        (TAG_TRIPLE_TERM, k(0x55), b""),
    ];
    for &(tag, k22, payload) in cases {
        let eb = make_eb(tag, k22);
        encode_term_def_into(&mut buf, &eb, payload).unwrap();
    }
    assert_eq!(buf.len(), 21 * 4 + 23 + 15 + 2 + 12);
    let mut cur = std::io::Cursor::new(&buf);
    let mut raw = Vec::new();
    for &(tag, k22, payload) in cases {
        let k23 = read_term_def_record(&mut cur, &mut raw).unwrap().unwrap();
        assert_eq!(k23[0], tag);
        assert_eq!(&k23[1..23], &k22);
        assert_eq!(raw.as_slice(), payload);
    }
    assert!(read_term_def_record(&mut cur, &mut raw).unwrap().is_none());
    assert!(read_term_def_record(&mut std::io::Cursor::new([9u8]), &mut raw).is_err());
    assert!(read_term_def_record(&mut std::io::Cursor::new(&buf[..10]), &mut raw).is_err());
}

#[test]
fn term_def_slice_reader_cross_window_overflow_and_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let k = |b: u8| {
        let mut x = [0u8; 22];
        x[..16].copy_from_slice(&[b; 16]);
        x
    };
    // 4096 最小窗下覆盖：全 5 tag、跨窗填充记录、> 10 KiB 超窗载荷回退、尾部空/非空混合
    let pad_4k = vec![b'p'; 4000];
    let huge_10k = vec![b'H'; 10_500];
    let cases: Vec<(u8, [u8; 22], &[u8])> = vec![
        (TAG_NAMED_NODE, k(0x01), b"http://ex.org/first"),
        (TAG_LITERAL_INLINE, *b"0123456789abcdefUVWXYZ", b""),
        (TAG_LITERAL_HASH, k(0x02), &pad_4k),
        (TAG_BLANK_NODE, k(0x03), b"b-after-boundary"),
        (TAG_LITERAL_HASH, k(0x04), &huge_10k),
        (TAG_TRIPLE_TERM, k(0x05), b""),
        (TAG_NAMED_NODE, k(0x06), b"http://ex.org/tail"),
    ];
    let mut buf = Vec::new();
    for &(tag, k22, payload) in &cases {
        encode_term_def_into(&mut buf, &make_eb(tag, k22), payload).unwrap();
    }
    let path = dir.path().join("td_window.bin");
    std::fs::write(&path, &buf).unwrap();
    let mut rdr = TermDefSliceReader::open(&path, 4096).unwrap();
    for (tag, k22, payload) in &cases {
        let (got_k23, got_raw) = rdr.next_record().unwrap().unwrap();
        assert_eq!(got_k23[0], *tag);
        assert_eq!(&got_k23[1..23], k22);
        assert_eq!(got_raw, *payload);
    }
    assert!(rdr.next_record().unwrap().is_none());

    // 与 read_term_def_record 逐条等价
    let mut cur = std::io::Cursor::new(&buf);
    let mut raw = Vec::new();
    for (tag, k22, payload) in &cases {
        let got_k23 = read_term_def_record(&mut cur, &mut raw).unwrap().unwrap();
        assert_eq!(got_k23[0], *tag);
        assert_eq!(&got_k23[1..23], k22);
        assert_eq!(raw.as_slice(), *payload);
    }
    assert!(read_term_def_record(&mut cur, &mut raw).unwrap().is_none());

    // 非法 tag / 截断 inline / 截断 header / 截断大载荷均须 Fail-Closed Corruption
    let bad_tag = dir.path().join("bad_tag.bin");
    std::fs::write(&bad_tag, [9u8]).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&bad_tag, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    let trunc_inline = dir.path().join("trunc_inline.bin");
    std::fs::write(&trunc_inline, [TAG_LITERAL_INLINE; 10]).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&trunc_inline, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    let trunc_hdr = dir.path().join("trunc_hdr.bin");
    std::fs::write(&trunc_hdr, [TAG_NAMED_NODE; 12]).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&trunc_hdr, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    let trunc_huge = dir.path().join("trunc_huge.bin");
    let mut huge_rec = Vec::new();
    encode_term_def_into(
        &mut huge_rec,
        &make_eb(TAG_LITERAL_HASH, k(0x09)),
        &huge_10k,
    )
    .unwrap();
    huge_rec.truncate(huge_rec.len() - 100);
    std::fs::write(&trunc_huge, &huge_rec).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&trunc_huge, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    // 损坏头声称 64 MiB（合法上限截断）、64 MiB + 1 与非零 TT 载荷均须立即 Fail-Closed
    let fake_len = dir.path().join("fake_len.bin");
    let mut fl = [0u8; 21];
    fl[0] = TAG_LITERAL_HASH;
    fl[17..21].copy_from_slice(&(64u32 * 1024 * 1024).to_le_bytes());
    std::fs::write(&fake_len, fl).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&fake_len, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    let over_cap = dir.path().join("over_cap.bin");
    fl[17..21].copy_from_slice(&(64u32 * 1024 * 1024 + 1).to_le_bytes());
    std::fs::write(&over_cap, fl).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&over_cap, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
    let bad_tt = dir.path().join("bad_tt.bin");
    fl[0] = TAG_TRIPLE_TERM;
    fl[17..21].copy_from_slice(&1u32.to_le_bytes());
    std::fs::write(&bad_tt, fl).unwrap();
    assert!(matches!(
        TermDefSliceReader::open(&bad_tt, 4096)
            .unwrap()
            .next_record(),
        Err(StorageError::Corruption(_))
    ));
}
