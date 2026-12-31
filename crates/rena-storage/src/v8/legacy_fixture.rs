//! `#194` 跨世代真实 `v4..=v7` 目录与 Raft 增量测试夹具构造器（仅供迁移/只读测试消费）

use crate::error::StorageError;
use crate::index::graph::GraphIndexes;
use crate::index::triple::TripleIndex;
use crate::index::DEFAULT_GRAPH;
use crate::node::dict_cold::DictColdOptions;
use crate::node::{NodeCacheOptions, NodeStore};
use crate::page::PageStore;
use crate::wal::{Wal, WalOp};
use rena_rdf::dict::{is_dict_term_id, term_id_ordinal};
use rena_rdf::encoded::{frame_text, tenant_salt, EncodedTerm};
use rena_rdf::term::{NamedNode, Quad, Term};
use std::path::Path;

fn term_text(t: &Term) -> String {
    match t {
        Term::NamedNode(nn) => nn.0.clone(),
        Term::BlankNode(b) => b.clone(),
        _ => frame_text(t),
    }
}

fn encode_into_legacy_nodes(
    nodes: &NodeStore,
    t: &Term,
    salt: &rena_rdf::encoded::TenantSalt,
    inline_scalars: bool,
    dict_ops: &mut Vec<WalOp>,
) -> Result<u64, StorageError> {
    if let Some(id) = nodes.try_lookup(t)? {
        return Ok(id);
    }
    let id = nodes.encode_term(t)?;
    if is_dict_term_id(id) {
        let enc = EncodedTerm::encode_for_format(t, salt, inline_scalars)?;
        let text = enc.str_key().map(|_| term_text(t));
        dict_ops.push(WalOp::DictEntry {
            id,
            encoded: enc.to_bytes(),
            text,
        });
    }
    Ok(id)
}

/// 在 `dir` 内构造真实 `v4..=v7` 磁盘数据目录（`56B NODE v1`、9 个 `PageStore` 文件、`graphs.dat` 与 64B/72B 超块）
#[allow(clippy::too_many_arguments)]
pub fn write_legacy_dir_for_tests(
    dir: &Path,
    tenant: u32,
    fmt: u32,
    last_ckpt: u64,
    alloc_floor: u64,
    quads: &[Quad],
    empty_graphs: &[NamedNode],
    inventory_complete: bool,
) -> Result<(), StorageError> {
    if !matches!(fmt, 4..=7) {
        return Err(StorageError::Corruption(format!(
            "legacy fixture fmt 仅支持 4..=7，实得 {fmt}"
        )));
    }
    std::fs::create_dir_all(dir)?;
    let salt = tenant_salt(tenant);
    let legacy_v4 = fmt == 4;
    let inline_scalars = fmt >= 7;
    let nodes = NodeStore::open_legacy_rw_for_tests(dir, salt, legacy_v4, inline_scalars)?;
    let mut def_ix = TripleIndex::default();
    let mut nam_ix = GraphIndexes::default();
    let mut named_reg = im::OrdSet::new();
    let mut dummy_ops = Vec::new();

    for gn in empty_graphs {
        let gid = encode_into_legacy_nodes(
            &nodes,
            &Term::NamedNode(gn.clone()),
            &salt,
            inline_scalars,
            &mut dummy_ops,
        )?;
        named_reg.insert(gid);
    }
    for q in quads {
        let g = match &q.g {
            Some(gn) => {
                let gid = encode_into_legacy_nodes(
                    &nodes,
                    &Term::NamedNode(gn.clone()),
                    &salt,
                    inline_scalars,
                    &mut dummy_ops,
                )?;
                named_reg.insert(gid);
                gid
            }
            None => DEFAULT_GRAPH,
        };
        let s = encode_into_legacy_nodes(&nodes, &q.s, &salt, inline_scalars, &mut dummy_ops)?;
        let p_id = encode_into_legacy_nodes(
            &nodes,
            &Term::NamedNode(q.p.clone()),
            &salt,
            inline_scalars,
            &mut dummy_ops,
        )?;
        let o = encode_into_legacy_nodes(&nodes, &q.o, &salt, inline_scalars, &mut dummy_ops)?;
        if g == DEFAULT_GRAPH {
            def_ix.try_insert(s, term_id_ordinal(p_id), o)?;
        } else {
            nam_ix.try_insert(g, s, term_id_ordinal(p_id), o)?;
        }
    }
    nodes.flush()?;

    let spo = PageStore::create_or_open(&dir.join("spo.dat"))?;
    let pos = PageStore::create_or_open(&dir.join("pos.dat"))?;
    let osp = PageStore::create_or_open(&dir.join("osp.dat"))?;
    let gspo = PageStore::create_or_open(&dir.join("gspo.dat"))?;
    let gosp = PageStore::create_or_open(&dir.join("gosp.dat"))?;
    let c0 = def_ix.write_spo_pages(&spo)?;
    let c1 = def_ix.write_pos_pages(&pos)?;
    let c2 = def_ix.write_osp_pages(&osp)?;
    let c3 = nam_ix.write_gspo_pages(&gspo)?;
    let c4 = nam_ix.write_gosp_pages(&gosp)?;
    spo.sync()?;
    pos.sync()?;
    osp.sync()?;
    gspo.sync()?;
    gosp.sync()?;

    for zero_name in [
        "ifa_out.dat",
        "ifa_in.dat",
        "edge_page.dat",
        "vertex_offset.dat",
    ] {
        let p = PageStore::create_or_open(&dir.join(zero_name))?;
        p.sync()?;
    }
    if fmt >= 6 {
        let gp = PageStore::create_or_open(&dir.join("graphs.dat"))?;
        crate::disk::write_registry(&gp, &named_reg, inventory_complete)?;
        gp.sync()?;
    } else {
        let _ = std::fs::remove_file(dir.join("tt.dat"));
        let _ = std::fs::remove_file(dir.join("rix.dat"));
    }

    let counts = [c0, c1, c2, c3, c4, 0, 0, 0, 0];
    let body_len = if fmt >= 7 { 72 } else { 64 };
    let mut sb_body = vec![0u8; body_len];
    sb_body[0..4].copy_from_slice(b"RENA");
    sb_body[4..8].copy_from_slice(&fmt.to_le_bytes());
    sb_body[8..16].copy_from_slice(&1u64.to_le_bytes());
    sb_body[16..20].copy_from_slice(&tenant.to_le_bytes());
    sb_body[20..28].copy_from_slice(&last_ckpt.to_le_bytes());
    for (i, c) in counts.iter().enumerate() {
        sb_body[28 + i * 4..32 + i * 4].copy_from_slice(&c.to_le_bytes());
    }
    if fmt >= 7 {
        sb_body[64..72].copy_from_slice(&alloc_floor.to_le_bytes());
    }
    let sb = PageStore::create_or_open(&dir.join("superblock.dat"))?;
    sb.write_page(0, &sb_body)?;
    sb.write_page(1, &sb_body)?;
    sb.sync()?;

    let (wal, _, _) = Wal::open(&dir.join("wal.log"))?;
    wal.sync()?;
    Ok(())
}

/// 基于现有 `v6/v7` 目录克隆的词典上下文导出连号 `WalOp` 批次（零写入 `src_dir`，供 `raft.log` 增量重放测试用）
pub fn export_legacy_raft_ops_for_tests(
    src_dir: &Path,
    stage_dir: &Path,
    tenant: u32,
    fmt: u32,
    batches: &[&[Quad]],
) -> Result<Vec<Vec<WalOp>>, StorageError> {
    std::fs::create_dir_all(stage_dir)?;
    for ent in std::fs::read_dir(src_dir)?.flatten() {
        let p = ent.path();
        if p.is_file() {
            std::fs::copy(&p, stage_dir.join(ent.file_name()))?;
        }
    }
    let salt = tenant_salt(tenant);
    let legacy_v4 = fmt == 4;
    let inline_scalars = fmt >= 7;
    let nodes = NodeStore::open_legacy_rw_for_tests(stage_dir, salt, legacy_v4, inline_scalars)?;
    let mut all_ops = Vec::with_capacity(batches.len());
    for batch in batches {
        let mut dict_ops = Vec::new();
        let mut recs = Vec::with_capacity(batch.len());
        for q in *batch {
            let g = match &q.g {
                Some(gn) => encode_into_legacy_nodes(
                    &nodes,
                    &Term::NamedNode(gn.clone()),
                    &salt,
                    inline_scalars,
                    &mut dict_ops,
                )?,
                None => DEFAULT_GRAPH,
            };
            let s = encode_into_legacy_nodes(&nodes, &q.s, &salt, inline_scalars, &mut dict_ops)?;
            let p_id = encode_into_legacy_nodes(
                &nodes,
                &Term::NamedNode(q.p.clone()),
                &salt,
                inline_scalars,
                &mut dict_ops,
            )?;
            let o = encode_into_legacy_nodes(&nodes, &q.o, &salt, inline_scalars, &mut dict_ops)?;
            recs.push((g, s, term_id_ordinal(p_id), o));
        }
        dict_ops.push(WalOp::InsertBatch(recs));
        all_ops.push(dict_ops);
    }
    let _ = DictColdOptions::default();
    let _ = NodeCacheOptions::default();
    Ok(all_ops)
}
