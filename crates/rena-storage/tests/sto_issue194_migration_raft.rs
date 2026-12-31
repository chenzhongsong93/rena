//! Issue `#194` Stage 3 TDD：`v4..=v7 -> v8` 无损迁移、只读零写、
//! `RFN8`/`RSNI v2` 白名单与旧文件清理、以及 `v8` 下 `RNBK v2` PITR 与超块 `[72..96]` 保留。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
#[cfg(feature = "raft")]
use rena_storage::backup::{backup_to_file_v2, restore_from_file};
#[cfg(feature = "raft")]
use rena_storage::disk::migrate_quiesced_v6_cluster_dir;
#[cfg(feature = "raft")]
use rena_storage::export_legacy_raft_ops_for_tests;
#[cfg(feature = "raft")]
use rena_storage::raft::codec::{encode_txn_entry, encode_txn_entry_v7, TxnEntryDecoder};
#[cfg(feature = "raft")]
use rena_storage::raft::{
    install_snapshot_atomic_with_raft_log, install_snapshot_dir, pack_snapshot_dir, RaftLogStore,
    RAFT_DIR,
};
#[cfg(feature = "raft")]
use rena_storage::wal::WalOp;
#[cfg(feature = "raft")]
use rena_storage::WriteTx;
use rena_storage::{write_legacy_dir_for_tests, Dataset, DiskDataset, Graph, StorageError};
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

#[cfg(feature = "raft")]
fn triple(s: &str, p: &str, o: &str) -> Quad {
    Quad::triple(Term::NamedNode(nn(s)), nn(p), Term::NamedNode(nn(o)))
}

fn long_quad(g: Option<&str>, s: &str, o: &str) -> Quad {
    Quad {
        g: g.map(nn),
        s: Term::NamedNode(nn(s)),
        p: nn("urn:mig:p"),
        o: Term::Literal(Literal {
            lexical: format!("{o}-{}", "x".repeat(48)),
            datatype: None,
            lang: None,
            dir: None,
        }),
    }
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for ent in std::fs::read_dir(dir).unwrap().flatten() {
        let p = ent.path();
        if p.is_file() {
            out.insert(
                ent.file_name().to_string_lossy().into_owned(),
                std::fs::read(&p).unwrap(),
            );
        }
    }
    out
}

fn all_quads(ds: &DiskDataset) -> HashSet<Quad> {
    let g = ds.default_graph().unwrap();
    let mut set: HashSet<Quad> = g.quads(None, None, None).collect();
    for gn in g.named_graphs() {
        for q in g.quads_in_graph(&gn, None, None, None) {
            set.insert(q);
        }
    }
    if g.inventory_complete() {
        let phys: HashSet<Quad> = g.physical_quads(usize::MAX).unwrap().into_iter().collect();
        assert_eq!(phys, set);
    } else {
        assert!(matches!(
            g.physical_quads(usize::MAX),
            Err(StorageError::Unsupported)
        ));
    }
    set
}

#[cfg(feature = "raft")]
fn pack_raw_rfn8(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(b"RFN8");
    buf.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (name, body) in entries {
        let nb = name.as_bytes();
        buf.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&(body.len() as u64).to_le_bytes());
        buf.extend_from_slice(body);
        buf.extend_from_slice(&crc32fast::hash(body).to_le_bytes());
    }
    buf.extend_from_slice(&crc32fast::hash(&buf).to_le_bytes());
    buf
}

#[cfg(feature = "raft")]
fn parse_raw_rfn8(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    assert_eq!(&data[..4], b"RFN8");
    let count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    let mut pos = 8usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let nlen = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        let name = std::str::from_utf8(&data[pos..pos + nlen])
            .unwrap()
            .to_string();
        pos += nlen;
        let flen = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()) as usize;
        pos += 8;
        let body = data[pos..pos + flen].to_vec();
        pos += flen + 4;
        out.push((name, body));
    }
    out
}

#[test]
fn v4_v5_v6_v7_open_readonly_and_copy_legacy_to_v8() {
    for fmt in [4u32, 5, 6, 7] {
        let src = tempfile::tempdir().unwrap();
        let mut quads = vec![long_quad(None, "urn:m:s1", "val-def")];
        let empty_graphs = if fmt >= 6 {
            quads.push(long_quad(Some("urn:m:g1"), "urn:m:s2", "val-named"));
            vec![nn("urn:m:empty")]
        } else {
            Vec::new()
        };
        let expect_complete = fmt >= 6;
        write_legacy_dir_for_tests(
            src.path(),
            194,
            fmt,
            5,
            if fmt == 7 { 5 } else { 0 },
            &quads,
            &empty_graphs,
            expect_complete,
        )
        .unwrap();

        let before = dir_snapshot(src.path());
        let ro = DiskDataset::open_readonly(src.path(), 194).unwrap();
        assert_eq!(all_quads(&ro), quads.iter().cloned().collect());
        if fmt == 7 {
            let ro7 = DiskDataset::open_legacy_v7_readonly(src.path(), 194).unwrap();
            assert_eq!(all_quads(&ro7), quads.iter().cloned().collect());
        }
        assert_eq!(
            dir_snapshot(src.path()),
            before,
            "v{fmt} 只读打开不得改写源目录"
        );

        let dst_root = tempfile::tempdir().unwrap();
        let target = dst_root.path().join(format!("migrated_v{fmt}"));
        ro.copy_legacy_to(&target).unwrap();
        assert_eq!(
            dir_snapshot(src.path()),
            before,
            "copy_legacy_to 不得改写源目录"
        );
        drop(ro);

        let ds = DiskDataset::open(&target, 194).unwrap();
        assert_eq!(ds.v8_storage_stats().unwrap().storage_format, 8);
        assert_eq!(all_quads(&ds), quads.iter().cloned().collect());
        let g = ds.default_graph().unwrap();
        assert_eq!(g.inventory_complete(), expect_complete);
        if fmt >= 6 {
            assert_eq!(g.named_graph_exists(&nn("urn:m:empty")), Some(true));
        }
        assert!(!target.join("spo.dat").exists());
        assert!(!target.join("graphs.dat").exists());
    }
}

#[cfg(feature = "raft")]
#[test]
fn migrate_quiesced_v6_and_v7_cluster_dirs_to_v8() {
    for fmt in [6u32, 7] {
        let src = tempfile::tempdir().unwrap();
        let base_q = long_quad(None, "urn:cl:base", "base-o");
        let empty_g = nn("urn:cl:empty");
        write_legacy_dir_for_tests(
            src.path(),
            194,
            fmt,
            100,
            100,
            std::slice::from_ref(&base_q),
            std::slice::from_ref(&empty_g),
            true,
        )
        .unwrap();

        let q99 = long_quad(None, "urn:cl:s99", "o99");
        let q101 = long_quad(None, "urn:cl:s101", "o101");
        let q102 = long_quad(Some("urn:cl:g_inc"), "urn:cl:s102", "o102");
        let q103 = long_quad(None, "urn:cl:s103", "o103");
        let ops_stage = tempfile::tempdir().unwrap();
        let ops = export_legacy_raft_ops_for_tests(
            src.path(),
            ops_stage.path(),
            194,
            fmt,
            &[
                std::slice::from_ref(&q99),
                std::slice::from_ref(&q101),
                std::slice::from_ref(&q102),
                std::slice::from_ref(&q103),
            ],
        )
        .unwrap();

        let raft_dir = src.path().join(RAFT_DIR);
        let store = RaftLogStore::open(&raft_dir, &[1]).unwrap();
        let enc = |idx: u64, txid: u64, op_slice: &[WalOp]| {
            let mut e = raft::prelude::Entry::default();
            e.set_term(1);
            e.set_index(idx);
            let payload = if fmt == 6 {
                encode_txn_entry(txid, op_slice).unwrap()
            } else {
                encode_txn_entry_v7(txid, op_slice).unwrap()
            };
            e.set_data(payload.into());
            let _ = TxnEntryDecoder::header(e.get_data()).unwrap();
            e
        };
        store
            .append_entries(&[
                enc(1, 99, &ops[0]),
                enc(2, 101, &ops[1]),
                enc(3, 102, &ops[2]),
                enc(4, 103, &ops[3]),
            ])
            .unwrap();
        let mut hs = raft::prelude::HardState::default();
        hs.set_term(1);
        hs.set_vote(1);
        hs.set_commit(3);
        store.save_hard_state(hs).unwrap();
        drop(store);

        let before_root = dir_snapshot(src.path());
        let before_raft = dir_snapshot(&raft_dir);
        let dst_parent = tempfile::tempdir().unwrap();
        let target = dst_parent.path().join(format!("mig_cl_v{fmt}"));
        let final_txid = migrate_quiesced_v6_cluster_dir(src.path(), &target, 194).unwrap();
        assert_eq!(final_txid, 102);
        assert_eq!(dir_snapshot(src.path()), before_root);
        assert_eq!(dir_snapshot(&raft_dir), before_raft);
        assert_eq!(
            DiskDataset::probe_storage_format_readonly(&target, 194).unwrap(),
            Some(8)
        );

        let ds = DiskDataset::open(&target, 194).unwrap();
        assert_eq!(ds.committed_txid(), 102);
        assert_eq!(ds.alloc_floor(), 102);
        assert!(!target.join("spo.dat").exists());
        assert!(!target.join("graphs.dat").exists());
        let got = all_quads(&ds);
        assert!(got.contains(&base_q));
        assert!(got.contains(&q101));
        assert!(got.contains(&q102));
        assert!(!got.contains(&q99));
        assert!(!got.contains(&q103));
        assert_eq!(
            ds.default_graph().unwrap().named_graph_exists(&empty_g),
            Some(true)
        );
    }
}

#[cfg(feature = "raft")]
#[test]
fn rfn8_whitelist_guards_and_post_install_cleanup() {
    let src = tempfile::tempdir().unwrap();
    let ds = DiskDataset::open(src.path(), 194).unwrap();
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&triple("urn:snap:s1", "urn:snap:p", "urn:snap:o1"))
            .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    let snap = pack_snapshot_dir(src.path()).unwrap();
    let parsed = parse_raw_rfn8(&snap);
    assert_eq!(
        parsed.last().map(|(n, _)| n.as_str()),
        Some("superblock.dat")
    );

    // Reject traversal, retired files, and superblock not placed last
    let bad_dir = tempfile::tempdir().unwrap();
    let mut e_trav = parsed.clone();
    e_trav.insert(0, ("../evil.rci".into(), b"x".to_vec()));
    let s_trav = pack_raw_rfn8(
        &e_trav
            .iter()
            .map(|(n, b)| (n.as_str(), b.clone()))
            .collect::<Vec<_>>(),
    );
    assert!(matches!(
        install_snapshot_dir(bad_dir.path(), &s_trav),
        Err(StorageError::Corruption(_))
    ));

    let mut e_ret = parsed.clone();
    e_ret.insert(0, ("spo.dat".into(), b"x".to_vec()));
    let s_ret = pack_raw_rfn8(
        &e_ret
            .iter()
            .map(|(n, b)| (n.as_str(), b.clone()))
            .collect::<Vec<_>>(),
    );
    assert!(matches!(
        install_snapshot_dir(bad_dir.path(), &s_ret),
        Err(StorageError::Corruption(_))
    ));

    let mut e_order = parsed.clone();
    let sb_item = e_order.pop().unwrap();
    e_order.insert(0, sb_item);
    let s_order = pack_raw_rfn8(
        &e_order
            .iter()
            .map(|(n, b)| (n.as_str(), b.clone()))
            .collect::<Vec<_>>(),
    );
    assert!(matches!(
        install_snapshot_dir(bad_dir.path(), &s_order),
        Err(StorageError::Corruption(_))
    ));

    // Pre-seed retired v7 + stale v8 files, then install RFN8 via Path A
    let dst = tempfile::tempdir().unwrap();
    let retired_or_stale = [
        "spo.dat",
        "graphs.dat",
        "vertex_offset.dat",
        "ckpt.intent",
        "cold_ix_c99_99.rci",
        "manifest_c99_99.rmf",
        "graphs_c99.dat",
    ];
    for f in retired_or_stale {
        std::fs::write(dst.path().join(f), b"stale").unwrap();
    }
    let raft_dir = dst.path().join(RAFT_DIR);
    let log_store = RaftLogStore::open(&raft_dir, &[1]).unwrap();
    install_snapshot_atomic_with_raft_log(
        dst.path(),
        &raft_dir,
        194,
        &snap,
        10,
        2,
        &[],
        None,
        Some(&log_store),
    )
    .unwrap();
    drop(log_store);

    for f in retired_or_stale {
        assert!(
            !dst.path().join(f).exists(),
            "RFN8 安装后应清理陈旧/退役文件 {f}"
        );
    }
    let ds_dst = DiskDataset::open(dst.path(), 194).unwrap();
    assert_eq!(all_quads(&ds_dst).len(), 1);
}

#[cfg(feature = "raft")]
#[test]
fn rnbk_v2_pitr_on_v8_preserves_manifest_tail_and_alloc_floor() {
    let src = tempfile::tempdir().unwrap();
    let (snap_mf_gen, snap_mf_seq) = {
        let ds = DiskDataset::open(src.path(), 1).unwrap();
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&triple("http://ex/s100", "http://ex/p", "http://ex/o100"))
            .unwrap();
        tx.commit().unwrap();
        ds.calibrate_cluster_watermark(100);
        ds.apply_cluster_txn(100, &[]).unwrap();
        ds.checkpoint().unwrap();
        let st = ds.v8_storage_stats().unwrap();
        (st.manifest_gen, st.manifest_seq)
    };

    let store = RaftLogStore::open(&src.path().join(RAFT_DIR), &[1]).unwrap();
    let ds_open = DiskDataset::open(src.path(), 1).unwrap();
    let make_ops = |q: Quad| {
        let mut tx = ds_open.begin_write().unwrap();
        tx.insert(&q).unwrap();
        let (ops, _) = tx.export_txn_ops();
        ops
    };
    let ops102 = make_ops(triple("http://ex/s102", "http://ex/p", "http://ex/o102"));
    let ops103 = make_ops(triple("http://ex/s103", "http://ex/p", "http://ex/o103"));
    let mut e102 = raft::prelude::Entry::default();
    e102.set_term(1);
    e102.set_index(1);
    e102.set_data(encode_txn_entry_v7(102, &ops102).unwrap().into());
    let mut e103 = raft::prelude::Entry::default();
    e103.set_term(1);
    e103.set_index(2);
    e103.set_data(encode_txn_entry_v7(103, &ops103).unwrap().into());
    store.append_entries(&[e102, e103]).unwrap();
    let mut hs = raft::prelude::HardState::default();
    hs.set_term(1);
    hs.set_vote(1);
    hs.set_commit(1);
    store.save_hard_state(hs).unwrap();
    drop(ds_open);
    drop(store);

    let bak = src.path().join("v8_pitr.rnbk");
    backup_to_file_v2(src.path(), &bak, true, 102, 1, 103).unwrap();

    let dst = tempfile::tempdir().unwrap();
    let info = restore_from_file(&bak, dst.path(), Some(101)).unwrap();
    assert_eq!(info.max_txid, 100);
    let ds_restored = DiskDataset::open(dst.path(), 1).unwrap();
    let st = ds_restored.v8_storage_stats().unwrap();
    assert_eq!(st.storage_format, 8);
    assert_eq!(st.manifest_gen, snap_mf_gen);
    assert_eq!(st.manifest_seq, snap_mf_seq);
    assert_eq!(ds_restored.committed_txid(), 100);
    assert_eq!(ds_restored.alloc_floor(), 103);

    let mut tx_next = ds_restored.begin_write().unwrap();
    tx_next
        .insert(&triple("http://ex/after", "http://ex/p", "http://ex/o"))
        .unwrap();
    tx_next.commit().unwrap();
    assert_eq!(ds_restored.committed_txid(), 104);
    ds_restored.checkpoint().unwrap();
}
