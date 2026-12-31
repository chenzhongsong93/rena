//! reifier 倒排仓（`rix.dat`）：支持 `v5/v6` 36B 只读与 `v7` 37B 追加式增量/checkpoint 流式影子压缩

use crate::cold::page_hint::advise_file_dontneed;
use crate::error::StorageError;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const RIX_BUF_CAP: usize = 64 * 1024;
/// `rix.dat` v5/v6 记录：`crc(4) + reifier_hash(16) + tt_hash(16)`
const RIX_RECORD: u64 = 36;
/// Issue `#151` (`V6-M02`): `rix.dat` v7 追加式增量记录：
/// `crc(4) + op(1: 1=Attach, 2=Detach) + tt_hash(16) + reifier_id(8) + graph_id(8) = 37B`
pub const RIX_RECORD_V7_SIZE: u64 = 37;
pub const RIX_OP_ATTACH: u8 = 1;
pub const RIX_OP_DETACH: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RixOpV7 {
    pub attach: bool,
    pub tt_hash: u128,
    pub reifier_id: u64,
    pub graph_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RixOpenRecords {
    V7(Vec<RixOpV7>),
    Legacy36(Vec<(u128, u128)>),
}

struct TmpFileGuard(Option<PathBuf>);
impl Drop for TmpFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn validate_rix_v7_frame(buf: &[u8; 37]) -> Option<RixOpV7> {
    let crc = u32::from_le_bytes(buf[..4].try_into().ok()?);
    if crc32fast::hash(&buf[4..37]) != crc {
        return None;
    }
    let attach = match buf[4] {
        RIX_OP_ATTACH => true,
        RIX_OP_DETACH => false,
        _ => return None,
    };
    Some(RixOpV7 {
        attach,
        tt_hash: u128::from_le_bytes(buf[5..21].try_into().ok()?),
        reifier_id: u64::from_le_bytes(buf[21..29].try_into().ok()?),
        graph_id: u64::from_le_bytes(buf[29..37].try_into().ok()?),
    })
}

fn has_valid_rix_after(
    f: &mut File,
    corrupt_pos: u64,
    len_total: u64,
    v7_mode: bool,
) -> Result<bool, StorageError> {
    let rec_sz = if v7_mode {
        RIX_RECORD_V7_SIZE
    } else {
        RIX_RECORD
    };
    if len_total.saturating_sub(corrupt_pos) <= rec_sz {
        return Ok(false);
    }
    let mut probe = corrupt_pos + rec_sz;
    let mut buf37 = [0u8; 37];
    let mut buf36 = [0u8; 36];
    while probe + rec_sz <= len_total {
        f.seek(SeekFrom::Start(probe))?;
        if v7_mode {
            if f.read_exact(&mut buf37).is_err() {
                break;
            }
            if validate_rix_v7_frame(&buf37).is_some() {
                return Ok(true);
            }
        } else {
            if f.read_exact(&mut buf36).is_err() {
                break;
            }
            let crc = u32::from_le_bytes(buf36[..4].try_into().unwrap());
            if crc32fast::hash(&buf36[4..]) == crc {
                return Ok(true);
            }
        }
        probe += rec_sz;
    }
    Ok(false)
}

fn encode_v7_rec(attach: bool, tt_hash: u128, reifier_id: u64, graph_id: u64) -> [u8; 37] {
    let mut rec = [0u8; 37];
    rec[4] = if attach { RIX_OP_ATTACH } else { RIX_OP_DETACH };
    rec[5..21].copy_from_slice(&tt_hash.to_le_bytes());
    rec[21..29].copy_from_slice(&reifier_id.to_le_bytes());
    rec[29..37].copy_from_slice(&graph_id.to_le_bytes());
    let crc = crc32fast::hash(&rec[4..37]);
    rec[0..4].copy_from_slice(&crc.to_le_bytes());
    rec
}

/// reifier 倒排仓（`rix.dat`）：支持 `v5/v6` 36B 只读与 `v7` 37B 追加式增量/checkpoint 流式影子压缩
pub struct RixStore {
    file: Option<BufWriter<File>>,
    path: PathBuf,
    readonly: bool,
    v7_mode: bool,
    dirty: bool,
    pending_tail_truncate: Option<u64>,
}

impl RixStore {
    pub fn open(path: &Path) -> Result<(Self, Vec<(u128, u128)>), StorageError> {
        Self::open_mode(path, false)
    }

    pub(crate) fn open_mode(
        path: &Path,
        readonly: bool,
    ) -> Result<(Self, Vec<(u128, u128)>), StorageError> {
        let (store, recs) = Self::open_mode_v7(path, readonly, false)?;
        match recs {
            RixOpenRecords::Legacy36(v) => Ok((store, v)),
            RixOpenRecords::V7(_) => unreachable!("v7_mode=false only produces Legacy36"),
        }
    }

    pub(crate) fn open_mode_v7(
        path: &Path,
        readonly: bool,
        v7_mode: bool,
    ) -> Result<(Self, RixOpenRecords), StorageError> {
        Self::open_mode_v7_from_offset(path, readonly, v7_mode, 0)
    }

    pub(crate) fn open_mode_v7_from_offset(
        path: &Path,
        readonly: bool,
        v7_mode: bool,
        start_offset: u64,
    ) -> Result<(Self, RixOpenRecords), StorageError> {
        if readonly && !path.exists() {
            if start_offset > 0 {
                return Err(StorageError::Corruption(
                    "rix.dat missing while .rrx covered_rix_len > 0".into(),
                ));
            }
            let empty = if v7_mode {
                RixOpenRecords::V7(Vec::new())
            } else {
                RixOpenRecords::Legacy36(Vec::new())
            };
            return Ok((
                Self {
                    file: None,
                    path: path.to_path_buf(),
                    readonly: true,
                    v7_mode,
                    dirty: false,
                    pending_tail_truncate: None,
                },
                empty,
            ));
        }
        let mut f = OpenOptions::new()
            .read(true)
            .write(!readonly)
            .create(!readonly)
            .truncate(false)
            .open(path)?;
        let len_total = f.metadata()?.len();
        let rec_sz = if v7_mode {
            RIX_RECORD_V7_SIZE
        } else {
            RIX_RECORD
        };
        if start_offset > len_total || !start_offset.is_multiple_of(rec_sz) {
            return Err(StorageError::Corruption(format!(
                "rix.dat invalid start_offset {start_offset} for len {len_total}"
            )));
        }
        let mut pos = start_offset;
        let recs = if v7_mode {
            let mut out = Vec::new();
            let mut buf = [0u8; 37];
            while pos + RIX_RECORD_V7_SIZE <= len_total {
                f.seek(SeekFrom::Start(pos))?;
                if f.read_exact(&mut buf).is_err() {
                    return Err(StorageError::Corruption(format!(
                        "rix.dat v7 short read at offset {pos}"
                    )));
                }
                let Some(op) = validate_rix_v7_frame(&buf) else {
                    if has_valid_rix_after(&mut f, pos, len_total, true)? {
                        return Err(StorageError::Corruption(format!(
                            "rix.dat v7 mid-file corruption at offset {pos}"
                        )));
                    }
                    break;
                };
                out.push(op);
                pos += RIX_RECORD_V7_SIZE;
            }
            RixOpenRecords::V7(out)
        } else {
            let mut out = Vec::new();
            let mut buf = [0u8; 36];
            while pos + RIX_RECORD <= len_total {
                f.seek(SeekFrom::Start(pos))?;
                if f.read_exact(&mut buf).is_err() {
                    return Err(StorageError::Corruption(format!(
                        "rix.dat legacy short read at offset {pos}"
                    )));
                }
                let crc = u32::from_le_bytes(buf[..4].try_into().unwrap());
                if crc32fast::hash(&buf[4..]) != crc {
                    if has_valid_rix_after(&mut f, pos, len_total, false)? {
                        return Err(StorageError::Corruption(format!(
                            "rix.dat legacy mid-file corruption at offset {pos}"
                        )));
                    }
                    break;
                }
                out.push((
                    u128::from_le_bytes(buf[4..20].try_into().unwrap()),
                    u128::from_le_bytes(buf[20..36].try_into().unwrap()),
                ));
                pos += RIX_RECORD;
            }
            RixOpenRecords::Legacy36(out)
        };
        let pending_tail_truncate = (!readonly && pos < len_total).then_some(pos);
        f.seek(SeekFrom::Start(pos))?;
        Ok((
            Self {
                file: Some(BufWriter::with_capacity(RIX_BUF_CAP, f)),
                path: path.to_path_buf(),
                readonly,
                v7_mode,
                dirty: false,
                pending_tail_truncate,
            },
            recs,
        ))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn commit_pending_tail_truncate(&mut self) -> Result<(), StorageError> {
        if self.readonly {
            self.pending_tail_truncate = None;
            return Ok(());
        }
        if self.pending_tail_truncate.take().is_some() {
            if let Some(bw) = &mut self.file {
                bw.flush()?;
                let cur_end = bw.get_mut().stream_position()?;
                let actual_len = bw.get_ref().metadata()?.len();
                if cur_end < actual_len {
                    bw.get_mut().set_len(cur_end)?;
                }
                bw.get_mut().seek(SeekFrom::End(0))?;
            }
        }
        Ok(())
    }

    /// Issue `#151` (`V6-M02`): 追加单条 37B Attach / Detach 增量记录（`O(1)`）
    pub(crate) fn append_v7(&mut self, op: RixOpV7) -> Result<(), StorageError> {
        if self.readonly {
            return Ok(());
        }
        if !self.v7_mode {
            return Err(StorageError::Unsupported);
        }
        let rec = encode_v7_rec(op.attach, op.tt_hash, op.reifier_id, op.graph_id);
        let f = self.file.as_mut().ok_or(StorageError::Unsupported)?;
        f.write_all(&rec)?;
        self.dirty = true;
        Ok(())
    }

    /// `#192` 流式 checkpoint 压实：消费活跃 `(tt_hash, reifier_id, graph_id)` 迭代器影子写 `.tmp` + `sync_all` + 原子替换（零全量 `Vec`）
    pub(crate) fn compact_v7_shadow_iter<I>(
        &mut self,
        entries: I,
    ) -> Result<(u64, u64), StorageError>
    where
        I: Iterator<Item = Result<(u128, u64, u64), StorageError>>,
    {
        if self.readonly {
            return Ok((0, 0));
        }
        if !self.v7_mode {
            return Err(StorageError::Unsupported);
        }
        let mut iter = entries;
        let first = iter.next().transpose()?;
        if first.is_none() && !self.dirty && self.pending_tail_truncate.is_none() {
            if let Some(bw) = &mut self.file {
                bw.flush()?;
                if bw.get_ref().metadata()?.len() == 0 {
                    return Ok((0, 0));
                }
            }
        }
        let mut tmp_name = self
            .path
            .file_name()
            .ok_or_else(|| StorageError::Corruption("rix.dat invalid path".into()))?
            .to_os_string();
        tmp_name.push(".tmp");
        let tmp_path = self.path.with_file_name(tmp_name);
        let mut guard = TmpFileGuard(Some(tmp_path.clone()));
        let mut count = 0u64;
        {
            let tmp_f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;
            let mut bw = BufWriter::with_capacity(RIX_BUF_CAP, tmp_f);
            for item in first.into_iter().map(Ok).chain(iter) {
                let (tt_hash, reifier_id, graph_id) = item?;
                bw.write_all(&encode_v7_rec(true, tt_hash, reifier_id, graph_id))?;
                count += 1;
            }
            bw.flush()?;
            bw.get_ref().sync_all()?;
            advise_file_dontneed(bw.get_ref());
        }
        if let Some(ref mut old_bw) = self.file {
            let _ = old_bw.flush();
        }
        self.file = None;
        std::fs::rename(&tmp_path, &self.path)?;
        guard.0 = None;
        let mut newf = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        newf.seek(SeekFrom::End(0))?;
        self.file = Some(BufWriter::with_capacity(RIX_BUF_CAP, newf));
        self.dirty = false;
        self.pending_tail_truncate = None;
        Ok((count.saturating_mul(RIX_RECORD_V7_SIZE), count))
    }

    #[cfg(test)]
    pub(crate) fn compact_v7_shadow(
        &mut self,
        entries: &[(u128, u64, u64)],
    ) -> Result<(), StorageError> {
        self.compact_v7_shadow_iter(entries.iter().copied().map(Ok))?;
        Ok(())
    }

    /// 追加挂接（36B legacy 路径）
    pub fn append(&mut self, reifier_hash: u128, tt_hash: u128) -> Result<(), StorageError> {
        if self.readonly {
            return Ok(());
        }
        let r_bytes = reifier_hash.to_le_bytes();
        let t_bytes = tt_hash.to_le_bytes();
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&r_bytes);
        hasher.update(&t_bytes);
        let crc = hasher.finalize();
        let f = self.file.as_mut().ok_or(StorageError::Unsupported)?;
        f.write_all(&crc.to_le_bytes())?;
        f.write_all(&r_bytes)?;
        f.write_all(&t_bytes)?;
        self.dirty = true;
        Ok(())
    }

    /// 整文件重写（36B legacy 路径，Phase 2B 后由 `append_v7` + `compact_v7_shadow_iter` 替代）
    pub fn rewrite(&mut self, entries: &[(u128, u128)]) -> Result<(), StorageError> {
        if self.readonly {
            return Ok(());
        }
        {
            let bw = self.file.as_mut().ok_or(StorageError::Unsupported)?;
            bw.flush()?;
            bw.get_mut().set_len(0)?;
            bw.get_mut().seek(SeekFrom::Start(0))?;
        }
        for (r, t) in entries {
            self.append(*r, *t)?;
        }
        if let Some(bw) = &mut self.file {
            bw.flush()?;
            bw.get_ref().sync_data()?;
        }
        self.dirty = false;
        self.pending_tail_truncate = None;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), StorageError> {
        if self.readonly {
            return Ok(());
        }
        if self.pending_tail_truncate.is_some() {
            self.commit_pending_tail_truncate()?;
        }
        if !self.dirty {
            return Ok(());
        }
        if let Some(file) = &mut self.file {
            file.flush()?;
            file.get_ref().sync_data()?;
        }
        self.dirty = false;
        Ok(())
    }

    /// `#194` 安全持久化增量 `rix.dat` 并返回覆盖长度（不原地重写历史段）
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn sync_and_durable_len(&mut self) -> Result<u64, StorageError> {
        if self.readonly || self.file.is_none() {
            return Ok(std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0));
        }
        self.sync()?;
        if let Some(bw) = &mut self.file {
            bw.flush()?;
            bw.get_ref().sync_all()?;
            self.dirty = false;
            Ok(bw.get_ref().metadata()?.len())
        } else {
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rix_v7_append_and_compact_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rix.dat");
        let (mut store, recs) = RixStore::open_mode_v7(&path, false, true).unwrap();
        assert_eq!(recs, RixOpenRecords::V7(Vec::new()));
        let op1 = RixOpV7 {
            attach: true,
            tt_hash: 0x1111,
            reifier_id: 1,
            graph_id: 10,
        };
        let op2 = RixOpV7 {
            attach: true,
            tt_hash: 0x1111,
            reifier_id: 1,
            graph_id: 20,
        };
        let op3 = RixOpV7 {
            attach: false,
            tt_hash: 0x1111,
            reifier_id: 1,
            graph_id: 10,
        };
        store.append_v7(op1).unwrap();
        store.append_v7(op2).unwrap();
        store.append_v7(op3).unwrap();
        store.sync().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            RIX_RECORD_V7_SIZE * 3
        );
        drop(store);

        let (mut store2, recs2) = RixStore::open_mode_v7(&path, false, true).unwrap();
        assert_eq!(recs2, RixOpenRecords::V7(vec![op1, op2, op3]));
        store2.compact_v7_shadow(&[(0x1111, 1, 20)]).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), RIX_RECORD_V7_SIZE);
        drop(store2);

        let (_, recs3) = RixStore::open_mode_v7(&path, true, true).unwrap();
        assert_eq!(
            recs3,
            RixOpenRecords::V7(vec![RixOpV7 {
                attach: true,
                tt_hash: 0x1111,
                reifier_id: 1,
                graph_id: 20
            }])
        );
    }
}
