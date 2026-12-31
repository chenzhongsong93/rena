//! `#154` 跨平台只读压缩段存储区（Unix `libc::mmap` / Windows 独立 8 句柄池 + 64 分片 CLOCK / `wasm32` `InMemory`）

use crate::cold::ColdReadMode;
use crate::error::StorageError;
#[cfg(not(target_arch = "wasm32"))]
use crate::node::shard_page_cap;
#[cfg(not(target_arch = "wasm32"))]
use crate::page::PAGE_SIZE;
#[cfg(not(target_arch = "wasm32"))]
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(target_arch = "wasm32")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_arch = "wasm32")]
use std::sync::Arc;
#[cfg(windows)]
use std::sync::Mutex;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, RwLock};

#[cfg(not(target_arch = "wasm32"))]
const PAGED_SHARDS: usize = 64;
#[cfg(windows)]
const WIN_READER_SHARDS: usize = 8;

#[cfg(unix)]
pub struct MmapMapping {
    ptr: *mut libc::c_void,
    len: usize,
}

#[cfg(unix)]
unsafe impl Send for MmapMapping {}
#[cfg(unix)]
unsafe impl Sync for MmapMapping {}

#[cfg(unix)]
impl MmapMapping {
    fn open(file: &File, len: u64) -> Result<Self, StorageError> {
        use std::os::unix::io::AsRawFd;
        if len == 0 {
            return Err(StorageError::Corruption(
                "cannot mmap empty cold file".into(),
            ));
        }
        let len_usize = usize::try_from(len)
            .map_err(|_| StorageError::Corruption("cold file exceeds address space".into()))?;
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len_usize,
                libc::PROT_READ,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED || ptr.is_null() {
            return Err(StorageError::Io(std::io::Error::last_os_error()));
        }
        Ok(Self {
            ptr,
            len: len_usize,
        })
    }

    #[inline]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr as *const u8, self.len) }
    }
}

#[cfg(unix)]
impl Drop for MmapMapping {
    fn drop(&mut self) {
        if self.len > 0 && !self.ptr.is_null() {
            crate::cold::page_hint::advise_mmap_dontneed(self.ptr as *mut u8, self.len);
            unsafe {
                let _ = libc::munmap(self.ptr, self.len);
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct ClockPageEntry {
    page_idx: u64,
    data: Arc<[u8]>,
    ref_bit: AtomicBool,
}

#[cfg(not(target_arch = "wasm32"))]
struct PagedClockShard {
    entries: Vec<ClockPageEntry>,
    index: HashMap<u64, usize>,
    hand: usize,
    max_pages: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl PagedClockShard {
    fn new(max_pages: usize) -> Self {
        Self {
            entries: Vec::new(),
            index: HashMap::new(),
            hand: 0,
            max_pages,
        }
    }

    fn get(&self, page_idx: u64) -> Option<Arc<[u8]>> {
        let &slot = self.index.get(&page_idx)?;
        let e = &self.entries[slot];
        if !e.ref_bit.load(Ordering::Relaxed) {
            e.ref_bit.store(true, Ordering::Relaxed);
        }
        Some(Arc::clone(&e.data))
    }

    fn insert(&mut self, page_idx: u64, data: Arc<[u8]>, resident: &AtomicUsize) {
        if self.max_pages == 0 {
            return;
        }
        if let Some(&slot) = self.index.get(&page_idx) {
            self.entries[slot].ref_bit.store(true, Ordering::Relaxed);
            return;
        }
        while self.entries.len() >= self.max_pages {
            if self.hand >= self.entries.len() {
                self.hand = 0;
            }
            if self.entries[self.hand]
                .ref_bit
                .swap(false, Ordering::Relaxed)
            {
                self.hand += 1;
                continue;
            }
            let victim = self.hand;
            let removed_len = self.entries[victim].data.len();
            let removed_key = self.entries[victim].page_idx;
            self.index.remove(&removed_key);
            self.entries.swap_remove(victim);
            if victim < self.entries.len() {
                let moved_key = self.entries[victim].page_idx;
                self.index.insert(moved_key, victim);
            }
            resident.fetch_sub(removed_len, Ordering::Relaxed);
        }
        let add_len = data.len();
        let idx = self.entries.len();
        self.entries.push(ClockPageEntry {
            page_idx,
            data,
            ref_bit: AtomicBool::new(true),
        });
        self.index.insert(page_idx, idx);
        resident.fetch_add(add_len, Ordering::Relaxed);
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct PagedState {
    file_len: u64,
    #[cfg(unix)]
    file: File,
    #[cfg(windows)]
    pool: Box<[Mutex<File>; WIN_READER_SHARDS]>,
    shards: Box<[RwLock<PagedClockShard>; PAGED_SHARDS]>,
    resident_bytes: AtomicUsize,
}

#[cfg(not(target_arch = "wasm32"))]
impl PagedState {
    fn open(path: &Path, file_len: u64, cache_max_bytes: usize) -> Result<Self, StorageError> {
        #[cfg(unix)]
        let file = OpenOptions::new().read(true).open(path)?;
        #[cfg(windows)]
        let pool = {
            let mut vec = Vec::with_capacity(WIN_READER_SHARDS);
            for _ in 0..WIN_READER_SHARDS {
                vec.push(Mutex::new(OpenOptions::new().read(true).open(path)?));
            }
            vec.try_into()
                .map_err(|_| StorageError::Corruption("win cold handle pool init failed".into()))?
        };
        let mut shards_vec = Vec::with_capacity(PAGED_SHARDS);
        for i in 0..PAGED_SHARDS {
            let cap = shard_page_cap(cache_max_bytes, i, PAGED_SHARDS);
            shards_vec.push(RwLock::new(PagedClockShard::new(cap)));
        }
        let shards: Box<[RwLock<PagedClockShard>; PAGED_SHARDS]> = shards_vec
            .try_into()
            .map_err(|_| StorageError::Corruption("cold clock shard init failed".into()))?;
        Ok(Self {
            file_len,
            #[cfg(unix)]
            file,
            #[cfg(windows)]
            pool,
            shards,
            resident_bytes: AtomicUsize::new(0),
        })
    }

    fn read_page_raw(&self, page_idx: u64) -> Result<Arc<[u8]>, StorageError> {
        let page_off = page_idx
            .checked_mul(PAGE_SIZE as u64)
            .ok_or_else(|| StorageError::Corruption("cold page offset overflow".into()))?;
        if page_off >= self.file_len {
            return Err(StorageError::Corruption(
                "cold page index out of bounds".into(),
            ));
        }
        let want = (self.file_len - page_off).min(PAGE_SIZE as u64) as usize;
        let mut buf = vec![0u8; want];
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(&mut buf, page_off).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    StorageError::Corruption("cold page unexpected eof".into())
                } else {
                    StorageError::Io(e)
                }
            })?;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileExt;
            let hi = ((page_idx.wrapping_mul(0x9e37_79b9_7f4a_7c15)) >> 61) as usize
                & (WIN_READER_SHARDS - 1);
            let f = self.pool[hi]
                .lock()
                .map_err(|_| StorageError::Corruption("cold win handle lock poisoned".into()))?;
            let mut done = 0usize;
            while done < buf.len() {
                let off = page_off + done as u64;
                match f.seek_read(&mut buf[done..], off) {
                    Ok(0) => {
                        return Err(StorageError::Corruption("cold page unexpected eof".into()))
                    }
                    Ok(n) => done += n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(StorageError::Io(e)),
                }
            }
        }
        Ok(Arc::<[u8]>::from(buf))
    }

    fn get_page(&self, page_idx: u64) -> Result<Arc<[u8]>, StorageError> {
        let sidx = (page_idx as usize) & (PAGED_SHARDS - 1);
        {
            let guard = self.shards[sidx]
                .read()
                .map_err(|_| StorageError::Corruption("cold clock read lock poisoned".into()))?;
            if let Some(p) = guard.get(page_idx) {
                return Ok(p);
            }
        }
        let page = self.read_page_raw(page_idx)?;
        let mut guard = self.shards[sidx]
            .write()
            .map_err(|_| StorageError::Corruption("cold clock write lock poisoned".into()))?;
        if let Some(existing) = guard.get(page_idx) {
            return Ok(existing);
        }
        guard.insert(page_idx, Arc::clone(&page), &self.resident_bytes);
        Ok(page)
    }

    fn read_into(&self, offset: u64, dst: &mut [u8]) -> Result<(), StorageError> {
        if dst.is_empty() {
            return if offset <= self.file_len {
                Ok(())
            } else {
                Err(StorageError::Corruption(
                    "cold read offset beyond eof".into(),
                ))
            };
        }
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or_else(|| StorageError::Corruption("cold read length overflow".into()))?;
        if end > self.file_len {
            return Err(StorageError::Corruption(format!(
                "cold read out of bounds: end={end} > len={}",
                self.file_len
            )));
        }
        let mut pos = 0usize;
        while pos < dst.len() {
            let cur_off = offset + pos as u64;
            let page_idx = cur_off / PAGE_SIZE as u64;
            let in_page = (cur_off % PAGE_SIZE as u64) as usize;
            let page = self.get_page(page_idx)?;
            if in_page >= page.len() {
                return Err(StorageError::Corruption("cold truncated tail page".into()));
            }
            let take = (page.len() - in_page).min(dst.len() - pos);
            dst[pos..pos + take].copy_from_slice(&page[in_page..in_page + take]);
            pos += take;
        }
        Ok(())
    }
}

pub enum ColdRegion {
    #[cfg(unix)]
    Mmap(Arc<MmapMapping>),
    #[cfg(not(target_arch = "wasm32"))]
    Paged(Arc<PagedState>),
    InMemory(Arc<[u8]>),
}

impl ColdRegion {
    pub fn from_bytes(bytes: Arc<[u8]>) -> Self {
        Self::InMemory(bytes)
    }

    pub fn open(
        path: &Path,
        mode: ColdReadMode,
        cache_max_bytes: usize,
    ) -> Result<Self, StorageError> {
        let effective = mode.resolve_effective()?;
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (path, cache_max_bytes, effective);
            Err(StorageError::Unsupported)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let file = OpenOptions::new().read(true).open(path)?;
            let file_len = file.metadata()?.len();
            match effective {
                ColdReadMode::Auto => unreachable!("resolved above"),
                ColdReadMode::Mmap => {
                    #[cfg(unix)]
                    {
                        Ok(Self::Mmap(Arc::new(MmapMapping::open(&file, file_len)?)))
                    }
                    #[cfg(not(unix))]
                    {
                        Err(StorageError::Unsupported)
                    }
                }
                ColdReadMode::Paged => Ok(Self::Paged(Arc::new(PagedState::open(
                    path,
                    file_len,
                    cache_max_bytes,
                )?))),
                ColdReadMode::InMemory => {
                    let bytes = std::fs::read(path)?;
                    Ok(Self::InMemory(Arc::<[u8]>::from(bytes)))
                }
            }
        }
    }

    pub fn active_mode(&self) -> ColdReadMode {
        match self {
            #[cfg(unix)]
            Self::Mmap(_) => ColdReadMode::Mmap,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(_) => ColdReadMode::Paged,
            Self::InMemory(_) => ColdReadMode::InMemory,
        }
    }

    pub fn len(&self) -> u64 {
        match self {
            #[cfg(unix)]
            Self::Mmap(m) => m.len as u64,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(p) => p.file_len,
            Self::InMemory(b) => b.len() as u64,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn read_into(&self, offset: u64, dst: &mut [u8]) -> Result<(), StorageError> {
        let end = offset
            .checked_add(dst.len() as u64)
            .ok_or_else(|| StorageError::Corruption("cold read offset overflow".into()))?;
        if end > self.len() {
            return Err(StorageError::Corruption(format!(
                "cold read out of bounds: end={end} > len={}",
                self.len()
            )));
        }
        match self {
            #[cfg(unix)]
            Self::Mmap(m) => {
                dst.copy_from_slice(&m.as_slice()[offset as usize..end as usize]);
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(p) => p.read_into(offset, dst),
            Self::InMemory(b) => {
                dst.copy_from_slice(&b[offset as usize..end as usize]);
                Ok(())
            }
        }
    }

    pub fn read_slice_or<'a>(
        &'a self,
        offset: u64,
        len: usize,
        #[cfg_attr(target_arch = "wasm32", allow(unused_variables))] scratch: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], StorageError> {
        let end = offset
            .checked_add(len as u64)
            .ok_or_else(|| StorageError::Corruption("cold slice offset overflow".into()))?;
        if end > self.len() {
            return Err(StorageError::Corruption(format!(
                "cold slice out of bounds: end={end} > len={}",
                self.len()
            )));
        }
        match self {
            #[cfg(unix)]
            Self::Mmap(m) => Ok(&m.as_slice()[offset as usize..end as usize]),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(p) => {
                scratch.resize(len, 0);
                p.read_into(offset, scratch)?;
                Ok(scratch.as_slice())
            }
            Self::InMemory(b) => Ok(&b[offset as usize..end as usize]),
        }
    }

    pub fn cache_resident_bytes(&self) -> usize {
        match self {
            #[cfg(unix)]
            Self::Mmap(_) => 0,
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(p) => p.resident_bytes.load(Ordering::Relaxed),
            Self::InMemory(b) => b.len(),
        }
    }

    #[inline]
    pub fn as_mapped_slice(&self) -> Option<&[u8]> {
        match self {
            #[cfg(unix)]
            Self::Mmap(m) => Some(m.as_slice()),
            #[cfg(not(target_arch = "wasm32"))]
            Self::Paged(_) => None,
            Self::InMemory(b) => Some(b),
        }
    }
}

static NEXT_SEGMENT_UID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub struct ColdSegmentHandle {
    pub path: PathBuf,
    region: Option<ColdRegion>,
    pub file_bytes: u64,
    pub is_checkpoint_bound: bool,
    pub super_gen: u64,
    pub seq: u64,
    pub segment_uid: u64,
    block_cache: Option<Arc<crate::cold::block_cache::ColdBlockCache>>,
    retired: AtomicBool,
    retire_on_drop: AtomicBool,
}

impl ColdSegmentHandle {
    pub fn new(
        path: PathBuf,
        region: ColdRegion,
        file_bytes: u64,
        is_checkpoint_bound: bool,
        super_gen: u64,
        seq: u64,
        retire_on_drop: bool,
    ) -> Self {
        Self {
            path,
            region: Some(region),
            file_bytes,
            is_checkpoint_bound,
            super_gen,
            seq,
            segment_uid: NEXT_SEGMENT_UID.fetch_add(1, Ordering::Relaxed),
            block_cache: None,
            retired: AtomicBool::new(false),
            retire_on_drop: AtomicBool::new(retire_on_drop),
        }
    }
    pub fn with_block_cache(
        mut self,
        cache: Arc<crate::cold::block_cache::ColdBlockCache>,
    ) -> Self {
        self.block_cache = Some(cache);
        self
    }
    #[inline]
    pub fn block_cache(&self) -> Option<&Arc<crate::cold::block_cache::ColdBlockCache>> {
        self.block_cache.as_ref()
    }
    pub fn region(&self) -> Result<&ColdRegion, StorageError> {
        self.region
            .as_ref()
            .ok_or_else(|| StorageError::Corruption("cold region closed".into()))
    }
    pub fn mark_retired(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }
    pub fn set_retire_on_drop(&self, allow: bool) {
        self.retire_on_drop.store(allow, Ordering::SeqCst);
    }
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
}

impl Drop for ColdSegmentHandle {
    fn drop(&mut self) {
        drop(self.region.take());
        #[cfg(not(target_arch = "wasm32"))]
        if self.retired.load(Ordering::SeqCst) && self.retire_on_drop.load(Ordering::SeqCst) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "region_tests.rs"]
mod tests;
