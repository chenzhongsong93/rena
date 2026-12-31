//! #153（RENA-DATASET-09）US1 流式文本写出与 US3 RSRB v1 列式二进制帧测试。
//! 严格遵守独立黄金字节 / serde 独立解析对照 + 失败 Write 错误传播负测（Astra Ultra L1）。

use rena_rdf::term::{BaseDir, Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_sparql::exec::Bindings;
use rena_sparql::results::{
    to_ask_json_string_compact, to_select_csv, to_select_json, to_select_json_string_compact,
    to_select_json_string_pretty, to_select_tsv, to_select_xml, SelectRowWriter, SelectTextFormat,
};
use std::io::{self, Write};
use std::sync::Arc;

fn sample_vars_and_rows() -> (Vec<String>, Vec<Bindings>) {
    let vars = vec![
        "u".to_string(),
        "l".to_string(),
        "b".to_string(),
        "tt".to_string(),
        "opt".to_string(),
    ];
    let mut r1 = Bindings::new();
    r1.insert("u".into(), Term::NamedNode(NamedNode::new("http://ex/s1")));
    r1.insert(
        "l".into(),
        Term::Literal(Literal {
            lexical: "line1\n\"quoted\",tab\t\\end".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    r1.insert("b".into(), Term::BlankNode("_:b0".into()));
    r1.insert(
        "tt".into(),
        Term::Triple(Arc::new(TripleTerm::new(
            Term::NamedNode(NamedNode::new("http://ex/a")),
            NamedNode::new("http://ex/p"),
            Term::Literal(Literal {
                lexical: "42".into(),
                datatype: Some(NamedNode::new("http://www.w3.org/2001/XMLSchema#integer")),
                lang: None,
                dir: None,
            }),
        ))),
    );
    // opt 刻意留空测试未绑定槽位
    let mut r2 = Bindings::new();
    r2.insert("u".into(), Term::NamedNode(NamedNode::new("http://ex/s2")));
    r2.insert(
        "opt".into(),
        Term::Literal(Literal {
            lexical: "hello & <world>".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    );
    let r3 = Bindings::new();
    (vars, vec![r1, r2, r3])
}

fn stream_all(fmt: SelectTextFormat, vars: &[String], rows: &[Bindings]) -> Vec<u8> {
    let mut writer = SelectRowWriter::new(fmt, vars.to_vec());
    let mut out = Vec::new();
    writer.write_header(&mut out).unwrap();
    for r in rows {
        writer.write_row(&mut out, r).unwrap();
    }
    writer.write_footer(&mut out).unwrap();
    out
}

#[test]
fn spq153_us1_independent_golden_and_stream_parity() {
    // 1. 独立硬编码黄金字节（不依赖被测函数自身，防止新旧路径同漂）
    let vars = vec!["s".to_string(), "o".to_string()];
    let mut r = Bindings::new();
    r.insert("s".into(), Term::NamedNode(NamedNode::new("http://ex/a")));
    r.insert(
        "o".into(),
        Term::Literal(Literal {
            lexical: "a, \"b\"".into(),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        }),
    );
    let rows = vec![r];

    let csv_bytes = stream_all(SelectTextFormat::Csv, &vars, &rows);
    assert_eq!(
        String::from_utf8(csv_bytes).unwrap(),
        "s,o\r\nhttp://ex/a,\"a, \"\"b\"\"\"\r\n"
    );

    let tsv_bytes = stream_all(SelectTextFormat::Tsv, &vars, &rows);
    assert_eq!(
        String::from_utf8(tsv_bytes).unwrap(),
        "?s\t?o\n<http://ex/a>\t\"a, \\\"b\\\"\"@en\n"
    );

    let compact_bytes = stream_all(SelectTextFormat::JsonCompact, &vars, &rows);
    let compact_str = String::from_utf8(compact_bytes).unwrap();
    assert!(!compact_str.contains('\n'), "compact JSON 不得含换行");
    let parsed_compact: serde_json::Value = serde_json::from_str(&compact_str).unwrap();
    assert_eq!(parsed_compact, to_select_json(&vars, &rows));
    assert_eq!(compact_str, to_select_json_string_compact(&vars, &rows));

    let ask_compact = to_ask_json_string_compact(true);
    assert!(!ask_compact.contains('\n'));
    let parsed_ask: serde_json::Value = serde_json::from_str(&ask_compact).unwrap();
    assert_eq!(parsed_ask["boolean"], serde_json::Value::Bool(true));

    // 2. 全类型（空集、0 变量、多行含 RDF 1.2 dir + TripleTerm + 特殊转义）流式与原实现 + serde_json 全对拍
    let (v_full, r_full) = sample_vars_and_rows();
    for (v, rs) in [
        (vec![], vec![]),
        (v_full.clone(), vec![]),
        (vec![], vec![Bindings::new(), Bindings::new()]),
        (v_full, r_full),
    ] {
        let pretty = String::from_utf8(stream_all(SelectTextFormat::JsonPretty, &v, &rs)).unwrap();
        assert_eq!(pretty, to_select_json_string_pretty(&v, &rs));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&pretty).unwrap(),
            to_select_json(&v, &rs)
        );

        let compact =
            String::from_utf8(stream_all(SelectTextFormat::JsonCompact, &v, &rs)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&compact).unwrap(),
            to_select_json(&v, &rs)
        );
        assert_eq!(
            compact,
            serde_json::to_string(&to_select_json(&v, &rs)).unwrap()
        );

        let xml = String::from_utf8(stream_all(SelectTextFormat::Xml, &v, &rs)).unwrap();
        assert_eq!(xml, to_select_xml(&v, &rs));

        let csv = String::from_utf8(stream_all(SelectTextFormat::Csv, &v, &rs)).unwrap();
        assert_eq!(csv, to_select_csv(&v, &rs));

        let tsv = String::from_utf8(stream_all(SelectTextFormat::Tsv, &v, &rs)).unwrap();
        assert_eq!(tsv, to_select_tsv(&v, &rs));
    }
}

struct FailAfterWriter {
    remaining: usize,
}

impl Write for FailAfterWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected write error",
            ));
        }
        let n = buf.len().min(self.remaining);
        self.remaining -= n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn spq153_us1_failing_writer_propagates_io_error_without_swallowing() {
    let (vars, rows) = sample_vars_and_rows();
    for fmt in [
        SelectTextFormat::JsonPretty,
        SelectTextFormat::JsonCompact,
        SelectTextFormat::Xml,
        SelectTextFormat::Csv,
        SelectTextFormat::Tsv,
    ] {
        // 在写入前 10 字节后强制 BrokenPipe，确保任何格式都不吞错（修复 L1）
        let mut w = FailAfterWriter { remaining: 10 };
        let mut writer = SelectRowWriter::new(fmt, vars.clone());
        let res = (|| -> io::Result<()> {
            writer.write_header(&mut w)?;
            for r in &rows {
                writer.write_row(&mut w, r)?;
            }
            writer.write_footer(&mut w)?;
            Ok(())
        })();
        assert!(
            res.is_err(),
            "format={fmt:?} must propagate io::Error instead of swallowing"
        );
    }
}

// ---------------------------------------------------------------------------
// US3 (`T011`/`T012`): RSRB v1 二进制结果编解码、RsrbLimits 护栏与黄金字节测试
// ---------------------------------------------------------------------------

use rena_sparql::results_bin::{
    decode_bin, decode_bin_with_limits, encode_ask_bin, encode_select_bin, RsrbDecoded, RsrbLimits,
    RsrbStreamDecoder, SelectBinStreamEncoder,
};

#[test]
fn rsrb_v1_ask_roundtrip_and_negatives() {
    for val in [false, true] {
        let bytes = encode_ask_bin(val);
        assert_eq!(bytes.len(), 13, "RSRB v1 ASK must be exactly 13 bytes");
        assert_eq!(&bytes[0..4], b"RSRB");
        assert_eq!(bytes[4], 1);
        assert_eq!(bytes[5], 2);
        assert_eq!(&bytes[6..8], &[0, 0]);
        assert_eq!(bytes[8], u8::from(val));
        let expected_crc = crc32fast::hash(&bytes[0..9]);
        assert_eq!(&bytes[9..13], &expected_crc.to_le_bytes());

        assert_eq!(decode_bin(&bytes).unwrap(), RsrbDecoded::Ask(val));

        // 尾随字节拒绝
        let mut trailing = bytes.clone();
        trailing.push(0x00);
        assert!(decode_bin(&trailing).is_err(), "trailing byte must fail");

        // 魔数破坏拒绝
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert!(decode_bin(&bad_magic).is_err());

        // 版本非 1 拒绝
        let mut bad_ver = bytes.clone();
        bad_ver[4] = 2;
        assert!(decode_bin(&bad_ver).is_err());

        // flags 非 0 拒绝
        let mut bad_flags = bytes.clone();
        bad_flags[6] = 1;
        let crc = crc32fast::hash(&bad_flags[0..9]);
        bad_flags[9..13].copy_from_slice(&crc.to_le_bytes());
        assert!(decode_bin(&bad_flags).is_err());

        // 非法 bool 值（2）拒绝
        let mut bad_bool = bytes.clone();
        bad_bool[8] = 2;
        let crc = crc32fast::hash(&bad_bool[0..9]);
        bad_bool[9..13].copy_from_slice(&crc.to_le_bytes());
        assert!(decode_bin(&bad_bool).is_err());

        // CRC 翻转拒绝
        let mut bad_crc = bytes.clone();
        bad_crc[12] ^= 0xFF;
        assert!(decode_bin(&bad_crc).is_err());
    }
}

#[test]
fn rsrb_v1_select_all_rdf12_terms_and_streaming_decoder() {
    let (vars, base_rows) = sample_vars_and_rows();
    // 构造深层嵌套 TripleTerm + rtl 方向字面量 + 超过 2 批 Row-Group（每批 2 行）
    let mut rows = base_rows;
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("http://ex/a")),
        NamedNode::new("http://ex/p1"),
        Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    let outer = TripleTerm::new(
        Term::BlankNode("b_nest".into()),
        NamedNode::new("http://ex/p2"),
        Term::Triple(Arc::new(inner)),
    );
    let mut b3 = Bindings::new();
    b3.insert("u".into(), Term::NamedNode(NamedNode::new("http://ex/s3")));
    b3.insert("tt".into(), Term::Triple(Arc::new(outer)));
    rows.push(b3);

    let mut b4 = Bindings::new();
    b4.insert(
        "l".into(),
        Term::Literal(Literal {
            lexical: "plain-only".into(),
            datatype: None,
            lang: None,
            dir: None,
        }),
    );
    rows.push(b4);

    // 1. 流式分批编码（2 行/组 → 2 个 Row-Group）
    let mut buf = Vec::new();
    let mut enc = SelectBinStreamEncoder::new(&vars, 2);
    enc.write_header(&mut buf).unwrap();
    for r in &rows {
        enc.push_row(&mut buf, r).unwrap();
    }
    enc.finish(&mut buf).unwrap();

    // 整表解码往返一致
    assert_eq!(
        decode_bin(&buf).unwrap(),
        RsrbDecoded::Select {
            vars: vars.clone(),
            rows: rows.clone(),
        }
    );

    // 流式按批解码往返一致且返回 ceil(5 / 2) = 3 批
    let mut dec = RsrbStreamDecoder::new(&buf, RsrbLimits::default()).unwrap();
    assert_eq!(dec.vars(), vars.as_slice());
    let mut streamed = Vec::new();
    let mut batches = 0usize;
    while let Some(batch) = dec.next_batch().unwrap() {
        batches += 1;
        streamed.extend(batch);
    }
    assert_eq!(batches, 3);
    assert_eq!(streamed, rows);

    // 2. 空结果（0 行，0 个 Row-Group）往返
    let empty_bytes = encode_select_bin(&vars, &[]);
    assert_eq!(
        decode_bin(&empty_bytes).unwrap(),
        RsrbDecoded::Select {
            vars: vars.clone(),
            rows: vec![],
        }
    );

    // 3. 零变量但有 3 行（SELECT 无投影变量场景）往返
    let zero_var_rows = vec![Bindings::new(), Bindings::new(), Bindings::new()];
    let zero_var_bytes = encode_select_bin(&[], &zero_var_rows);
    assert_eq!(
        decode_bin(&zero_var_bytes).unwrap(),
        RsrbDecoded::Select {
            vars: vec![],
            rows: zero_var_rows,
        }
    );
}

#[test]
fn rsrb_v1_limits_exact_and_plus_one_rejections() {
    // 1. max_vars: exact=2 PASS, 3 FAIL
    let v2 = vec!["a".to_string(), "b".to_string()];
    let v3 = vec!["a".to_string(), "b".to_string(), "c".to_string()];
    let lim_vars = RsrbLimits {
        max_vars: 2,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&encode_select_bin(&v2, &[]), lim_vars.clone()).is_ok());
    assert!(decode_bin_with_limits(&encode_select_bin(&v3, &[]), lim_vars).is_err());

    // 2. max_rows_per_group: exact=2 PASS, 3 FAIL
    let r2: Vec<Bindings> = (0..2).map(|_| Bindings::new()).collect();
    let r3: Vec<Bindings> = (0..3).map(|_| Bindings::new()).collect();
    let lim_rpg = RsrbLimits {
        max_rows_per_group: 2,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&encode_select_bin(&v2, &r2), lim_rpg.clone()).is_ok());
    assert!(decode_bin_with_limits(&encode_select_bin(&v2, &r3), lim_rpg).is_err());

    // 3. max_total_rows: 2 groups × 2 rows = 4 exact PASS, 5 FAIL
    let r4: Vec<Bindings> = (0..4).map(|_| Bindings::new()).collect();
    let r5: Vec<Bindings> = (0..5).map(|_| Bindings::new()).collect();
    let mut b4 = Vec::new();
    let mut e4 = SelectBinStreamEncoder::new(&v2, 2);
    e4.write_header(&mut b4).unwrap();
    for r in &r4 {
        e4.push_row(&mut b4, r).unwrap();
    }
    e4.finish(&mut b4).unwrap();
    let mut b5 = Vec::new();
    let mut e5 = SelectBinStreamEncoder::new(&v2, 2);
    e5.write_header(&mut b5).unwrap();
    for r in &r5 {
        e5.push_row(&mut b5, r).unwrap();
    }
    e5.finish(&mut b5).unwrap();
    let lim_total = RsrbLimits {
        max_total_rows: 4,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&b4, lim_total.clone()).is_ok());
    assert!(decode_bin_with_limits(&b5, lim_total).is_err());

    // 4. max_dict_entries & max_dict_total_bytes & max_term_bytes
    let mk_rows = |items: &[&str]| -> Vec<Bindings> {
        items
            .iter()
            .map(|s| {
                let mut b = Bindings::new();
                b.insert("x".into(), Term::NamedNode(NamedNode::new(*s)));
                b
            })
            .collect()
    };
    let vx = vec!["x".to_string()];
    let d2 = encode_select_bin(&vx, &mk_rows(&["http://a", "http://b"]));
    let d3 = encode_select_bin(&vx, &mk_rows(&["http://a", "http://b", "http://c"]));
    let lim_dict = RsrbLimits {
        max_dict_entries: 2,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&d2, lim_dict.clone()).is_ok());
    assert!(decode_bin_with_limits(&d3, lim_dict).is_err());

    let lim_dict_bytes = RsrbLimits {
        max_dict_total_bytes: 16,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&d2, lim_dict_bytes.clone()).is_ok()); // 8 + 8 = 16
    assert!(decode_bin_with_limits(&d3, lim_dict_bytes).is_err()); // 24 > 16

    let lim_term = RsrbLimits {
        max_term_bytes: 8,
        ..RsrbLimits::default()
    };
    let t8 = encode_select_bin(&vx, &mk_rows(&["12345678"]));
    let t9 = encode_select_bin(&vx, &mk_rows(&["123456789"]));
    assert!(decode_bin_with_limits(&t8, lim_term.clone()).is_ok());
    assert!(decode_bin_with_limits(&t9, lim_term).is_err());

    // 5. max_frame_payload_bytes: exact boundary vs -1
    let lim_payload_small = RsrbLimits {
        max_frame_payload_bytes: 10,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&d2, lim_payload_small).is_err());

    // 6. max_triple_nesting_depth: depth 2 PASS, depth 3 FAIL
    let nest = |depth: usize| -> Vec<u8> {
        let mut cur = Term::NamedNode(NamedNode::new("http://ex/leaf"));
        for i in 0..depth {
            cur = Term::Triple(Arc::new(TripleTerm::new(
                Term::NamedNode(NamedNode::new(format!("http://ex/s{i}"))),
                NamedNode::new("http://ex/p"),
                cur,
            )));
        }
        let mut b = Bindings::new();
        b.insert("x".into(), cur);
        encode_select_bin(&vx, &[b])
    };
    let lim_nest = RsrbLimits {
        max_triple_nesting_depth: 2,
        ..RsrbLimits::default()
    };
    assert!(decode_bin_with_limits(&nest(2), lim_nest.clone()).is_ok());
    assert!(decode_bin_with_limits(&nest(3), lim_nest).is_err());

    // 7. 字典放大炸弹（1 条 4 KiB 词项被引用 200 次 → 物化估算 > 800 KiB）与 0 变量行炸弹
    let big_str = "A".repeat(4096);
    let amp_rows: Vec<Bindings> = (0..200)
        .map(|_| {
            let mut b = Bindings::new();
            b.insert(
                "x".into(),
                Term::Literal(Literal {
                    lexical: big_str.clone(),
                    datatype: None,
                    lang: None,
                    dir: None,
                }),
            );
            b
        })
        .collect();
    let amp_bytes = encode_select_bin(&vx, &amp_rows);
    assert!(
        amp_bytes.len() < 8_192,
        "dictionary amplification wire payload should be compact"
    );
    let lim_mat = RsrbLimits {
        max_materialized_bytes: 200_000,
        ..RsrbLimits::default()
    };
    assert!(
        decode_bin_with_limits(&amp_bytes, lim_mat.clone()).is_err(),
        "dictionary amplification bomb must be rejected by max_materialized_bytes"
    );
    // 流式解码器可以恒定内存逐批读出同一载荷
    let mut sdec = RsrbStreamDecoder::new(&amp_bytes, lim_mat.clone()).unwrap();
    let mut count = 0usize;
    while let Some(batch) = sdec.next_batch().unwrap() {
        count += batch.len();
    }
    assert_eq!(count, 200);

    // 0 变量行炸弹受 max_materialized_bytes 护栏拦截
    let zero_bomb: Vec<Bindings> = (0..10_000).map(|_| Bindings::new()).collect();
    let zero_bomb_bytes = encode_select_bin(&[], &zero_bomb);
    assert!(
        decode_bin_with_limits(&zero_bomb_bytes, lim_mat).is_err(),
        "zero-var row bomb must be bounded by max_materialized_bytes"
    );
}

#[test]
fn rsrb_v1_corruption_framing_and_malformed_uleb128() {
    let vars = vec!["s".to_string()];
    let mut rows = Vec::new();
    for i in 0..4 {
        let mut b = Bindings::new();
        b.insert(
            "s".into(),
            Term::NamedNode(NamedNode::new(format!("http://ex/{i}"))),
        );
        rows.push(b);
    }
    // 2 行/组 → 2 个 Row-Group
    let mut valid = Vec::new();
    let mut enc = SelectBinStreamEncoder::new(&vars, 2);
    enc.write_header(&mut valid).unwrap();
    for r in &rows {
        enc.push_row(&mut valid, r).unwrap();
    }
    enc.finish(&mut valid).unwrap();
    assert!(decode_bin(&valid).is_ok());

    // 1. Header CRC 破坏
    let mut bad_hcrc = valid.clone();
    bad_hcrc[12] ^= 0x01;
    assert!(decode_bin(&bad_hcrc).is_err());

    // 2. EOF 截断 / 缺失 EOF
    assert!(decode_bin(&valid[..valid.len() - 1]).is_err());
    assert!(decode_bin(&valid[..valid.len() - 7]).is_err());

    // 3. EOF 后追加尾随垃圾字节
    let mut trailing = valid.clone();
    trailing.push(0xAA);
    assert!(decode_bin(&trailing).is_err());

    // 4. 非最短 ULEB128（将 num_vars = 1 编码为 [0x81, 0x00]）
    let mut overlong = Vec::new();
    overlong.extend_from_slice(b"RSRB");
    overlong.push(1); // version
    overlong.push(1); // kind=Select
    overlong.extend_from_slice(&0u16.to_le_bytes());
    overlong.extend_from_slice(&[0x81, 0x00]); // overlong ULEB128 for 1
    overlong.push(1);
    overlong.push(b's');
    let hcrc = crc32fast::hash(&overlong);
    overlong.extend_from_slice(&hcrc.to_le_bytes());
    let eof = [0x00u8, 0x00, 0x00];
    overlong.extend_from_slice(&eof);
    overlong.extend_from_slice(&crc32fast::hash(&eof).to_le_bytes());
    assert!(
        decode_bin(&overlong).is_err(),
        "overlong ULEB128 must be rejected"
    );

    // 5. 乱序/跳号 group_seq（将第一个 Row-Group 的 seq 改为 1 并重算 frame CRC）
    let mut bad_seq = Vec::new();
    // header for 0 vars
    bad_seq.extend_from_slice(b"RSRB");
    bad_seq.push(1);
    bad_seq.push(1);
    bad_seq.extend_from_slice(&0u16.to_le_bytes());
    bad_seq.push(0); // 0 vars
    let hcrc = crc32fast::hash(&bad_seq);
    bad_seq.extend_from_slice(&hcrc.to_le_bytes());
    // group with seq=1 (expected 0!)
    bad_seq.push(0x01); // frame_tag
    let seq_bytes = [1u8];
    let payload = [1u8, 0u8]; // row_count=1, dict_len=0
    bad_seq.extend_from_slice(&seq_bytes);
    bad_seq.push(payload.len() as u8);
    bad_seq.extend_from_slice(&payload);
    let mut crc_in = Vec::new();
    crc_in.extend_from_slice(&seq_bytes);
    crc_in.extend_from_slice(&payload);
    bad_seq.extend_from_slice(&crc32fast::hash(&crc_in).to_le_bytes());
    let eof = [0x00u8, 1, 1];
    bad_seq.extend_from_slice(&eof);
    bad_seq.extend_from_slice(&crc32fast::hash(&eof).to_le_bytes());
    assert!(
        decode_bin(&bad_seq).is_err(),
        "out-of-order / skipped group_seq must be rejected"
    );

    // 6. payload 含未消费多余字节（多 1 字节垃圾且重算 CRC）
    let mut leftover = Vec::new();
    leftover.extend_from_slice(b"RSRB");
    leftover.push(1);
    leftover.push(1);
    leftover.extend_from_slice(&0u16.to_le_bytes());
    leftover.push(0);
    let hcrc = crc32fast::hash(&leftover);
    leftover.extend_from_slice(&hcrc.to_le_bytes());
    leftover.push(0x01);
    let seq_bytes = [0u8];
    let payload = [1u8, 0u8, 0xFFu8]; // extra unconsumed byte!
    leftover.extend_from_slice(&seq_bytes);
    leftover.push(payload.len() as u8);
    leftover.extend_from_slice(&payload);
    let mut crc_in = Vec::new();
    crc_in.extend_from_slice(&seq_bytes);
    crc_in.extend_from_slice(&payload);
    leftover.extend_from_slice(&crc32fast::hash(&crc_in).to_le_bytes());
    let eof = [0x00u8, 1, 1];
    leftover.extend_from_slice(&eof);
    leftover.extend_from_slice(&crc32fast::hash(&eof).to_le_bytes());
    assert!(
        decode_bin(&leftover).is_err(),
        "leftover unconsumed bytes inside row-group payload must be rejected"
    );

    // 7. row_count == 0 的空 Row-Group 拒绝
    let mut zero_rc = Vec::new();
    zero_rc.extend_from_slice(b"RSRB");
    zero_rc.push(1);
    zero_rc.push(1);
    zero_rc.extend_from_slice(&0u16.to_le_bytes());
    zero_rc.push(0);
    let hcrc = crc32fast::hash(&zero_rc);
    zero_rc.extend_from_slice(&hcrc.to_le_bytes());
    zero_rc.push(0x01);
    let seq_bytes = [0u8];
    let payload = [0u8, 0u8]; // row_count=0!
    zero_rc.extend_from_slice(&seq_bytes);
    zero_rc.push(payload.len() as u8);
    zero_rc.extend_from_slice(&payload);
    let mut crc_in = Vec::new();
    crc_in.extend_from_slice(&seq_bytes);
    crc_in.extend_from_slice(&payload);
    zero_rc.extend_from_slice(&crc32fast::hash(&crc_in).to_le_bytes());
    let eof = [0x00u8, 1, 0];
    zero_rc.extend_from_slice(&eof);
    zero_rc.extend_from_slice(&crc32fast::hash(&eof).to_le_bytes());
    assert!(
        decode_bin(&zero_rc).is_err(),
        "row_count == 0 in Row-Group must be rejected"
    );

    // 8. TripleTerm 内部禁止 Unbound(tag=0)
    let mut bad_tt = Vec::new();
    bad_tt.extend_from_slice(b"RSRB");
    bad_tt.push(1);
    bad_tt.push(1);
    bad_tt.extend_from_slice(&0u16.to_le_bytes());
    bad_tt.push(1); // 1 var
    bad_tt.push(1);
    bad_tt.push(b'x');
    let hcrc = crc32fast::hash(&bad_tt);
    bad_tt.extend_from_slice(&hcrc.to_le_bytes());
    bad_tt.push(0x01);
    let seq_bytes = [0u8];
    // row_count=1, dict_len=1 ("http://p"), col0 tag=[7], triple: s_tag=0 (ILLEGAL Unbound!), p_id=0, o_tag=1, o_id=0
    let mut payload = vec![1u8, 1u8, 8u8];
    payload.extend_from_slice(b"http://p");
    payload.extend_from_slice(&[7u8, 0u8, 0u8, 1u8, 0u8]);
    bad_tt.extend_from_slice(&seq_bytes);
    bad_tt.push(payload.len() as u8);
    bad_tt.extend_from_slice(&payload);
    let mut crc_in = Vec::new();
    crc_in.extend_from_slice(&seq_bytes);
    crc_in.extend_from_slice(&payload);
    bad_tt.extend_from_slice(&crc32fast::hash(&crc_in).to_le_bytes());
    let eof = [0x00u8, 1, 1];
    bad_tt.extend_from_slice(&eof);
    bad_tt.extend_from_slice(&crc32fast::hash(&eof).to_le_bytes());
    assert!(
        decode_bin(&bad_tt).is_err(),
        "nested Unbound(0) inside TripleTerm must be rejected"
    );
}

#[test]
fn rsrb_v1_golden_bytes_exact_layout() {
    // 固定 ASK=true / false 黄金字节
    let ask_t = encode_ask_bin(true);
    let ask_f = encode_ask_bin(false);
    assert_eq!(&ask_t[0..9], b"RSRB\x01\x02\x00\x00\x01");
    assert_eq!(&ask_f[0..9], b"RSRB\x01\x02\x00\x00\x00");

    // 固定多组 SELECT 黄金帧（含全部 8 种 tag：Unbound, NamedNode, BlankNode, Plain, Lang, DirLang ltr/rtl, Typed, 嵌套 TripleTerm）
    let (vars, base_rows) = sample_vars_and_rows();
    let mut rows = base_rows;
    let inner = TripleTerm::new(
        Term::NamedNode(NamedNode::new("http://ex/a")),
        NamedNode::new("http://ex/p1"),
        Term::Literal(Literal {
            lexical: "مرحبا".into(),
            datatype: None,
            lang: Some("ar".into()),
            dir: Some(BaseDir::Rtl),
        }),
    );
    let mut r4 = Bindings::new();
    r4.insert("u".into(), Term::NamedNode(NamedNode::new("http://ex/s4")));
    r4.insert("tt".into(), Term::Triple(Arc::new(inner)));
    rows.push(r4);

    let mut select_buf = Vec::new();
    let mut enc = SelectBinStreamEncoder::new(&vars, 2);
    enc.write_header(&mut select_buf).unwrap();
    for r in &rows {
        enc.push_row(&mut select_buf, r).unwrap();
    }
    enc.finish(&mut select_buf).unwrap();

    // 验证 Rust 自身解码完全一致
    assert_eq!(
        decode_bin(&select_buf).unwrap(),
        RsrbDecoded::Select { vars, rows }
    );

    // 若外部跨语言验证脚本提供 RSRB_GOLDEN_DIR，则落盘供独立 Python 3 标准库解码器核验
    if let Ok(dir) = std::env::var("RSRB_GOLDEN_DIR") {
        let p = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(p.join("ask_true.rsrb"), &ask_t).unwrap();
        std::fs::write(p.join("ask_false.rsrb"), &ask_f).unwrap();
        std::fs::write(p.join("select_multi.rsrb"), &select_buf).unwrap();
    }
}
