//! `str_store` 并发只读句柄池与 v7/v8 锁外定位校验读取器

use super::str_prefix::{
    decode_verified_v8_frame, parse_v8_frame_header, PrefixTable, V8HeaderParse,
    RST8_MAX_HDR_BYTES, RST8_MIN_FRAME_BYTES,
};
use super::str_scan::decode_verified_v7_slice;
use super::str_store::{StrLoc, RECORD_HEADER_SIZE};
use crate::error::StorageError;
use rena_rdf::encoded::TenantSalt;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;

#[cfg(windows)]
const WIN_READER_POOL_SHARDS: usize = 8;
const V8_READ_STACK_CAP: usize = 256;

/// 跨平台独立只读句柄池：Unix 单句柄 `pread`，Windows 8 独立句柄防内核偏移竞争
pub(crate) struct ReaderHandle {
    #[cfg(unix)]
    file: Option<File>,
    #[cfg(windows)]
    pool: Option<Box<[Mutex<File>; WIN_READER_POOL_SHARDS]>>,
    #[cfg(not(any(unix, windows)))]
    _fallback: (),
}

impl ReaderHandle {
    pub(crate) fn empty() -> Self {
        Self {
            #[cfg(unix)]
            file: None,
            #[cfg(windows)]
            pool: None,
            #[cfg(not(any(unix, windows)))]
            _fallback: (),
        }
    }

    pub(crate) fn open_for_path(path: &Path) -> Result<Self, StorageError> {
        #[cfg(unix)]
        {
            Ok(Self {
                file: Some(OpenOptions::new().read(true).open(path)?),
            })
        }
        #[cfg(windows)]
        {
            // H4：严禁 File::try_clone()；每个分片独立打开只读句柄
            let mut vec = Vec::with_capacity(WIN_READER_POOL_SHARDS);
            for _ in 0..WIN_READER_POOL_SHARDS {
                vec.push(Mutex::new(OpenOptions::new().read(true).open(path)?));
            }
            let arr: [Mutex<File>; WIN_READER_POOL_SHARDS] = vec
                .try_into()
                .map_err(|_| StorageError::Corruption("win reader pool init failed".into()))?;
            Ok(Self {
                pool: Some(Box::new(arr)),
            })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Ok(Self::empty())
        }
    }

    pub(crate) fn read_exact_at(
        &self,
        offset: u64,
        buf: &mut [u8],
        expected_hash: u128,
    ) -> Result<(), StorageError> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            let _ = expected_hash;
            let f = self
                .file
                .as_ref()
                .ok_or_else(|| StorageError::Corruption("str_store reader unavailable".into()))?;
            f.read_exact_at(buf, offset).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    StorageError::Corruption(format!("str_store unexpected eof at offset {offset}"))
                } else {
                    StorageError::Io(e)
                }
            })
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let pool = self
                .pool
                .as_ref()
                .ok_or_else(|| StorageError::Corruption("str_store reader unavailable".into()))?;
            let lo = expected_hash as u64;
            let hi = (expected_hash >> 64) as u64;
            let idx = ((lo ^ hi).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 61) as usize
                & (WIN_READER_POOL_SHARDS - 1);
            let f = pool[idx]
                .lock()
                .map_err(|_| StorageError::Corruption("str_store reader lock poisoned".into()))?;
            let mut done = 0usize;
            while done < buf.len() {
                let cur_off = offset.checked_add(done as u64).ok_or_else(|| {
                    StorageError::Corruption("str_store read offset overflow".into())
                })?;
                match f.seek_read(&mut buf[done..], cur_off) {
                    Ok(0) => {
                        return Err(StorageError::Corruption(format!(
                            "str_store unexpected eof at offset {cur_off}"
                        )));
                    }
                    Ok(n) => done += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(StorageError::Io(e)),
                }
            }
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (offset, buf, expected_hash);
            Err(StorageError::Unsupported)
        }
    }
}

pub(crate) enum V8ReadAttempt {
    Hit(Arc<str>),
    NeedFlush,
}

/// 并发只读句柄（与 `Mutex<StrStore>` 写锁解耦）
pub(crate) struct StrReader {
    io: ReaderHandle,
    readable_len: Arc<AtomicU64>,
    is_v8: bool,
    prefixes: Option<Arc<PrefixTable>>,
    salt: TenantSalt,
}

impl StrReader {
    pub(crate) fn empty(readable_len: Arc<AtomicU64>) -> Self {
        Self {
            io: ReaderHandle::empty(),
            readable_len,
            is_v8: false,
            prefixes: None,
            salt: [0u8; 16],
        }
    }

    pub(crate) fn empty_v8(
        readable_len: Arc<AtomicU64>,
        prefixes: Arc<PrefixTable>,
        salt: TenantSalt,
    ) -> Self {
        Self {
            io: ReaderHandle::empty(),
            readable_len,
            is_v8: true,
            prefixes: Some(prefixes),
            salt,
        }
    }

    pub(crate) fn open_for_path(
        path: &Path,
        readable_len: Arc<AtomicU64>,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            io: ReaderHandle::open_for_path(path)?,
            readable_len,
            is_v8: false,
            prefixes: None,
            salt: [0u8; 16],
        })
    }

    pub(crate) fn open_for_path_v8(
        path: &Path,
        readable_len: Arc<AtomicU64>,
        prefixes: Arc<PrefixTable>,
        salt: TenantSalt,
    ) -> Result<Self, StorageError> {
        Ok(Self {
            io: ReaderHandle::open_for_path(path)?,
            readable_len,
            is_v8: true,
            prefixes: Some(prefixes),
            salt,
        })
    }

    #[inline]
    pub(crate) fn readable_len(&self) -> u64 {
        self.readable_len.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn snapshot_prefixes(&self) -> Result<Vec<String>, StorageError> {
        match &self.prefixes {
            Some(t) => t.snapshot_prefixes(),
            None => Ok(Vec::new()),
        }
    }

    #[inline]
    pub(crate) fn prefixes(&self) -> Option<&Arc<PrefixTable>> {
        self.prefixes.as_ref()
    }

    #[inline]
    pub(crate) fn salt(&self) -> &TenantSalt {
        &self.salt
    }

    /// Issue `#195`: 在单次只读区间读取最多 `dst.len()` 字节（上限受 `readable_len` 约束）；
    /// 当 `start_off >= readable_len`（如记录仍在 `BufWriter` 未刷出）时返回 `Ok(0)`。
    pub(crate) fn read_v8_window(
        &self,
        start_off: u64,
        dst: &mut [u8],
        shard_hint: u128,
    ) -> Result<usize, StorageError> {
        if !self.is_v8 {
            return Err(StorageError::Corruption(
                "StrReader::read_v8_window 仅支持 v8 RST8 存储".into(),
            ));
        }
        let readable = self.readable_len.load(Ordering::Acquire);
        if start_off >= readable || dst.is_empty() {
            return Ok(0);
        }
        let avail = ((readable - start_off) as usize).min(dst.len());
        self.io
            .read_exact_at(start_off, &mut dst[..avail], shard_hint)?;
        Ok(avail)
    }

    pub(crate) fn read_at(
        &self,
        loc: StrLoc,
        expected_hash: u128,
    ) -> Result<Arc<str>, StorageError> {
        let end = loc.record_end()?;
        let cur_readable = self.readable_len.load(Ordering::Acquire);
        if end > cur_readable {
            return Err(StorageError::Corruption(format!(
                "str_store cold read beyond readable_len: end={end} > readable_len={cur_readable}"
            )));
        }
        let rec_len = (RECORD_HEADER_SIZE as usize)
            .checked_add(loc.len as usize)
            .ok_or_else(|| StorageError::Corruption("str_store record size overflow".into()))?;
        let mut buf = vec![0u8; rec_len];
        self.io.read_exact_at(loc.offset, &mut buf, expected_hash)?;
        let text = decode_verified_v7_slice(&buf, loc, expected_hash, "str_store")?;
        Ok(Arc::<str>::from(text))
    }

    pub(crate) fn try_read_v8_at(
        &self,
        offset: u64,
        expected_hash: u128,
    ) -> Result<V8ReadAttempt, StorageError> {
        if !self.is_v8 {
            return Err(StorageError::Unsupported);
        }
        let prefixes = self
            .prefixes
            .as_ref()
            .ok_or_else(|| StorageError::Corruption("str_store v8 prefix table missing".into()))?;
        let cur_readable = self.readable_len.load(Ordering::Acquire);
        if offset >= cur_readable {
            return Ok(V8ReadAttempt::NeedFlush);
        }
        let avail = (cur_readable - offset).min(V8_READ_STACK_CAP as u64) as usize;
        if avail < RST8_MIN_FRAME_BYTES {
            return Ok(V8ReadAttempt::NeedFlush);
        }
        let mut stack = [0u8; V8_READ_STACK_CAP];
        self.io
            .read_exact_at(offset, &mut stack[..avail], expected_hash)?;
        let hdr = parse_v8_frame_header(&stack[..avail.min(RST8_MAX_HDR_BYTES)])?;
        let total_len = match &hdr {
            V8HeaderParse::Incomplete => return Ok(V8ReadAttempt::NeedFlush),
            V8HeaderParse::PrefixDef { .. } => {
                return Err(StorageError::Corruption(format!(
                    "str_store v8 read hit PREFIX_DEF at offset {offset}"
                )));
            }
            V8HeaderParse::Plain { total_len, .. } | V8HeaderParse::Prefixed { total_len, .. } => {
                *total_len
            }
        };
        let rec_end = offset
            .checked_add(total_len as u64)
            .ok_or_else(|| StorageError::Corruption("str_store v8 offset overflow".into()))?;
        if rec_end > cur_readable {
            return Ok(V8ReadAttempt::NeedFlush);
        }
        let text = if total_len <= avail {
            decode_verified_v8_frame(
                &stack[..total_len],
                hdr,
                prefixes,
                &self.salt,
                Some(expected_hash),
                offset,
                "str_store",
            )?
            .0
        } else {
            let mut heap = vec![0u8; total_len];
            heap[..avail].copy_from_slice(&stack[..avail]);
            let rest_off = offset
                .checked_add(avail as u64)
                .ok_or_else(|| StorageError::Corruption("str_store v8 offset overflow".into()))?;
            self.io
                .read_exact_at(rest_off, &mut heap[avail..total_len], expected_hash)?;
            decode_verified_v8_frame(
                &heap,
                hdr,
                prefixes,
                &self.salt,
                Some(expected_hash),
                offset,
                "str_store",
            )?
            .0
        };
        Ok(V8ReadAttempt::Hit(Arc::<str>::from(text)))
    }

    pub(crate) fn read_at_v8(
        &self,
        offset: u64,
        expected_hash: u128,
    ) -> Result<Arc<str>, StorageError> {
        match self.try_read_v8_at(offset, expected_hash)? {
            V8ReadAttempt::Hit(s) => Ok(s),
            V8ReadAttempt::NeedFlush => Err(StorageError::Corruption(format!(
                "str_store v8 cold read beyond readable_len at offset {offset} (readable={})",
                self.readable_len()
            ))),
        }
    }
}
