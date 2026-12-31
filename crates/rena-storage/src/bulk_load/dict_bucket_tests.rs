//! `#223` `dict_bucket` 与边界页/分桶/单源归并单元测试。

use super::*;
use crate::bulk_load::dict_emit::run_dict_emit_with_threshold;
use crate::bulk_load::dict_files::write_nodes_boundary_pages_and_hdr;
use crate::bulk_load::ingest::run_ingest;
use crate::bulk_load::prefix_sketch::FastPrefixMap;
use crate::bulk_load::slot_codec::encode_term_def_into;
use crate::bulk_load::{
    bucket_for_tag_key22, fast_hash_tag_key22, BulkLoadConfig, BulkLoadFormat,
    BulkLoadPhaseTimings, BulkLoadVerify,
};
use crate::node::dict_cold::builder::{FwdMergeInput, RdicBuildMeta};
use crate::node::dict_cold::builder_v2::{build_rdic_v2_file_with_bloom_hint, RdicV2BuildOpts};
use crate::node::dict_cold::DICT_TOMBSTONE_SENTINEL;
use rena_rdf::encoded::{
    tenant_salt, TAG_BLANK_NODE, TAG_LITERAL_HASH, TAG_LITERAL_INLINE, TAG_NAMED_NODE,
    TAG_TRIPLE_TERM,
};
use std::fs::OpenOptions;

#[test]
fn verify_rst8_frame_all_four_shapes_and_collision() {
    let prefixes = vec!["http://example.org/ns/".to_string()];
    let mut f = Vec::new();
    for (pfx_match, text) in [
        (None, ""),
        (None, "short-text"),
        (None, &"x".repeat(90)),
        (Some((0, prefixes[0].len())), "http://example.org/ns/item"),
        (
            Some((0, prefixes[0].len())),
            &format!("http://example.org/ns/{}", "z".repeat(80)),
        ),
        (None, "中文-🚀-utf8"),
    ] {
        f.clear();
        encode_v8_string_frame_into(&mut f, pfx_match, text).unwrap();
        verify_rst8_frame_matches_raw(&f, text.as_bytes(), &prefixes).unwrap();
        let bad = format!("{text}!");
        assert!(matches!(
            verify_rst8_frame_matches_raw(&f, bad.as_bytes(), &prefixes),
            Err(StorageError::HashCollision)
        ));
    }
    assert!(matches!(
        verify_rst8_frame_matches_raw(&[0u8; 3], b"", &prefixes),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn bucket_hash_table_rehash_drop_locs_and_pwrite_concurrent() {
    let mut ht = BucketHashTable::with_capacity(4);
    for i in 0u64..200 {
        let mut k23 = [0u8; 23];
        k23[0] = (i % 5) as u8;
        k23[1..9].copy_from_slice(&i.to_le_bytes());
        let h = hash_k23_intra_bucket(&k23);
        let pos = match ht.probe_with_hash(&k23, h) {
            ProbeSlot::Empty(p) => p,
            ProbeSlot::Found(_) => panic!("unexpected duplicate key"),
        };
        let idx = ht.insert_at_empty(pos, h, k23, i * 10, 4).unwrap();
        ht.keys_ids[idx].1 = i + 1;
    }
    ht.drop_str_locs();
    assert!(ht.str_locs.is_empty());
    for i in 0u64..200 {
        let mut k23 = [0u8; 23];
        k23[0] = (i % 5) as u8;
        k23[1..9].copy_from_slice(&i.to_le_bytes());
        let h = hash_k23_intra_bucket(&k23);
        assert_eq!(ht.get_id(&k23), Some(i + 1));
        assert_eq!(ht.get_id_with_hash(&k23, h), Some(i + 1));
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("pw.bin");
    let f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(&p)
        .unwrap();
    std::thread::scope(|s| {
        for t in 0u64..4 {
            let fr = &f;
            s.spawn(move || {
                let buf = vec![t as u8 + 1; 4096];
                pwrite_all(fr, t * 4096, &buf).unwrap();
            });
        }
    });
    let got = std::fs::read(&p).unwrap();
    assert_eq!(got.len(), 16384);
    for t in 0usize..4 {
        assert!(got[t * 4096..(t + 1) * 4096]
            .iter()
            .all(|&b| b == (t as u8 + 1)));
    }
}

#[test]
fn bucket_ssot_monotonic_for_hash_tags_and_fast_hash_mixes_tag() {
    for buckets in [8usize, 16, 32, 64, 128, 256] {
        for tag in [
            TAG_NAMED_NODE,
            TAG_BLANK_NODE,
            TAG_LITERAL_HASH,
            TAG_TRIPLE_TERM,
        ] {
            let mut prev = 0usize;
            for hi in 0u8..=255 {
                let mut k = [0u8; 22];
                k[0] = hi;
                let b = bucket_for_tag_key22(tag, &k, buckets);
                assert!(b < buckets && b >= prev);
                prev = b;
            }
        }
    }
    let k = [0xABu8; 22];
    assert_ne!(
        fast_hash_tag_key22(TAG_NAMED_NODE, &k) & 0x3FFFF,
        fast_hash_tag_key22(TAG_BLANK_NODE, &k) & 0x3FFFF
    );
    let mut spread = std::collections::HashSet::new();
    for i in 0u8..32 {
        let mut k_in = [b'a'; 22];
        k_in[21] = i;
        spread.insert(bucket_for_tag_key22(TAG_LITERAL_INLINE, &k_in, 16));
    }
    assert!(spread.len() >= 8);
}

#[test]
fn single_source_fwd_merge_rejects_unsorted_and_dedups_tombstone_before_live() {
    let dir = tempfile::tempdir().unwrap();
    let meta = RdicBuildMeta {
        checkpoint_bound: false,
        inline_scalars: true,
        sync_file: false,
        super_gen: 1,
        salt: tenant_salt(1),
        covered_nodes_pages: 2,
        covered_next_ordinal: 10,
        covered_generation: 0,
        covered_str_len: 16,
        nodes_digest: 0,
        str_digest: 0,
    };
    let opts = RdicV2BuildOpts {
        allow_tombstones: false,
        strip_tombstones: true,
        v8_no_digest: true,
        omit_str_index: true,
    };
    let mut k1 = [0u8; 40];
    k1[8] = 1;
    let mut k2 = [0u8; 40];
    k2[8] = 2;

    let unsorted = vec![(k2, 2), (k1, 1)];
    assert!(matches!(
        build_rdic_v2_file_with_bloom_hint(
            &dir.path().join("bad.rdi.tmp"),
            &dir.path().join("bad.rdi"),
            &meta,
            opts,
            vec![(0, FwdMergeInput::Slice(&unsorted))],
            vec![],
            None,
            0,
        ),
        Err(StorageError::Corruption(_))
    ));

    let dup = vec![(k1, DICT_TOMBSTONE_SENTINEL), (k1, 99), (k2, 2)];
    let (hdr, _) = build_rdic_v2_file_with_bloom_hint(
        &dir.path().join("ok.rdi.tmp"),
        &dir.path().join("ok.rdi"),
        &meta,
        opts,
        vec![(0, FwdMergeInput::Slice(&dup))],
        vec![],
        None,
        0,
    )
    .unwrap();
    assert_eq!(hdr.fwd_count, 1);
}

#[test]
fn nodes_boundary_pages_exact_151_multiple_and_empty() {
    let dir = tempfile::tempdir().unwrap();
    let f_empty = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(dir.path().join("empty_nodes.dat"))
        .unwrap();
    assert_eq!(
        write_nodes_boundary_pages_and_hdr(&f_empty, vec![], 0, 1).unwrap(),
        1
    );
    assert_eq!(f_empty.metadata().unwrap().len(), 4096);

    let f_151 = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .open(dir.path().join("nodes_151.dat"))
        .unwrap();
    let mut bslots = Vec::new();
    for ord in 1..=(SLOTS_PER_PAGE_V2 as u32) {
        let mut eb = [0u8; 40];
        eb[0] = TAG_NAMED_NODE;
        eb[8..12].copy_from_slice(&ord.to_le_bytes());
        bslots.push((ord, u64::from(ord), eb, 16u64));
    }
    assert_eq!(
        write_nodes_boundary_pages_and_hdr(&f_151, bslots, SLOTS_PER_PAGE_V2, 152).unwrap(),
        2
    );
    assert_eq!(f_151.metadata().unwrap().len(), 8192);
}

#[test]
fn hash_collision_and_forced_skewed_bucket_slices() {
    let tmp = tempfile::tempdir().unwrap();
    let out_col = tmp.path().join("db_col");
    let spill_col = tmp.path().join("spill_col");
    std::fs::create_dir_all(&out_col).unwrap();
    std::fs::create_dir_all(&spill_col).unwrap();
    let td = spill_col.join("term_defs_0.bin");
    let sr = spill_col.join("slot_refs_0.bin");
    let bf = spill_col.join("b_fwd_0.bin");
    let mut td_bytes = Vec::new();
    let mut eb = [0u8; 40];
    eb[0] = TAG_NAMED_NODE;
    eb[8..24].copy_from_slice(&[0x77; 16]);
    for iri in ["http://ex.org/alpha", "http://ex.org/beta"] {
        encode_term_def_into(&mut td_bytes, &eb, iri.as_bytes()).unwrap();
    }
    std::fs::write(&td, td_bytes).unwrap();
    std::fs::write(&sr, []).unwrap();
    let err = {
        let guard = DictOutputGuard::new(&out_col);
        let str_f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(out_col.join("str_store.dat"))
            .unwrap();
        let nodes_f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(out_col.join("nodes.dat"))
            .unwrap();
        let str_w = Mutex::new((str_f, 16u64));
        let next_ord = std::sync::atomic::AtomicU64::new(1);
        let bslots = Mutex::new(Vec::new());
        let ng = Mutex::new(im::OrdSet::new());
        let empty_pfx = FastPrefixMap::from_prefixes(&[]);
        let pred_acc = Mutex::new(Vec::new());
        let ctx = BucketEmitCtx {
            term_def_path: &td,
            slot_ref_path: &sr,
            b_fwd_path: &bf,
            str_writer: &str_w,
            nodes_file: &nodes_f,
            next_ord_atomic: &next_ord,
            prefixes: &[],
            pfx_map: &empty_pfx,
            extra_named_keys: &[],
            pred_keys: &[],
            pred_id_acc: &pred_acc,
            boundary_slots: &bslots,
            named_reg_acc: &ng,
            join_writers: &[],
            join_shards: 1,
            local_shard_init: 64,
            local_shard_flush: 64,
            skew_threshold: 1024,
            max_est_unique: 32_768,
            max_arena_cap: 4 * 1024 * 1024,
        };
        let res = process_bucket_fused(&ctx);
        drop(str_w);
        drop(nodes_f);
        drop(guard);
        res
    };
    assert!(matches!(err, Err(StorageError::HashCollision)));
    assert_eq!(std::fs::read_dir(&out_col).unwrap().count(), 0);

    let src = tmp.path().join("skew.nq");
    let mut body = String::with_capacity(256 * 1024);
    for i in 0..1_200u32 {
        body.push_str(&format!(
            "<http://ex.org/s/{i}> <http://ex.org/hot/p> \"inline17to22-{i:06}\" .\n"
        ));
    }
    std::fs::write(&src, body).unwrap();
    let out_skew = tmp.path().join("db_skew");
    let spill_skew = tmp.path().join("spill_skew");
    std::fs::create_dir_all(&out_skew).unwrap();
    std::fs::create_dir_all(&spill_skew).unwrap();
    let cfg = BulkLoadConfig {
        dir: out_skew.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NQuads,
        tenant: 1,
        memory_budget_mb: 256,
        threads: 4,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Full,
        temp_dir: Some(spill_skew.clone()),
    };
    let salt = tenant_salt(1);
    let ingest = run_ingest(&cfg, &spill_skew, &salt, 8, 8).unwrap();
    let mut pt = BulkLoadPhaseTimings::default();
    let d_out =
        run_dict_emit_with_threshold(&cfg, &spill_skew, &salt, ingest, 8, 1024, &mut pt).unwrap();
    assert!(d_out.unique_dict_terms > 1_200);
    assert!(out_skew.join("cold_dict_c1_1.rdi").exists());
}

#[test]
fn tag_range_fwd_iter_covers_empty_all_tags_inline_merge_and_truncation() {
    use crate::bulk_load::dict_files::TagRangeFwdIter;
    let tmp = tempfile::tempdir().unwrap();
    let p0 = tmp.path().join("b_fwd_0.bin");
    let p1 = tmp.path().join("b_fwd_1.bin");
    let p2 = tmp.path().join("b_fwd_2.bin");
    std::fs::write(&p0, []).unwrap();

    let mk = |tag: u8, b0: u8, b1: u8, id: u64| -> ([u8; 40], u64) {
        let mut eb = [0u8; 40];
        eb[0] = tag;
        eb[8] = b0;
        eb[9] = b1;
        (eb, id)
    };
    let b1_items = vec![
        mk(TAG_NAMED_NODE, 0x10, 1, 10),
        mk(TAG_BLANK_NODE, 0x10, 2, 11),
        mk(TAG_LITERAL_INLINE, 0x20, 0, 12),
        mk(TAG_LITERAL_INLINE, 0x40, 0, 13),
        mk(TAG_LITERAL_HASH, 0x10, 3, 14),
        mk(TAG_TRIPLE_TERM, 0x10, 4, 15),
    ];
    let b2_items = vec![
        mk(TAG_NAMED_NODE, 0x80, 1, 20),
        mk(TAG_BLANK_NODE, 0x80, 2, 21),
        mk(TAG_LITERAL_INLINE, 0x10, 0, 22),
        mk(TAG_LITERAL_INLINE, 0x30, 0, 23),
        mk(TAG_LITERAL_HASH, 0x80, 3, 24),
        mk(TAG_TRIPLE_TERM, 0x80, 4, 25),
    ];
    let write_bfwd = |path: &Path, items: &[([u8; 40], u64)]| -> [(u64, u64); 5] {
        let mut bytes = Vec::with_capacity(items.len() * B_FWD_REC_SIZE);
        let mut slices = [(0u64, 0u64); 5];
        let mut seen = [false; 5];
        for (i, &(eb, id)) in items.iter().enumerate() {
            let mut rec = [0u8; B_FWD_REC_SIZE];
            rec[0] = eb[0];
            rec[1..23].copy_from_slice(&eb[8..30]);
            rec[23..31].copy_from_slice(&id.to_le_bytes());
            bytes.extend_from_slice(&rec);
            let ti = usize::from(eb[0]);
            if !seen[ti] {
                seen[ti] = true;
                slices[ti] = ((i * B_FWD_REC_SIZE) as u64, 1);
            } else {
                slices[ti].1 += 1;
            }
        }
        std::fs::write(path, bytes).unwrap();
        slices
    };
    let s0 = [(0u64, 0u64); 5];
    let s1 = write_bfwd(&p1, &b1_items);
    let s2 = write_bfwd(&p2, &b2_items);
    let got: Vec<([u8; 40], u64)> = TagRangeFwdIter::new(
        vec![p0.clone(), p1.clone(), p2.clone()],
        vec![s0, s1, s2],
        128,
    )
    .map(Result::unwrap)
    .collect();
    let mut expected: Vec<([u8; 40], u64)> = b1_items.into_iter().chain(b2_items).collect();
    expected.sort_unstable_by_key(|a| a.0);
    assert_eq!(got, expected);

    // BucketLookupTable 对齐 31 B 读取且非 31 倍数 Fail-Closed
    let ltbl = crate::bulk_load::dict_files::BucketLookupTable::load_readonly(&p1, 128).unwrap();
    let mut sample_k23 = [0u8; 23];
    sample_k23[0] = TAG_NAMED_NODE;
    sample_k23[1] = 0x10;
    sample_k23[2] = 1;
    assert_eq!(
        ltbl.get_with_hash(&sample_k23, hash_k23_intra_bucket(&sample_k23)),
        Some(10)
    );
    let p_mis = tmp.path().join("b_fwd_mis.bin");
    std::fs::write(&p_mis, [0u8; B_FWD_REC_SIZE + 5]).unwrap();
    assert!(matches!(
        crate::bulk_load::dict_files::BucketLookupTable::load_readonly(&p_mis, 128),
        Err(StorageError::Corruption(_))
    ));

    // 截断 b_fwd_1.bin 须触发 Fail-Closed Corruption
    let full = std::fs::read(&p1).unwrap();
    std::fs::write(&p1, &full[..full.len() - 10]).unwrap();
    let res: Result<Vec<_>, _> =
        TagRangeFwdIter::new(vec![p0, p1, p2], vec![s0, s1, s2], 128).collect();
    assert!(matches!(res, Err(StorageError::Corruption(_))));
}

#[test]
fn dict_output_guard_extend_stage3_cleans_real_manifest_name() {
    let dir = tempfile::tempdir().unwrap();
    let manifest_name = crate::v8::manifest::manifest_file_name(1, 1);
    let manifest_tmp = format!("{manifest_name}.tmp");
    std::fs::write(dir.path().join(&manifest_name), b"m").unwrap();
    std::fs::write(dir.path().join(&manifest_tmp), b"t").unwrap();
    std::fs::write(dir.path().join("cold_ix_c1_1.rci"), b"i").unwrap();
    {
        let mut g = DictOutputGuard::new(dir.path());
        g.extend_stage3(dir.path());
    }
    assert!(!dir.path().join(&manifest_name).exists());
    assert!(!dir.path().join(&manifest_tmp).exists());
    assert!(!dir.path().join("cold_ix_c1_1.rci").exists());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn under_1024mb_stage3_error_cleans_stage2_and_stage3_outputs() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("s.nt");
    std::fs::write(
        &src,
        "<http://ex.org/s> <http://ex.org/p> <http://ex.org/o> .\n",
    )
    .unwrap();
    let out = tmp.path().join("db");
    let spill = tmp.path().join("spill");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::create_dir_all(&spill).unwrap();
    let cfg = BulkLoadConfig {
        dir: out.clone(),
        inputs: vec![src],
        format: BulkLoadFormat::NTriples,
        tenant: 1,
        memory_budget_mb: 128,
        threads: 2,
        inline_scalars: true,
        enable_ifa: true,
        verify: BulkLoadVerify::Fast,
        temp_dir: Some(spill.clone()),
    };
    let salt = tenant_salt(1);
    let ingest = run_ingest(&cfg, &spill, &salt, 8, 8).unwrap();
    let mut pt = BulkLoadPhaseTimings::default();
    let (d, mut guard) =
        crate::bulk_load::dict_emit::run_dict_emit_guarded(&cfg, &spill, &salt, ingest, 8, &mut pt)
            .unwrap();
    assert!(out.join("str_store.dat").exists());
    assert!(out.join("cold_dict_c1_1.rdi").exists());
    guard.extend_stage3(&out);
    // 截断 quad_join_0.bin 触发真实 Stage 3 Err(Corruption)
    std::fs::write(&d.quad_join_paths[0], [0u8; 5]).unwrap();
    let res = crate::bulk_load::index_emit::run_index_emit(&cfg, &spill, &salt, d, &mut pt);
    drop(guard);
    assert!(matches!(res, Err(StorageError::Corruption(_))));
    assert_eq!(std::fs::read_dir(&out).unwrap().count(), 0);
}
