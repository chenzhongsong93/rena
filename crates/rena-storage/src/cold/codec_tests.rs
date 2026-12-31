use super::*;
use rena_rdf::dict::{
    INLINE_TAG_BOOLEAN, INLINE_TAG_DATETIME, INLINE_TAG_DECIMAL, INLINE_TAG_DOUBLE,
    INLINE_TAG_INTEGER, INLINE_ZERO_BIAS,
};

fn tag_id(tag: u8, payload: u64) -> u64 {
    ((tag as u64) << 60) | (payload & ((1u64 << 60) - 1))
}

#[test]
fn codec_roundtrip_all_tags_const_b_and_malformed_checks() {
    let mut buf = Vec::new();
    let mut dec24 = [Rec24::new(0, 0, 0); COLD_BLOCK_CAP];

    let r24_const_b = [Rec24::new(1, 5, 100), Rec24::new(2, 5, 3)];
    encode_block_24(&r24_const_b, &mut buf).unwrap();
    assert_ne!(buf[0] & BLOCK_FLAG_CONST_B, 0);
    assert_eq!(buf[0] & BLOCK_FLAG_CONST_A, 0);
    decode_block_24(&buf, r24_const_b.len(), &mut dec24).unwrap();
    assert_eq!(&dec24[..2], &r24_const_b);

    // !const_a 且 b=[5, 9, 5] 首尾相同但中间不同，严禁误判为 FLAG_CONST_B
    let r24_non_const_b = [
        Rec24::new(1, 5, 10),
        Rec24::new(1, 9, 1),
        Rec24::new(2, 5, 1),
    ];
    buf.clear();
    encode_block_24(&r24_non_const_b, &mut buf).unwrap();
    assert_eq!(buf[0] & BLOCK_FLAG_CONST_B, 0);
    assert_eq!(buf[0] & BLOCK_FLAG_CONST_A, 0);
    decode_block_24(&buf, r24_non_const_b.len(), &mut dec24).unwrap();
    assert_eq!(&dec24[..3], &r24_non_const_b);

    let mut rows24 = Vec::with_capacity(128);
    let inline_vals = [
        tag_id(0x0, 10),
        tag_id(0x2, 42),
        tag_id(INLINE_TAG_BOOLEAN, 0),
        tag_id(INLINE_TAG_BOOLEAN, 1),
        tag_id(INLINE_TAG_INTEGER, INLINE_ZERO_BIAS + 1),
        tag_id(INLINE_TAG_INTEGER, INLINE_ZERO_BIAS - 1),
        tag_id(INLINE_TAG_DECIMAL, INLINE_ZERO_BIAS),
        tag_id(INLINE_TAG_DOUBLE, INLINE_ZERO_BIAS + 99),
        tag_id(INLINE_TAG_DATETIME, INLINE_ZERO_BIAS + 500),
        u64::MAX,
    ];
    let mut sorted_c = inline_vals.to_vec();
    sorted_c.sort_unstable();
    sorted_c.dedup();
    for (i, &c) in sorted_c.iter().enumerate() {
        rows24.push(Rec24::new(100 + (i as u64 / 3), 500 + (i as u64 % 2), c));
    }
    while rows24.len() < 128 {
        let last = *rows24.last().unwrap();
        rows24.push(Rec24::new(last.a + 1, 1, 7));
    }
    rows24.sort_unstable();
    buf.clear();
    encode_block_24(&rows24, &mut buf).unwrap();
    decode_block_24(&buf, 128, &mut dec24).unwrap();
    assert_eq!(&dec24[..128], &rows24[..128]);

    let mut bad = buf.clone();
    bad[0] |= 0b1000_0000;
    assert!(matches!(
        decode_block_24(&bad, 128, &mut dec24),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        decode_block_24(&buf, 127, &mut dec24),
        Err(StorageError::Corruption(_))
    ));
    assert!(matches!(
        decode_block_24(&buf[..buf.len() - 1], 128, &mut dec24),
        Err(StorageError::Corruption(_))
    ));
    let mut trailing = buf.clone();
    trailing.push(0);
    assert!(matches!(
        decode_block_24(&trailing, 128, &mut dec24),
        Err(StorageError::Corruption(_))
    ));

    let r32 = vec![
        Rec32::new(10, 1, 2, 100),
        Rec32::new(10, 1, 2, 105),
        Rec32::new(10, 2, 2, 1),
        Rec32::new(20, 1, 9, tag_id(INLINE_TAG_INTEGER, INLINE_ZERO_BIAS + 3)),
    ];
    buf.clear();
    encode_block_32(&r32, &mut buf).unwrap();
    let mut dec32 = [Rec32::new(0, 0, 0, 0); COLD_BLOCK_CAP];
    decode_block_32(&buf, r32.len(), &mut dec32).unwrap();
    assert_eq!(&dec32[..r32.len()], &r32[..]);
}
