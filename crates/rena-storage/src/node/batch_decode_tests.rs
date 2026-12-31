use super::*;
use crate::node::open_v8::V8NodeOpenSpec;
use crate::node::{DictColdOptions, NodeCacheOptions};
use rena_rdf::dict::make_dict_term_id;
use rena_rdf::encoded::tenant_salt;
use rena_rdf::inline_term::XSD_INTEGER;
use rena_rdf::term::{Literal, NamedNode};

#[test]
fn v8_batch_decode_coalescing_reduces_cold_reads_and_handles_oversize_unflushed_noninline() {
    let dir = tempfile::tempdir().unwrap();
    let no_cache = NodeCacheOptions {
        dict_cache_max_bytes: 0,
        page_cache_max_bytes: 0,
    };
    let cold_opts = DictColdOptions {
        dict_freeze_threshold: 0,
        ..DictColdOptions::default()
    };

    // 1. Coalesced small frames + > 64 KiB frame + unflushed BufWriter 场景
    let ns = NodeStore::open_v8_with_cold_dict(
        dir.path(),
        tenant_salt(1950),
        false,
        false,
        no_cache,
        cold_opts,
        V8NodeOpenSpec::default(),
    )
    .unwrap();

    let mut pairs = Vec::new();
    for i in 0..80u32 {
        let t = Term::NamedNode(NamedNode::new(format!(
            "http://batch-unit.example.org/prefix/item_{i:04}_padding_0123456789abcdef"
        )));
        let id = ns.encode_term(&t).unwrap();
        pairs.push((id, t));
    }
    // 超出 64 KiB 窗口的单条巨型字面量 -> 安全回退至单条读取
    let huge = Term::Literal(Literal {
        lexical: "H".repeat(72 * 1024),
        datatype: None,
        lang: None,
        dir: None,
    });
    let huge_id = ns.encode_term(&huge).unwrap();
    pairs.push((huge_id, huge));
    ns.flush().unwrap();

    // 另写入一条仅留在 BufWriter 未调用 flush_str_store_buf 的字符串（dirty_slots 命中）
    let unflushed = Term::Literal(Literal {
        lexical: "unflushed_bufwriter_payload_0123456789abcdef0123456789abcdef".into(),
        datatype: Some(NamedNode::new("http://example.org/dt")),
        lang: None,
        dir: None,
    });
    let unflushed_id = ns.encode_term(&unflushed).unwrap();
    pairs.push((unflushed_id, unflushed));
    ns.debug_clear_caches().unwrap();

    let before_reads = ns.debug_memory_stats().unwrap().str_cold_reads;
    let ids: Vec<TermId> = pairs.iter().rev().map(|(id, _)| *id).collect();
    let mut out = vec![None; ids.len()];
    ns.decode_term_ids_batch(&ids, &mut out).unwrap();
    let after_reads = ns.debug_memory_stats().unwrap().str_cold_reads;
    let delta_reads = after_reads - before_reads;
    assert!(
        delta_reads <= 6,
        "80+ coalesced cold strings expected <= 6 syscalls, got {delta_reads}"
    );
    for (rev_idx, (_, expected_term)) in pairs.iter().rev().enumerate() {
        assert_eq!(out[rev_idx].as_ref(), Some(expected_term));
    }

    // 2. inline_scalars = false（legacy）模式下 0xA 标量哨兵不误解码
    let ns_no_inline = NodeStore::open_read_mode(
        tempfile::tempdir().unwrap().path(),
        tenant_salt(1951),
        false,
        false,
        false,
        false,
        no_cache,
        DictColdOptions::default(),
        None,
    )
    .unwrap();
    let inline_42 = rena_rdf::inline_term::encode_inline_term_id(&Term::Literal(Literal {
        lexical: "42".into(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    }))
    .unwrap();
    let mut legacy_out = vec![None; 1];
    ns_no_inline
        .decode_term_ids_batch(&[inline_42], &mut legacy_out)
        .unwrap();
    assert_eq!(legacy_out[0], None);

    // 3. ADR-A3 守卫：在 dirty_slots 注入可内联标量走 TAG_LITERAL_HASH -> 报 Corruption
    let bad_lit = Term::Literal(Literal {
        lexical: "42".into(),
        datatype: Some(NamedNode::new(XSD_INTEGER)),
        lang: None,
        dir: None,
    });
    let frame42 = rena_rdf::encoded::frame_text(&bad_lit);
    let h42 = super::super::str_hash_of(&frame42, &ns.salt);
    let mut raw_enc = [0u8; 40];
    raw_enc[0] = TAG_LITERAL_HASH;
    raw_enc[8..24].copy_from_slice(&h42.to_le_bytes());
    let forged_enc = EncodedTerm::from_bytes(&raw_enc);
    let forged_id = make_dict_term_id(TAG_LITERAL_HASH, 0, 90_001).unwrap();
    ns.register_string(h42, &frame42).unwrap();
    ns.record_dirty_slot(90_001, forged_id, 0, forged_enc, 1, 0)
        .unwrap();
    let mut err_out = vec![None; 1];
    assert!(matches!(
        ns.decode_term_ids_batch(&[forged_id], &mut err_out),
        Err(StorageError::Corruption(_))
    ));
}
