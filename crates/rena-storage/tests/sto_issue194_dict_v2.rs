//! Issue `#194` Stage 1 TDD：`NODE v2` (27B)、`CDLT v2` (72B)、`RST8` 与 `RDIC v2`

use rena_rdf::dict::TermId;
use rena_rdf::dict::{is_dict_term_id, make_dict_term_id, term_id_generation};
use rena_rdf::encoded::{tenant_salt, EncodedTerm, TAG_LITERAL_INLINE, TAG_TRIPLE_TERM};
use rena_rdf::term::{Literal, NamedNode, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::node::dict_cold::builder::{FwdMergeInput, RdicBuildMeta};
use rena_storage::node::dict_cold::builder_v2::{build_fwd_rdic_v2_file, RdicV2BuildOpts};
use rena_storage::node::dict_cold::format::{read_and_validate_rdic_meta, DictSectionKind};
use rena_storage::node::dict_cold::format_v2::{
    decode_fwd_block_v2_into, encode_fwd_block_v2, FLAG_ALLOW_TOMBSTONES, FLAG_V8_NO_DIGEST,
    FWD_DIR_ENTRY_SIZE_V2, RDIC_VERSION_V2,
};
use rena_storage::node::dict_cold::reader::FrozenDictRun;
use rena_storage::node::dict_cold::{
    is_rdi_cold_corruption, DictColdOptions, DictColdRuntimeCounters, DictColdState,
    DICT_TOMBSTONE_SENTINEL,
};
use rena_storage::node::{NodeCacheOptions, NodeStore, NODE_RECORD_SIZE_V2, SLOTS_PER_PAGE_V2};
use rena_storage::StorageError;
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn nn(s: &str) -> Term {
    Term::NamedNode(NamedNode::new(s))
}

fn lit_raw(s: &str, dt: Option<&str>, lang: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: dt.map(NamedNode::new),
        lang: lang.map(str::to_string),
        dir: None,
    })
}

fn patch_page_with_valid_crc(path: &Path, page_id: u64, mut edit: impl FnMut(&mut [u8; 4096])) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut buf = [0u8; 4096];
    f.seek(SeekFrom::Start(page_id * 4096)).unwrap();
    f.read_exact(&mut buf).unwrap();
    edit(&mut buf);
    let crc = crc32fast::hash(&buf[16..]);
    buf[8..12].copy_from_slice(&crc.to_le_bytes());
    f.seek(SeekFrom::Start(page_id * 4096)).unwrap();
    f.write_all(&buf).unwrap();
}

fn flip_file_byte(path: &Path, off: u64, xor_mask: u8) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&[b[0] ^ xor_mask]).unwrap();
}

fn list_files_with(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .collect();
    out.sort();
    out
}

#[test]
fn node_v2_slots_151_per_page_generation_tt_and_corruption_guards() {
    assert_eq!(NODE_RECORD_SIZE_V2, 27);
    assert_eq!(SLOTS_PER_PAGE_V2, 151);

    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(11);
    let ns = NodeStore::open_v8_with_options(
        dir.path(),
        salt,
        false,
        NodeCacheOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
        },
        DictColdOptions {
            cold_tier_enabled: false,
            ..Default::default()
        },
    )
    .unwrap();

    // 1. Over 1 page (>151 slots) + inline literals + short strings + TripleTerm
    let mut ids = Vec::new();
    for i in 0..160u32 {
        let term = nn(&format!("http://example.org/entity/{i}"));
        let (id, _, _) = ns.encode_term_with_flag(&term).unwrap();
        ids.push((id, term));
    }
    let short_lit = lit_raw("hi!", None, None);
    let (short_id, short_enc, _) = ns.encode_term_with_flag(&short_lit).unwrap();
    assert_eq!(short_enc.tag(), TAG_LITERAL_INLINE);
    let lang_lit = lit_raw("bonjour", None, Some("fr"));
    let (lang_id, lang_enc, _) = ns.encode_term_with_flag(&lang_lit).unwrap();
    assert_ne!(lang_enc.tag(), TAG_LITERAL_INLINE);
    let empty_lit = lit_raw("", None, None);
    let (empty_id, _, _) = ns.encode_term_with_flag(&empty_lit).unwrap();
    let tt_term = Term::Triple(Arc::new(TripleTerm::new(
        nn("http://example.org/s"),
        NamedNode::new("http://example.org/p"),
        lit_raw("v", None, None),
    )));
    let (tt_id, tt_enc, _) = ns.encode_term_with_flag(&tt_term).unwrap();
    assert_eq!(tt_enc.tag(), TAG_TRIPLE_TERM);

    // 2. Delete and re-insert to bump 29-bit generation before flush
    let doomed = nn("http://example.org/entity/0");
    assert!(ns.remove_term(&doomed).unwrap());
    let (reborn_id, _, _) = ns.encode_term_with_flag(&doomed).unwrap();
    assert!(term_id_generation(reborn_id) > 0);
    assert!(is_dict_term_id(reborn_id));

    ns.flush().unwrap();
    let nodes_path = dir.path().join("nodes.dat");
    let nodes_len = std::fs::metadata(&nodes_path).unwrap().len();
    assert_eq!(
        nodes_len,
        3 * 4096,
        "165 slots fit in 2 data pages + page 0"
    );

    // Zero cache reopen + 1-hop decode verification
    drop(ns);
    let ns2 = NodeStore::open_v8(dir.path(), salt).unwrap();
    ns2.debug_clear_caches().unwrap();
    assert_eq!(
        ns2.decode_to_term(ids[0].0).unwrap(),
        None,
        "tombstoned old id stays None"
    );
    for (id, t) in &ids[1..] {
        assert_eq!(ns2.decode_to_term(*id).unwrap().as_ref(), Some(t));
    }
    assert_eq!(ns2.decode_to_term(short_id).unwrap(), Some(short_lit));
    assert_eq!(ns2.decode_to_term(lang_id).unwrap(), Some(lang_lit));
    assert_eq!(ns2.decode_to_term(empty_id).unwrap(), Some(empty_lit));
    assert_eq!(ns2.decode_to_term(tt_id).unwrap(), Some(tt_term));
    assert_eq!(ns2.decode_to_term(reborn_id).unwrap(), Some(doomed));
    drop(ns2);

    // 3. Corruption checks with valid page CRC so NODE v2 checks trigger directly
    // 3a. Non-zero page 1 trailer [4093..4096]
    let d_trailer = tempfile::tempdir().unwrap();
    let tr_nodes = d_trailer.path().join("nodes.dat");
    std::fs::copy(&nodes_path, &tr_nodes).unwrap();
    std::fs::copy(
        dir.path().join("str_store.dat"),
        d_trailer.path().join("str_store.dat"),
    )
    .unwrap();
    std::fs::copy(dir.path().join("tt.dat"), d_trailer.path().join("tt.dat")).unwrap();
    std::fs::copy(dir.path().join("rix.dat"), d_trailer.path().join("rix.dat")).unwrap();
    patch_page_with_valid_crc(&tr_nodes, 1, |p| p[4094] = 0xAA);
    assert!(matches!(
        NodeStore::open_v8(d_trailer.path(), salt),
        Err(StorageError::Corruption(_))
    ));

    // 3b. Hash tag slot with invalid low str_off (1..15)
    let d_low = tempfile::tempdir().unwrap();
    let low_nodes = d_low.path().join("nodes.dat");
    std::fs::copy(&nodes_path, &low_nodes).unwrap();
    std::fs::copy(
        dir.path().join("str_store.dat"),
        d_low.path().join("str_store.dat"),
    )
    .unwrap();
    std::fs::copy(dir.path().join("tt.dat"), d_low.path().join("tt.dat")).unwrap();
    std::fs::copy(dir.path().join("rix.dat"), d_low.path().join("rix.dat")).unwrap();
    patch_page_with_valid_crc(&low_nodes, 1, |p| {
        // Slot 0 str_off_u48 starts at PAGE_HEADER_SIZE + 21
        let so = 16 + 21;
        p[so..so + 6].copy_from_slice(&[7, 0, 0, 0, 0, 0]);
    });
    assert!(matches!(
        NodeStore::open_v8(d_low.path(), salt),
        Err(StorageError::Corruption(_))
    ));

    // 3c. TripleTerm slot (on page 2, slot 11) with str_off != 0
    let d_tt = tempfile::tempdir().unwrap();
    let tt_nodes = d_tt.path().join("nodes.dat");
    std::fs::copy(&nodes_path, &tt_nodes).unwrap();
    std::fs::copy(
        dir.path().join("str_store.dat"),
        d_tt.path().join("str_store.dat"),
    )
    .unwrap();
    std::fs::copy(dir.path().join("tt.dat"), d_tt.path().join("tt.dat")).unwrap();
    std::fs::copy(dir.path().join("rix.dat"), d_tt.path().join("rix.dat")).unwrap();
    let tt_slot_idx = (tt_id as u32 - 1) as usize % (SLOTS_PER_PAGE_V2 as usize);
    patch_page_with_valid_crc(&tt_nodes, 2, |p| {
        let off = 16 + tt_slot_idx * NODE_RECORD_SIZE_V2 + 21;
        p[off] = 32;
    });
    assert!(matches!(
        NodeStore::open_v8(d_tt.path(), salt),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn cdlt_v2_dirty_spill_and_runtime_freeze_enable_1hop_decode() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(22);
    let cold_opts = DictColdOptions {
        cold_tier_enabled: true,
        dict_freeze_threshold: 32,
        forward_cache_max_bytes: 0,
        str_index_cache_max_bytes: 0,
        ..Default::default()
    };
    let ns = NodeStore::open_v8_with_options(
        dir.path(),
        salt,
        false,
        NodeCacheOptions {
            dict_cache_max_bytes: 0,
            page_cache_max_bytes: 0,
        },
        cold_opts,
    )
    .unwrap();

    let mut pairs = Vec::new();
    for i in 0..96u32 {
        let t = nn(&format!("https://vocab.org/class/Item{i:04}"));
        let (id, _, _) = ns.encode_term_with_flag(&t).unwrap();
        pairs.push((id, t));
    }
    ns.debug_maybe_dict_freeze().unwrap();
    assert!(ns.dirty_cold_run_count() >= 1);
    assert!(ns.debug_dirty_count() < 96);

    let rdi_runs = list_files_with(dir.path(), "cold_dict_e", ".rdi");
    let rdl_runs = list_files_with(dir.path(), "cold_dirty_e", ".rdl");
    assert!(!rdi_runs.is_empty());
    assert!(!rdl_runs.is_empty());

    // Confirm runtime .rdi uses RDIC v2 & CDLT v2 version == 2
    let rdi_bytes = std::fs::read(&rdi_runs[0]).unwrap();
    assert_eq!(&rdi_bytes[0..4], b"RDIC");
    assert_eq!(u16::from_le_bytes(rdi_bytes[4..6].try_into().unwrap()), 2);
    let rdl_bytes = std::fs::read(&rdl_runs[0]).unwrap();
    assert_eq!(&rdl_bytes[0..4], b"CDLT");
    assert_eq!(u16::from_le_bytes(rdl_bytes[4..6].try_into().unwrap()), 2);

    // Every cold lookup hits 1-hop decode from CDLT v2 str_off even with zero cache
    ns.debug_clear_caches().unwrap();
    for (id, t) in &pairs {
        assert_eq!(ns.decode_to_term(*id).unwrap().as_ref(), Some(t));
    }

    // Flush merges CDLT v2 -> NODE v2 cleanly and removes dirty cold runs
    ns.flush().unwrap();
    assert_eq!(ns.dirty_cold_run_count(), 0);
}

#[test]
fn rst8_short_frames_prefix_promotion_bufwriter_retry_and_collision() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(33);
    let ns = NodeStore::open_v8(dir.path(), salt).unwrap();

    // Unflushed BufWriter reads + NeedFlush retry + boundary lengths (0, 1, 62, 63, prefix >63)
    let short_texts = ["", "a", "ab"];
    let mut ids = Vec::new();
    for s in short_texts {
        let t = lit_raw(s, None, Some("zh"));
        let (id, _, _) = ns.encode_term_with_flag(&t).unwrap();
        ids.push((id, t));
    }
    let boundary_62 = format!("http://p.org/{}", "x".repeat(62 - 13));
    let boundary_63 = format!("http://p.org/{}", "y".repeat(63 - 13));
    let pfx_varint = format!(
        "http://shared-namespace.example.org/items/{}",
        "z".repeat(80)
    );
    let pfx_second = format!(
        "http://shared-namespace.example.org/items/{}",
        "w".repeat(80)
    );
    let pfx_third = "http://shared-namespace.example.org/items/short".to_string();
    for s in [
        &boundary_62,
        &boundary_63,
        &pfx_varint,
        &pfx_second,
        &pfx_third,
    ] {
        let t = nn(s);
        let (id, _, _) = ns.encode_term_with_flag(&t).unwrap();
        let h = ns.debug_hash_of(&t).unwrap();
        assert_eq!(
            ns.debug_resolve_string_no_flush(h).unwrap().as_deref(),
            Some(s.as_str())
        );
        ids.push((id, t));
    }
    // Saturation check at MAX_PREFIXES=4096 (beyond 4096 distinct prefixes falls back cleanly to Plain)
    for i in 0..4100u32 {
        let s_a = nn(&format!("http://sat-pfx-{i:04}.example.org/a"));
        let s_b = nn(&format!("http://sat-pfx-{i:04}.example.org/b"));
        let (ia, _, _) = ns.encode_term_with_flag(&s_a).unwrap();
        let (ib, _, _) = ns.encode_term_with_flag(&s_b).unwrap();
        ids.push((ia, s_a));
        ids.push((ib, s_b));
    }
    let pfxs = ns.debug_snapshot_prefixes().unwrap();
    assert_eq!(pfxs.len(), 4096);
    assert!(
        pfxs.iter()
            .any(|p| p == "http://shared-namespace.example.org/items/"),
        "expected 2-hit promoted prefix, got len={}",
        pfxs.len()
    );

    // Clear caches WITHOUT flushing strs BufWriter -> decode_to_term hits NeedFlush -> flush_buf -> Hit
    ns.debug_clear_caches().unwrap();
    for (id, t) in &ids {
        assert_eq!(ns.decode_to_term(*id).unwrap().as_ref(), Some(t));
    }
    ns.flush().unwrap();

    // Check str_store starts with 16B RST8 header
    let str_path = dir.path().join("str_store.dat");
    let raw_str = std::fs::read(&str_path).unwrap();
    assert_eq!(&raw_str[0..4], b"RST8");
    assert_eq!(u32::from_le_bytes(raw_str[4..8].try_into().unwrap()), 8);
    let covered_end = raw_str.len() as u64;

    // ADR-A3 collision via debug_inject_string
    let h_62 = ns.debug_hash_of(&nn(&boundary_62)).unwrap();
    assert!(matches!(
        ns.debug_inject_string(h_62, "http://evil.collision/"),
        Err(StorageError::HashCollision)
    ));
    drop(ns);

    // Manifest prefix immutability & tail append
    let ns_tail =
        NodeStore::open_v8_with_manifest_tail(dir.path(), salt, covered_end, pfxs).unwrap();
    let tail_term = nn("http://shared-namespace.example.org/items/tail_item");
    let (tail_id, _, _) = ns_tail.encode_term_with_flag(&tail_term).unwrap();
    ns_tail.flush().unwrap();
    drop(ns_tail);

    // Append torn garbage tail -> RW reopen truncates cleanly
    let good_len = std::fs::metadata(&str_path).unwrap().len();
    {
        let mut f = OpenOptions::new().append(true).open(&str_path).unwrap();
        f.write_all(&[0xDE, 0xAD, 0xBE, 0xEF, 0x05, 0x41, 0x42])
            .unwrap();
    }
    let ns_rec = NodeStore::open_v8(dir.path(), salt).unwrap();
    assert_eq!(ns_rec.decode_to_term(tail_id).unwrap(), Some(tail_term));
    assert_eq!(std::fs::metadata(&str_path).unwrap().len(), good_len);
    drop(ns_rec);

    // Corrupt mid-file byte -> Fail-Closed Corruption
    let d_mid = tempfile::tempdir().unwrap();
    for f in ["nodes.dat", "str_store.dat", "tt.dat", "rix.dat"] {
        std::fs::copy(dir.path().join(f), d_mid.path().join(f)).unwrap();
    }
    flip_file_byte(&d_mid.path().join("str_store.dat"), 24, 0xFF);
    assert!(matches!(
        NodeStore::open_v8(d_mid.path(), salt),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn rdic_v2_modes_0_1_2_tombstone_layers_and_tamper_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(44);
    let counters = DictColdRuntimeCounters::default();

    // 1. Direct unit roundtrip of RDIC v2 Mode 0, Mode 1 (incl. non-trailing 0 & shrinking trim), Mode 2, STR block
    let k_h1 = EncodedTerm::encode_named_node("http://ex.org/1", &salt).to_bytes();
    let k_h2 = EncodedTerm::encode_named_node("http://ex.org/2", &salt).to_bytes();
    let mut hash_blk_recs = vec![(k_h1, 100u64), (k_h2, 200u64)];
    hash_blk_recs.sort_unstable_by_key(|a| a.0);
    let mut buf = Vec::new();
    encode_fwd_block_v2(&hash_blk_recs, &mut buf).unwrap();
    assert_eq!(buf[1], 0); // mode 0
    let mut dec = Vec::new();
    decode_fwd_block_v2_into(&buf, 2, Some(&hash_blk_recs[0].0), false, &mut dec).unwrap();
    assert_eq!(dec, hash_blk_recs);

    let mut m1_a = [0u8; 40];
    m1_a[0] = TAG_LITERAL_INLINE;
    m1_a[8..13].copy_from_slice(&[b'a', 0, b'b', b'c', b'd']);
    let mut m1_b = [0u8; 40];
    m1_b[0] = TAG_LITERAL_INLINE;
    m1_b[8..11].copy_from_slice(b"axy");
    let id_11 = make_dict_term_id(TAG_LITERAL_INLINE, 0, 11).unwrap();
    let id_12 = make_dict_term_id(TAG_LITERAL_INLINE, 0, 12).unwrap();
    let m1_recs = vec![(m1_a, id_11), (m1_b, id_12)];
    encode_fwd_block_v2(&m1_recs, &mut buf).unwrap();
    assert_eq!(buf[1], 1); // mode 1
    decode_fwd_block_v2_into(&buf, 2, Some(&m1_recs[0].0), false, &mut dec).unwrap();
    assert_eq!(dec, m1_recs);

    let mut m2_b = [0u8; 40];
    m2_b[0] = TAG_TRIPLE_TERM;
    m2_b[24] = 9; // forces mode 2 fallback
    let m2_recs = vec![(k_h1, 1u64), (m2_b, 2u64)];
    let mut m2_sorted = m2_recs;
    m2_sorted.sort_unstable_by_key(|a| a.0);
    encode_fwd_block_v2(&m2_sorted, &mut buf).unwrap();
    assert_eq!(buf[1], 2); // mode 2
    decode_fwd_block_v2_into(&buf, 2, Some(&m2_sorted[0].0), false, &mut dec).unwrap();
    assert_eq!(dec, m2_sorted);

    // Mode 2 fallback roundtrip check complete

    // 2. Multi-run RDIC v2 file build: clean base vs tombstone delta layer
    let base_tmp = dir.path().join("base.rdi.tmp");
    let base_fin = dir.path().join("base.rdi");
    let meta = RdicBuildMeta {
        checkpoint_bound: true,
        inline_scalars: true,
        sync_file: false,
        super_gen: 1,
        salt,
        covered_nodes_pages: 2,
        covered_next_ordinal: 10,
        covered_generation: 0,
        covered_str_len: 16,
        nodes_digest: 0,
        str_digest: 0,
    };
    let clean_opts = RdicV2BuildOpts {
        allow_tombstones: false,
        strip_tombstones: true,
        v8_no_digest: true,
        omit_str_index: false,
    };
    let mut base_entries: Vec<([u8; 40], TermId)> = (1u64..=70)
        .map(|i| {
            (
                EncodedTerm::encode_named_node(&format!("urn:n:{i}"), &salt).to_bytes(),
                i,
            )
        })
        .collect();
    base_entries.sort_unstable_by_key(|a| a.0);
    let (bhdr, _) = build_fwd_rdic_v2_file(
        &base_tmp,
        &base_fin,
        &meta,
        clean_opts,
        vec![(0, FwdMergeInput::Slice(&base_entries))],
    )
    .unwrap();
    assert_eq!(bhdr.fwd_count, 70);
    assert_ne!(bhdr.flags & FLAG_V8_NO_DIGEST, 0);
    assert_eq!(bhdr.flags & FLAG_ALLOW_TOMBSTONES, 0);
    // Clean v1 read_and_validate_rdic_meta rejects v2, FrozenDictRun accepts v2 cleanly
    assert!(
        read_and_validate_rdic_meta(&rena_storage::cold::region::ColdRegion::from_bytes(
            std::fs::read(&base_fin).unwrap().into()
        ))
        .is_err()
    );

    let run_base = Arc::new(
        FrozenDictRun::open_file(
            &base_fin,
            ColdReadMode::Auto,
            1024 * 1024,
            true,
            1,
            1,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )
        .unwrap(),
    );
    assert_eq!(run_base.version, RDIC_VERSION_V2);

    // Tombstone delta layer in ckpt_extra_runs shadows deleted key in base
    let del_key = EncodedTerm::encode_named_node("urn:n:5", &salt).to_bytes();
    let delta_tmp = dir.path().join("delta.rdi.tmp");
    let delta_fin = dir.path().join("delta.rdi");
    let delta_entries = vec![(del_key, DICT_TOMBSTONE_SENTINEL)];
    build_fwd_rdic_v2_file(
        &delta_tmp,
        &delta_fin,
        &meta,
        RdicV2BuildOpts {
            allow_tombstones: true,
            strip_tombstones: false,
            v8_no_digest: true,
            omit_str_index: false,
        },
        vec![(1, FwdMergeInput::Slice(&delta_entries))],
    )
    .unwrap();
    let run_delta = Arc::new(
        FrozenDictRun::open_file(
            &delta_fin,
            ColdReadMode::Auto,
            1024 * 1024,
            true,
            1,
            2,
            false,
            Arc::clone(&counters.bloom_rejects),
            Arc::clone(&counters.block_reads),
        )
        .unwrap(),
    );

    let state = DictColdState {
        base_run: Some(Arc::clone(&run_base)),
        ckpt_extra_runs: vec![Arc::clone(&run_delta)],
        runtime_runs: Vec::new(),
    };
    assert_eq!(state.lookup_forward(&del_key).unwrap(), Some(None));
    let live_key = EncodedTerm::encode_named_node("urn:n:6", &salt).to_bytes();
    assert!(matches!(
        state.lookup_forward(&live_key).unwrap(),
        Some(Some(_))
    ));

    // Flip 1 byte in FWD_DIR (52B) -> open fails dir_crc32; flip byte in FWD_DATA -> lookup fails block_crc32
    let dir_off = run_base.sections[DictSectionKind::FwdDir as usize].offset;
    let bad_dir = dir.path().join("bad_dir.rdi");
    std::fs::copy(&base_fin, &bad_dir).unwrap();
    flip_file_byte(&bad_dir, dir_off + (FWD_DIR_ENTRY_SIZE_V2 as u64 - 3), 0x01);
    let err = FrozenDictRun::open_file(
        &bad_dir,
        ColdReadMode::Auto,
        0,
        true,
        1,
        3,
        false,
        Arc::clone(&counters.bloom_rejects),
        Arc::clone(&counters.block_reads),
    )
    .err()
    .unwrap();
    assert!(is_rdi_cold_corruption(&err));

    let data_off = run_base.sections[DictSectionKind::FwdData as usize].offset;
    let bad_blk = dir.path().join("bad_blk.rdi");
    std::fs::copy(&base_fin, &bad_blk).unwrap();
    flip_file_byte(&bad_blk, data_off + 5, 0x01);
    let bad_blk_run = FrozenDictRun::open_file(
        &bad_blk,
        ColdReadMode::InMemory,
        0,
        true,
        1,
        4,
        false,
        Arc::clone(&counters.bloom_rejects),
        Arc::clone(&counters.block_reads),
    )
    .unwrap();
    assert!(is_rdi_cold_corruption(
        &bad_blk_run.lookup_forward(&base_entries[0].0).unwrap_err()
    ));
}
