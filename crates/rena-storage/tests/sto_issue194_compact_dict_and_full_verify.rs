//! `#194` Tagless `TermId`、`FLAG_V8_OMIT_STR_INDEX`、`TripleTerm` 成员保底与流式 `Full` 校验专项测试

use rena_rdf::dict::make_dict_term_id;
use rena_rdf::encoded::{tenant_salt, EncodedTerm, TAG_LITERAL_HASH, TAG_LITERAL_INLINE};
use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::node::dict_cold::format_v2::{
    decode_fwd_block_v2_into, encode_fwd_block_v2, FLAG_V8_OMIT_STR_INDEX,
};
use rena_storage::node::dict_cold::reader::FrozenDictRun;
use rena_storage::node::dict_cold::DictColdRuntimeCounters;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, StorageError, VerifyOnOpenMode, WriteTx,
};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn flip_file_byte(path: &Path, off: u64, mask: u8) {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(off)).unwrap();
    f.read_exact(&mut b).unwrap();
    f.seek(SeekFrom::Start(off)).unwrap();
    f.write_all(&[b[0] ^ mask]).unwrap();
    f.sync_all().unwrap();
}

fn list_rdi(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(".rdi"))
        })
        .collect();
    v.sort();
    v
}

#[test]
fn tagless_term_id_saves_bytes_and_rejects_corrupt_top_bits() {
    let salt = tenant_salt(7);
    let mut m0 = Vec::new();
    let mut m1 = Vec::new();
    for i in 1u32..=64 {
        let mut k = EncodedTerm::encode_named_node(&format!("http://ex.org/{i}"), &salt).to_bytes();
        k[0] = TAG_LITERAL_HASH;
        m0.push((k, make_dict_term_id(TAG_LITERAL_HASH, 0, i).unwrap()));

        let mut ki = [0u8; 40];
        ki[0] = TAG_LITERAL_INLINE;
        ki[8..12].copy_from_slice(&i.to_be_bytes());
        m1.push((ki, make_dict_term_id(TAG_LITERAL_INLINE, 0, i).unwrap()));
    }
    m0.sort_unstable_by_key(|a| a.0);
    m1.sort_unstable_by_key(|a| a.0);

    let mut b0 = Vec::new();
    encode_fwd_block_v2(&m0, &mut b0).unwrap();
    assert_eq!(b0[1], 0);
    assert!(b0.len() < 4 + 64 * 16 + 64 * 2 + 16);
    let mut dec = Vec::new();
    decode_fwd_block_v2_into(&b0, 64, Some(&m0[0].0), false, &mut dec).unwrap();
    assert_eq!(dec, m0);

    let mut b1 = Vec::new();
    encode_fwd_block_v2(&m1, &mut b1).unwrap();
    assert_eq!(b1[1], 1);
    decode_fwd_block_v2_into(&b1, 64, Some(&m1[0].0), false, &mut dec).unwrap();
    assert_eq!(dec, m1);

    // Non-zero top 3 bits in raw decoded u64 varint must fail closed (for mode 1 single small block, append high bits)
    let mut k_a = [0u8; 40];
    k_a[0] = TAG_LITERAL_INLINE;
    k_a[8] = b'a';
    let mut single = Vec::new();
    let id_a = make_dict_term_id(TAG_LITERAL_INLINE, 0, 1).unwrap();
    encode_fwd_block_v2(&[(k_a, id_a)], &mut single).unwrap();
    single.pop();
    // 0x8000_0000_0000_0001 in uleb128: low bits have top-3-bit bit61 set
    let forged = (1u64 << 61) | 1u64;
    let mut v = forged;
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            single.push(byte);
            break;
        }
        single.push(byte | 0x80);
    }
    assert!(decode_fwd_block_v2_into(&single, 1, None, false, &mut dec).is_err());
}

#[test]
fn v8_omit_str_index_preserves_decode_collision_tail_and_tt_members() {
    let dir = tempfile::tempdir().unwrap();
    let opts = DiskOptions {
        cold_tier_enabled: true,
        dict_freeze_threshold: 4,
        cold_freeze_threshold: 0,
        ..DiskOptions::default()
    };
    let ds = DiskDataset::open_with_options(dir.path(), 194, opts).unwrap();

    let tt_only_s = Term::NamedNode(nn("http://tt-only.example.org/subject"));
    let tt_only_p = nn("http://tt-only.example.org/predicate");
    let tt_only_lit = Term::Literal(Literal {
        lexical: "short".into(),
        datatype: None,
        lang: None,
        dir: None,
    });
    let doomed_iri = Term::NamedNode(nn("http://shared-tt-standalone.example.org/n"));
    let tt = Term::Triple(Arc::new(TripleTerm::new(
        tt_only_s.clone(),
        tt_only_p.clone(),
        tt_only_lit.clone(),
    )));
    let tt2 = Term::Triple(Arc::new(TripleTerm::new(
        doomed_iri.clone(),
        nn("http://ex.org/p2"),
        Term::Literal(Literal {
            lexical: "long-tt-literal-member-".repeat(3),
            datatype: None,
            lang: Some("en".into()),
            dir: None,
        }),
    )));

    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..8u32 {
            tx.insert(&Quad::triple(
                Term::NamedNode(nn(&format!("http://standalone.org/s/{i}"))),
                nn("http://standalone.org/p"),
                Term::BlankNode(format!("bn_{i}_{}", "x".repeat(20))),
            ))
            .unwrap();
        }
        tx.insert(&Quad::triple(
            doomed_iri.clone(),
            nn("http://ex.org/p"),
            Term::NamedNode(nn("http://ex.org/o")),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            tt.clone(),
            nn("http://ex.org/hasScore"),
            Term::NamedNode(nn("http://ex.org/v")),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            tt2.clone(),
            nn("http://ex.org/tag"),
            Term::NamedNode(nn("http://ex.org/v2")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // Remove the standalone triple using doomed_iri so doomed_iri slot becomes tombstone after compact,
    // while tt2 STILL needs doomed_iri member string from sparse STR_DATA!
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&Quad::triple(
            doomed_iri.clone(),
            nn("http://ex.org/p"),
            Term::NamedNode(nn("http://ex.org/o")),
        ))
        .unwrap();
        assert!(ds.debug_nodes().remove_term(&doomed_iri).unwrap());
        tx.commit().unwrap();
    }
    ds.compact().unwrap();

    let rdis = list_rdi(dir.path(), "cold_dict_c");
    assert_eq!(rdis.len(), 1);
    let ctr = DictColdRuntimeCounters::default();
    let run = FrozenDictRun::open_file(
        &rdis[0],
        ColdReadMode::Auto,
        1024 * 1024,
        true,
        1,
        1,
        false,
        ctr.bloom_rejects,
        ctr.block_reads,
    )
    .unwrap();
    assert_ne!(run.header.flags & FLAG_V8_OMIT_STR_INDEX, 0);
    // Only TripleTerm member strings reside in sparse STR_DATA; standalone s/0..s/7 & bn_0..bn_7 are omitted!
    assert!(run.header.str_count < run.header.fwd_count);
    drop(run);

    // decode_by_hash for standalone omitted term + cross-tag ADR-A3 collision check
    let nodes = ds.debug_nodes();
    let s0 = Term::NamedNode(nn("http://standalone.org/s/0"));
    let h_s0 = nodes.debug_hash_of(&s0).unwrap();
    assert_eq!(nodes.decode_by_hash(h_s0).unwrap(), s0);
    assert!(matches!(
        nodes.debug_inject_string(h_s0, "http://evil-collision.org/"),
        Err(StorageError::HashCollision)
    ));
    assert!(nodes
        .encode_term(&Term::BlankNode("http://standalone.org/s/0".into()))
        .is_ok());

    // Write uncheckpointed WAL entries (both a TT referencing pre-ckpt standalone term and a fresh term)
    let wal_iri = Term::NamedNode(nn("http://standalone.org/wal_tail"));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            wal_iri.clone(),
            nn("http://standalone.org/p"),
            s0.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    drop(ds);

    // Reopen with cold_tier_enabled = false AND VerifyOnOpenMode::Full (exercises unpack_rdis_to_hot + WAL overlay)
    let opts_hot = DiskOptions {
        cold_tier_enabled: false,
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    };
    let ds_hot = DiskDataset::open_with_options(dir.path(), 194, opts_hot).unwrap();
    let all: Vec<Quad> = ds_hot
        .default_graph()
        .unwrap()
        .physical_quads(usize::MAX)
        .unwrap();
    assert!(all.iter().any(|q| q.s == tt));
    assert!(all.iter().any(|q| q.s == tt2));
    assert!(all.iter().any(|q| q.s == wal_iri));
    ds_hot.verify_integrity().unwrap();
}

#[test]
fn v8_streaming_full_verify_catches_head_mid_and_final_str_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open_with_options(dir.path(), 194, DiskOptions::default()).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        // Write >160 KiB into str_store.dat so middle bytes lie outside head/tail 64 KiB Fast digests
        let pad = "M".repeat(90);
        for i in 0..1000u32 {
            tx.insert(&Quad::triple(
                Term::NamedNode(nn(&format!("http://stream.verify.org/s/{i:04}/{pad}"))),
                nn("http://stream.verify.org/p"),
                Term::NamedNode(nn(&format!("http://stream.verify.org/o/{i:04}/{pad}"))),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    let ckpt_str_len = ds.v8_storage_stats().unwrap().covered_str_len;
    assert!(ckpt_str_len > 140 * 1024);

    // Tombstone + re-insert to bump generation and verify WAL overlay under Full mode too
    let doomed = Term::NamedNode(nn(&format!(
        "http://stream.verify.org/s/0000/{}",
        "M".repeat(90)
    )));
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&Quad::triple(
            doomed,
            nn("http://stream.verify.org/p"),
            Term::NamedNode(nn(&format!(
                "http://stream.verify.org/o/0000/{}",
                "M".repeat(90)
            ))),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(nn("http://stream.verify.org/s/reborn")),
            nn("http://stream.verify.org/p"),
            Term::NamedNode(nn("http://stream.verify.org/o/reborn")),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    drop(ds);

    let full_opts = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    };
    let ds_ok = DiskDataset::open_with_options(dir.path(), 194, full_opts).unwrap();
    ds_ok.verify_integrity().unwrap();
    let str_len = std::fs::metadata(dir.path().join("str_store.dat"))
        .unwrap()
        .len();
    assert!(str_len > ckpt_str_len);
    drop(ds_ok);

    // 1. Mid-file corruption strictly between 64 KiB head/tail windows: Fast skips, Full/verify_integrity catch!
    let d_mid = tempfile::tempdir().unwrap();
    for ent in std::fs::read_dir(dir.path()).unwrap().flatten() {
        if ent.file_type().unwrap().is_file() {
            std::fs::copy(ent.path(), d_mid.path().join(ent.file_name())).unwrap();
        }
    }
    flip_file_byte(&d_mid.path().join("str_store.dat"), ckpt_str_len / 2, 0x1F);
    let ds_fast =
        DiskDataset::open_with_options(d_mid.path(), 194, DiskOptions::default()).unwrap();
    assert!(matches!(
        ds_fast.verify_integrity(),
        Err(StorageError::Corruption(_))
    ));
    drop(ds_fast);
    assert!(matches!(
        DiskDataset::open_with_options(d_mid.path(), 194, full_opts),
        Err(StorageError::Corruption(_))
    ));

    // 2. Final-byte corruption on uncheckpointed tail (readonly Full must fail closed instead of silently skipping!)
    flip_file_byte(&dir.path().join("str_store.dat"), str_len - 1, 0x1F);
    assert!(matches!(
        DiskDataset::open_readonly_with_options(dir.path(), 194, full_opts),
        Err(StorageError::Corruption(_))
    ));
}

#[test]
fn v8_checkpoint_stage1_failure_with_rdf12_reifies_mutations_recovers_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let tt0 = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://stage1-rix.org/0s")),
        nn("http://stage1-rix.org/p"),
        Term::NamedNode(nn("http://stage1-rix.org/0o")),
    )));
    let tt1 = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://stage1-rix.org/1s")),
        nn("http://stage1-rix.org/p"),
        Term::NamedNode(nn("http://stage1-rix.org/1o")),
    )));
    let tt2 = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://stage1-rix.org/2s")),
        nn("http://stage1-rix.org/p"),
        Term::NamedNode(nn("http://stage1-rix.org/2o")),
    )));
    let r0 = nn("http://stage1-rix.org/r0");
    let r1 = nn("http://stage1-rix.org/r1");
    let r2 = nn("http://stage1-rix.org/r2");
    let reifies = nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies");

    let ds = DiskDataset::open_with_options(dir.path(), 194, DiskOptions::default()).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(r1.clone()),
            reifies.clone(),
            tt1.clone(),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(r2.clone()),
            reifies.clone(),
            tt2.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // Mutate rdf:reifies (delete r1, add r0) then inject Stage 1 failure before superblock commit.
    {
        let mut tx = ds.begin_write().unwrap();
        tx.remove(&Quad::triple(
            Term::NamedNode(r1.clone()),
            reifies.clone(),
            tt1.clone(),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(r0.clone()),
            reifies.clone(),
            tt0.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.debug_fail_checkpoint_after_intent_renames(1);
    assert!(ds.checkpoint().is_err());
    drop(ds);

    // Must reopen cleanly under both Fast and Full without rix.dat CRC/truncation corruption.
    let full_opts = DiskOptions {
        verify_on_open: VerifyOnOpenMode::Full,
        ..DiskOptions::default()
    };
    let ds_ro = DiskDataset::open_readonly_with_options(dir.path(), 194, full_opts).unwrap();
    assert_eq!(
        ds_ro.reifiers_of(&tt0).unwrap(),
        vec![Term::NamedNode(r0.clone())]
    );
    assert!(ds_ro.reifiers_of(&tt1).unwrap().is_empty());
    assert_eq!(
        ds_ro.reifiers_of(&tt2).unwrap(),
        vec![Term::NamedNode(r2.clone())]
    );
    drop(ds_ro);

    let ds_rw = DiskDataset::open_with_options(dir.path(), 194, DiskOptions::default()).unwrap();
    ds_rw.checkpoint().unwrap();
    assert_eq!(
        ds_rw.reifiers_of(&tt0).unwrap(),
        vec![Term::NamedNode(r0.clone())]
    );
    assert!(ds_rw.reifiers_of(&tt1).unwrap().is_empty());
    assert_eq!(
        ds_rw.reifiers_of(&tt2).unwrap(),
        vec![Term::NamedNode(r2.clone())]
    );

    // Now detach ALL reifiers -> checkpoint with has_rix=false & covered_rix_len > 0 -> reopen cleanly.
    {
        let mut tx = ds_rw.begin_write().unwrap();
        tx.remove(&Quad::triple(
            Term::NamedNode(r0.clone()),
            reifies.clone(),
            tt0.clone(),
        ))
        .unwrap();
        tx.remove(&Quad::triple(
            Term::NamedNode(r2.clone()),
            reifies.clone(),
            tt2.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds_rw.checkpoint().unwrap();
    drop(ds_rw);

    let ds_final = DiskDataset::open_with_options(dir.path(), 194, full_opts).unwrap();
    assert!(ds_final.reifiers_of(&tt0).unwrap().is_empty());
    assert!(ds_final.reifiers_of(&tt1).unwrap().is_empty());
    assert!(ds_final.reifiers_of(&tt2).unwrap().is_empty());
    ds_final.verify_integrity().unwrap();
}

#[test]
fn v8_verify_integrity_catches_truncated_nodes_dat_and_corrupted_rix_dat() {
    let dir = tempfile::tempdir().unwrap();
    let tt = Term::Triple(Arc::new(TripleTerm::new(
        Term::NamedNode(nn("http://verify-rix.org/s")),
        nn("http://verify-rix.org/p"),
        Term::NamedNode(nn("http://verify-rix.org/o")),
    )));
    let ds = DiskDataset::open_with_options(dir.path(), 194, DiskOptions::default()).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(nn("http://verify-rix.org/r")),
            nn("http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies"),
            tt,
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    ds.verify_integrity().unwrap();
    drop(ds);

    // 1. Corrupt covered rix.dat -> online verify_integrity() catches precheck mismatch
    let d_rix = tempfile::tempdir().unwrap();
    for ent in std::fs::read_dir(dir.path()).unwrap().flatten() {
        if ent.file_type().unwrap().is_file() {
            std::fs::copy(ent.path(), d_rix.path().join(ent.file_name())).unwrap();
        }
    }
    {
        let ds_rix =
            DiskDataset::open_with_options(d_rix.path(), 194, DiskOptions::default()).unwrap();
        flip_file_byte(&d_rix.path().join("rix.dat"), 8, 0xFF);
        assert!(matches!(
            ds_rix.verify_integrity(),
            Err(StorageError::Corruption(_))
        ));
    }

    // 2. Truncate nodes.dat to 0 bytes -> verify_integrity() fails closed on page-count check
    let ds_trunc = DiskDataset::open_with_options(dir.path(), 194, DiskOptions::default()).unwrap();
    OpenOptions::new()
        .write(true)
        .open(dir.path().join("nodes.dat"))
        .unwrap()
        .set_len(0)
        .unwrap();
    assert!(matches!(
        ds_trunc.verify_integrity(),
        Err(StorageError::Corruption(_))
    ));
}
