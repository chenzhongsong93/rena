//! Issue `#154` 端到端 SPARQL -> DiskDataset -> DiskGraph -> ColdSection 全链路 Fail-Closed 回归

use rena_rdf::term::{Literal, NamedNode, Quad, Term};
use rena_sparql::algebra;
use rena_sparql::exec::{
    compile_select_ask_plan, execute_query_with_config, open_compiled_select_stream, ExecConfig,
};
use rena_sparql::parser::parse_query;
use rena_storage::cold::format::{read_and_validate_rcic_meta, SectionKind};
use rena_storage::cold::region::ColdRegion;
use rena_storage::cold::ColdReadMode;
use rena_storage::{Dataset, DiskDataset, WriteTx};
use std::path::PathBuf;

fn nn(iri: &str) -> NamedNode {
    NamedNode::new(iri)
}

fn int_lit(v: i64) -> Term {
    Term::Literal(Literal {
        lexical: v.to_string(),
        datatype: Some(nn("http://www.w3.org/2001/XMLSchema#integer")),
        lang: None,
        dir: None,
    })
}

fn find_checkpoint_rci(dir: &std::path::Path) -> PathBuf {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("cold_ix_c") && n.ends_with(".rci"))
        })
        .expect("checkpoint .rci file must exist")
}

#[test]
fn sparql_cold_block_corruption_fails_closed_across_all_query_paths() {
    let dir = tempfile::tempdir().unwrap();
    {
        let ds = DiskDataset::open(dir.path(), 154).unwrap();
        let mut tx = ds.begin_write().unwrap();
        for i in 0..80i64 {
            let s = Term::NamedNode(nn(&format!("urn:s:{i}")));
            assert!(tx
                .insert(&Quad::triple(
                    s.clone(),
                    nn("urn:p:type"),
                    Term::NamedNode(nn("urn:Item"))
                ))
                .unwrap());
            assert!(tx
                .insert(&Quad::triple(s.clone(), nn("urn:p:val"), int_lit(i)))
                .unwrap());
            if i % 2 == 0 {
                assert!(tx
                    .insert(&Quad::triple(
                        s.clone(),
                        nn("urn:p:opt"),
                        Term::NamedNode(nn(&format!("urn:opt:{i}"))),
                    ))
                    .unwrap());
            }
            assert!(tx
                .insert(&Quad {
                    g: Some(nn("urn:g:named")),
                    s,
                    p: nn("urn:p:gval"),
                    o: Term::NamedNode(nn(&format!("urn:go:{i}"))),
                })
                .unwrap());
        }
        tx.commit().unwrap();
        ds.checkpoint().unwrap();
    }

    // 破坏 POS/OSP/GPOS/GOSP 所有冷压缩块载荷字节（保持 SPO/GSPO 完好以顺利完成 open_internal），
    // 确保 COUNT(*)/FILTER 区间下推/OPTIONAL/点查反查/命名图查询全部上抛 Err 绝不静默返回空结果
    let rci = find_checkpoint_rci(dir.path());
    let reg = ColdRegion::open(&rci, ColdReadMode::InMemory, 0).unwrap();
    let meta = read_and_validate_rcic_meta(&reg).unwrap();
    drop(reg);

    let mut bytes = std::fs::read(&rci).unwrap();
    for kind in [
        SectionKind::Pos,
        SectionKind::Osp,
        SectionKind::Gpos,
        SectionKind::Gosp,
    ] {
        let sec = &meta.sections[kind as usize];
        let is_rec32 = (kind as u8) >= 3;
        let esz = kind.entry_size();
        let off_field = if is_rec32 { 32 } else { 24 };
        for blk in 0..sec.block_count {
            let dir_ent = sec.dir_off as usize + (blk as usize) * esz;
            let byte_off = u64::from_le_bytes(
                bytes[dir_ent + off_field..dir_ent + off_field + 8]
                    .try_into()
                    .unwrap(),
            ) as usize;
            bytes[byte_off + 1] ^= 0x5A;
        }
    }
    std::fs::write(&rci, &bytes).unwrap();

    let ds = DiskDataset::open(dir.path(), 154).unwrap();
    assert_eq!(ds.cold_memory_stats().default_cold_run_count, 1);

    let queries = [
        // 1. COUNT(*) 按谓语路径走 POS
        "SELECT (COUNT(*) AS ?c) WHERE { ?s <urn:p:type> <urn:Item> }",
        // 2. FILTER 区间下推走 POS PredObjectRangeCursor
        "SELECT ?s WHERE { ?s <urn:p:val> ?v . FILTER(?v >= 10 && ?v <= 50) }",
        // 3. ORDER BY + LIMIT 走 OrderBy 内联有序扫描
        "SELECT ?s ?v WHERE { ?s <urn:p:val> ?v } ORDER BY ?v LIMIT 5",
        // 4. FILTER 区间下推 + ORDER BY + LIMIT
        "SELECT ?s ?v WHERE { ?s <urn:p:val> ?v . FILTER(?v >= 10 && ?v <= 50) } ORDER BY ?v LIMIT 5",
        // 5. 聚合 MIN 内联快路径
        "SELECT (MIN(?v) AS ?mv) WHERE { ?s <urn:p:val> ?v }",
        // 6. OPTIONAL 范围右探查 + 点查右探查
        "SELECT ?s ?v WHERE { ?s <urn:p:type> <urn:Item> . OPTIONAL { ?s <urn:p:val> ?v . FILTER(?v >= 10) } }",
        "SELECT ?s ?y WHERE { ?s <urn:p:type> <urn:Item> . OPTIONAL { ?s <urn:p:opt> ?y } }",
        // 7. 点查/反查走 POS & OSP（含多模式连接探针）
        "ASK { ?s <urn:p:opt> <urn:opt:10> }",
        "ASK { ?s ?p <urn:opt:10> }",
        "SELECT ?s ?t WHERE { ?s <urn:p:opt> <urn:opt:10> . ?s <urn:p:type> ?t }",
        // 8. 命名图谓语扫描走 GPOS
        "SELECT ?s WHERE { GRAPH <urn:g:named> { ?s <urn:p:gval> ?o } }",
    ];

    let cfg = ExecConfig::default();
    for sparql in queries {
        let parsed = parse_query(sparql).unwrap();
        let alg = algebra::translate(&parsed).unwrap();
        let res = execute_query_with_config(&ds, &alg, &cfg);
        assert!(
            res.is_err(),
            "corrupted cold section must fail closed for materialized query `{sparql}`, got {res:?}"
        );

        if let Some(plan) = compile_select_ask_plan(&parsed, &cfg).unwrap() {
            if !plan.is_ask {
                let g = ds.default_graph().unwrap();
                let stream_res = open_compiled_select_stream(g, &plan, &cfg).and_then(|mut s| {
                    let mut buf = Vec::new();
                    while s.next_decoded_row(&mut buf)? {}
                    Ok(())
                });
                assert!(
                    stream_res.is_err(),
                    "corrupted cold section must fail closed for streaming query `{sparql}`, got {stream_res:?}"
                );
            }
        }
    }
}
