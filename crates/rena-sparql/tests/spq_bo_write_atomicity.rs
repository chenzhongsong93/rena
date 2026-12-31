//! 批 BO（Debt #74 清偿，写原子性）行为锁：SPQ-243~245。
//!
//! 复评发现 1 复刻：并发 UPDATE 同主体读改写（DELETE+INSERT
//! OPTIONAL WHERE 形态的 wordCount upsert）——旧「WHERE 物化在事务外」
//! 两步形态下，两并发写者基于同一过期快照物化编辑，后提交者 DELETE 落空
//! → 属性双值（ch002690 双值实证）。修复 = `write_quads_validated`（物化
//! 时记录 committed_version，begin_write 持写门后复核——不一致则持门
//! 重物化，语义对齐 Jena 事务串行化）。锁形态：并发对拍终态单值。

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::parser::parse_update;
use rena_sparql::update::execute_update;
use rena_storage::{Dataset, MemoryDataset, WriteTx};

const G: &str = "urn:tq:test";
const P: &str = "PREFIX novel: <https://novelos.dev/ns/>\n";

fn nn(iri: &str) -> NamedNode {
    NamedNode(iri.to_string())
}

fn quad(s: &str, p: &str, o: &str) -> Quad {
    Quad {
        s: Term::NamedNode(nn(&format!("https://novelos.dev/ent/{s}"))),
        p: nn(&format!("https://novelos.dev/ns/{p}")),
        o: Term::Literal(Literal {
            lexical: o.to_string(),
            datatype: None,
            lang: None,
            dir: None,
        }),
        g: Some(nn(G)),
    }
}

/// 种子：1 chapter + 初始 wordCount
fn seeded() -> MemoryDataset {
    let ds = MemoryDataset::new(1);
    let mut tx = ds.begin_write().expect("tx");
    tx.insert(&quad("ch000001", "chapterId", "ch000001"))
        .unwrap();
    tx.insert(&quad("ch000001", "wordCount", "2000")).unwrap();
    tx.commit().unwrap();
    ds
}

/// 复评复刻形态：wordCount upsert（DELETE 落空窗口即双值病）
fn upsert(wc: u32) -> String {
    format!(
        "{P}DELETE {{ GRAPH <{G}> {{ ?c novel:wordCount ?old }} }} \
         INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount {wc} }} }} \
         WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"ch000001\" . \
         OPTIONAL {{ ?c novel:wordCount ?old }} }} }}"
    )
}

fn word_count_values(ds: &MemoryDataset) -> Vec<String> {
    let q = format!(
        "{P}SELECT ?v FROM <{G}> WHERE {{ ?c novel:chapterId \"ch000001\" ; novel:wordCount ?v }}"
    );
    let ast = rena_sparql::parser::parse_query(&q).expect("parse");
    let alg = rena_sparql::algebra::translate(&ast).expect("translate");
    let mut out: Vec<String> = match rena_sparql::exec::execute_query(ds, &alg).expect("exec") {
        rena_sparql::exec::QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                b.get("v")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        other => format!("{other:?}"),
                    })
                    .unwrap_or_default()
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    };
    out.sort();
    out
}

// 覆盖:测试设计批 BO 段 SPQ-243（并发同主体 upsert 终态单值——8 线程 ×
// 25 次 wordCount upsert；旧形态稳定产出双值，修复后恒单值）
#[test]
fn spq243_concurrent_upsert_single_value() {
    let ds = seeded();
    let ds_ref = &ds;
    std::thread::scope(|s| {
        for t in 0..8u32 {
            s.spawn(move || {
                for i in 0..25u32 {
                    let wc = 2000 + t * 100 + i;
                    let upd = parse_update(&upsert(wc)).expect("parse");
                    execute_update(ds_ref, &upd).expect("update");
                }
            });
        }
    });
    let values = word_count_values(&ds);
    assert_eq!(
        values.len(),
        1,
        "并发 upsert 终态 wordCount 应恰一值（Debt #74 双值病复现面）：{values:?}"
    );
}

// 覆盖:测试设计批 BO 段 SPQ-244（串行 upsert 语义零退化——单线程
// 反复 upsert 值正确跟随最后一次）
#[test]
fn spq244_sequential_upsert_value_follows_last() {
    let ds = seeded();
    for wc in [3000u32, 4000, 5000] {
        let upd = parse_update(&upsert(wc)).unwrap();
        execute_update(&ds, &upd).unwrap();
    }
    assert_eq!(word_count_values(&ds), vec!["5000".to_string()]);
}

// 覆盖:测试设计批 BO 段 SPQ-245（写门互斥——并发 begin_write 单写者；
// committed_version 随提交单调 +1）
#[test]
fn spq245_write_gate_and_version_monotonic() {
    let ds = seeded();
    let v0 = ds.committed_version().expect("MemoryDataset 有版本观测");
    let ds_ref = &ds;
    std::thread::scope(|s| {
        for _ in 0..4u32 {
            s.spawn(move || {
                for i in 0..10u32 {
                    let upd = parse_update(&upsert(6000 + i)).unwrap();
                    execute_update(ds_ref, &upd).unwrap();
                }
            });
        }
    });
    let v1 = ds.committed_version().unwrap();
    assert_eq!(v1 - v0, 40, "40 次 upsert 应推进 40 版（每次 commit +1）");
    assert_eq!(word_count_values(&ds).len(), 1, "终态单值");
}

// 覆盖:测试设计批 BO·续 SPQ-248（跨主体并发写——4 线程各 100 次不同
// chapter upsert，终态每主体恰一值且值为该线程最后一次——无丢失更新）
#[test]
fn spq248_disjoint_subjects_no_lost_update() {
    let ds = seeded();
    // 三章种子
    {
        let mut tx = ds.begin_write().unwrap();
        for ch in ["ch000002", "ch000003", "ch000004"] {
            tx.insert(&quad(ch, "chapterId", ch)).unwrap();
            tx.insert(&quad(ch, "wordCount", "1000")).unwrap();
        }
        tx.commit().unwrap();
    }
    let ds_ref = &ds;
    std::thread::scope(|s| {
        for t in 0..4u32 {
            let ch = ["ch000001", "ch000002", "ch000003", "ch000004"][t as usize];
            s.spawn(move || {
                for i in 0..100u32 {
                    let upd_str = format!(
                        "{P}DELETE {{ GRAPH <{G}> {{ ?c novel:wordCount ?old }} }} \
                         INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount {} }} }} \
                         WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"{ch}\" . \
                         OPTIONAL {{ ?c novel:wordCount ?old }} }} }}",
                        7000 + t * 100 + i
                    );
                    let upd = parse_update(&upd_str).unwrap();
                    execute_update(ds_ref, &upd).unwrap();
                }
            });
        }
    });
    let q = format!(
        "{P}SELECT ?c (COUNT(?v) AS ?n) FROM <{G}> WHERE {{ ?c novel:chapterId ?id ; novel:wordCount ?v }} GROUP BY ?c"
    );
    let ast = rena_sparql::parser::parse_query(&q).unwrap();
    let alg = rena_sparql::algebra::translate(&ast).unwrap();
    match rena_sparql::exec::execute_query(&ds, &alg).unwrap() {
        rena_sparql::exec::QueryResult::Select(rows) => {
            assert_eq!(rows.len(), 4, "四章各应有 wordCount 值组");
            for row in &rows {
                let n = row
                    .get("n")
                    .and_then(|t| match t {
                        Term::Literal(l) => l.lexical.parse::<u32>().ok(),
                        _ => None,
                    })
                    .unwrap_or(0);
                assert_eq!(n, 1, "每主体恰一值（无丢失更新/无双值）");
            }
        }
        _ => panic!("期望 Select"),
    }
}

// 覆盖:测试设计批 BO·续 SPQ-249（读写并发不变量——写者 upsert 期间读者
// 反复查询，任何时刻观察到的 wordCount 恒单值——commit 原子性可见面）
#[test]
fn spq249_reader_never_sees_intermediate_state() {
    let ds = seeded();
    let ds_ref = &ds;
    std::thread::scope(|s| {
        s.spawn(move || {
            for i in 0..200u32 {
                let upd = parse_update(&upsert(8000 + i)).unwrap();
                execute_update(ds_ref, &upd).unwrap();
            }
        });
        s.spawn(move || {
            for _ in 0..200u32 {
                let q = format!(
                    "{P}SELECT ?v FROM <{G}> WHERE {{ ?c novel:chapterId \"ch000001\" ; novel:wordCount ?v }}"
                );
                let ast = rena_sparql::parser::parse_query(&q).unwrap();
                let alg = rena_sparql::algebra::translate(&ast).unwrap();
                match rena_sparql::exec::execute_query(ds_ref, &alg).unwrap() {
                    rena_sparql::exec::QueryResult::Select(rows) => {
                        assert!(
                            rows.len() <= 1,
                            "读者任何时刻不应见到中间态（双值/零值之外的状态）：{rows:?}"
                        );
                    }
                    _ => panic!("期望 Select"),
                }
            }
        });
    });
    assert_eq!(word_count_values(&ds).len(), 1, "终态单值");
}

fn disk_word_count_values(ds: &rena_storage::DiskDataset, ch: &str) -> Vec<String> {
    let q = format!(
        "{P}SELECT ?v FROM <{G}> WHERE {{ ?c novel:chapterId \"{ch}\" ; novel:wordCount ?v }}"
    );
    let ast = rena_sparql::parser::parse_query(&q).expect("parse");
    let alg = rena_sparql::algebra::translate(&ast).expect("translate");
    let mut out: Vec<String> = match rena_sparql::exec::execute_query(ds, &alg).expect("exec") {
        rena_sparql::exec::QueryResult::Select(rows) => rows
            .iter()
            .map(|b| {
                b.get("v")
                    .map(|t| match t {
                        Term::Literal(l) => l.lexical.clone(),
                        other => format!("{other:?}"),
                    })
                    .unwrap_or_default()
            })
            .collect(),
        _ => panic!("期望 Select 结果"),
    };
    out.sort();
    out
}

// 覆盖: Issue #150 (`RENA-STORE-08`) Debt #74 DiskDataset 真实落盘热点同主体并发 upsert
#[test]
fn spq150_disk_concurrent_same_subject_upsert_single_value() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(rena_storage::DiskDataset::open(dir.path(), 1501).unwrap());
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("ch000001", "chapterId", "ch000001"))
            .unwrap();
        tx.insert(&quad("ch000001", "wordCount", "2000")).unwrap();
        tx.commit().unwrap();
    }
    let reader_stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(9));
    std::thread::scope(|s| {
        let reader_handle = {
            let ds = std::sync::Arc::clone(&ds);
            let barrier = std::sync::Arc::clone(&barrier);
            let stop = std::sync::Arc::clone(&reader_stop);
            s.spawn(move || {
                barrier.wait();
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let vals = disk_word_count_values(ds.as_ref(), "ch000001");
                    assert!(
                        vals.len() <= 1,
                        "DiskDataset 并发热点 upsert 读者绝不可见双值中间态: {vals:?}"
                    );
                }
            })
        };
        let writer_handles: Vec<_> = (0..8u32)
            .map(|t| {
                let ds = std::sync::Arc::clone(&ds);
                let barrier = std::sync::Arc::clone(&barrier);
                s.spawn(move || {
                    barrier.wait();
                    for i in 0..25u32 {
                        let wc = 2000 + t * 100 + i;
                        let upd = parse_update(&upsert(wc)).expect("parse");
                        execute_update(ds.as_ref(), &upd).expect("update");
                    }
                })
            })
            .collect();
        for h in writer_handles {
            h.join().unwrap();
        }
        reader_stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader_handle.join().unwrap();
    });
    let vals = disk_word_count_values(ds.as_ref(), "ch000001");
    assert_eq!(
        vals.len(),
        1,
        "DiskDataset 热点同主体 8×25 并发 upsert 终态须恰一值（防 Debt #74 双值回归）: {vals:?}"
    );
    drop(ds);
    let reopened = rena_storage::DiskDataset::open(dir.path(), 1501).unwrap();
    let recovered = disk_word_count_values(&reopened, "ch000001");
    assert_eq!(recovered, vals, "冷重开后终态单值须与重启前一致");
}

// 覆盖: Issue #150 (`RENA-STORE-08`) DiskDataset 不相交多主体并发 upsert（无丢失更新、触发组提交合批）
#[test]
fn spq150_disk_disjoint_subjects_no_lost_update_and_coalesced() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(rena_storage::DiskDataset::open(dir.path(), 1502).unwrap());
    let chapters: Vec<String> = (1..=8).map(|i| format!("ch{i:06}")).collect();
    {
        let mut tx = ds.begin_write().unwrap();
        for ch in &chapters {
            tx.insert(&quad(ch, "chapterId", ch)).unwrap();
            tx.insert(&quad(ch, "wordCount", "1000")).unwrap();
        }
        tx.commit().unwrap();
    }
    let syncs_before = ds.wal_sync_count();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    std::thread::scope(|s| {
        for (t, ch) in chapters.iter().enumerate() {
            let ds = std::sync::Arc::clone(&ds);
            let barrier = std::sync::Arc::clone(&barrier);
            let ch = ch.clone();
            s.spawn(move || {
                barrier.wait();
                for i in 0..30u32 {
                    let wc = 5000 + (t as u32) * 1000 + i;
                    let upd_str = format!(
                        "{P}DELETE {{ GRAPH <{G}> {{ ?c novel:wordCount ?old }} }} \
                         INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount {wc} }} }} \
                         WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"{ch}\" . \
                         OPTIONAL {{ ?c novel:wordCount ?old }} }} }}"
                    );
                    let upd = parse_update(&upd_str).unwrap();
                    execute_update(ds.as_ref(), &upd).unwrap();
                }
            });
        }
    });
    let sync_delta = ds.wal_sync_count() - syncs_before;
    assert!(
        sync_delta < 240,
        "8 线程不相交多主体 240 次更新应触发组提交合批（实际 sync_delta={sync_delta}）"
    );
    for (t, ch) in chapters.iter().enumerate() {
        let expected = format!("{}", 5000 + (t as u32) * 1000 + 29);
        let vals = disk_word_count_values(ds.as_ref(), ch);
        assert_eq!(vals, vec![expected], "{ch} 终态须为该线程末值且无双值");
    }
}

// 覆盖: Issue #150 (`RENA-STORE-08`) Phantom OPTIONAL / NOT EXISTS / 未入典词项冲突必检负测
#[test]
fn spq150_disk_phantom_optional_and_not_exists_conflict_detected() {
    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(rena_storage::DiskDataset::open(dir.path(), 1503).unwrap());
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("ch000001", "chapterId", "ch000001"))
            .unwrap();
        tx.commit().unwrap();
    }
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    std::thread::scope(|s| {
        for t in 0..8u32 {
            let ds = std::sync::Arc::clone(&ds);
            let barrier = std::sync::Arc::clone(&barrier);
            s.spawn(move || {
                barrier.wait();
                let guard_upd = format!(
                    "{P}INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount {} }} }} \
                     WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"ch000001\" . \
                     FILTER NOT EXISTS {{ ?c novel:wordCount ?any }} }} }}",
                    9000 + t
                );
                let upd = parse_update(&guard_upd).unwrap();
                execute_update(ds.as_ref(), &upd).unwrap();
            });
        }
    });
    let vals = disk_word_count_values(ds.as_ref(), "ch000001");
    assert_eq!(
        vals.len(),
        1,
        "8 线程并发 FILTER NOT EXISTS 初始化写入只允许 1 笔生效（Phantom 必检）: {vals:?}"
    );
}

// 覆盖: Issue #150 (`RENA-STORE-08`) 显式 expected_version (If-Match) 严格核验 staging_version 不绕过
#[test]
fn spq150_disk_explicit_expected_version_still_conflicts() {
    use rena_sparql::update_atomic::{
        execute_update_atomic, AtomicUpdateError, AtomicUpdateLimits,
    };

    let dir = tempfile::tempdir().unwrap();
    let ds = std::sync::Arc::new(rena_storage::DiskDataset::open(dir.path(), 1504).unwrap());
    {
        let mut tx = ds.begin_write().unwrap();
        tx.insert(&quad("ch000001", "chapterId", "ch000001"))
            .unwrap();
        tx.insert(&quad("ch000002", "chapterId", "ch000002"))
            .unwrap();
        tx.commit().unwrap();
    }
    let v0 = ds.committed_version().unwrap();
    let upd_ch2 = parse_update(&format!(
        "{P}INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount 1111 }} }} \
         WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"ch000002\" }} }}"
    ))
    .unwrap();
    execute_update(ds.as_ref(), &upd_ch2).unwrap();

    let upd_ch1 = parse_update(&format!(
        "{P}INSERT {{ GRAPH <{G}> {{ ?c novel:wordCount 2222 }} }} \
         WHERE {{ GRAPH <{G}> {{ ?c novel:chapterId \"ch000001\" }} }}"
    ))
    .unwrap();
    let res = execute_update_atomic::<
        _,
        fn(&rena_sparql::update_atomic::OverlayGraph<'_, _>) -> Result<(), ()>,
        (),
    >(
        ds.as_ref(),
        &upd_ch1,
        Some(v0),
        AtomicUpdateLimits::default(),
        None,
        &mut |_, _, _| Ok(()),
    );
    assert!(
        matches!(res, Err(AtomicUpdateError::VersionConflict { expected, .. }) if expected == v0),
        "显式 If-Match expected_version 即使针对不相交主体也绝不可绕过: {res:?}"
    );
}
