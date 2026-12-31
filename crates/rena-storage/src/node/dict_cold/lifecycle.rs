//! `#191` 冷词典 `RDIC v1` 生命周期管理：双摘要预检、安全冷挂载与孤儿清理

use crate::cold::lifecycle::compute_page_store_digest;
use crate::cold::ColdReadMode;
use crate::error::StorageError;
use crate::node::dict_cold::dirty_spill::{is_rdl_tmp_name, parse_runtime_rdl_name};
use crate::node::dict_cold::format::{
    compute_salt_fingerprint, FLAG_CHECKPOINT_BOUND, FLAG_INLINE_SCALARS,
};
use crate::node::dict_cold::reader::FrozenDictRun;
use crate::page::PageStore;
use rena_rdf::encoded::TenantSalt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

const STR_DIGEST_BUF_BYTES: usize = 64 * 1024;
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

pub fn checkpoint_rdi_paths(dir: &Path, super_gen: u64, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_dict_c{super_gen}_{seq}.rdi");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

pub fn runtime_rdi_paths(dir: &Path, seq: u64) -> (PathBuf, PathBuf) {
    let name = format!("cold_dict_e{seq}.rdi");
    (dir.join(format!("{name}.tmp")), dir.join(name))
}

pub fn parse_checkpoint_rdi_name(name: &str) -> Option<(u64, u64)> {
    let stem = name.strip_prefix("cold_dict_c")?.strip_suffix(".rdi")?;
    let (g, s) = stem.split_once('_')?;
    Some((g.parse().ok()?, s.parse().ok()?))
}

pub fn parse_runtime_rdi_name(name: &str) -> Option<u64> {
    let stem = name.strip_prefix("cold_dict_e")?.strip_suffix(".rdi")?;
    stem.parse().ok()
}

pub fn is_rdi_tmp_name(name: &str) -> bool {
    name.starts_with("cold_dict_") && name.ends_with(".tmp")
}

/// 用单份 64 KiB 栈缓冲流式计算 `str_store.dat[0..prefix_len]` 64-bit 双摘要 `(fnv_fold32 << 32) | crc32`；
/// `prefix_len == 0` 返回 `0`。严禁读取超过 `prefix_len` 的尾部并严禁向堆分配缓冲。
pub fn compute_str_prefix_digest(str_path: &Path, prefix_len: u64) -> Result<u64, StorageError> {
    if prefix_len == 0 {
        return Ok(0);
    }
    let mut f = File::open(str_path)?;
    let actual_len = f.metadata()?.len();
    if actual_len < prefix_len {
        return Err(StorageError::Corruption(format!(
            "str_store.dat truncated ({actual_len} < covered_str_len {prefix_len})"
        )));
    }
    let mut buf = [0u8; STR_DIGEST_BUF_BYTES];
    let mut crc_hasher = crc32fast::Hasher::new();
    let mut fnv: u64 = FNV_OFFSET_BASIS;
    let mut rem = prefix_len;
    while rem > 0 {
        let want = (rem as usize).min(STR_DIGEST_BUF_BYTES);
        let slice = &mut buf[..want];
        f.read_exact(slice)?;
        crc_hasher.update(slice);
        let mut chunks = slice.chunks_exact(8);
        for c in &mut chunks {
            let w = u64::from_le_bytes(c.try_into().unwrap());
            fnv ^= w;
            fnv = fnv.wrapping_mul(FNV_PRIME);
        }
        let tail = chunks.remainder();
        if !tail.is_empty() {
            let mut last = [0u8; 8];
            last[..tail.len()].copy_from_slice(tail);
            fnv ^= u64::from_le_bytes(last);
            fnv = fnv.wrapping_mul(FNV_PRIME);
        }
        rem -= want as u64;
    }
    let fnv_fold32 = ((fnv >> 32) ^ fnv) as u32;
    let crc32 = crc_hasher.finalize();
    Ok((u64::from(fnv_fold32) << 32) | u64::from(crc32))
}

pub fn find_checkpoint_rdi_candidates(dir: &Path, super_gen: u64) -> Vec<(u64, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
            if let Some((g, seq)) = parse_checkpoint_rdi_name(name) {
                if g == super_gen {
                    out.push((seq, p));
                }
            }
        }
    }
    out.sort_unstable_by_key(|b| std::cmp::Reverse(b.0));
    out
}

pub fn max_dict_cold_seq_in_dir(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut max_seq = 0u64;
    for ent in rd.flatten() {
        if let Some(name) = ent.file_name().to_str() {
            if let Some((_, s)) = parse_checkpoint_rdi_name(name) {
                max_seq = max_seq.max(s);
            } else if let Some(s) = parse_runtime_rdi_name(name) {
                max_seq = max_seq.max(s);
            } else if let Some(s) = parse_runtime_rdl_name(name) {
                max_seq = max_seq.max(s);
            }
        }
    }
    max_seq
}

/// 尝试以 4 KiB + 64 KiB 双摘要核验并零堆挂载 `cold_dict_c<super_gen>_<seq>.rdi`：
/// - 权威 `nodes.dat` 页校验损坏必立即返回 `Err(Corruption)`（绝不静默降级）；
/// - 仅 `.rdi` 元信息/目录 CRC/双摘要失配时打印结构化告警并安全返回 `Ok(None)` 触发全量权威扫描。
#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
pub fn try_mount_checkpoint_dict(
    dir: &Path,
    salt: &TenantSalt,
    super_gen: u64,
    inline_scalars: bool,
    pages: &PageStore,
    expected_next_ordinal: u32,
    expected_generation: u32,
    str_path: &Path,
    actual_str_len: u64,
    read_mode: ColdReadMode,
    cache_max_bytes: usize,
    bloom_rejects: &Arc<AtomicU64>,
    block_reads: &Arc<AtomicU64>,
) -> Result<Option<Arc<FrozenDictRun>>, StorageError> {
    let candidates = find_checkpoint_rdi_candidates(dir, super_gen);
    if candidates.is_empty() {
        return Ok(None);
    }
    let pages_u64 = pages.page_count()?;
    let actual_nodes_pages = u32::try_from(pages_u64)
        .map_err(|_| StorageError::Corruption("nodes.dat page count exceeds u32".into()))?;
    // 权威页 CRC 校验：若 nodes.dat 物理损坏立即上抛 Err，绝不伪装回退！
    let nodes_digest = compute_page_store_digest(pages, actual_nodes_pages)?;
    let expected_salt = compute_salt_fingerprint(salt);

    for (seq, path) in candidates {
        let run = match FrozenDictRun::open_file(
            &path,
            read_mode,
            cache_max_bytes,
            true,
            super_gen,
            seq,
            false,
            Arc::clone(bloom_rejects),
            Arc::clone(block_reads),
        ) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(
                    dir = %dir.display(),
                    file = %path.display(),
                    reason = %err,
                    "checkpoint .rdi 校验失败，回退权威词典重扫"
                );
                continue;
            }
        };
        let h = &run.header;
        let inline_match = ((h.flags & FLAG_INLINE_SCALARS) != 0) == inline_scalars;
        if run.version != crate::node::dict_cold::format::RDIC_VERSION
            || (h.flags & FLAG_CHECKPOINT_BOUND) == 0
            || !inline_match
            || h.super_gen != super_gen
            || h.salt_fingerprint != expected_salt
            || h.covered_nodes_pages != actual_nodes_pages
            || h.covered_next_ordinal != expected_next_ordinal
            || h.covered_generation != expected_generation
            || h.nodes_digest != nodes_digest
            || h.covered_str_len > actual_str_len
        {
            tracing::warn!(
                dir = %dir.display(),
                file = %path.display(),
                reason = "metadata_or_nodes_digest_mismatch",
                "checkpoint .rdi 元信息或 nodes.dat 摘要失配，回退权威词典重扫"
            );
            continue;
        }
        match compute_str_prefix_digest(str_path, h.covered_str_len) {
            Ok(d) if d == h.str_digest => return Ok(Some(Arc::new(run))),
            Ok(_) => {
                tracing::warn!(
                    dir = %dir.display(),
                    file = %path.display(),
                    reason = "str_digest_mismatch",
                    "checkpoint .rdi str_store 前缀摘要失配，回退权威词典重扫"
                );
            }
            Err(err) => {
                tracing::warn!(
                    dir = %dir.display(),
                    file = %path.display(),
                    reason = %err,
                    "checkpoint .rdi str_store 前缀核验异常，回退权威词典重扫"
                );
            }
        }
    }
    Ok(None)
}

/// 仅读写模式调用：`open_readonly` 绝不调用本清理函数
pub fn cleanup_orphan_cold_dict_files(
    dir: &Path,
    active_gen: u64,
    mounted_path: Option<&Path>,
    cold_tier_enabled: bool,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_rdi_tmp_name(name)
            || parse_runtime_rdi_name(name).is_some()
            || is_rdl_tmp_name(name)
            || parse_runtime_rdl_name(name).is_some()
        {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        if let Some((g, _)) = parse_checkpoint_rdi_name(name) {
            let keep = mounted_path.is_some_and(|m| m == p) && g == active_gen;
            if !keep && (g != active_gen || cold_tier_enabled) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}

/// checkpoint 激活新基线后安全清理旧运行期/旧代次 `.rdi`（保留当前 `keep_path`）
pub fn cleanup_obsolete_checkpoint_rdi(dir: &Path, current_gen: u64, keep_path: Option<&Path>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if is_rdi_tmp_name(name)
            || parse_runtime_rdi_name(name).is_some()
            || is_rdl_tmp_name(name)
            || parse_runtime_rdl_name(name).is_some()
        {
            let _ = std::fs::remove_file(&p);
        } else if let Some((g, _)) = parse_checkpoint_rdi_name(name) {
            let is_keep = keep_path.is_some_and(|k| k == p) && g == current_gen;
            if !is_keep && g <= current_gen {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
}
