//! Issue `#192` (`RENA-STORE-I192-02`)：RDF 1.2 冷热分层引擎（`RTT v1` + `RRX v1`）、
//! 运行期 `tt_hot` 微冻结、尾扫显式 `HashCollision`、篡改回退、`tt_freeze_lock` 并发安全与只读零写删测试。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_rdf::triple_term::TripleTerm;
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, DiskOptions, Graph, StorageError, WriteTx};
use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const REIFIES_IRI: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies";

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn tt_term(s: Term, p: &str, o: Term) -> Term {
    Term::Triple(Arc::new(TripleTerm::new(s, nn(p), o)))
}

fn opts_rdf12(tt_threshold: usize, cache_bytes: usize) -> DiskOptions {
    DiskOptions {
        enable_ifa: false,
        cold_tier_enabled: true,
        cold_read_mode: ColdReadMode::Paged,
        cold_freeze_threshold: 0,
        dict_freeze_threshold: 0,
        rdf12_freeze_threshold: tt_threshold,
        rdf12_cache_max_bytes: cache_bytes,
        ..DiskOptions::default()
    }
}

fn files_with(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .collect();
    v.sort();
    v
}

fn dir_snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    for ent in std::fs::read_dir(dir).unwrap() {
        let ent = ent.unwrap();
        let p = ent.path();
        if p.is_file() {
            let mut f = std::fs::File::open(&p).unwrap();
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).unwrap();
            out.insert(ent.file_name().to_string_lossy().into_owned(), buf);
        }
    }
    out
}

#[test]
fn tt_runtime_minor_freeze_and_checkpoint_rtt_rrx_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let cache_cap = 32 * 1024;
    let ds = DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(32, cache_cap)).unwrap();

    let mut expected_quads = HashSet::new();
    let mut expected_reifiers: Vec<(Term, Vec<Term>)> = Vec::new();

    for batch in 0..4u64 {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..45u64 {
            let id = batch * 45 + i;
            let inner = tt_term(
                Term::NamedNode(nn(&format!("urn:tt:s:{id}"))),
                "urn:tt:p",
                Term::NamedNode(nn(&format!("urn:tt:o:{id}"))),
            );
            let outer = if id % 5 == 0 {
                tt_term(
                    inner.clone(),
                    "urn:tt:meta",
                    Term::NamedNode(nn(&format!("urn:tt:m:{id}"))),
                )
            } else {
                inner.clone()
            };
            let q = Quad::triple(
                Term::NamedNode(nn(&format!("urn:host:{id}"))),
                nn("urn:p:has"),
                outer.clone(),
            );
            tx.insert(&q).unwrap();
            expected_quads.insert(q);
            if id % 4 == 0 {
                let r = nn(&format!("urn:reifier:{id}"));
                let rq = Quad::triple(Term::NamedNode(r.clone()), nn(REIFIES_IRI), outer.clone());
                tx.insert(&rq).unwrap();
                expected_quads.insert(rq);
                expected_reifiers.push((outer, vec![Term::NamedNode(r)]));
            }
        }
        tx.commit().unwrap();
    }

    let stats_pre = ds.node_memory_stats().unwrap();
    assert!(
        stats_pre.tt_cold_mounted && !files_with(dir.path(), "cold_tt_e", ".rtt").is_empty(),
        "运行期微冻结须落盘 cold_tt_e*.rtt: {stats_pre:?}"
    );
    assert!(
        stats_pre.tt_hot_entries < 180,
        "微冻结须收紧 tt_hot 常驻条目"
    );

    ds.checkpoint().unwrap();
    assert_eq!(files_with(dir.path(), "cold_tt_c", ".rtt").len(), 1);
    assert_eq!(files_with(dir.path(), "cold_rix_c", ".rrx").len(), 1);
    assert!(files_with(dir.path(), "cold_tt_e", ".rtt").is_empty());
    drop(ds);

    let reopened =
        DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(32, cache_cap)).unwrap();
    let stats_post = reopened.node_memory_stats().unwrap();
    assert!(stats_post.tt_cold_mounted);
    assert_eq!(
        stats_post.tt_hot_entries, 0,
        "checkpoint 重启后 tt_hot 应为 0"
    );
    assert_eq!(
        reopened
            .default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect::<HashSet<_>>(),
        expected_quads
    );
    for (tt, exp_r) in &expected_reifiers {
        assert_eq!(reopened.reifier_lookup(tt).unwrap(), *exp_r);
    }
    let stats_after_q = reopened.node_memory_stats().unwrap();
    assert!(stats_after_q.tt_cache_bytes <= stats_after_q.tt_cache_cap_bytes);
}

#[test]
fn reopen_tt_tail_scan_and_non_masked_hash_collision() {
    let dir = tempfile::tempdir().unwrap();
    let ds =
        DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024)).unwrap();
    let t1 = tt_term(
        Term::NamedNode(nn("urn:hc:s1")),
        "urn:hc:p",
        Term::NamedNode(nn("urn:hc:o1")),
    );
    let r1 = nn("urn:hc:r1");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(r1.clone()),
            nn(REIFIES_IRI),
            t1.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // checkpoint 之后继续追加新 triple term（位于 .rtt covered_len 之后）
    let t2 = tt_term(
        Term::NamedNode(nn("urn:hc:s2")),
        "urn:hc:p",
        Term::NamedNode(nn("urn:hc:o2")),
    );
    let r2 = nn("urn:hc:r2");
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&Quad::triple(
            Term::NamedNode(r2.clone()),
            nn(REIFIES_IRI),
            t2.clone(),
        ))
        .unwrap();
        tx.commit().unwrap();
    }
    drop(ds);

    // 未造假碰撞前先重开验证 tail scan 补齐有效
    {
        let reopened =
            DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024))
                .unwrap();
        assert_eq!(
            reopened.reifier_lookup(&t1).unwrap(),
            vec![Term::NamedNode(r1)]
        );
        assert_eq!(
            reopened.reifier_lookup(&t2).unwrap(),
            vec![Term::NamedNode(r2)]
        );
    }

    // 读取 tt.dat 首个 76B 合法帧（已冻结进 .rtt），同 tt_hash 篡改 s_hash 并重算合法帧 CRC32 追加至 tt.dat 尾扫段
    let tt_path = dir.path().join("tt.dat");
    let raw = std::fs::read(&tt_path).unwrap();
    assert!(raw.len() >= 152, "应至少含 t1 与 t2 两帧 (76B*2)");
    let mut coll_frame: [u8; 76] = raw[0..76].try_into().unwrap();
    coll_frame[20] ^= 0x01; // 修改 TtRecord::s_hash，保持 coll_frame[4..20] tt_hash 与冷 .rtt 中 t1 一致
    let new_crc = crc32fast::hash(&coll_frame[4..76]);
    coll_frame[0..4].copy_from_slice(&new_crc.to_le_bytes());
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&tt_path)
            .unwrap();
        f.write_all(&coll_frame).unwrap();
        f.sync_all().unwrap();
    }

    assert!(
        matches!(
            DiskDataset::open_readonly(dir.path(), 192),
            Err(StorageError::HashCollision)
        ),
        "open_readonly 遇到 tt.dat 尾扫同 hash 异记录时必须显式返回 HashCollision"
    );
    assert!(
        matches!(
            DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024)),
            Err(StorageError::HashCollision)
        ),
        "读写打开遇到 tt.dat 尾扫 HashCollision 绝不可被回退机制静默掩盖"
    );
}

#[test]
fn rtt_rrx_tamper_fallback_and_open_readonly_zero_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let ds =
        DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024)).unwrap();
    let mut expected_quads = HashSet::new();
    let mut pairs = Vec::new();
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..24u64 {
            let t = tt_term(
                Term::NamedNode(nn(&format!("urn:f:s:{i}"))),
                "urn:f:p",
                Term::NamedNode(nn(&format!("urn:f:o:{i}"))),
            );
            let r = nn(&format!("urn:f:r:{i}"));
            let q = Quad::triple(Term::NamedNode(r.clone()), nn(REIFIES_IRI), t.clone());
            tx.insert(&q).unwrap();
            expected_quads.insert(q);
            pairs.push((t, vec![Term::NamedNode(r)]));
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();
    drop(ds);

    let rtts = files_with(dir.path(), "cold_tt_c", ".rtt");
    let rrxs = files_with(dir.path(), "cold_rix_c", ".rrx");
    assert_eq!(rtts.len(), 1);
    assert_eq!(rrxs.len(), 1);

    let mut saved_pair = Vec::new();
    for path in [&rtts[0], &rrxs[0]] {
        saved_pair.push((path.clone(), std::fs::read(path).unwrap()));
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        let len = f.metadata().unwrap().len();
        f.seek(SeekFrom::Start(len - 4)).unwrap();
        let mut b = [0u8; 1];
        f.read_exact(&mut b).unwrap();
        b[0] ^= 0xFF;
        f.seek(SeekFrom::Start(len - 4)).unwrap();
        f.write_all(&b).unwrap();
        f.sync_all().unwrap();
    }

    let snap_ro = dir_snapshot(dir.path());
    assert!(
        matches!(
            DiskDataset::open_readonly(dir.path(), 192),
            Err(StorageError::Corruption(_))
        ),
        "v8 下损坏 .rtt/.rrx 时 open_readonly 必须 Fail-Closed 拒绝且零写删"
    );
    assert_eq!(
        dir_snapshot(dir.path()),
        snap_ro,
        "open_readonly 遇损坏 .rtt/.rrx 必须零写删"
    );
    assert!(
        matches!(
            DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024)),
            Err(StorageError::Corruption(_))
        ),
        "v8 下损坏 .rtt/.rrx 时 open 必须 Fail-Closed 拒绝"
    );

    for (path, orig) in &saved_pair {
        std::fs::write(path, orig).unwrap();
    }
    let rw =
        DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(250_000, 64 * 1024)).unwrap();
    assert_eq!(
        rw.default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect::<HashSet<_>>(),
        expected_quads
    );
    for (t, exp) in &pairs {
        assert_eq!(rw.reifier_lookup(t).unwrap(), *exp);
    }
}

#[test]
fn tt_freeze_lock_concurrent_writer_freeze_checkpoint_stress() {
    let dir = tempfile::tempdir().unwrap();
    let ds = Arc::new(
        DiskDataset::open_with_options(dir.path(), 192, opts_rdf12(24, 32 * 1024)).unwrap(),
    );
    let done = Arc::new(AtomicBool::new(false));

    let ds_c = Arc::clone(&ds);
    let done_c = Arc::clone(&done);
    let h_ckpt = std::thread::spawn(move || {
        while !done_c.load(Ordering::Relaxed) {
            ds_c.checkpoint().unwrap();
            std::thread::sleep(Duration::from_millis(12));
        }
    });

    let ds_r = Arc::clone(&ds);
    let done_r = Arc::clone(&done);
    let h_read = std::thread::spawn(move || {
        let probe = tt_term(
            Term::NamedNode(nn("urn:cc:s:0")),
            "urn:cc:p",
            Term::NamedNode(nn("urn:cc:o:0")),
        );
        while !done_r.load(Ordering::Relaxed) {
            let _ = ds_r.reifier_lookup(&probe).unwrap();
            let _ = ds_r
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .count();
        }
    });

    let mut expected = HashSet::new();
    for i in 0..96u64 {
        let t = tt_term(
            Term::NamedNode(nn(&format!("urn:cc:s:{i}"))),
            "urn:cc:p",
            Term::NamedNode(nn(&format!("urn:cc:o:{i}"))),
        );
        let q = Quad::triple(
            Term::NamedNode(nn(&format!("urn:cc:r:{i}"))),
            nn(REIFIES_IRI),
            t,
        );
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&q).unwrap();
        tx.commit().unwrap();
        expected.insert(q);
    }

    done.store(true, Ordering::Relaxed);
    h_ckpt.join().unwrap();
    h_read.join().unwrap();
    ds.checkpoint().unwrap();
    assert_eq!(
        ds.default_graph()
            .unwrap()
            .quads(None, None, None)
            .collect::<HashSet<_>>(),
        expected
    );
}
