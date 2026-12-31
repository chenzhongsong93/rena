//! PageStore：自管 4KB 页层（ADR-A1：不引 mmap；页头 16B + crc32，对齐系统架构§5.2）
//!
//! 页头 16B = page_id(8) + crc32(4) + flags(2) + reserved(2)，crc 覆盖页体全 4080B。
//! 越界读 / 页号错位 / crc 不匹配均返回 Corruption，绝不静默。

use crate::error::StorageError;
use std::fs::{File, OpenOptions};
#[cfg(not(unix))]
use std::io::Read;
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(unix))]
use std::sync::{Mutex, MutexGuard};
#[cfg(unix)]
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// 锁中毒统一映射（P0 约定：库代码不 panic，poison → Corruption 走错误分层）
#[cfg(not(unix))]
fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    m.lock()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

#[cfg(unix)]
fn file_read<T>(l: &RwLock<T>) -> Result<RwLockReadGuard<'_, T>, StorageError> {
    l.read()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

#[cfg(unix)]
fn file_write<T>(l: &RwLock<T>) -> Result<RwLockWriteGuard<'_, T>, StorageError> {
    l.write()
        .map_err(|_| StorageError::Corruption("lock poisoned".into()))
}

#[cfg(unix)]
type PageFile = RwLock<Option<File>>;
#[cfg(not(unix))]
type PageFile = Mutex<Option<File>>;

#[inline]
fn new_page_file(f: Option<File>) -> PageFile {
    #[cfg(unix)]
    {
        RwLock::new(f)
    }
    #[cfg(not(unix))]
    {
        Mutex::new(f)
    }
}

pub const PAGE_SIZE: usize = 4096;
pub const PAGE_HEADER_SIZE: usize = 16;

pub struct PageStore {
    file: PageFile,
    page_count: AtomicU64,
}

impl PageStore {
    pub fn open_readonly(path: &Path) -> Result<Self, StorageError> {
        let f = File::open(path)?;
        let len = f.metadata()?.len();
        if len % PAGE_SIZE as u64 != 0 {
            return Err(StorageError::Corruption(format!(
                "page file {} length {} is not a multiple of PAGE_SIZE ({})",
                path.display(),
                len,
                PAGE_SIZE
            )));
        }
        let pc = len / PAGE_SIZE as u64;
        Ok(Self {
            file: new_page_file(Some(f)),
            page_count: AtomicU64::new(pc),
        })
    }

    /// 只读打开可选页文件：文件存在时校验整页对齐并按实际长度定页数；文件缺失且 `expected_pages == 0`
    /// 视为空只读 Store；若 `expected_pages > 0` 仍缺失则返回 `Corruption`（fail-closed）。
    pub(crate) fn open_readonly_optional(
        path: &Path,
        expected_pages: u32,
    ) -> Result<Self, StorageError> {
        match File::open(path) {
            Ok(f) => {
                let len = f.metadata()?.len();
                if len % PAGE_SIZE as u64 != 0 {
                    return Err(StorageError::Corruption(format!(
                        "page file {} length {} is not a multiple of PAGE_SIZE ({})",
                        path.display(),
                        len,
                        PAGE_SIZE
                    )));
                }
                let pc = len / PAGE_SIZE as u64;
                Ok(Self {
                    file: new_page_file(Some(f)),
                    page_count: AtomicU64::new(pc),
                })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && expected_pages == 0 => Ok(Self {
                file: new_page_file(None),
                page_count: AtomicU64::new(0),
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err(StorageError::Corruption(format!(
                    "missing page store {} (expected {expected_pages} pages)",
                    path.display()
                )))
            }
            Err(e) => Err(StorageError::Io(e)),
        }
    }

    /// 打开或创建页文件；页计数由文件长度推导
    pub fn create_or_open(path: &Path) -> Result<Self, StorageError> {
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false) // 打开已存在文件必须保留内容（重开恢复）
            .open(path)?;
        let len = f.metadata()?.len();
        let pc = len / PAGE_SIZE as u64;
        // 文件长度非整页 → 尾部是上次崩溃留下的半页 torn write，直接截掉；
        // 半页 crc 必然校验不过，留在文件里只会让页计数虚高、恢复时误读
        if len % PAGE_SIZE as u64 != 0 {
            f.set_len(pc * PAGE_SIZE as u64)?;
        }
        Ok(Self {
            file: new_page_file(Some(f)),
            page_count: AtomicU64::new(pc),
        })
    }

    pub fn page_count(&self) -> Result<u64, StorageError> {
        Ok(self.page_count.load(Ordering::SeqCst))
    }

    /// 写整页：body 长度必须 ≤ PAGE_SIZE-16（不足补零）；page_count 单调推进
    pub fn write_page(&self, page_id: u64, body: &[u8]) -> Result<(), StorageError> {
        assert!(
            body.len() <= PAGE_SIZE - PAGE_HEADER_SIZE,
            "页体溢出：{} > {}",
            body.len(),
            PAGE_SIZE - PAGE_HEADER_SIZE
        );
        let mut buf = [0u8; PAGE_SIZE];
        buf[..8].copy_from_slice(&page_id.to_le_bytes());
        buf[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + body.len()].copy_from_slice(body);
        // flags/reserved 留 0（v1 未用，格式定死）
        let crc = crc32fast::hash(&buf[PAGE_HEADER_SIZE..]);
        buf[8..12].copy_from_slice(&crc.to_le_bytes());
        #[cfg(unix)]
        let mut guard = file_write(&self.file)?;
        #[cfg(not(unix))]
        let mut guard = lock(&self.file)?;
        let Some(f) = guard.as_mut() else {
            return Err(StorageError::Corruption("readonly empty page store".into()));
        };
        f.seek(SeekFrom::Start(page_id * PAGE_SIZE as u64))?;
        f.write_all(&buf)?;
        self.page_count.fetch_max(page_id + 1, Ordering::SeqCst);
        Ok(())
    }

    /// 读整页并校验（复用调用方提供的栈缓冲，零额外堆拷贝）：越界 / 页号错位 / crc 不匹配 → Corruption
    /// 锁内仅执行物理读取，CRC 与页号校验统一在释放文件锁后进行；Unix 使用共享读锁 + `read_exact_at`。
    pub fn read_page_into(
        &self,
        page_id: u64,
        buf: &mut [u8; PAGE_SIZE],
    ) -> Result<(), StorageError> {
        if page_id >= self.page_count.load(Ordering::SeqCst) {
            return Err(StorageError::Corruption(format!("页 {page_id} 越界")));
        }
        #[cfg(unix)]
        {
            let guard = file_read(&self.file)?;
            if page_id >= self.page_count.load(Ordering::SeqCst) {
                return Err(StorageError::Corruption(format!("页 {page_id} 越界")));
            }
            let Some(f) = guard.as_ref() else {
                return Err(StorageError::Corruption("readonly empty page store".into()));
            };
            f.read_exact_at(buf, page_id * PAGE_SIZE as u64)?;
            drop(guard);
        }
        #[cfg(not(unix))]
        {
            let mut guard = lock(&self.file)?;
            if page_id >= self.page_count.load(Ordering::SeqCst) {
                return Err(StorageError::Corruption(format!("页 {page_id} 越界")));
            }
            let Some(f) = guard.as_mut() else {
                return Err(StorageError::Corruption("readonly empty page store".into()));
            };
            f.seek(SeekFrom::Start(page_id * PAGE_SIZE as u64))?;
            f.read_exact(buf)?;
            drop(guard);
        }
        let stored_id = u64::from_le_bytes(buf[..8].try_into().unwrap());
        let stored_crc = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        if stored_id != page_id {
            return Err(StorageError::Corruption(format!(
                "页号错位 {stored_id} != {page_id}"
            )));
        }
        if crc32fast::hash(&buf[PAGE_HEADER_SIZE..]) != stored_crc {
            return Err(StorageError::Corruption(format!(
                "页 {page_id} checksum 不匹配"
            )));
        }
        Ok(())
    }

    /// 读整页并校验：越界 / 页号错位 / crc 不匹配 → Corruption
    /// 锁内仅执行物理读取，CRC 与页号校验统一在释放文件锁后进行；Unix 使用共享读锁 + `read_exact_at`。
    pub fn read_page(&self, page_id: u64) -> Result<[u8; PAGE_SIZE], StorageError> {
        let mut buf = [0u8; PAGE_SIZE];
        self.read_page_into(page_id, &mut buf)?;
        Ok(buf)
    }

    /// 截断到 n 页（索引整体重写时用）
    pub fn truncate_pages(&self, n: u64) -> Result<(), StorageError> {
        #[cfg(unix)]
        let mut guard = file_write(&self.file)?;
        #[cfg(not(unix))]
        let mut guard = lock(&self.file)?;
        let Some(f) = guard.as_mut() else {
            return Err(StorageError::Corruption("readonly empty page store".into()));
        };
        f.set_len(n * PAGE_SIZE as u64)?;
        self.page_count.store(n, Ordering::SeqCst);
        Ok(())
    }

    /// 影子写提交（批 A T5 审查修复 C1）：tmp 影子文件（调用方已写满并 sync）原子改名
    /// 覆盖本 store 的目标文件，并重开句柄 + 按新文件长度重置页计数。
    /// 同目录 rename 在 NTFS/Linux 均为原子替换；旧句柄在改名后被替换 drop
    /// （Rust 默认 share 模式含 FILE_SHARE_DELETE，Windows 上允许覆盖打开中的文件）。
    /// 崩溃窗口推演见 disk.rs checkpoint 注释：正式文件因此永远是某一代完整快照，
    /// 不存在"truncate 后写一半"的中间态。
    pub fn replace_with(&self, tmp_path: &Path, target_path: &Path) -> Result<(), StorageError> {
        #[cfg(unix)]
        let mut guard = file_write(&self.file)?;
        #[cfg(not(unix))]
        let mut guard = lock(&self.file)?;
        if guard.is_none() {
            return Err(StorageError::Corruption("readonly empty page store".into()));
        }
        std::fs::rename(tmp_path, target_path)?;
        let newf = OpenOptions::new()
            .read(true)
            .write(true)
            .open(target_path)?;
        let pc = newf.metadata()?.len() / PAGE_SIZE as u64;
        *guard = Some(newf); // 旧句柄（已被覆盖/删除待定）随 drop 释放
        self.page_count.store(pc, Ordering::SeqCst);
        Ok(())
    }

    /// fsync 落盘
    pub fn sync(&self) -> Result<(), StorageError> {
        #[cfg(unix)]
        {
            if let Some(ref f) = *file_read(&self.file)? {
                f.sync_all()?;
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(ref f) = *lock(&self.file)? {
                f.sync_all()?;
            }
        }
        Ok(())
    }

    /// 建议内核回收阴影写入完成后的 OS 页缓存（失败静默忽略）
    pub fn advise_dontneed(&self) {
        #[cfg(unix)]
        if let Ok(guard) = file_read(&self.file) {
            if let Some(ref f) = *guard {
                crate::cold::page_hint::advise_file_dontneed(f);
            }
        }
        #[cfg(not(unix))]
        if let Ok(guard) = lock(&self.file) {
            if let Some(ref f) = *guard {
                crate::cold::page_hint::advise_file_dontneed(f);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_readonly_rejects_non_page_multiple_length() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("spo.dat");
        {
            let mut f = File::create(&p).unwrap();
            f.write_all(&vec![0u8; PAGE_SIZE + 17]).unwrap();
            f.sync_all().unwrap();
        }
        let err = match PageStore::open_readonly(&p) {
            Ok(_) => panic!("expected Corruption for non-page-multiple length"),
            Err(e) => e,
        };
        assert!(matches!(err, StorageError::Corruption(_)), "err={err:?}");

        let err_opt = match PageStore::open_readonly_optional(&p, 0) {
            Ok(_) => panic!("expected Corruption for non-page-multiple optional length"),
            Err(e) => e,
        };
        assert!(
            matches!(err_opt, StorageError::Corruption(_)),
            "err={err_opt:?}"
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().len(),
            (PAGE_SIZE + 17) as u64,
            "open_readonly* must not truncate file"
        );
    }
}
