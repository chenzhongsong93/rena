//! 字符串仓（实体模型.md：StrLookup 落盘）：`v7` 24B 定长记录 + `v8` `RST8` 前缀压缩帧

use super::str_prefix::{
    decode_verified_v8_frame, encode_v8_prefix_def_into, encode_v8_string_frame_into,
    parse_v8_frame_header, PrefixTable, V8HeaderParse, RST8_HEADER_SIZE, RST8_MAX_HDR_BYTES,
};
pub(crate) use super::str_reader::{StrReader, V8ReadAttempt};
use super::str_scan::{decode_verified_v7_slice, open_v8_header_and_scan, scan_v7_from_offset};
use crate::error::StorageError;
use rena_rdf::encoded::TenantSalt;
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

pub(crate) const RECORD_HEADER_SIZE: u64 = 24;
const STORE_BUF_CAP: usize = 64 * 1024;
const STACK_REC_CAP: usize = 1024 + RECORD_HEADER_SIZE as usize;

/// 字符串在 `str_store.dat` 中的物理定位（16B `Copy`）：
/// `v7` 下 `len` 为 UTF-8 载荷字节数；`v8` 下 `len` 为 `RST8` 完整物理帧字节数
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StrLoc {
    pub(crate) offset: u64,
    pub(crate) len: u32,
}

impl StrLoc {
    #[inline]
    pub(crate) fn record_end(self) -> Result<u64, StorageError> {
        let total = RECORD_HEADER_SIZE
            .checked_add(self.len as u64)
            .ok_or_else(|| StorageError::Corruption("str_store record length overflow".into()))?;
        self.offset
            .checked_add(total)
            .ok_or_else(|| StorageError::Corruption("str_store record offset overflow".into()))
    }

    #[inline]
    pub(crate) fn record_end_v8(self) -> Result<u64, StorageError> {
        self.offset
            .checked_add(self.len as u64)
            .ok_or_else(|| StorageError::Corruption("str_store v8 record offset overflow".into()))
    }

    #[inline]
    pub(crate) fn record_end_for(self, is_v8: bool) -> Result<u64, StorageError> {
        if is_v8 {
            self.record_end_v8()
        } else {
            self.record_end()
        }
    }
}

pub struct StrStore {
    file: Option<BufWriter<File>>,
    write_pos: u64,
    readable_len: Arc<AtomicU64>,
    durable_len: Arc<AtomicU64>,
    readonly: bool,
    dirty: bool,
    poisoned: bool,
    is_v8: bool,
    prefixes: Arc<PrefixTable>,
    salt: TenantSalt,
    scratch_v8: Vec<u8>,
    fail_next_sync: AtomicBool,
    fail_next_write: AtomicBool,
}

pub(crate) type OpenedStrStore = (StrStore, StrReader, Vec<(u128, StrLoc)>);
pub(crate) type OpenedStrStoreChecked = (StrStore, StrReader, Vec<(u128, StrLoc)>, HashSet<u128>);

fn open_backing_file(path: &Path, readonly: bool) -> Result<Option<File>, StorageError> {
    match OpenOptions::new()
        .read(true)
        .write(!readonly)
        .create(!readonly)
        .truncate(false)
        .open(path)
    {
        Ok(f) => Ok(Some(f)),
        Err(e) if readonly && e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(StorageError::Io(e)),
    }
}

impl StrStore {
    fn empty_readonly(
        is_v8: bool,
        prefixes: Arc<PrefixTable>,
        salt: TenantSalt,
    ) -> (Self, StrReader) {
        let readable_len = Arc::new(AtomicU64::new(0));
        let durable_len = Arc::new(AtomicU64::new(0));
        let reader = if is_v8 {
            StrReader::empty_v8(Arc::clone(&readable_len), Arc::clone(&prefixes), salt)
        } else {
            StrReader::empty(Arc::clone(&readable_len))
        };
        let store = Self {
            file: None,
            write_pos: 0,
            readable_len,
            durable_len,
            readonly: true,
            dirty: false,
            poisoned: false,
            is_v8,
            prefixes,
            salt,
            scratch_v8: Vec::new(),
            fail_next_sync: AtomicBool::new(false),
            fail_next_write: AtomicBool::new(false),
        };
        (store, reader)
    }

    #[allow(dead_code)]
    pub(crate) fn open_mode(path: &Path, readonly: bool) -> Result<OpenedStrStore, StorageError> {
        let (store, reader, out, _) = Self::open_mode_checked(path, readonly, false)?;
        Ok((store, reader, out))
    }

    pub(crate) fn open_mode_checked(
        path: &Path,
        readonly: bool,
        collect_forbidden_v7_scalars: bool,
    ) -> Result<OpenedStrStoreChecked, StorageError> {
        Self::open_mode_from_offset_checked(path, 0, readonly, collect_forbidden_v7_scalars, |_| {
            Ok(None)
        })
    }

    pub(crate) fn open_mode_from_offset_checked<F>(
        path: &Path,
        start_offset: u64,
        readonly: bool,
        collect_forbidden_v7_scalars: bool,
        cold_lookup: F,
    ) -> Result<OpenedStrStoreChecked, StorageError>
    where
        F: FnMut(u128) -> Result<Option<StrLoc>, StorageError>,
    {
        let Some(mut f) = open_backing_file(path, readonly)? else {
            if start_offset > 0 {
                return Err(crate::node::dict_cold::rdi_corrupt(
                    "str_store missing while start_offset > 0",
                ));
            }
            let (st, rd) = Self::empty_readonly(false, Arc::new(PrefixTable::new()), [0u8; 16]);
            return Ok((st, rd, Vec::new(), HashSet::new()));
        };
        let len_total = f.metadata()?.len();
        if start_offset > len_total {
            return Err(crate::node::dict_cold::rdi_corrupt(format!(
                "str_store len {len_total} < covered_str_len {start_offset}"
            )));
        }
        let (pos, out, forbidden_v7_scalars) = scan_v7_from_offset(
            &mut f,
            start_offset,
            len_total,
            collect_forbidden_v7_scalars,
            cold_lookup,
        )?;
        if !readonly && pos < len_total {
            f.set_len(pos)?;
        }
        f.seek(SeekFrom::End(0))?;
        let readable_len = Arc::new(AtomicU64::new(pos));
        let durable_len = Arc::new(AtomicU64::new(pos));
        let reader = StrReader::open_for_path(path, Arc::clone(&readable_len))?;
        Ok((
            Self {
                file: Some(BufWriter::with_capacity(STORE_BUF_CAP, f)),
                write_pos: pos,
                readable_len,
                durable_len,
                readonly,
                dirty: false,
                poisoned: false,
                is_v8: false,
                prefixes: Arc::new(PrefixTable::new()),
                salt: [0u8; 16],
                scratch_v8: Vec::new(),
                fail_next_sync: AtomicBool::new(false),
                fail_next_write: AtomicBool::new(false),
            },
            reader,
            out,
            forbidden_v7_scalars,
        ))
    }

    pub(crate) fn open_mode_v8_checked(
        path: &Path,
        salt: TenantSalt,
        readonly: bool,
    ) -> Result<OpenedStrStore, StorageError> {
        Self::open_mode_v8_from_offset_checked(path, 0, Vec::new(), salt, readonly, |_| Ok(None))
    }

    pub(crate) fn open_mode_v8_from_offset_checked<F>(
        path: &Path,
        start_offset: u64,
        manifest_prefixes: Vec<String>,
        salt: TenantSalt,
        readonly: bool,
        cold_lookup: F,
    ) -> Result<OpenedStrStore, StorageError>
    where
        F: FnMut(u128) -> Result<Option<StrLoc>, StorageError>,
    {
        if start_offset > 0 && start_offset < RST8_HEADER_SIZE {
            return Err(crate::node::dict_cold::rdi_corrupt(format!(
                "str_store v8 covered_str_len {start_offset} < {RST8_HEADER_SIZE}"
            )));
        }
        let prefixes = Arc::new(PrefixTable::from_manifest_snapshot(manifest_prefixes)?);
        let Some(mut f) = open_backing_file(path, readonly)? else {
            if start_offset > 0 {
                return Err(crate::node::dict_cold::rdi_corrupt(
                    "str_store missing while start_offset > 0",
                ));
            }
            return Ok({
                let (st, rd) = Self::empty_readonly(true, prefixes, salt);
                (st, rd, Vec::new())
            });
        };
        let Some((pos, out, header_written_now)) = open_v8_header_and_scan(
            &mut f,
            start_offset,
            &salt,
            &prefixes,
            readonly,
            cold_lookup,
        )?
        else {
            let (st, rd) = Self::empty_readonly(true, prefixes, salt);
            return Ok((st, rd, Vec::new()));
        };
        let readable_len = Arc::new(AtomicU64::new(pos));
        let durable_len = Arc::new(AtomicU64::new(if header_written_now { 0 } else { pos }));
        let reader = StrReader::open_for_path_v8(
            path,
            Arc::clone(&readable_len),
            Arc::clone(&prefixes),
            salt,
        )?;
        Ok((
            Self {
                file: Some(BufWriter::with_capacity(STORE_BUF_CAP, f)),
                write_pos: pos,
                readable_len,
                durable_len,
                readonly,
                dirty: header_written_now,
                poisoned: false,
                is_v8: true,
                prefixes,
                salt,
                scratch_v8: Vec::with_capacity(256),
                fail_next_sync: AtomicBool::new(false),
                fail_next_write: AtomicBool::new(false),
            },
            reader,
            out,
        ))
    }

    pub(crate) fn append(&mut self, hash: u128, text: &str) -> Result<StrLoc, StorageError> {
        if self.is_v8 {
            return Err(StorageError::Unsupported);
        }
        self.check_writable()?;
        let b = text.as_bytes();
        let len_u32 = u32::try_from(b.len())
            .map_err(|_| StorageError::Corruption("str_store string exceeds u32::MAX".into()))?;
        let rec_len = RECORD_HEADER_SIZE
            .checked_add(len_u32 as u64)
            .ok_or_else(|| StorageError::Corruption("str_store record length overflow".into()))?;
        let offset = self.write_pos;
        let new_write_pos = offset
            .checked_add(rec_len)
            .ok_or_else(|| StorageError::Corruption("str_store file offset overflow".into()))?;
        let (len_b, hash_b) = (len_u32.to_le_bytes(), hash.to_le_bytes());
        let mut hasher = crc32fast::Hasher::new();
        hasher.update(&len_b);
        hasher.update(&hash_b);
        hasher.update(b);
        let crc_b = hasher.finalize().to_le_bytes();
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| StorageError::Corruption("str_store not writable".into()))?;
        let total = rec_len as usize;
        let res = if total <= STACK_REC_CAP {
            let mut sb = [0u8; STACK_REC_CAP];
            sb[0..4].copy_from_slice(&crc_b);
            sb[4..8].copy_from_slice(&len_b);
            sb[8..24].copy_from_slice(&hash_b);
            sb[24..total].copy_from_slice(b);
            f.write_all(&sb[..total])
        } else {
            let mut hb = Vec::with_capacity(total);
            hb.extend_from_slice(&crc_b);
            hb.extend_from_slice(&len_b);
            hb.extend_from_slice(&hash_b);
            hb.extend_from_slice(b);
            f.write_all(&hb)
        };
        self.finish_write(res, new_write_pos)?;
        Ok(StrLoc {
            offset,
            len: len_u32,
        })
    }

    pub(crate) fn append_v8(&mut self, text: &str) -> Result<StrLoc, StorageError> {
        if !self.is_v8 {
            return Err(StorageError::Unsupported);
        }
        self.check_writable()?;
        let (maybe_def, pfx_match) = self.prefixes.match_or_promote(text)?;
        self.scratch_v8.clear();
        if let Some((new_pid, ref pfx_str)) = maybe_def {
            encode_v8_prefix_def_into(&mut self.scratch_v8, new_pid, pfx_str);
        }
        let def_len = self.scratch_v8.len() as u64;
        let frame_start = self.scratch_v8.len();
        encode_v8_string_frame_into(&mut self.scratch_v8, pfx_match, text)?;
        let str_frame_len = u32::try_from(self.scratch_v8.len() - frame_start).map_err(|_| {
            StorageError::Corruption("str_store v8 frame length exceeds u32".into())
        })?;
        let str_offset = self
            .write_pos
            .checked_add(def_len)
            .ok_or_else(|| StorageError::Corruption("str_store v8 offset overflow".into()))?;
        let new_write_pos = self
            .write_pos
            .checked_add(self.scratch_v8.len() as u64)
            .ok_or_else(|| StorageError::Corruption("str_store v8 file offset overflow".into()))?;
        let f = self
            .file
            .as_mut()
            .ok_or_else(|| StorageError::Corruption("str_store not writable".into()))?;
        let res = f.write_all(&self.scratch_v8);
        self.finish_write(res, new_write_pos)?;
        Ok(StrLoc {
            offset: str_offset,
            len: str_frame_len,
        })
    }

    fn check_writable(&mut self) -> Result<(), StorageError> {
        if self.poisoned {
            return Err(StorageError::Corruption(
                "str_store poisoned after uncertain write".into(),
            ));
        }
        if self.readonly {
            return Err(StorageError::Unsupported);
        }
        if self.fail_next_write.swap(false, Ordering::SeqCst) {
            self.poisoned = true;
            return Err(StorageError::Io(std::io::Error::other(
                "injected str_store write failure",
            )));
        }
        Ok(())
    }

    fn finish_write(
        &mut self,
        write_res: std::io::Result<()>,
        new_write_pos: u64,
    ) -> Result<(), StorageError> {
        if let Err(e) = write_res {
            self.poisoned = true;
            return Err(StorageError::Io(e));
        }
        self.write_pos = new_write_pos;
        self.dirty = true;
        let buf_len = self.file.as_ref().map_or(0u64, |f| f.buffer().len() as u64);
        let os_flushed = new_write_pos
            .checked_sub(buf_len)
            .ok_or_else(|| StorageError::Corruption("str_store write_pos underflow".into()))?;
        self.readable_len.store(os_flushed, Ordering::Release);
        Ok(())
    }

    pub(crate) fn read_unflushed(
        &self,
        loc: StrLoc,
        expected_hash: u128,
    ) -> Result<Option<Arc<str>>, StorageError> {
        let Some(f) = self.file.as_ref() else {
            return Ok(None);
        };
        let buf = f.buffer();
        let buf_start = self
            .write_pos
            .checked_sub(buf.len() as u64)
            .ok_or_else(|| StorageError::Corruption("str_store write_pos underflow".into()))?;
        let end = loc.record_end()?;
        if loc.offset < buf_start || end > self.write_pos {
            return Ok(None);
        }
        let rec = &buf[(loc.offset - buf_start) as usize..(end - buf_start) as usize];
        let text = decode_verified_v7_slice(rec, loc, expected_hash, "str_store unflushed")?;
        Ok(Some(Arc::<str>::from(text)))
    }

    pub(crate) fn read_unflushed_v8(
        &self,
        offset: u64,
        expected_hash: u128,
    ) -> Result<Option<Arc<str>>, StorageError> {
        let Some(f) = self.file.as_ref() else {
            return Ok(None);
        };
        let buf = f.buffer();
        let buf_start = self
            .write_pos
            .checked_sub(buf.len() as u64)
            .ok_or_else(|| StorageError::Corruption("str_store write_pos underflow".into()))?;
        if offset < buf_start || offset >= self.write_pos {
            return Ok(None);
        }
        let tail = &buf[(offset - buf_start) as usize..];
        let hdr = parse_v8_frame_header(&tail[..tail.len().min(RST8_MAX_HDR_BYTES)])?;
        let total_len = match &hdr {
            V8HeaderParse::Plain { total_len, .. } | V8HeaderParse::Prefixed { total_len, .. } => {
                *total_len
            }
            _ => {
                return Err(StorageError::Corruption(format!(
                    "str_store v8 unflushed invalid frame at offset {offset}"
                )));
            }
        };
        if total_len > tail.len() {
            return Err(StorageError::Corruption(format!(
                "str_store v8 unflushed truncated frame at offset {offset}"
            )));
        }
        let (text, _) = decode_verified_v8_frame(
            &tail[..total_len],
            hdr,
            &self.prefixes,
            &self.salt,
            Some(expected_hash),
            offset,
            "str_store unflushed",
        )?;
        Ok(Some(Arc::<str>::from(text)))
    }

    pub fn flush_buf(&mut self) -> Result<(), StorageError> {
        if self.poisoned {
            return Err(StorageError::Corruption(
                "str_store poisoned after uncertain write".into(),
            ));
        }
        if self.readonly {
            return Ok(());
        }
        if let Some(ref mut f) = self.file {
            if let Err(e) = f.flush() {
                self.poisoned = true;
                return Err(StorageError::Io(e));
            }
            self.readable_len.store(self.write_pos, Ordering::Release);
        }
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), StorageError> {
        if self.poisoned {
            return Err(StorageError::Corruption(
                "str_store poisoned after uncertain write".into(),
            ));
        }
        if self.readonly || !self.dirty {
            return Ok(());
        }
        if let Some(ref mut f) = self.file {
            if let Err(e) = f.flush() {
                self.poisoned = true;
                return Err(StorageError::Io(e));
            }
            self.readable_len.store(self.write_pos, Ordering::Release);
            if self.fail_next_sync.swap(false, Ordering::SeqCst) {
                return Err(StorageError::Io(std::io::Error::other(
                    "injected str_store sync failure",
                )));
            }
            f.get_ref().sync_data()?;
            self.durable_len.store(self.write_pos, Ordering::Release);
        }
        self.dirty = false;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) fn durable_len(&self) -> u64 {
        self.durable_len.load(Ordering::Acquire)
    }

    #[allow(dead_code)]
    pub(crate) fn snapshot_prefixes(&self) -> Result<Vec<String>, StorageError> {
        self.prefixes.snapshot_prefixes()
    }

    #[allow(dead_code)]
    pub(crate) fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    pub(crate) fn inject_fail_next_sync(&self) {
        self.fail_next_sync.store(true, Ordering::SeqCst);
    }

    pub(crate) fn inject_fail_next_write(&self) {
        self.fail_next_write.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offset_tail_scan_cold_collision_and_torn_tail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("str_store.dat");
        let (mut st, _, recs, _) = StrStore::open_mode_checked(&path, false, false).unwrap();
        assert!(recs.is_empty());
        let l1 = st.append(101, "alpha").unwrap();
        st.sync().unwrap();
        let covered = l1.record_end().unwrap();
        let _l2 = st.append(202, "beta").unwrap();
        st.sync().unwrap();
        drop(st);

        let (_, _, tail_recs, _) =
            StrStore::open_mode_from_offset_checked(&path, covered, true, false, |_| Ok(None))
                .unwrap();
        assert_eq!(tail_recs.len(), 1);
        assert_eq!(tail_recs[0].0, 202);

        let (mut st2, _, _, _) =
            StrStore::open_mode_from_offset_checked(&path, covered, false, false, |_| Ok(None))
                .unwrap();
        let _ = st2.append(101, "alpha_evil").unwrap();
        st2.sync().unwrap();
        drop(st2);
        let err = StrStore::open_mode_from_offset_checked(&path, covered, true, false, |h| {
            Ok((h == 101).then_some(l1))
        })
        .err()
        .unwrap();
        assert!(matches!(err, StorageError::HashCollision));
    }
}
