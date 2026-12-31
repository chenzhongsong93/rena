//! Issue `#213` (`RENA-STORE-I213-02`) 回归测试：
//! `contains_batch` 同宾语 `POS/GPOS` 路由、排序去重、热冷墓碑优先级、命名图隔离与 Fail-Closed。

use rena_rdf::term::{NamedNode, Quad, Term};
use rena_storage::cold::format::{read_and_validate_rcic_meta, SectionKind};
use rena_storage::cold::region::ColdRegion;
use rena_storage::cold::ColdReadMode;
use rena_storage::{
    Dataset, DiskDataset, DiskOptions, Graph, ResolvedGraphId, StorageError, WriteTx,
    DEFAULT_GRAPH, MORSEL_BATCH_CAP,
};
use tempfile::tempdir;

fn nn(s: &str) -> NamedNode {
    NamedNode::new(s.to_string())
}

fn iri(s: &str) -> Term {
    Term::NamedNode(nn(s))
}

fn open_cold_disk(dir: &std::path::Path) -> DiskDataset {
    DiskDataset::open_with_options(
        dir,
        213,
        DiskOptions {
            enable_ifa: false,
            cold_tier_enabled: true,
            cold_read_mode: ColdReadMode::Paged,
            cold_freeze_threshold: 256,
            ..DiskOptions::default()
        },
    )
    .unwrap()
}

fn resolve_id(g: &impl Graph, term: &Term) -> u64 {
    match g.resolve_term_id(term) {
        rena_storage::ResolvedTermId::Found(id) => id,
        _ => panic!("missing term id for {term:?}"),
    }
}

#[test]
fn contains_batch_same_object_pos_gpos_parity_with_mutations_and_duplicates() {
    let dir = tempdir().unwrap();
    let ds = open_cold_disk(dir.path());
    let p_likes = nn("urn:p:likes");
    let p_other = nn("urn:p:other");
    let g1 = nn("urn:g:1");
    let g2 = nn("urn:g:2");
    let o_hot = iri("urn:o:target");
    let o_alt = iri("urn:o:alt");

    // 写入多轮并 checkpoint，形成冷段
    {
        let mut tx = ds.begin_write().unwrap();
        for i in 0..400u32 {
            let s = iri(&format!("urn:s:{i:04}"));
            if i % 2 == 0 {
                tx.insert(&Quad::triple(s.clone(), p_likes.clone(), o_hot.clone()))
                    .unwrap();
            } else {
                tx.insert(&Quad::triple(s.clone(), p_likes.clone(), o_alt.clone()))
                    .unwrap();
            }
            if i % 3 == 0 {
                tx.insert(&Quad {
                    s: s.clone(),
                    p: p_likes.clone(),
                    o: o_hot.clone(),
                    g: Some(g1.clone()),
                })
                .unwrap();
            }
            if i % 5 == 0 {
                tx.insert(&Quad {
                    s,
                    p: p_likes.clone(),
                    o: o_hot.clone(),
                    g: Some(g2.clone()),
                })
                .unwrap();
            }
        }
        tx.insert(&Quad::triple(iri("urn:s:0001"), p_other, o_hot.clone()))
            .unwrap();
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // 第二轮写入冷段制造多冷 run：删旧偶数、插新、删后重插
    {
        let mut tx = ds.begin_write().unwrap();
        for i in (0..400u32).step_by(20) {
            tx.remove(&Quad::triple(
                iri(&format!("urn:s:{i:04}")),
                p_likes.clone(),
                o_hot.clone(),
            ))
            .unwrap();
        }
        for i in 400..700u32 {
            tx.insert(&Quad::triple(
                iri(&format!("urn:s:{i:04}")),
                p_likes.clone(),
                o_hot.clone(),
            ))
            .unwrap();
        }
        tx.commit().unwrap();
    }
    ds.checkpoint().unwrap();

    // 热层 overlay：删冷段中 2/4/6、删后重插 2、新增热 900、命名图 g1 删除 0
    {
        let mut tx = ds.begin_write().unwrap();
        for i in [2u32, 4, 6] {
            tx.remove(&Quad::triple(
                iri(&format!("urn:s:{i:04}")),
                p_likes.clone(),
                o_hot.clone(),
            ))
            .unwrap();
        }
        tx.insert(&Quad::triple(
            iri("urn:s:0002"),
            p_likes.clone(),
            o_hot.clone(),
        ))
        .unwrap();
        tx.insert(&Quad::triple(
            iri("urn:s:0900"),
            p_likes.clone(),
            o_hot.clone(),
        ))
        .unwrap();
        tx.remove(&Quad {
            s: iri("urn:s:0000"),
            p: p_likes.clone(),
            o: o_hot.clone(),
            g: Some(g1.clone()),
        })
        .unwrap();
        tx.commit().unwrap();
    }

    let g = ds.default_graph().unwrap();
    let handle = g.parallel_read_handle().unwrap();
    let p_id = resolve_id(&g, &Term::NamedNode(p_likes.clone()));
    let p_ord = (p_id & 0xFFFF_FFFF) as u32;
    let o_hot_id = resolve_id(&g, &o_hot);
    let o_alt_id = resolve_id(&g, &o_alt);
    let g1_id = match g.resolve_graph_id(Some(&g1)) {
        ResolvedGraphId::Found(id) => id,
        _ => panic!("g1 missing"),
    };
    let g2_id = match g.resolve_graph_id(Some(&g2)) {
        ResolvedGraphId::Found(id) => id,
        _ => panic!("g2 missing"),
    };

    // 乱序 + 重复键 + 热增/热删/删后重插/不存在，全部共享同一宾语 o_hot_id
    let probe_idx = [
        400u32, 4, 2, 20, 400, 6, 900, 1, 8, 2, 0, 500, 699, 6, 900, 12,
    ];
    let pairs_same_o: Vec<(u64, u64)> = probe_idx
        .iter()
        .map(|&i| (resolve_id(&g, &iri(&format!("urn:s:{i:04}"))), o_hot_id))
        .collect();

    let mut got_def = Vec::new();
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &pairs_same_o, &mut got_def)
        .unwrap();
    let exp_def: Vec<u16> = pairs_same_o
        .iter()
        .enumerate()
        .filter_map(|(idx, &(s, o))| {
            g.contains_raw_ids(DEFAULT_GRAPH, s, p_ord, o)
                .unwrap()
                .then_some(idx as u16)
        })
        .collect();
    assert_eq!(got_def, exp_def);

    // 单元素直探路径（hit 与 miss）
    let mut single = Vec::new();
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &[pairs_same_o[0]], &mut single)
        .unwrap();
    assert_eq!(single, vec![0]);
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &[pairs_same_o[1]], &mut single)
        .unwrap();
    assert!(single.is_empty());

    // 异宾语混合批次走 SPO 回退路径
    let pairs_mixed_o = vec![
        (resolve_id(&g, &iri("urn:s:0001")), o_alt_id),
        (resolve_id(&g, &iri("urn:s:0002")), o_hot_id),
        (resolve_id(&g, &iri("urn:s:0004")), o_hot_id),
        (resolve_id(&g, &iri("urn:s:0001")), o_alt_id),
    ];
    let mut got_mixed = Vec::new();
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &pairs_mixed_o, &mut got_mixed)
        .unwrap();
    assert_eq!(got_mixed, vec![0, 1, 3]);

    // 命名图 GPOS 同宾语隔离校验（g1 已删 s:0000，g2 仍含 s:0000）
    let mut got_g1 = Vec::new();
    let mut got_g2 = Vec::new();
    handle
        .contains_batch(g1_id, p_ord, &pairs_same_o, &mut got_g1)
        .unwrap();
    handle
        .contains_batch(g2_id, p_ord, &pairs_same_o, &mut got_g2)
        .unwrap();
    let exp_g1: Vec<u16> = pairs_same_o
        .iter()
        .enumerate()
        .filter_map(|(idx, &(s, o))| {
            g.contains_raw_ids(g1_id, s, p_ord, o)
                .unwrap()
                .then_some(idx as u16)
        })
        .collect();
    let exp_g2: Vec<u16> = pairs_same_o
        .iter()
        .enumerate()
        .filter_map(|(idx, &(s, o))| {
            g.contains_raw_ids(g2_id, s, p_ord, o)
                .unwrap()
                .then_some(idx as u16)
        })
        .collect();
    assert_eq!(got_g1, exp_g1);
    assert_eq!(got_g2, exp_g2);
    assert_ne!(got_g1, got_g2);

    // 空批次与满上限（MORSEL_BATCH_CAP）边界
    let mut empty_hits = vec![7u16];
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &[], &mut empty_hits)
        .unwrap();
    assert!(empty_hits.is_empty());
    let full_cap: Vec<(u64, u64)> = vec![(pairs_same_o[0].0, o_hot_id); MORSEL_BATCH_CAP];
    let mut full_hits = Vec::new();
    handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &full_cap, &mut full_hits)
        .unwrap();
    assert_eq!(full_hits.len(), MORSEL_BATCH_CAP);
    assert_eq!(full_hits[0], 0);
    assert_eq!(
        full_hits[MORSEL_BATCH_CAP - 1],
        (MORSEL_BATCH_CAP - 1) as u16
    );

    // 超出 MORSEL_BATCH_CAP 显式报 Corruption
    let over: Vec<(u64, u64)> = vec![(pairs_same_o[0].0, o_hot_id); MORSEL_BATCH_CAP + 1];
    let err = handle
        .contains_batch(DEFAULT_GRAPH, p_ord, &over, &mut got_def)
        .unwrap_err();
    assert!(matches!(err, StorageError::Corruption(_)));

    // 真实 .rci 冷块 CRC32 篡改：POS 与 GPOS 同宾语 contains_batch 必 fail-closed 返 Corruption
    let probe_pos_pair = (resolve_id(&g, &iri("urn:s:0008")), o_hot_id);
    let probe_gpos_pair = (resolve_id(&g, &iri("urn:s:0003")), o_hot_id);
    drop(handle);
    drop(g);
    drop(ds);

    let mut rci_paths: Vec<std::path::PathBuf> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("rci"))
        .collect();
    rci_paths.sort();
    assert!(!rci_paths.is_empty(), "expected at least one .rci file");
    let mut corrupted = 0usize;
    for path in &rci_paths {
        let reg = ColdRegion::open(path, ColdReadMode::Paged, 0).unwrap();
        let meta = read_and_validate_rcic_meta(&reg).unwrap();
        drop(reg);
        let mut bytes = std::fs::read(path).unwrap();
        let mut touched = false;
        for kind in [SectionKind::Pos, SectionKind::Gpos] {
            let sec = meta.sections[kind as usize];
            if sec.block_count > 0 {
                let off = sec.data_off as usize;
                bytes[off + 2] ^= 0x5A;
                touched = true;
            }
        }
        if touched {
            std::fs::write(path, &bytes).unwrap();
            corrupted += 1;
        }
    }
    assert!(corrupted > 0, "expected to corrupt Pos/Gpos cold blocks");

    let ds_bad = open_cold_disk(dir.path());
    let g_bad = ds_bad.default_graph().unwrap();
    let h_bad = g_bad.parallel_read_handle().unwrap();
    let mut crc_hits = Vec::new();
    let pos_err = h_bad
        .contains_batch(
            DEFAULT_GRAPH,
            p_ord,
            &[probe_pos_pair, probe_pos_pair],
            &mut crc_hits,
        )
        .unwrap_err();
    assert!(
        matches!(pos_err, StorageError::Corruption(_)),
        "expected POS Corruption, got {pos_err:?}"
    );
    let gpos_err = h_bad
        .contains_batch(
            g1_id,
            p_ord,
            &[probe_gpos_pair, probe_gpos_pair],
            &mut crc_hits,
        )
        .unwrap_err();
    assert!(
        matches!(gpos_err, StorageError::Corruption(_)),
        "expected GPOS Corruption, got {gpos_err:?}"
    );
}
