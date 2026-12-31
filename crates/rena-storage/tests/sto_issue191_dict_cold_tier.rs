//! Issue `#191` Phase 4 TDD：`NodeStore` 伴生冷层 (`RDIC v1`) 核心语义、墓碑与 Fail-Closed 验收（T010）。

use rena_rdf::encoded::{tenant_salt, EncodedTerm, TAG_TRIPLE_TERM};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::node::dict_cold::builder::{build_fwd_rdic_file, FwdMergeInput, RdicBuildMeta};
use rena_storage::node::dict_cold::format::{
    DictSectionKind, BLOCK_HEADER_SIZE, RDIC_DATA_START_OFF,
};
use rena_storage::node::dict_cold::reader::FrozenDictRun;
use rena_storage::node::dict_cold::DICT_TOMBSTONE_SENTINEL;
use rena_storage::{Dataset, DiskDataset, DiskOptions, GraphTarget, StorageError, WriteTx};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn lit_raw(s: &str, dt: Option<&str>, lang: Option<&str>) -> Term {
    Term::Literal(Literal {
        lexical: s.to_string(),
        datatype: dt.map(nn),
        lang: lang.map(str::to_string),
        dir: None,
    })
}

fn plain_lit(s: &str) -> Term {
    lit_raw(s, None, None)
}

fn dt_lit(s: &str, dt: &str) -> Term {
    lit_raw(s, Some(dt), None)
}

fn lang_lit(s: &str, lang: &str) -> Term {
    lit_raw(s, None, Some(lang))
}

fn rdi_files(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".rdi"))
        })
        .collect();
    out.sort();
    out
}

fn flip_byte_at(path: &Path, off: u64, xor_mask: u8) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    let mut b = [0u8; 1];
    f.read_exact(&mut b).unwrap();
    b[0] ^= xor_mask;
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&b).unwrap();
    f.sync_all().unwrap();
}

fn opts_small_threshold(freeze_threshold: usize) -> DiskOptions {
    DiskOptions {
        dict_cache_max_bytes: 16 * 1024,
        dict_forward_cache_max_bytes: 64 * 1024,
        dict_str_index_cache_max_bytes: 32 * 1024,
        dict_freeze_threshold: freeze_threshold,
        cold_freeze_threshold: 0,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 4 * 1024 * 1024,
        ..DiskOptions::default()
    }
}

fn open_frozen_default(path: &Path, chk: bool, gen: u64, seq: u64) -> FrozenDictRun {
    FrozenDictRun::open_file(
        path,
        ColdReadMode::Paged,
        0,
        chk,
        gen,
        seq,
        false,
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
    )
    .unwrap()
}

#[test]
fn rdic_v1_roundtrip_all_tags_nul_triple_empty_crc_and_bloom_rejects() {
    let dir = tempfile::tempdir().unwrap();
    let salt = tenant_salt(191);

    // 1. 空节 RDIC v1 往返
    let empty_meta = RdicBuildMeta {
        checkpoint_bound: true,
        inline_scalars: true,
        sync_file: true,
        super_gen: 1,
        salt,
        covered_nodes_pages: 1,
        covered_next_ordinal: 1,
        covered_generation: 0,
        covered_str_len: 0,
        nodes_digest: 0,
        str_digest: 0,
    };
    let empty_final = dir.path().join("empty.rdi");
    build_fwd_rdic_file(
        &dir.path().join("empty.rdi.tmp"),
        &empty_final,
        &empty_meta,
        vec![],
    )
    .unwrap();
    let empty_run = open_frozen_default(&empty_final, true, 1, 1);
    assert_eq!(empty_run.header.fwd_count, 0);
    assert_eq!(empty_run.header.str_count, 0);
    assert_eq!(empty_run.lookup_forward(&[0x55u8; 40]).unwrap(), None);
    assert!(!empty_run.probe_str_index_hit(999).unwrap());

    // 全 tag 0x0..=0xE 合成前向归并（covered_nodes_pages >= 2）+ Bloom 拒真计数
    let mut tagged = Vec::new();
    for tag in 0u8..=0xE {
        for sub in 0u64..8 {
            let mut key = [0u8; 40];
            key[0] = tag;
            key[8..16].copy_from_slice(&sub.to_le_bytes());
            key[32..40].copy_from_slice(&(tag as u64 + 1000).to_le_bytes());
            tagged.push((key, ((tag as u64 + 1) << 32) | (sub + 1)));
        }
    }
    tagged.sort_unstable_by_key(|a| a.0);
    let synth_meta = RdicBuildMeta {
        covered_nodes_pages: 2,
        covered_next_ordinal: 200,
        ..empty_meta
    };
    let synth_final = dir.path().join("synth.rdi");
    build_fwd_rdic_file(
        &dir.path().join("synth.rdi.tmp"),
        &synth_final,
        &synth_meta,
        vec![(0, FwdMergeInput::Slice(&tagged))],
    )
    .unwrap();
    let bloom_cnt = Arc::new(AtomicU64::new(0));
    let read_cnt = Arc::new(AtomicU64::new(0));
    let synth_run = FrozenDictRun::open_file(
        &synth_final,
        ColdReadMode::Paged,
        0,
        true,
        1,
        2,
        false,
        Arc::clone(&bloom_cnt),
        Arc::clone(&read_cnt),
    )
    .unwrap();
    for &(ref k, id) in &tagged {
        assert_eq!(synth_run.lookup_forward(k).unwrap(), Some(id));
    }
    let reads_before = read_cnt.load(Ordering::Relaxed);
    for miss in 0u64..400 {
        let mut key = [0u8; 40];
        key[0] = 0x0E;
        key[16..24].copy_from_slice(&(miss + 90_000).to_le_bytes());
        assert_eq!(synth_run.lookup_forward(&key).unwrap(), None);
    }
    assert!(
        bloom_cnt.load(Ordering::Relaxed) >= 370,
        "bloom_rejects={}, reads_delta={}",
        bloom_cnt.load(Ordering::Relaxed),
        read_cnt.load(Ordering::Relaxed) - reads_before
    );
    drop(synth_run);

    // 2. 真实 DiskDataset 混合全部 RDF 词项种类（NamedNode / BlankNode / inline / lang / NUL / >4096B / TAG_TRIPLE_TERM）
    let db_dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(db_dir.path(), 191, opts_small_threshold(0)).unwrap();
    let oversized = "X".repeat(5000);
    let inner_tt = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(nn("urn:tt:s")),
        nn("urn:tt:p"),
        plain_lit("tt\u{0000}inner"),
    )));
    let terms = vec![
        Term::NamedNode(nn("urn:n:alpha")),
        Term::BlankNode("bn_cold_1".into()),
        dt_lit("42", "http://www.w3.org/2001/XMLSchema#integer"),
        dt_lit("true", "http://www.w3.org/2001/XMLSchema#boolean"),
        lang_lit("你好", "zh-Hans"),
        plain_lit("left\u{0000}right"),
        plain_lit(&oversized),
        inner_tt.clone(),
    ];
    let mut non_inline_ids = Vec::new();
    for (i, t) in terms.iter().enumerate() {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx
            .insert(&Quad::triple(
                t.clone(),
                nn(&format!("urn:p:{i}")),
                t.clone()
            ))
            .unwrap());
        tx.commit().unwrap();
    }
    for t in &terms {
        let enc = EncodedTerm::encode_for_format(t, &salt, true).unwrap();
        let id = ds.debug_nodes().try_lookup(t).unwrap().unwrap();
        non_inline_ids.push((t.clone(), enc, id));
    }
    assert_eq!(non_inline_ids.last().unwrap().1.tag(), TAG_TRIPLE_TERM);
    ds.checkpoint().unwrap();
    drop(ds);

    // 验证 0-heap 重开全词项读写与 FWD/STR 全 6 节 + 头/尾篡改 Fail-Closed
    let c1_files = rdi_files(db_dir.path(), "cold_dict_c1_");
    assert_eq!(c1_files.len(), 1);
    let saved_c1 = std::fs::read(&c1_files[0]).unwrap();
    {
        let reopened =
            DiskDataset::open_with_options(db_dir.path(), 191, opts_small_threshold(0)).unwrap();
        let st = reopened.node_memory_stats().unwrap();
        assert_eq!((st.forward_hot_entries, st.str_index_hot_entries), (0, 0));
        assert!(st.cold_dict_mounted);
        for (t, enc, id) in &non_inline_ids {
            if rena_rdf::dict::is_dict_term_id(*id) {
                assert_eq!(reopened.debug_nodes().try_get(enc).unwrap(), Some(*id));
            }
            assert_eq!(reopened.debug_nodes().try_lookup(t).unwrap(), Some(*id));
            assert_eq!(
                reopened.debug_nodes().decode_to_term(*id).unwrap().as_ref(),
                Some(t)
            );
        }
    }

    let secs = open_frozen_default(&c1_files[0], true, 1, 1).sections;
    for (label, off) in [
        ("header_crc", 124u64),
        ("footer_magic", (saved_c1.len() - 4) as u64),
        ("fwd_dir", secs[DictSectionKind::FwdDir as usize].offset + 1),
        (
            "fwd_bloom",
            secs[DictSectionKind::FwdBloom as usize].offset + 1,
        ),
        ("str_dir", secs[DictSectionKind::StrDir as usize].offset + 1),
        (
            "str_bloom",
            secs[DictSectionKind::StrBloom as usize].offset + 1,
        ),
    ] {
        let mut tampered = saved_c1.clone();
        tampered[off as usize] ^= 0x5A;
        let tmp = dir.path().join(format!("tampered_{label}.rdi"));
        std::fs::write(&tmp, &tampered).unwrap();
        let res = FrozenDictRun::open_file(
            &tmp,
            ColdReadMode::Paged,
            0,
            true,
            1,
            1,
            false,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicU64::new(0)),
        );
        assert!(matches!(res, Err(StorageError::Corruption(_))), "{label}");
    }

    let mut bad_fwd = saved_c1.clone();
    bad_fwd[secs[DictSectionKind::FwdData as usize].offset as usize + BLOCK_HEADER_SIZE] ^= 0x33;
    let p_fwd = dir.path().join("bad_fwd_data.rdi");
    std::fs::write(&p_fwd, &bad_fwd).unwrap();
    let r_fwd = open_frozen_default(&p_fwd, true, 1, 1);
    assert!(matches!(
        r_fwd.lookup_forward(&non_inline_ids[0].1.to_bytes()),
        Err(StorageError::Corruption(_))
    ));

    let mut bad_str = saved_c1;
    bad_str[secs[DictSectionKind::StrData as usize].offset as usize + BLOCK_HEADER_SIZE] ^= 0x33;
    let p_str = dir.path().join("bad_str_data.rdi");
    std::fs::write(&p_str, &bad_str).unwrap();
    let r_str = open_frozen_default(&p_str, true, 1, 1);
    let h0 = if r_str.omits_str_index() {
        EncodedTerm::encode_named_node("urn:tt:s", &salt).payload_hash()
    } else {
        EncodedTerm::encode_for_format(&non_inline_ids[0].0, &salt, true)
            .unwrap()
            .payload_hash()
    };
    assert!(matches!(
        r_str.probe_str_index_hit(h0),
        Err(StorageError::Corruption(_))
    ));
    assert_eq!(secs[0].offset, RDIC_DATA_START_OFF);
}

#[test]
fn remove_term_tombstone_reinsert_major_compact_and_checkpoint_strip() {
    let dir = tempfile::tempdir().unwrap();
    let opts = opts_small_threshold(32);
    let ds = DiskDataset::open_with_options(dir.path(), 191, opts).unwrap();
    let q_perm = Quad::triple(
        Term::NamedNode(nn("urn:base:s:3")),
        nn("urn:p:rel"),
        Term::NamedNode(nn("urn:base:o:3")),
    );
    let q_reins = Quad::triple(
        Term::NamedNode(nn("urn:base:s:7")),
        nn("urn:p:rel"),
        Term::NamedNode(nn("urn:base:o:7")),
    );

    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..40u64 {
            let q = Quad::triple(
                Term::NamedNode(nn(&format!("urn:base:s:{i}"))),
                nn("urn:p:rel"),
                Term::NamedNode(nn(&format!("urn:base:o:{i}"))),
            );
            tx.insert(&q).unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // 先撤销含目标词项的三元组以维持 Stage C/E 引用完整，再执行节点级 remove_term 与重插
    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.remove(&q_perm).unwrap());
        assert!(tx.remove(&q_reins).unwrap());
        tx.commit().unwrap();
    }
    let victim_perm = q_perm.s.clone();
    let victim_reinsert = q_reins.s.clone();
    let perm_old_id = ds.debug_nodes().try_lookup(&victim_perm).unwrap().unwrap();
    let reinsert_old_id = ds
        .debug_nodes()
        .try_lookup(&victim_reinsert)
        .unwrap()
        .unwrap();
    assert!(ds.debug_nodes().remove_term(&victim_perm).unwrap());
    assert!(!ds.debug_nodes().remove_term(&victim_perm).unwrap());
    assert!(ds.debug_nodes().remove_term(&victim_reinsert).unwrap());
    let reinserted_new_id = ds.debug_nodes().encode_term(&victim_reinsert).unwrap();
    assert_ne!(reinserted_new_id, reinsert_old_id);

    // 连续多波写入穿过 MAX_DICT_COLD_RUNS (4) 触发 major_compact
    for wave in 0..6u64 {
        let mut tx = ds.begin_write().unwrap();
        for k in 0..24u64 {
            tx.insert(&Quad::triple(
                Term::NamedNode(nn(&format!("urn:w{wave}:s:{k}"))),
                nn(&format!("urn:w{wave}:p")),
                plain_lit(&format!("wave-{wave}-val-long-payload-{k}")),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }

    let stats = ds.node_memory_stats().unwrap();
    assert!(stats.cold_dict_freezes >= 5 && stats.cold_dict_compactions >= 1);
    assert!(stats.cold_dict_run_count <= 5);

    ds.debug_nodes().debug_clear_caches().unwrap();
    assert_eq!(ds.debug_nodes().try_lookup(&victim_perm).unwrap(), None);
    assert_eq!(ds.debug_nodes().decode_to_term(perm_old_id).unwrap(), None);
    assert_eq!(
        ds.debug_nodes().try_lookup(&victim_reinsert).unwrap(),
        Some(reinserted_new_id)
    );
    assert_eq!(
        ds.debug_nodes().decode_to_term(reinserted_new_id).unwrap(),
        Some(victim_reinsert.clone())
    );

    let mut found_tombstone = false;
    for ef in &rdi_files(dir.path(), "cold_dict_e") {
        let mut cur = open_frozen_default(ef, false, 0, 1).fwd_cursor().unwrap();
        while let Some((_, val)) = cur.next_entry().unwrap() {
            if val == DICT_TOMBSTONE_SENTINEL {
                found_tombstone = true;
            }
        }
    }
    assert!(
        found_tombstone,
        "major_compact must retain tombstones in e*.rdi"
    );

    // checkpoint + compact 剥离全部 0 墓碑并合入单份 cold_dict_c*
    ds.checkpoint().unwrap();
    assert!(rdi_files(dir.path(), "cold_dict_e").is_empty());
    ds.compact().unwrap();
    let c_latest = rdi_files(dir.path(), "cold_dict_c");
    assert_eq!(c_latest.len(), 1);
    let mut cur = open_frozen_default(&c_latest[0], true, 2, 1)
        .fwd_cursor()
        .unwrap();
    while let Some((_, val)) = cur.next_entry().unwrap() {
        assert_ne!(val, DICT_TOMBSTONE_SENTINEL);
    }
    drop(ds);

    let reopened = DiskDataset::open_with_options(dir.path(), 191, opts).unwrap();
    let rn = reopened.debug_nodes();
    assert_eq!(rn.try_lookup(&victim_perm).unwrap(), None);
    assert_eq!(
        rn.try_lookup(&victim_reinsert).unwrap(),
        Some(reinserted_new_id)
    );
    assert!(rn
        .try_lookup(&Term::NamedNode(nn("urn:base:s:0")))
        .unwrap()
        .is_some());
}

#[test]
fn h2_strings_cache_eviction_and_str_reader_collision_reject() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        dict_cache_max_bytes: 256,
        dict_forward_cache_max_bytes: 256,
        dict_str_index_cache_max_bytes: 256,
        dict_freeze_threshold: 0,
        cold_freeze_threshold: 0,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 191, opts).unwrap();
    let n = ds.debug_nodes();
    let mut recorded = Vec::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..24u64 {
            let s = Term::NamedNode(nn(&format!("urn:evict:long-namespace-item-{i:04}-payload")));
            let o = plain_lit(&format!("evict-literal-body-{i:04}-{}", "Z".repeat(64)));
            tx.insert(&Quad::triple(s.clone(), nn("urn:p:text"), o.clone()))
                .unwrap();
            recorded.push((s, o));
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    n.debug_clear_caches().unwrap();
    n.debug_clear_decode_memo().unwrap();
    assert_eq!(ds.node_memory_stats().unwrap().str_index_hot_entries, 0);

    for (s, o) in &recorded {
        let sid = n.try_lookup(s).unwrap().unwrap();
        let oid = n.try_lookup(o).unwrap().unwrap();
        assert_eq!(n.decode_to_term(sid).unwrap().as_ref(), Some(s));
        assert_eq!(n.decode_to_term(oid).unwrap().as_ref(), Some(o));
    }

    let h0 = n.debug_hash_of(&recorded[0].1).unwrap();
    let err = n.debug_inject_string(h0, "COLLIDING_FORGED_STRING");
    assert!(matches!(err, Err(StorageError::HashCollision)));
    let enc0 = EncodedTerm::encode_for_format(&recorded[0].1, &tenant_salt(191), true).unwrap();
    let oid0 = n.try_lookup(&recorded[0].1).unwrap().unwrap();
    let replay_err = n.replay_dict_entry(oid0, &enc0.to_bytes(), Some("WRONG_REPLAY_TEXT"));
    assert!(matches!(replay_err, Err(StorageError::Corruption(_))));
}

#[test]
fn damaged_rdi_block_fail_closed_across_try_get_prepare_batch_and_try_lookup_rec() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        dict_cache_max_bytes: 0,
        page_cache_max_bytes: 0,
        dict_forward_cache_max_bytes: 0,
        dict_str_index_cache_max_bytes: 0,
        dict_freeze_threshold: 0,
        cold_freeze_threshold: 0,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 191, opts).unwrap();
    let q = Quad::triple(
        Term::NamedNode(nn("urn:fail:s")),
        nn("urn:fail:p"),
        Term::NamedNode(nn("urn:fail:o")),
    );
    let pre_delete_batch = ds
        .prepare_write_batch(GraphTarget::Fixed(None), std::slice::from_ref(&q), &[])
        .unwrap();

    {
        let mut tx = ds.begin_write().unwrap();
        assert!(tx.insert(&q).unwrap());
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let c1 = rdi_files(dir.path(), "cold_dict_c1_");
    let secs = open_frozen_default(&c1[0], true, 1, 1).sections;

    flip_byte_at(
        &c1[0],
        secs[DictSectionKind::FwdData as usize].offset + BLOCK_HEADER_SIZE as u64,
        0x7F,
    );
    ds.debug_nodes().debug_clear_caches().unwrap();

    let s_enc = EncodedTerm::encode_for_format(&q.s, &tenant_salt(191), true).unwrap();
    assert!(matches!(
        ds.debug_nodes().try_get(&s_enc),
        Err(StorageError::Corruption(_))
    ));
    let mut tx_batch = ds.begin_write().unwrap();
    assert!(matches!(
        tx_batch.apply_prepared_batch(&pre_delete_batch),
        Err(StorageError::Corruption(_))
    ));
    drop(tx_batch);
    assert!(matches!(
        ds.debug_remove_committed(std::slice::from_ref(&q)),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn node_memory_stats_honest_accounting_and_cache_caps() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        dict_cache_max_bytes: 8 * 1024,
        dict_forward_cache_max_bytes: 6 * 1024,
        dict_str_index_cache_max_bytes: 4 * 1024,
        dict_freeze_threshold: 0,
        cold_freeze_threshold: 0,
        cold_read_mode: ColdReadMode::Paged,
        cold_cache_max_bytes: 1024 * 1024,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 191, opts).unwrap();
    let mut terms = Vec::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..120u64 {
            let s = Term::NamedNode(nn(&format!("urn:stats:s:{i}")));
            let o = plain_lit(&format!("stats-long-literal-{i}-{}", "A".repeat(40)));
            tx.insert(&Quad::triple(s.clone(), nn("urn:stats:p"), o.clone()))
                .unwrap();
            terms.push(s);
            terms.push(o);
        }
        tx.commit().unwrap();
    }

    let hot_stats = ds.node_memory_stats().unwrap();
    assert!(hot_stats.forward_hot_entries >= 240);
    assert!(hot_stats.str_index_hot_entries >= 240);
    assert!(hot_stats.estimated_authoritative_index_bytes > 0);
    assert!(!hot_stats.cold_dict_mounted);

    ds.checkpoint().unwrap();
    let ck = ds.node_memory_stats().unwrap();
    assert_eq!(ck.forward_hot_entries, 0);
    assert_eq!(ck.str_index_hot_entries, 0);
    assert_eq!(ck.estimated_authoritative_index_bytes, 0);
    assert!(ck.cold_dict_mounted && ck.cold_dict_run_count == 1 && ck.cold_dict_file_bytes > 0);
    assert_eq!(ck.forward_entries, ck.cold_dict_fwd_entries);
    assert_eq!(ck.str_index_entries, ck.cold_dict_str_entries);
    assert_eq!(ck.forward_cache_cap_bytes, 6 * 1024);
    assert_eq!(ck.str_index_cache_cap_bytes, 4 * 1024);

    let n = ds.debug_nodes();
    for t in &terms {
        let id = n.try_lookup(t).unwrap().unwrap();
        assert_eq!(n.decode_to_term(id).unwrap().as_ref(), Some(t));
        if let Some(h) = n.debug_hash_of(t) {
            let _ = n.decode_by_hash(h);
        }
    }
    let warm = ds.node_memory_stats().unwrap();
    assert!(warm.forward_cache_entries > 0 && warm.str_index_cache_entries > 0);
    assert!(warm.forward_cache_bytes <= warm.forward_cache_cap_bytes);
    assert!(warm.str_index_cache_bytes <= warm.str_index_cache_cap_bytes);
}
