//! `#223` Stage 1 零重复堆分配热缓存与 `SinkWriter`（大缓冲直写免 `BufWriter` 二次拷贝）。

use super::pred_table::PRED_ID_OVERFLOW;
use crate::error::StorageError;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::Path;

#[inline]
pub(crate) fn fnv1a_str(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

pub(crate) enum SinkWriter {
    Direct(File),
    Buffered(BufWriter<File>),
}

impl SinkWriter {
    pub(crate) fn open(path: &Path, direct: bool, buf_cap: usize) -> Result<Self, StorageError> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        if direct {
            Ok(Self::Direct(f))
        } else {
            Ok(Self::Buffered(BufWriter::with_capacity(buf_cap, f)))
        }
    }

    #[inline]
    pub(crate) fn write_all(&mut self, buf: &[u8]) -> Result<(), StorageError> {
        match self {
            Self::Direct(f) => f.write_all(buf)?,
            Self::Buffered(w) => w.write_all(buf)?,
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn flush(&mut self) -> Result<(), StorageError> {
        match self {
            Self::Direct(_) => Ok(()),
            Self::Buffered(w) => {
                w.flush()?;
                Ok(())
            }
        }
    }
}

/// 跨平台纯安全显式偏移全量写（Unix `write_all_at`；Windows `seek_write` 循环防短写/`Interrupted`）。
#[cfg(unix)]
pub(crate) fn pwrite_all(file: &File, offset: u64, data: &[u8]) -> Result<(), StorageError> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(data, offset)?;
    Ok(())
}

#[cfg(windows)]
pub(crate) fn pwrite_all(file: &File, offset: u64, data: &[u8]) -> Result<(), StorageError> {
    use std::os::windows::fs::FileExt;
    let mut off = offset;
    let mut rem = data;
    while !rem.is_empty() {
        match file.seek_write(rem, off) {
            Ok(0) => {
                return Err(StorageError::Io(std::io::Error::new(
                    std::io::ErrorKind::WriteZero,
                    "pwrite_all wrote 0 bytes",
                )));
            }
            Ok(n) => {
                off = off
                    .checked_add(n as u64)
                    .ok_or_else(|| StorageError::Corruption("pwrite_all offset overflow".into()))?;
                rem = &rem[n..];
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(StorageError::Io(e)),
        }
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn pwrite_all(_file: &File, _offset: u64, _data: &[u8]) -> Result<(), StorageError> {
    Err(StorageError::Unsupported)
}

pub(crate) struct LastSubjCache {
    max_len: usize,
    text: String,
    eb: [u8; 40],
    bucket: usize,
    valid: bool,
}

impl LastSubjCache {
    pub(crate) fn new(max_len: usize) -> Self {
        Self {
            max_len,
            text: String::new(),
            eb: [0u8; 40],
            bucket: 0,
            valid: false,
        }
    }

    #[inline]
    pub(crate) fn get(&self, iri: &str) -> Option<([u8; 40], usize)> {
        if self.valid && iri.len() <= self.max_len && self.text == iri {
            Some((self.eb, self.bucket))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn put(&mut self, iri: &str, eb: [u8; 40], bucket: usize) {
        if iri.len() <= self.max_len {
            self.text.clear();
            self.text.push_str(iri);
            self.eb = eb;
            self.bucket = bucket;
            self.valid = true;
        }
    }
}

struct IriSlot {
    hash: u64,
    text: String,
    eb: [u8; 40],
    bucket: usize,
    lpid: u16,
    valid: bool,
}

/// 复用 `String` 缓冲区的直接映射 IRI 缓存（命中跳过 `SipHash-2-4-128` 与 `term_defs` 写）。
pub(crate) struct IriCache {
    slots: Vec<IriSlot>,
    mask: usize,
    max_len: usize,
}

impl IriCache {
    pub(crate) fn new(slot_count: usize, max_len: usize) -> Self {
        let cap = slot_count.next_power_of_two().max(16);
        let slots = (0..cap)
            .map(|_| IriSlot {
                hash: 0,
                text: String::new(),
                eb: [0u8; 40],
                bucket: 0,
                lpid: PRED_ID_OVERFLOW,
                valid: false,
            })
            .collect();
        Self {
            slots,
            mask: cap - 1,
            max_len,
        }
    }

    #[inline]
    pub(crate) fn get(&self, iri: &str) -> Option<(u64, [u8; 40], usize)> {
        if iri.len() > self.max_len {
            return None;
        }
        let h = fnv1a_str(iri);
        let s = &self.slots[(h as usize) & self.mask];
        if s.valid && s.hash == h && s.text == iri {
            Some((h, s.eb, s.bucket))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn get_pred(&self, iri: &str) -> Option<([u8; 40], usize, u16)> {
        if iri.len() > self.max_len {
            return None;
        }
        let h = fnv1a_str(iri);
        let s = &self.slots[(h as usize) & self.mask];
        if s.valid && s.hash == h && s.text == iri {
            Some((s.eb, s.bucket, s.lpid))
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn put_with_hash(
        &mut self,
        hash: u64,
        iri: &str,
        eb: [u8; 40],
        bucket: usize,
        lpid: u16,
    ) {
        if iri.len() <= self.max_len {
            let s = &mut self.slots[(hash as usize) & self.mask];
            s.hash = hash;
            s.text.clear();
            s.text.push_str(iri);
            s.eb = eb;
            s.bucket = bucket;
            s.lpid = lpid;
            s.valid = true;
        }
    }

    #[inline]
    pub(crate) fn put(&mut self, iri: &str, eb: [u8; 40], bucket: usize) {
        if iri.len() <= self.max_len {
            let h = fnv1a_str(iri);
            self.put_with_hash(h, iri, eb, bucket, PRED_ID_OVERFLOW);
        }
    }

    #[inline]
    pub(crate) fn put_pred(&mut self, iri: &str, eb: [u8; 40], bucket: usize, lpid: u16) {
        if iri.len() <= self.max_len {
            let h = fnv1a_str(iri);
            self.put_with_hash(h, iri, eb, bucket, lpid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_reuse_string_buffer_and_bypass_oversized() {
        let mut last = LastSubjCache::new(16);
        assert!(last.get("http://a").is_none());
        last.put("http://a", [1; 40], 3);
        assert_eq!(last.get("http://a"), Some(([1; 40], 3)));
        let cap_before = last.text.capacity();
        last.put("http://b", [2; 40], 4);
        assert_eq!(last.text.capacity(), cap_before);
        assert_eq!(last.get("http://b"), Some(([2; 40], 4)));
        last.put("http://exceeds-max-len", [3; 40], 5);
        assert_eq!(last.get("http://b"), Some(([2; 40], 4)));

        let mut cache = IriCache::new(16, 16);
        cache.put("http://x", [7; 40], 2);
        assert_eq!(
            cache.get("http://x").map(|x| (x.1, x.2)),
            Some(([7; 40], 2))
        );
        let dir = tempfile::tempdir().unwrap();
        for direct in [false, true] {
            let p = dir.path().join(format!("sink_{direct}.bin"));
            let mut w = SinkWriter::open(&p, direct, 1024).unwrap();
            w.write_all(b"hello-rena").unwrap();
            w.flush().unwrap();
            assert_eq!(std::fs::read(&p).unwrap(), b"hello-rena");
        }
    }
}
