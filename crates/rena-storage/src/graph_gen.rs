//! 伴生逐图世代文件 `graph_gen.dat`（影子写 + CRC32 校验，零改动 `v6` `graphs.dat` / `SUPER_FMT_VERSION`）。

use crate::error::StorageError;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

const GRAPH_GEN_FILE: &str = "graph_gen.dat";
const GRAPH_GEN_TMP_FILE: &str = "graph_gen.dat.tmp";
const GRAPH_GEN_MAGIC: &[u8; 8] = b"RNGG\x01\x00\x00\x00";
const MAX_GRAPH_GEN_ENTRIES: usize = 10_000_000;

/// 清理上次崩溃残留的 `graph_gen.dat.tmp`
pub(crate) fn cleanup_tmp(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(GRAPH_GEN_TMP_FILE));
}

/// 在 `checkpoint_locked` 期间原子影子写 `graph_gen.dat`（按 `g_id` 升序 + CRC32）
pub(crate) fn write_shadow(
    dir: &Path,
    ckpt_txid: u64,
    gens: &im::OrdMap<u64, u64>,
) -> Result<(), StorageError> {
    let tmp_path = dir.join(GRAPH_GEN_TMP_FILE);
    let final_path = dir.join(GRAPH_GEN_FILE);

    let count = gens.len() as u64;
    let mut payload = Vec::with_capacity(24 + gens.len() * 16 + 4);
    payload.extend_from_slice(GRAPH_GEN_MAGIC);
    payload.extend_from_slice(&ckpt_txid.to_le_bytes());
    payload.extend_from_slice(&count.to_le_bytes());
    for (&g_id, &gen_txid) in gens {
        payload.extend_from_slice(&g_id.to_le_bytes());
        payload.extend_from_slice(&gen_txid.to_le_bytes());
    }
    let crc = crc32fast::hash(&payload);
    payload.extend_from_slice(&crc.to_le_bytes());

    let mut tmp = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&tmp_path)?;
    tmp.write_all(&payload)?;
    tmp.sync_all()?;
    drop(tmp);

    std::fs::rename(&tmp_path, &final_path)?;
    Ok(())
}

/// 冷启动读取 `graph_gen.dat`；仅当魔数、CRC32 通过且 `ckpt_txid == expected_ckpt_txid` 时返回精确基线映射
pub(crate) fn try_load_matching(
    dir: &Path,
    expected_ckpt_txid: u64,
) -> Option<im::OrdMap<u64, u64>> {
    let path = dir.join(GRAPH_GEN_FILE);
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    if buf.len() < 28 {
        return None;
    }
    let (body, crc_bytes) = buf.split_at(buf.len() - 4);
    let stored_crc = u32::from_le_bytes(crc_bytes.try_into().ok()?);
    if crc32fast::hash(body) != stored_crc {
        return None;
    }
    if &body[..8] != GRAPH_GEN_MAGIC {
        return None;
    }
    let ckpt_txid = u64::from_le_bytes(body[8..16].try_into().ok()?);
    if ckpt_txid != expected_ckpt_txid {
        return None;
    }
    let count = u64::from_le_bytes(body[16..24].try_into().ok()?) as usize;
    if count > MAX_GRAPH_GEN_ENTRIES || body.len() != 24 + count * 16 {
        return None;
    }
    let mut map = im::OrdMap::new();
    for i in 0..count {
        let base = 24 + i * 16;
        let g_id = u64::from_le_bytes(body[base..base + 8].try_into().ok()?);
        let gen_txid = u64::from_le_bytes(body[base + 8..base + 16].try_into().ok()?);
        map.insert(g_id, gen_txid);
    }
    Some(map)
}
