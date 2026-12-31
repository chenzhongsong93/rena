//! `#194` `RMNF v1` 落盘原子写/读校验、CoW `graphs_c` 与读写孤儿清理

use crate::error::StorageError;
use crate::page::PAGE_SIZE;
use crate::v8::manifest::{graphs_cow_file_name, manifest_file_name, V8Manifest};
use crate::v8::{sync_dir, SuperblockV8};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(crate) fn write_manifest_atomic(
    dir: &Path,
    manifest: &V8Manifest,
) -> Result<(PathBuf, u32), StorageError> {
    let bytes = manifest.encode()?;
    let full_crc32 = crc32fast::hash(&bytes);
    let final_name = manifest_file_name(manifest.manifest_gen, manifest.manifest_seq);
    let tmp_path = dir.join(format!("{final_name}.tmp"));
    let final_path = dir.join(final_name);
    {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp_path)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e));
    }
    sync_dir(dir)?;
    Ok((final_path, full_crc32))
}

pub(crate) fn read_and_verify_manifest(
    dir: &Path,
    sb: &SuperblockV8,
    salt_fp_lo: u64,
) -> Result<V8Manifest, StorageError> {
    let path = dir.join(manifest_file_name(sb.manifest_gen, sb.manifest_seq));
    let bytes = std::fs::read(&path)
        .map_err(|e| StorageError::Corruption(format!("读取 {} 失败：{e}", path.display())))?;
    let actual_crc = crc32fast::hash(&bytes);
    if actual_crc != sb.manifest_crc32 {
        return Err(StorageError::Corruption(format!(
            "MANIFEST 全文 CRC32 ({actual_crc:#x}) 与 superblock.manifest_crc32 ({:#x}) 不匹配",
            sb.manifest_crc32
        )));
    }
    let m = V8Manifest::decode(&bytes)?;
    if m.tenant != sb.tenant
        || m.manifest_gen != sb.manifest_gen
        || m.manifest_seq != sb.manifest_seq
        || m.last_ckpt_txid != sb.last_ckpt
        || m.salt_fp_lo != salt_fp_lo
    {
        return Err(StorageError::Corruption(
            "MANIFEST 元信息与 superblock 或 tenant_salt 不一致".into(),
        ));
    }
    Ok(m)
}

pub(crate) fn compute_file_crc32_exact(
    path: &Path,
    expected_len: u64,
) -> Result<u32, StorageError> {
    let mut f = File::open(path)?;
    let actual_len = f.metadata()?.len();
    if actual_len != expected_len {
        return Err(StorageError::Corruption(format!(
            "文件 {} 大小不匹配：{actual_len} != {expected_len}",
            path.display()
        )));
    }
    let mut h = crc32fast::Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize())
}

pub(crate) fn write_graphs_cow(
    dir: &Path,
    manifest_gen: u64,
    registry: &im::OrdSet<u64>,
    complete: bool,
) -> Result<(u32, u32, PathBuf), StorageError> {
    let final_name = graphs_cow_file_name(manifest_gen);
    let tmp_path = dir.join(format!("{final_name}.tmp"));
    let final_path = dir.join(final_name);
    let pages = {
        let ps = crate::page::PageStore::create_or_open(&tmp_path)?;
        let n = crate::disk::write_registry(&ps, registry, complete)?;
        ps.sync()?;
        n
    };
    let expected_bytes = u64::from(pages) * PAGE_SIZE as u64;
    let crc = compute_file_crc32_exact(&tmp_path, expected_bytes)?;
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(StorageError::Io(e));
    }
    sync_dir(dir)?;
    Ok((pages, crc, final_path))
}

pub(crate) fn read_and_verify_graphs_cow(
    dir: &Path,
    manifest_gen: u64,
    expected_pages: u32,
    expected_crc32: u32,
) -> Result<(im::OrdSet<u64>, bool), StorageError> {
    let path = dir.join(graphs_cow_file_name(manifest_gen));
    let expected_len = u64::from(expected_pages) * PAGE_SIZE as u64;
    let crc = compute_file_crc32_exact(&path, expected_len)?;
    if crc != expected_crc32 {
        return Err(StorageError::Corruption(format!(
            "{} CRC32 ({crc:#x}) 与 MANIFEST ({expected_crc32:#x}) 不匹配",
            path.display()
        )));
    }
    let ps = crate::page::PageStore::open_readonly(&path)?;
    crate::disk::load_registry(&ps)
}

/// 仅读写模式调用：清理 `.tmp`、运行期 `e*` 与不属于活跃 `MANIFEST` 的旧代次文件
pub(crate) fn cleanup_v8_orphans(dir: &Path, manifest: &V8Manifest) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let active_mf = manifest_file_name(manifest.manifest_gen, manifest.manifest_seq);
    let active_graphs = graphs_cow_file_name(manifest.manifest_gen);
    let active_segs: HashSet<&str> = manifest
        .entries
        .iter()
        .map(|e| e.file_name.as_str())
        .collect();
    for ent in rd.flatten() {
        let p = ent.path();
        let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let is_tmp = name.ends_with(".tmp");
        let is_runtime_e = (name.starts_with("cold_ix_e") && name.ends_with(".rci"))
            || (name.starts_with("cold_dict_e") && name.ends_with(".rdi"))
            || (name.starts_with("cold_dirty_e") && name.ends_with(".rdl"))
            || (name.starts_with("cold_tt_e") && name.ends_with(".rtt"))
            || (name.starts_with("cold_rix_e") && name.ends_with(".rrx"))
            || (name.starts_with("cold_dense_e") && name.ends_with(".rds"));
        let is_stale_mf =
            name.starts_with("manifest_c") && name.ends_with(".rmf") && name != active_mf;
        let is_stale_graphs =
            name.starts_with("graphs_c") && name.ends_with(".dat") && name != active_graphs;
        let is_stale_c_seg = (name.starts_with("cold_ix_c") && name.ends_with(".rci")
            || name.starts_with("cold_del_c") && name.ends_with(".rcd")
            || name.starts_with("cold_dict_c") && name.ends_with(".rdi")
            || name.starts_with("cold_tt_c") && name.ends_with(".rtt")
            || name.starts_with("cold_rix_c") && name.ends_with(".rrx")
            || name.starts_with("cold_dense_c") && name.ends_with(".rds"))
            && !active_segs.contains(name);
        if is_tmp || is_runtime_e || is_stale_mf || is_stale_graphs || is_stale_c_seg {
            let _ = std::fs::remove_file(&p);
        }
    }
}
