use rena_rdf::datetime::DateTime;
use rena_rdf::dict::{
    is_dict_term_id, is_inline_term_id, make_dict_term_id, make_term_id, term_id_top_nibble,
};
use rena_rdf::encoded::{EncodedTerm, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_TRIPLE_TERM};
use rena_rdf::error::RdfError;
use rena_rdf::inline_term::{
    decode_inline_f64, decode_inline_term_id, encode_inline_f64, encode_inline_term_id,
    format_canonical_double, inline_dec_as_f64_exact, next_valid_double_id, prev_valid_double_id,
    write_canonical_double, INLINE_DBL_MAX_ID, INLINE_DBL_MIN_ID, INLINE_DBL_NEG_SUB_ZERO_ID,
    INLINE_DBL_POS_ABOVE_ZERO_ID, INLINE_DBL_ZERO_ID, XSD_BOOLEAN, XSD_DATETIME, XSD_DECIMAL,
    XSD_DOUBLE, XSD_INTEGER,
};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use std::collections::HashMap;
use std::sync::Arc;

fn lit(lexical: &str, dt: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: lexical.to_owned(),
        datatype: dt.map(|s| NamedNode::new(s.to_owned())),
        lang: None,
        dir: None,
    })
}

#[test]
fn golden_23_positive_and_5_reject_vectors() {
    let golden: &[(&str, &str, u64)] = &[
        // 0xA Boolean (2)
        ("false", XSD_BOOLEAN, 0xA000_0000_0000_0000),
        ("true", XSD_BOOLEAN, 0xA000_0000_0000_0001),
        // 0xB Integer (4)
        ("-576460752303423488", XSD_INTEGER, 0xB000_0000_0000_0000),
        ("-1", XSD_INTEGER, 0xB7FF_FFFF_FFFF_FFFF),
        ("0", XSD_INTEGER, 0xB800_0000_0000_0000),
        ("576460752303423487", XSD_INTEGER, 0xBFFF_FFFF_FFFF_FFFF),
        // 0xC Decimal (6 + -0.1)
        ("-576460752303.423488", XSD_DECIMAL, 0xC000_0000_0000_0000),
        ("-1.5", XSD_DECIMAL, 0xC7FF_FFFF_FFE9_1CA0),
        ("-0.1", XSD_DECIMAL, 0xC7FF_FFFF_FFFE_7960),
        ("-0.000001", XSD_DECIMAL, 0xC7FF_FFFF_FFFF_FFFF),
        ("0.0", XSD_DECIMAL, 0xC800_0000_0000_0000),
        ("1.25", XSD_DECIMAL, 0xC800_0000_0013_12D0),
        ("576460752303.423487", XSD_DECIMAL, 0xCFFF_FFFF_FFFF_FFFF),
        // 0xD Double (7 + ties-to-even)
        ("-18446744073709550000.0", XSD_DOUBLE, 0xD000_0000_0000_0001), // skip? No, check canonical lex below
    ];
    let _ = golden;

    // 精确核对全部 23 组黄金十六进制向量（0xD 边界用 f64::from_bits(u64) 取精确规范串）
    let vecs_23: Vec<(Term, u64)> = vec![
        (lit("false", Some(XSD_BOOLEAN)), 0xA000_0000_0000_0000),
        (lit("true", Some(XSD_BOOLEAN)), 0xA000_0000_0000_0001),
        (
            lit("-576460752303423488", Some(XSD_INTEGER)),
            0xB000_0000_0000_0000,
        ),
        (lit("-1", Some(XSD_INTEGER)), 0xB7FF_FFFF_FFFF_FFFF),
        (lit("0", Some(XSD_INTEGER)), 0xB800_0000_0000_0000),
        (
            lit("576460752303423487", Some(XSD_INTEGER)),
            0xBFFF_FFFF_FFFF_FFFF,
        ),
        (
            lit("-576460752303.423488", Some(XSD_DECIMAL)),
            0xC000_0000_0000_0000,
        ),
        (lit("-1.5", Some(XSD_DECIMAL)), 0xC7FF_FFFF_FFE9_1CA0),
        (lit("-0.000001", Some(XSD_DECIMAL)), 0xC7FF_FFFF_FFFF_FFFF),
        (lit("0.0", Some(XSD_DECIMAL)), 0xC800_0000_0000_0000),
        (lit("1.25", Some(XSD_DECIMAL)), 0xC800_0000_0013_12D0),
        (
            lit("576460752303.423487", Some(XSD_DECIMAL)),
            0xCFFF_FFFF_FFFF_FFFF,
        ),
        (
            lit(
                &format_canonical_double(-((1u64 << 63) as f64 * 2.0 - 2048.0)).unwrap(),
                Some(XSD_DOUBLE),
            ),
            0xD000_0000_0000_0001,
        ),
        (lit("-1.0E0", Some(XSD_DOUBLE)), 0xD400_0000_0000_0000),
        (
            lit(
                &format_canonical_double(-(2.0f64.powi(-63))).unwrap(),
                Some(XSD_DOUBLE),
            ),
            0xD7F0_0000_0000_0000,
        ),
        (lit("0.0E0", Some(XSD_DOUBLE)), 0xD800_0000_0000_0000),
        (
            lit(
                &format_canonical_double(2.0f64.powi(-63)).unwrap(),
                Some(XSD_DOUBLE),
            ),
            0xD810_0000_0000_0000,
        ),
        (lit("1.0E0", Some(XSD_DOUBLE)), 0xDC00_0000_0000_0000),
        (
            lit(
                &format_canonical_double((1u64 << 63) as f64 * 2.0 - 2048.0).unwrap(),
                Some(XSD_DOUBLE),
            ),
            0xDFFF_FFFF_FFFF_FFFF,
        ),
        (
            lit("0000-01-01T00:00:00Z", Some(XSD_DATETIME)),
            0xE723_233E_56E9_0000,
        ),
        (
            lit("1969-12-31T23:59:59.999999Z", Some(XSD_DATETIME)),
            0xE7FF_FFFF_FFFF_FFFF,
        ),
        (
            lit("1970-01-01T00:00:00Z", Some(XSD_DATETIME)),
            0xE800_0000_0000_0000,
        ),
        (
            lit("9999-12-31T23:59:59.999999Z", Some(XSD_DATETIME)),
            0xEB84_440C_CC73_5FFF,
        ),
    ];
    assert_eq!(vecs_23.len(), 23);

    for (term, expected_id) in &vecs_23 {
        assert!(is_inline_term_id(*expected_id));
        assert!(!is_dict_term_id(*expected_id));
        let got_id =
            encode_inline_term_id(term).unwrap_or_else(|| panic!("expected inline for {term:?}"));
        assert_eq!(got_id, *expected_id, "mismatch id for {term:?}");
        let back = decode_inline_term_id(got_id).unwrap();
        assert_eq!(&back, term, "roundtrip mismatch for {expected_id:#018x}");
    }

    // 补充 -0.1 验证符号-绝对值小数解码
    let neg_tenth = lit("-0.1", Some(XSD_DECIMAL));
    assert_eq!(
        encode_inline_term_id(&neg_tenth),
        Some(0xC7FF_FFFF_FFFE_7960)
    );
    assert_eq!(
        decode_inline_term_id(0xC7FF_FFFF_FFFE_7960).unwrap(),
        neg_tenth
    );

    // 5 组非法拒绝十六进制向量 + 缝隙载荷 0xD7FF_FFFF_FFFF_FFFF
    for bad_id in [
        0xD000_0000_0000_0000u64,
        0xD7FF_FFFF_FFFF_FFFFu64,
        0xD800_0000_0000_0001u64,
        0xE723_21DE_9562_3C00u64,
        0xE723_233E_56E8_FFFFu64,
        0xEB84_440C_CC73_6000u64,
        0xA000_0000_0000_0002u64,
    ] {
        assert!(
            matches!(decode_inline_term_id(bad_id), Err(RdfError::Decode(_))),
            "expected Decode error for {bad_id:#018x}"
        );
    }
}

#[test]
fn v7_f02_inline_dec_as_f64_exact_parity() {
    let cases: &[(&str, i64)] = &[
        ("500000000001.1", 500_000_000_001_100_000),
        ("500000000001.7", 500_000_000_001_700_000),
        ("576460752301.3", 576_460_752_301_300_000),
        ("100000000001.001", 100_000_000_001_001_000),
        ("0.0", 0),
        ("42.0", 42_000_000),
        ("-0.1", -100_000),
        ("576460752303.423487", 576_460_752_303_423_487),
        ("-576460752303.423488", -576_460_752_303_423_488),
        ("-0.000001", -1),
        ("1.25", 1_250_000),
        ("-1.5", -1_500_000),
    ];
    for &(lex, scaled) in cases {
        let id = encode_inline_term_id(&lit(lex, Some(XSD_DECIMAL))).unwrap();
        let back = decode_inline_term_id(id).unwrap();
        let Term::Literal(l) = back else {
            unreachable!()
        };
        assert_eq!(l.lexical, lex);

        // 模拟基准 Decimal::parse(lex).as_f64()：按无尾零整数尾数除 10^scale
        let (int_s, frac_s) = lex.split_once('.').unwrap();
        let trimmed_frac = if frac_s == "0" { "" } else { frac_s };
        let mut combined = String::from(int_s);
        combined.push_str(trimmed_frac);
        let ref_mant: f64 = combined.parse().unwrap();
        let ref_f64 = ref_mant / 10f64.powi(trimmed_frac.len() as i32);

        let fast_f64 = inline_dec_as_f64_exact(scaled);
        assert_eq!(
            fast_f64.to_bits(),
            ref_f64.to_bits(),
            "bit mismatch for {lex} (scaled={scaled}): fast={fast_f64} ref={ref_f64}"
        );
    }
}

#[test]
fn lexical_bijection_ties_to_even_and_double_monotonicity() {
    // 0xC 非零尾零 & "-0.0" 一律拒绝内联（回落词典保留原 scale）
    for bad_dec in [
        "1.50",
        "-0.10",
        "500000000000.000040",
        "-0.0",
        "+1.0",
        "01.2",
        ".5",
        "5",
    ] {
        assert_eq!(
            encode_inline_term_id(&lit(bad_dec, Some(XSD_DECIMAL))),
            None,
            "decimal {bad_dec} must fall back to dictionary"
        );
    }
    // 0xB 非规范拒绝
    for bad_int in [
        "-0",
        "+1",
        "01",
        "-01",
        "576460752303423488",
        "-576460752303423489",
    ] {
        assert_eq!(
            encode_inline_term_id(&lit(bad_int, Some(XSD_INTEGER))),
            None,
            "integer {bad_int} must fall back to dictionary"
        );
    }
    // 0xA 非规范拒绝
    for bad_bool in ["1", "0", "TRUE", "True", " false"] {
        assert_eq!(
            encode_inline_term_id(&lit(bad_bool, Some(XSD_BOOLEAN))),
            None
        );
    }

    // 0xD ties-to-even 平局与双射拒绝
    assert_eq!(
        encode_inline_term_id(&lit("1.0000000000000002E15", Some(XSD_DOUBLE))),
        Some(0xDF1C_6BF5_2634_0002)
    );
    assert_eq!(
        encode_inline_term_id(&lit("1.0000000000000003E15", Some(XSD_DOUBLE))),
        None
    );
    for bad_dbl in [
        "+0.0E0", "-0.0E0", "0.0e0", "1E0", "NaN", "INF", "-INF", "1e100", " 1.0E0",
    ] {
        assert_eq!(
            encode_inline_term_id(&lit(bad_dbl, Some(XSD_DOUBLE))),
            None,
            "double {bad_dbl} must fall back to dictionary"
        );
    }

    // write_canonical_double 在 0xD 域外与精确 ties-to-even 中点均一致且零 panic
    let mut stack_buf = [0u8; 32];
    assert_eq!(
        write_canonical_double(f64::from_bits(0x430c_6bf5_2634_0002), &mut stack_buf),
        Some("1.0000000000000002E15")
    );
    assert_eq!(
        encode_inline_term_id(&lit("-1.0000000000000002E15", Some(XSD_DOUBLE))),
        Some(0xD0E3_940A_D9CB_FFFE)
    );
    assert_eq!(
        encode_inline_term_id(&lit("-1.0000000000000003E15", Some(XSD_DOUBLE))),
        None
    );
    assert_eq!(
        write_canonical_double(1e100, &mut stack_buf),
        Some("1.0E100")
    );
    for extreme in [f64::MAX, f64::MIN_POSITIVE, f64::from_bits(1)] {
        let s = format_canonical_double(extreme).unwrap();
        assert_eq!(s.parse::<f64>().unwrap().to_bits(), extreme.to_bits());
    }
    assert_eq!(format_canonical_double(-0.0), None);
    assert_eq!(format_canonical_double(f64::NAN), None);
    assert_eq!(format_canonical_double(f64::INFINITY), None);

    // 1,525+ 点单调性（全 127 个指数 960..=1086）与跨越双零缝隙前驱/后继
    let mut prev_id = 0u64;
    let mut prev_val = f64::NEG_INFINITY;
    let mut count = 0usize;
    for exp in (960u64..=1086).rev() {
        for &mant in &[MANT_MAX, MANT_MID, 2, 1, 0] {
            let bits = (1u64 << 63) | (exp << 52) | mant;
            let v = f64::from_bits(bits);
            let id = encode_inline_f64(v).unwrap();
            assert!(id > prev_id && v > prev_val);
            assert_eq!(decode_inline_f64(id).unwrap().to_bits(), bits);
            prev_id = id;
            prev_val = v;
            count += 1;
        }
    }
    let zero_id = encode_inline_f64(0.0).unwrap();
    assert!(zero_id > prev_id && 0.0 > prev_val);
    prev_id = zero_id;
    prev_val = 0.0;
    count += 1;
    for exp in 960u64..=1086 {
        for &mant in &[0, 1, 2, MANT_MID, MANT_MAX] {
            let bits = (exp << 52) | mant;
            let v = f64::from_bits(bits);
            let id = encode_inline_f64(v).unwrap();
            assert!(id > prev_id && v > prev_val);
            assert_eq!(decode_inline_f64(id).unwrap().to_bits(), bits);
            prev_id = id;
            prev_val = v;
            count += 1;
        }
    }
    assert!(count > 1_200);
    assert_eq!(prev_valid_double_id(INLINE_DBL_MIN_ID), None);
    assert_eq!(next_valid_double_id(INLINE_DBL_MAX_ID), None);
    assert_eq!(
        prev_valid_double_id(INLINE_DBL_POS_ABOVE_ZERO_ID),
        Some(INLINE_DBL_ZERO_ID)
    );
    assert_eq!(
        prev_valid_double_id(INLINE_DBL_ZERO_ID),
        Some(INLINE_DBL_NEG_SUB_ZERO_ID)
    );
    assert_eq!(
        next_valid_double_id(INLINE_DBL_NEG_SUB_ZERO_ID),
        Some(INLINE_DBL_ZERO_ID)
    );
    assert_eq!(
        next_valid_double_id(INLINE_DBL_ZERO_ID),
        Some(INLINE_DBL_POS_ABOVE_ZERO_ID)
    );
}

const MANT_MAX: u64 = (1u64 << 52) - 1;
const MANT_MID: u64 = 1u64 << 51;

#[test]
fn v7_nul_literals_99b_triple_terms_and_fallible_try_to_term() {
    let salt = [0x11u8; 16];
    let a = lit("a", None);
    let a_nul = lit("a\0", None);
    let a_nul_b = lit("a\0b", None);
    let only_nul = lit("\0", None);

    // v7 下含 NUL 字面量禁用 TAG_LITERAL_INLINE，改走 TAG_LITERAL_HASH + frame_text 允许入典无损还原
    assert_eq!(
        EncodedTerm::encode_for_format(&a, &salt, true)
            .unwrap()
            .tag(),
        TAG_LITERAL_INLINE
    );
    for t in [&a_nul, &a_nul_b, &only_nul] {
        let enc = EncodedTerm::encode_for_format(t, &salt, true).unwrap();
        assert_eq!(enc.tag(), TAG_LITERAL_HASH);
        let framed = rena_rdf::encoded::frame_text(t);
        let back = enc
            .try_to_term(|h| {
                if h == enc.payload_hash() {
                    Ok::<_, &str>(Some(framed.clone()))
                } else {
                    Ok(None)
                }
            })
            .unwrap();
        assert_eq!(&back, t);
    }

    // 99B TT 成员区分 "a" vs "a\0" 以及 17B "abcdefghijklmnopX" vs "abcdefghijklmnopY"（含嵌套 TT）
    let s = Term::NamedNode(NamedNode::new("urn:s"));
    let p = NamedNode::new("urn:p");
    let tt_a = Term::Triple(Arc::new(TripleTerm::new(s.clone(), p.clone(), a.clone())));
    let tt_a_nul = Term::Triple(Arc::new(TripleTerm::new(
        s.clone(),
        p.clone(),
        a_nul.clone(),
    )));
    let tt_17x = Term::Triple(Arc::new(TripleTerm::new(
        s.clone(),
        p.clone(),
        lit("abcdefghijklmnopX", None),
    )));
    let tt_17y = Term::Triple(Arc::new(TripleTerm::new(
        s.clone(),
        p.clone(),
        lit("abcdefghijklmnopY", None),
    )));
    let tt_nested_x = Term::Triple(Arc::new(TripleTerm::new(
        s.clone(),
        p.clone(),
        tt_17x.clone(),
    )));
    let tt_nested_y = Term::Triple(Arc::new(TripleTerm::new(s, p, tt_17y.clone())));

    let enc_a = EncodedTerm::encode_for_format(&tt_a, &salt, true).unwrap();
    let enc_a_nul = EncodedTerm::encode_for_format(&tt_a_nul, &salt, true).unwrap();
    assert_eq!(enc_a.tag(), TAG_TRIPLE_TERM);
    assert_ne!(enc_a.payload_hash(), enc_a_nul.payload_hash());

    let enc_17x = EncodedTerm::encode_for_format(&tt_17x, &salt, true).unwrap();
    let enc_17y = EncodedTerm::encode_for_format(&tt_17y, &salt, true).unwrap();
    assert_ne!(enc_17x.payload_hash(), enc_17y.payload_hash());

    let enc_nx = EncodedTerm::encode_for_format(&tt_nested_x, &salt, true).unwrap();
    let enc_ny = EncodedTerm::encode_for_format(&tt_nested_y, &salt, true).unwrap();
    assert_ne!(enc_nx.payload_hash(), enc_ny.payload_hash());

    // try_to_term 坏 UTF-8 / 非零尾填充 / 缺失 DictMiss / 未知 tag 均返回 Err 不 panic
    let mut bad_utf8_bytes = [0u8; 40];
    bad_utf8_bytes[0] = TAG_LITERAL_INLINE;
    bad_utf8_bytes[8] = 0xFF;
    bad_utf8_bytes[9] = 0xFE;
    let bad_utf8 = EncodedTerm::from_bytes(&bad_utf8_bytes);
    assert!(matches!(
        bad_utf8.try_to_term(|_| Ok::<_, &str>(None)),
        Err(RdfError::Decode(_))
    ));

    let mut dirty_tail_bytes = [0u8; 40];
    dirty_tail_bytes[0] = TAG_LITERAL_INLINE;
    dirty_tail_bytes[8] = b'a';
    dirty_tail_bytes[10] = b'x'; // 非零尾填充字节
    let dirty_tail = EncodedTerm::from_bytes(&dirty_tail_bytes);
    assert!(matches!(
        dirty_tail.try_to_term(|_| Ok::<_, &str>(None)),
        Err(RdfError::Decode(_))
    ));

    let mut unknown_tag_bytes = [0u8; 40];
    unknown_tag_bytes[0] = 0x7F;
    let unknown_tag = EncodedTerm::from_bytes(&unknown_tag_bytes);
    assert!(matches!(
        unknown_tag.try_to_term(|_| Ok::<_, &str>(None)),
        Err(RdfError::Decode(_))
    ));

    let map: HashMap<u128, String> = HashMap::new();
    assert!(matches!(
        enc_17x.try_to_term(|h| Ok::<_, &str>(map.get(&h).cloned())),
        Err(RdfError::DictMiss(_))
    ));
}

#[test]
fn dict_term_id_guards_and_wide_year_datetime_api() {
    assert!(matches!(
        make_dict_term_id(5, 0, 1),
        Err(RdfError::Encode(_))
    ));
    assert!(matches!(
        make_dict_term_id(0, 0, 0),
        Err(RdfError::Encode(_))
    ));
    let valid_dict = make_dict_term_id(0, 0, 1).unwrap();
    assert!(is_dict_term_id(valid_dict));
    assert!(!is_inline_term_id(valid_dict));
    assert_eq!(term_id_top_nibble(valid_dict), 0x0);

    let max_dict = make_dict_term_id(4, 0x1FFF_FFFF, 1).unwrap();
    assert!(is_dict_term_id(max_dict));
    assert_eq!(term_id_top_nibble(max_dict), 0x9);

    // 保留旧 make_term_id bit-layout helper（兼容现有 triple_term.rs / sip128.rs）
    assert_eq!(make_term_id(5, 0, 1) >> 61, 5);
    assert!(!is_dict_term_id(make_term_id(5, 0, 1)));
    assert!(!is_dict_term_id(u64::MAX));
    assert!(!is_inline_term_id(u64::MAX));

    // 宽年份 300000 / -300000 公开 API 验算（zero panic, i128 精准）
    let dt_far_future = DateTime::parse("300000-01-01T00:00:00Z").unwrap();
    assert!(dt_far_future.to_epoch_micros_i128().is_some());
    assert_eq!(dt_far_future.to_epoch_micros_checked(), None);
    assert_eq!(dt_far_future.to_epoch_micros(), i64::MAX);

    let dt_far_past = DateTime::parse("-300000-01-01T00:00:00Z").unwrap();
    assert!(dt_far_past.to_epoch_micros_i128().is_some());
    assert_eq!(dt_far_past.to_epoch_micros_checked(), None);
    assert_eq!(dt_far_past.to_epoch_micros(), i64::MIN);

    // DateTime 0xE 非规范词法回落检查
    for bad_dt in [
        "2020-01-01T00:00:00+00:00",
        "2020-01-01T00:00:00",
        "2020-01-01T00:00:00.0Z",
        "2020-01-01T00:00:00.10Z",
        "-0001-01-01T00:00:00Z",
        "2020-01-01T23:59:60Z",
    ] {
        assert_eq!(
            encode_inline_term_id(&lit(bad_dt, Some(XSD_DATETIME))),
            None
        );
    }
}
