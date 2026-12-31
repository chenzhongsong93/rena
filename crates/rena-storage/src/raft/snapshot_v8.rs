//! `#194` `v8` 动态集群快照打包（`RFN8`）、`RSNI v2` 安装清单编码与安装后旧文件收敛清理

use super::read_verified_page_slice;
#[cfg(not(feature = "raft"))]
use super::write_synced_file;
#[cfg(feature = "raft")]
use super::{write_synced_file, SNAP_MANIFEST_MAGIC};
use crate::error::StorageError;
use crate::node::dict_cold::format::compute_salt_fingerprint;
use crate::page::PAGE_SIZE;
use crate::v8::manifest::{
    graphs_cow_file_name, manifest_file_name, parse_checkpoint_segment_name,
    read_and_verify_manifest, SegmentKind, V8Manifest,
};
use crate::v8::{SuperblockV8, SUPER_FMT_VERSION_V8};
use rena_rdf::encoded::tenant_salt;
use std::collections::HashSet;
use std::path::Path;
#[cfg(feature = "raft")]
use std::path::PathBuf;

pub(super) const SNAPSHOT_V8_MAGIC: &[u8; 4] = b"RFN8";
#[cfg(feature = "raft")]
pub(super) const SNAP_MANIFEST_VERSION_V2: u32 = 2;

const RETIRED_V7_AND_TRANSIENT: [&str; 12] = [
    "spo.dat",
    "pos.dat",
    "osp.dat",
    "gspo.dat",
    "gosp.dat",
    "ifa_out.dat",
    "ifa_in.dat",
    "edge_page.dat",
    "vertex_offset.dat",
    "graphs.dat",
    "ckpt.intent",
    "ckpt.intent.tmp",
];

/// 严格单段 ASCII 白名单：禁 `/`、`\`、`..`、NUL、`.tmp`、退役 9 文件与运行期 `e*` 段
pub(super) fn validate_v8_snap_file_name(name: &str) -> Result<(), StorageError> {
    if name.is_empty()
        || !name.is_ascii()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
        || name.ends_with(".tmp")
    {
        return Err(StorageError::Corruption(format!(
            "RFN8 非法快照文件名（路径遍历/非 ASCII）：{name:?}"
        )));
    }
    if matches!(
        name,
        "superblock.dat" | "nodes.dat" | "str_store.dat" | "tt.dat" | "rix.dat"
    ) {
        return Ok(());
    }
    if let Some(stem) = name
        .strip_prefix("manifest_c")
        .and_then(|s| s.strip_suffix(".rmf"))
    {
        if let Some((g, seq)) = stem.split_once('_') {
            if !g.is_empty()
                && !seq.is_empty()
                && g.bytes().all(|b| b.is_ascii_digit())
                && seq.bytes().all(|b| b.is_ascii_digit())
                && g.parse::<u64>().is_ok()
                && seq.parse::<u64>().is_ok()
            {
                return Ok(());
            }
        }
    }
    if let Some(g) = name
        .strip_prefix("graphs_c")
        .and_then(|s| s.strip_suffix(".dat"))
    {
        if !g.is_empty() && g.bytes().all(|b| b.is_ascii_digit()) && g.parse::<u64>().is_ok() {
            return Ok(());
        }
    }
    for kind in [
        SegmentKind::ColdIx,
        SegmentKind::ColdDel,
        SegmentKind::ColdDict,
        SegmentKind::ColdTt,
        SegmentKind::ColdRix,
        SegmentKind::ColdDense,
    ] {
        if parse_checkpoint_segment_name(kind, name).is_some() {
            return Ok(());
        }
    }
    Err(StorageError::Corruption(format!(
        "RFN8 拒绝白名单外文件：{name:?}"
    )))
}

fn decode_active_v8_superblock_slice(bytes: &[u8]) -> Result<Option<SuperblockV8>, StorageError> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(PAGE_SIZE) {
        return Ok(None);
    }
    let pc = (bytes.len() / PAGE_SIZE).min(2) as u64;
    let mut best: Option<SuperblockV8> = None;
    let mut saw_v8 = false;
    for pid in 0..pc {
        let Ok(body) = read_verified_page_slice(bytes, pid, "superblock.dat") else {
            continue;
        };
        if &body[..4] != b"RENA" {
            return Ok(None);
        }
        let fmt = u32::from_le_bytes(body[4..8].try_into().unwrap());
        if fmt == SUPER_FMT_VERSION_V8 {
            saw_v8 = true;
            let sb = SuperblockV8::decode(body)?;
            if best.is_none_or(|b| sb.generation > b.generation) {
                best = Some(sb);
            }
        }
    }
    if saw_v8 && best.is_none() {
        return Err(StorageError::Corruption(
            "RFN8 superblock 无有效 v8 槽位".into(),
        ));
    }
    Ok(best)
}

pub(super) fn detect_v8_superblock_in_dir(
    dir: &Path,
) -> Result<Option<SuperblockV8>, StorageError> {
    let sb_path = dir.join("superblock.dat");
    if !sb_path.exists() {
        return Ok(None);
    }
    let bytes = std::fs::read(&sb_path)?;
    decode_active_v8_superblock_slice(&bytes)
}

pub(super) fn pack_v8_snapshot_dir(dir: &Path, sb: &SuperblockV8) -> Result<Vec<u8>, StorageError> {
    let salt_fp = compute_salt_fingerprint(&tenant_salt(sb.tenant));
    let salt_fp_lo = u64::from_le_bytes(salt_fp[0..8].try_into().unwrap());
    let manifest = read_and_verify_manifest(dir, sb, salt_fp_lo)?;

    let mut names: Vec<String> = Vec::with_capacity(8 + manifest.entries.len());
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_unique = |n: String| -> Result<(), StorageError> {
        validate_v8_snap_file_name(&n)?;
        if !seen.insert(n.clone()) {
            return Err(StorageError::Corruption(format!("RFN8 打包重复文件 {n}")));
        }
        names.push(n);
        Ok(())
    };

    push_unique("nodes.dat".to_string())?;
    push_unique("str_store.dat".to_string())?;
    if dir.join("tt.dat").exists() {
        push_unique("tt.dat".to_string())?;
    }
    if dir.join("rix.dat").exists() {
        push_unique("rix.dat".to_string())?;
    }
    push_unique(graphs_cow_file_name(manifest.manifest_gen))?;
    for entry in &manifest.entries {
        push_unique(entry.file_name.clone())?;
    }
    push_unique(manifest_file_name(
        manifest.manifest_gen,
        manifest.manifest_seq,
    ))?;
    // superblock.dat 严格排在最后
    push_unique("superblock.dat".to_string())?;

    let mut buf = Vec::new();
    buf.extend_from_slice(SNAPSHOT_V8_MAGIC);
    buf.extend_from_slice(&(names.len() as u32).to_le_bytes());
    for name in &names {
        let bytes = std::fs::read(dir.join(name))
            .map_err(|e| StorageError::Corruption(format!("RFN8 打包缺文件 {name}: {e}")))?;
        let nb = name.as_bytes();
        let nlen = u16::try_from(nb.len())
            .map_err(|_| StorageError::Corruption("RFN8 文件名超 u16".into()))?;
        buf.extend_from_slice(&nlen.to_le_bytes());
        buf.extend_from_slice(nb);
        buf.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
        buf.extend_from_slice(&bytes);
        buf.extend_from_slice(&crc32fast::hash(&bytes).to_le_bytes());
    }
    let total = crc32fast::hash(&buf);
    buf.extend_from_slice(&total.to_le_bytes());
    Ok(buf)
}

pub(super) fn parse_v8_snapshot_stream(data: &[u8]) -> Result<Vec<(String, &[u8])>, StorageError> {
    if data.len() < 12 || &data[..4] != SNAPSHOT_V8_MAGIC {
        return Err(StorageError::Corruption("RFN8 快照流魔数或长度非法".into()));
    }
    let body_end = data.len() - 4;
    let total = u32::from_le_bytes(data[body_end..].try_into().unwrap());
    if crc32fast::hash(&data[..body_end]) != total {
        return Err(StorageError::Corruption("RFN8 快照流总 CRC 失配".into()));
    }
    let file_count = u32::from_le_bytes(data[4..8].try_into().unwrap()) as usize;
    if !(4..=256).contains(&file_count) {
        return Err(StorageError::Corruption(format!(
            "RFN8 文件数 {file_count} 超安全范围"
        )));
    }
    let mut pos = 8usize;
    let mut parsed = Vec::with_capacity(file_count);
    let mut seen = HashSet::new();
    for _ in 0..file_count {
        let len_end = pos
            .checked_add(2)
            .ok_or_else(|| StorageError::Corruption("RFN8 偏移溢出".into()))?;
        if len_end > body_end {
            return Err(StorageError::Corruption("RFN8 截断（文件名长）".into()));
        }
        let name_len = u16::from_le_bytes(data[pos..len_end].try_into().unwrap()) as usize;
        pos = len_end;
        let hdr_end = pos
            .checked_add(name_len)
            .and_then(|n| n.checked_add(8))
            .ok_or_else(|| StorageError::Corruption("RFN8 文件头偏移溢出".into()))?;
        if hdr_end > body_end {
            return Err(StorageError::Corruption("RFN8 截断（文件头）".into()));
        }
        let name = std::str::from_utf8(&data[pos..pos + name_len])
            .map_err(|_| StorageError::Corruption("RFN8 文件名非法 UTF-8".into()))?;
        validate_v8_snap_file_name(name)?;
        if !seen.insert(name.to_string()) {
            return Err(StorageError::Corruption(format!("RFN8 重复文件 {name}")));
        }
        pos += name_len;
        let file_len = usize::try_from(u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap()))
            .map_err(|_| StorageError::Corruption("RFN8 文件长度溢出".into()))?;
        pos += 8;
        let file_end = pos
            .checked_add(file_len)
            .and_then(|n| n.checked_add(4))
            .ok_or_else(|| StorageError::Corruption("RFN8 文件体偏移溢出".into()))?;
        if file_end > body_end {
            return Err(StorageError::Corruption("RFN8 截断（文件体）".into()));
        }
        let body = &data[pos..pos + file_len];
        pos += file_len;
        let crc = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        pos += 4;
        if crc32fast::hash(body) != crc {
            return Err(StorageError::Corruption(format!(
                "RFN8 文件 {name} CRC 失配"
            )));
        }
        parsed.push((name.to_string(), body));
    }
    if pos != body_end || parsed.len() != file_count {
        return Err(StorageError::Corruption("RFN8 含未消费尾字节".into()));
    }
    if parsed.last().map(|(n, _)| n.as_str()) != Some("superblock.dat") {
        return Err(StorageError::Corruption(
            "RFN8 违反 superblock.dat 末位约束".into(),
        ));
    }
    validate_v8_stream_cross_links(&parsed)?;
    Ok(parsed)
}

fn find_stream_file<'a>(parsed: &'a [(String, &'a [u8])], name: &str) -> Option<&'a [u8]> {
    parsed.iter().find(|(n, _)| n == name).map(|(_, b)| *b)
}

fn validate_v8_stream_cross_links<'a>(
    parsed: &'a [(String, &'a [u8])],
) -> Result<(), StorageError> {
    let sb_bytes = find_stream_file(parsed, "superblock.dat")
        .ok_or_else(|| StorageError::Corruption("RFN8 缺 superblock.dat".into()))?;
    let sb = decode_active_v8_superblock_slice(sb_bytes)?
        .ok_or_else(|| StorageError::Corruption("RFN8 superblock 非 v8".into()))?;
    let _ = find_stream_file(parsed, "nodes.dat")
        .ok_or_else(|| StorageError::Corruption("RFN8 缺 nodes.dat".into()))?;
    let str_bytes = find_stream_file(parsed, "str_store.dat")
        .ok_or_else(|| StorageError::Corruption("RFN8 缺 str_store.dat".into()))?;

    let mf_name = manifest_file_name(sb.manifest_gen, sb.manifest_seq);
    let mf_bytes = find_stream_file(parsed, &mf_name)
        .ok_or_else(|| StorageError::Corruption(format!("RFN8 缺活跃 {mf_name}")))?;
    if crc32fast::hash(mf_bytes) != sb.manifest_crc32 {
        return Err(StorageError::Corruption(
            "RFN8 manifest CRC 与超块失配".into(),
        ));
    }
    let mf = V8Manifest::decode(mf_bytes)?;
    let salt_fp = compute_salt_fingerprint(&tenant_salt(sb.tenant));
    let salt_fp_lo = u64::from_le_bytes(salt_fp[0..8].try_into().unwrap());
    if mf.tenant != sb.tenant
        || mf.manifest_gen != sb.manifest_gen
        || mf.manifest_seq != sb.manifest_seq
        || mf.salt_fp_lo != salt_fp_lo
    {
        return Err(StorageError::Corruption(
            "RFN8 manifest 与超块/租户盐失配".into(),
        ));
    }
    if (str_bytes.len() as u64) < mf.covered_str_len {
        return Err(StorageError::Corruption("RFN8 str_store 长度不足".into()));
    }

    let graphs_name = graphs_cow_file_name(mf.manifest_gen);
    let gr_bytes = find_stream_file(parsed, &graphs_name)
        .ok_or_else(|| StorageError::Corruption(format!("RFN8 缺 {graphs_name}")))?;
    if gr_bytes.len() != (mf.graphs_page_count as usize) * PAGE_SIZE
        || crc32fast::hash(gr_bytes) != mf.graphs_crc32
    {
        return Err(StorageError::Corruption(
            "RFN8 CoW graphs 长度或 CRC 失配".into(),
        ));
    }

    let mut expected_set: HashSet<&str> = HashSet::from([
        "superblock.dat",
        "nodes.dat",
        "str_store.dat",
        mf_name.as_str(),
        graphs_name.as_str(),
    ]);
    for entry in &mf.entries {
        let seg = find_stream_file(parsed, &entry.file_name).ok_or_else(|| {
            StorageError::Corruption(format!("RFN8 缺 MANIFEST 段 {}", entry.file_name))
        })?;
        let hdr_len = entry.kind.hdr_crc_len();
        if (seg.len() as u64) != entry.file_bytes || seg.len() < hdr_len + 24 {
            return Err(StorageError::Corruption(format!(
                "RFN8 段 {} 长度不符",
                entry.file_name
            )));
        }
        let hcrc = crc32fast::hash(&seg[..hdr_len]);
        let fcrc = crc32fast::hash(&seg[seg.len() - 24..]);
        if hcrc != entry.hdr_crc32 || fcrc != entry.ftr_crc32 {
            return Err(StorageError::Corruption(format!(
                "RFN8 段 {} 头/尾 CRC 与 MANIFEST 失配",
                entry.file_name
            )));
        }
        expected_set.insert(entry.file_name.as_str());
    }
    for (name, _) in parsed {
        if matches!(name.as_str(), "tt.dat" | "rix.dat") {
            continue;
        }
        if !expected_set.contains(name.as_str()) {
            return Err(StorageError::Corruption(format!(
                "RFN8 含 MANIFEST 未登记文件 {name}"
            )));
        }
    }
    Ok(())
}

#[cfg(feature = "raft")]
pub(super) fn encode_manifest_v2(
    tenant: u32,
    snap_index: u64,
    snap_term: u64,
    hs: &raft::prelude::HardState,
    raft_dir: &Path,
    file_names: &[String],
) -> Result<Vec<u8>, StorageError> {
    let raft_str = raft_dir
        .to_str()
        .ok_or_else(|| StorageError::Corruption("raft_dir 非合法 UTF-8".into()))?;
    let rb = raft_str.as_bytes();
    let rb_len = u32::try_from(rb.len())
        .map_err(|_| StorageError::Corruption("raft_dir 路径过长".into()))?;
    let mut buf = Vec::with_capacity(60 + rb.len() + file_names.len() * 32 + 4);
    buf.extend_from_slice(SNAP_MANIFEST_MAGIC);
    buf.extend_from_slice(&SNAP_MANIFEST_VERSION_V2.to_le_bytes());
    buf.extend_from_slice(&tenant.to_le_bytes());
    buf.extend_from_slice(&snap_index.to_le_bytes());
    buf.extend_from_slice(&snap_term.to_le_bytes());
    buf.extend_from_slice(&hs.term.to_le_bytes());
    buf.extend_from_slice(&hs.vote.to_le_bytes());
    buf.extend_from_slice(&hs.commit.to_le_bytes());
    buf.extend_from_slice(&(file_names.len() as u32).to_le_bytes());
    buf.extend_from_slice(&rb_len.to_le_bytes());
    buf.extend_from_slice(rb);
    for name in file_names {
        validate_v8_snap_file_name(name)?;
        let nb = name.as_bytes();
        let nlen = u16::try_from(nb.len())
            .map_err(|_| StorageError::Corruption("RSNI v2 文件名超 u16".into()))?;
        buf.extend_from_slice(&nlen.to_le_bytes());
        buf.extend_from_slice(nb);
    }
    let crc = crc32fast::hash(&buf);
    buf.extend_from_slice(&crc.to_le_bytes());
    Ok(buf)
}

#[cfg(feature = "raft")]
pub(super) fn decode_manifest_v2_tail(
    bytes: &[u8],
    body_start: usize,
    crc_off: usize,
    file_count: usize,
) -> Result<(PathBuf, Vec<String>), StorageError> {
    if body_start + 60 > crc_off {
        return Err(StorageError::Corruption("RSNI v2 长度截断".into()));
    }
    let rb_len = u32::from_le_bytes(bytes[56..60].try_into().unwrap()) as usize;
    let mut pos = 60usize
        .checked_add(rb_len)
        .ok_or_else(|| StorageError::Corruption("RSNI v2 路径溢出".into()))?;
    if pos > crc_off {
        return Err(StorageError::Corruption("RSNI v2 raft_dir 越界".into()));
    }
    let raft_str = std::str::from_utf8(&bytes[60..pos])
        .map_err(|_| StorageError::Corruption("RSNI v2 raft_dir 非法 UTF-8".into()))?;
    let mut names = Vec::with_capacity(file_count.min(256));
    for _ in 0..file_count {
        if pos + 2 > crc_off {
            return Err(StorageError::Corruption("RSNI v2 文件名长越界".into()));
        }
        let nlen = u16::from_le_bytes(bytes[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        if pos + nlen > crc_off {
            return Err(StorageError::Corruption("RSNI v2 文件名越界".into()));
        }
        let name = std::str::from_utf8(&bytes[pos..pos + nlen])
            .map_err(|_| StorageError::Corruption("RSNI v2 文件名非法 UTF-8".into()))?;
        validate_v8_snap_file_name(name)?;
        names.push(name.to_string());
        pos += nlen;
    }
    if pos != crc_off {
        return Err(StorageError::Corruption("RSNI v2 含未消费尾字节".into()));
    }
    if names.last().map(String::as_str) != Some("superblock.dat") {
        return Err(StorageError::Corruption(
            "RSNI v2 末位须为 superblock.dat".into(),
        ));
    }
    Ok((PathBuf::from(raft_str), names))
}

/// 快照安装/恢复完成 Stage 4 后，清理退役 `v7` 文件、`.tmp` 与不在活跃 `RFN8` 清单中的陈旧 `v8` 文件
pub(super) fn cleanup_post_install_v8(dataset_dir: &Path, keep_names: &[String]) {
    let keep: HashSet<&str> = keep_names.iter().map(String::as_str).collect();
    for legacy in RETIRED_V7_AND_TRANSIENT {
        if !keep.contains(legacy) {
            let _ = std::fs::remove_file(dataset_dir.join(legacy));
        }
    }
    let Ok(rd) = std::fs::read_dir(dataset_dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if keep.contains(name)
            || matches!(
                name,
                "wal.log"
                    | "superblock.dat"
                    | "nodes.dat"
                    | "str_store.dat"
                    | "tt.dat"
                    | "rix.dat"
                    | "rena-dataset.json"
                    | super::SNAP_MANIFEST_FILE
                    | super::WAL_SNAP_TMP
            )
        {
            continue;
        }
        let is_v8_or_tmp = name.ends_with(".tmp")
            || (name.starts_with("manifest_c") && name.ends_with(".rmf"))
            || (name.starts_with("graphs_c") && name.ends_with(".dat"))
            || name.ends_with(".rci")
            || name.ends_with(".rcd")
            || name.ends_with(".rdi")
            || name.ends_with(".rtt")
            || name.ends_with(".rrx")
            || name.ends_with(".rds");
        if is_v8_or_tmp {
            let _ = std::fs::remove_file(&p);
        }
    }
}

pub(super) fn install_v8_snapshot_dir(
    dir: &Path,
    parsed: &[(String, &[u8])],
) -> Result<(), StorageError> {
    let keep_names: Vec<String> = parsed.iter().map(|(n, _)| n.clone()).collect();
    for (name, body) in parsed {
        let tmp = dir.join(format!("{name}.tmp"));
        write_synced_file(&tmp, body)?;
        std::fs::rename(&tmp, dir.join(name))?;
    }
    cleanup_post_install_v8(dir, &keep_names);
    super::sync_dir(dir)?;
    Ok(())
}

#[cfg(all(test, feature = "raft"))]
mod tests {
    use super::*;
    use crate::dataset::{Dataset, Graph, WriteTx};
    use crate::disk::DiskDataset;
    use rena_rdf::term::{NamedNode, Term};
    use rena_rdf::Quad;

    #[test]
    fn rsni_v2_crash_recovery_completes_install_and_cleans_stale_files() {
        let src = tempfile::tempdir().unwrap();
        let ds = DiskDataset::open(src.path(), 194).unwrap();
        {
            let mut tx = ds.begin_write().unwrap();
            tx.insert(&Quad::triple(
                Term::NamedNode(NamedNode::new("urn:rec:s")),
                NamedNode::new("urn:rec:p"),
                Term::NamedNode(NamedNode::new("urn:rec:o")),
            ))
            .unwrap();
            tx.commit().unwrap();
        }
        ds.checkpoint().unwrap();
        drop(ds);

        let snap = super::super::pack_snapshot_dir(src.path()).unwrap();
        let parsed = parse_v8_snapshot_stream(&snap).unwrap();
        let names: Vec<String> = parsed.iter().map(|(n, _)| n.clone()).collect();

        let dst = tempfile::tempdir().unwrap();
        let stage_dir = dst.path().join(super::super::SNAP_STAGE_DIR);
        let raft_dir = dst.path().join(crate::raft::RAFT_DIR);
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::create_dir_all(&raft_dir).unwrap();
        for (name, body) in &parsed {
            write_synced_file(&stage_dir.join(name), body).unwrap();
        }
        std::fs::write(dst.path().join("spo.dat"), b"stale-v7").unwrap();
        std::fs::write(dst.path().join("cold_ix_c88_88.rci"), b"stale-v8").unwrap();
        write_synced_file(&dst.path().join(super::super::WAL_SNAP_TMP), &[]).unwrap();
        let raft_tmp = raft_dir.join(super::super::RAFT_LOG_SNAP_TMP);
        write_synced_file(
            &raft_tmp,
            &crate::raft::log_store::encode_trunc_record((3, 50)),
        )
        .unwrap();
        let hs = raft::prelude::HardState::default();
        let mf_bytes = encode_manifest_v2(194, 50, 3, &hs, &raft_dir, &names).unwrap();
        write_synced_file(
            &dst.path().join(super::super::SNAP_MANIFEST_FILE),
            &mf_bytes,
        )
        .unwrap();

        assert!(super::super::recover_pending_snapshot_install(dst.path()).unwrap());
        assert!(!dst.path().join(super::super::SNAP_MANIFEST_FILE).exists());
        assert!(!stage_dir.exists());
        assert!(!dst.path().join("spo.dat").exists());
        assert!(!dst.path().join("cold_ix_c88_88.rci").exists());
        let reopened = DiskDataset::open(dst.path(), 194).unwrap();
        assert_eq!(
            reopened
                .default_graph()
                .unwrap()
                .quads(None, None, None)
                .count(),
            1
        );
    }
}
