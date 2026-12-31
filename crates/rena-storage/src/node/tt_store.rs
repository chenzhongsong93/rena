//! triple_term 外置表（`tt.dat`，56B 记录；reifier 倒排已拆分至 `rix_store.rs`）。
//!
//! **56B 记录** = `s_hash(16) + p_hash(16) + o_hash(16) + flags(8)`；
//! 表键 = triple term 的 16B 结构哈希（句柄即哈希，ADR-CE8）。

#[cfg_attr(target_arch = "wasm32", allow(unused_imports))]
pub use super::rix_store::RIX_RECORD_V7_SIZE;
pub use super::rix_store::{RixOpV7, RixOpenRecords, RixStore};
use crate::error::StorageError;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const TT_BUF_CAP: usize = 64 * 1024;

/// 56B 外置表记录（ADR-009 钉版布局）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtRecord {
    pub s_hash: u128,
    pub p_hash: u128,
    pub o_hash: u128,
    pub flags: u64,
}

/// 成员类别位（flags bits 8-11；p 恒 NN 不占位）
pub const TT_MEMBER_NN: u64 = 0;
pub const TT_MEMBER_BN: u64 = 1;
pub const TT_MEMBER_LIT: u64 = 2;
pub const TT_MEMBER_TRIPLE: u64 = 3;

impl TtRecord {
    /// s 成员类别
    pub fn s_kind(&self) -> u64 {
        (self.flags >> 8) & 0x3
    }
    /// o 成员类别
    pub fn o_kind(&self) -> u64 {
        (self.flags >> 10) & 0x3
    }

    pub fn is_valid_flags(flags: u64) -> bool {
        (flags & !0x0F03) == 0
    }

    pub fn to_bytes(&self) -> [u8; 56] {
        let mut b = [0u8; 56];
        b[..16].copy_from_slice(&self.s_hash.to_le_bytes());
        b[16..32].copy_from_slice(&self.p_hash.to_le_bytes());
        b[32..48].copy_from_slice(&self.o_hash.to_le_bytes());
        b[48..56].copy_from_slice(&self.flags.to_le_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; 56]) -> Self {
        Self {
            s_hash: u128::from_le_bytes(b[..16].try_into().unwrap()),
            p_hash: u128::from_le_bytes(b[16..32].try_into().unwrap()),
            o_hash: u128::from_le_bytes(b[32..48].try_into().unwrap()),
            flags: u64::from_le_bytes(b[48..56].try_into().unwrap()),
        }
    }
}

/// tt.dat 记录头：crc(4) + tt_hash(16)
const TT_HEADER: u64 = 20;
pub(crate) const TT_RECORD_SIZE: u64 = TT_HEADER + 56;

fn validate_tt_frame(buf: &[u8; 76]) -> Option<(u128, TtRecord)> {
    let crc = u32::from_le_bytes(buf[..4].try_into().ok()?);
    if crc32fast::hash(&buf[4..76]) != crc {
        return None;
    }
    let tt_hash = u128::from_le_bytes(buf[4..20].try_into().ok()?);
    let rec_bytes: &[u8; 56] = buf[20..76].try_into().ok()?;
    let rec = TtRecord::from_bytes(rec_bytes);
    if !TtRecord::is_valid_flags(rec.flags) {
        return None;
    }
    Some((tt_hash, rec))
}

/// 扫描坏区 `[corrupt_pos..len_total]` 之后是否仍存在任何合法 76B TT 帧（区分中段损坏与真残尾，V6-B10）
fn has_valid_tt_record_after(
    f: &mut File,
    corrupt_pos: u64,
    len_total: u64,
) -> Result<bool, StorageError> {
    if len_total.saturating_sub(corrupt_pos) <= TT_RECORD_SIZE {
        return Ok(false);
    }
    let near_start = corrupt_pos + 1;
    let near_end = len_total.min(corrupt_pos + TT_RECORD_SIZE + 4096);
    if near_end >= near_start + TT_RECORD_SIZE {
        let mut window = vec![0u8; (near_end - near_start) as usize];
        f.seek(SeekFrom::Start(near_start))?;
        f.read_exact(&mut window)?;
        for chunk in window.windows(TT_RECORD_SIZE as usize) {
            let arr: &[u8; 76] = chunk.try_into().unwrap();
            if validate_tt_frame(arr).is_some() {
                return Ok(true);
            }
        }
    }
    let mut probe = corrupt_pos + TT_RECORD_SIZE;
    let mut buf = [0u8; 76];
    while probe + TT_RECORD_SIZE <= len_total {
        f.seek(SeekFrom::Start(probe))?;
        if f.read_exact(&mut buf).is_err() {
            break;
        }
        if validate_tt_frame(&buf).is_some() {
            return Ok(true);
        }
        probe += TT_RECORD_SIZE;
    }
    Ok(false)
}

/// append-only 56B 记录仓（打开阶段严格只读扫描，零 `set_len` 销毁现场）
pub struct TtStore {
    file: Option<BufWriter<File>>,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    path: PathBuf,
    readonly: bool,
    dirty: bool,
    write_end: u64,
    /// 打开时若遇到纯尾部残字节，`open_mode` 推迟截断至 Stage C 全通过后再由 `commit_pending_tail_truncate` 收尾
    pending_tail_truncate: Option<u64>,
}

pub(crate) type TtOpenWithEnd = (TtStore, Vec<(u128, TtRecord, u64)>);

impl TtStore {
    /// 打开并非破坏性扫描重建（尾截断延后至 `commit_pending_tail_truncate` / `sync`）
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<(Self, Vec<(u128, TtRecord)>), StorageError> {
        Self::open_mode(path, false)
    }

    #[cfg(test)]
    pub(crate) fn open_mode(
        path: &Path,
        readonly: bool,
    ) -> Result<(Self, Vec<(u128, TtRecord)>), StorageError> {
        Self::open_mode_from_offset(path, readonly, 0)
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn open_mode_with_end(
        path: &Path,
        readonly: bool,
    ) -> Result<TtOpenWithEnd, StorageError> {
        Self::open_mode_from_offset_with_end(path, readonly, 0)
    }

    #[cfg(test)]
    pub(crate) fn open_mode_from_offset(
        path: &Path,
        readonly: bool,
        start_offset: u64,
    ) -> Result<(Self, Vec<(u128, TtRecord)>), StorageError> {
        let (store, recs) = Self::open_mode_from_offset_with_end(path, readonly, start_offset)?;
        Ok((store, recs.into_iter().map(|(h, r, _)| (h, r)).collect()))
    }

    pub(crate) fn open_mode_from_offset_with_end(
        path: &Path,
        readonly: bool,
        start_offset: u64,
    ) -> Result<TtOpenWithEnd, StorageError> {
        if readonly && !path.exists() {
            if start_offset > 0 {
                return Err(StorageError::Corruption(
                    "tt.dat missing while .rtt covered_tt_len > 0".into(),
                ));
            }
            return Ok((
                Self {
                    file: None,
                    path: path.to_path_buf(),
                    readonly: true,
                    dirty: false,
                    write_end: 0,
                    pending_tail_truncate: None,
                },
                Vec::new(),
            ));
        }
        let mut f = OpenOptions::new()
            .read(true)
            .write(!readonly)
            .create(!readonly)
            .truncate(false)
            .open(path)?;
        let len_total = f.metadata()?.len();
        if start_offset > len_total || !start_offset.is_multiple_of(TT_RECORD_SIZE) {
            return Err(StorageError::Corruption(format!(
                "tt.dat invalid start_offset {start_offset} for len {len_total}"
            )));
        }
        let mut out = Vec::new();
        let mut pos = start_offset;
        loop {
            if pos + TT_RECORD_SIZE > len_total {
                break;
            }
            f.seek(SeekFrom::Start(pos))?;
            let mut buf = [0u8; 76];
            if f.read_exact(&mut buf).is_err() {
                return Err(StorageError::Corruption(format!(
                    "tt.dat short read at offset {pos}"
                )));
            }
            let Some((tt_hash, rec)) = validate_tt_frame(&buf) else {
                if has_valid_tt_record_after(&mut f, pos, len_total)? {
                    return Err(StorageError::Corruption(format!(
                        "tt.dat mid-file corruption at offset {pos} before subsequent valid frame"
                    )));
                }
                break;
            };
            pos += TT_RECORD_SIZE;
            out.push((tt_hash, rec, pos));
        }
        let pending_tail_truncate = (!readonly && pos < len_total).then_some(pos);
        f.seek(SeekFrom::Start(pos))?;
        Ok((
            Self {
                file: Some(BufWriter::with_capacity(TT_BUF_CAP, f)),
                path: path.to_path_buf(),
                readonly,
                dirty: false,
                write_end: pos,
                pending_tail_truncate,
            },
            out,
        ))
    }

    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// 刷盘 `tt.dat` 并返回严格帧对齐的已持久化字节边界（`sync` 后持互斥锁快照截断点）
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn sync_and_durable_len(&mut self) -> Result<u64, StorageError> {
        if self.readonly {
            let raw = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
            return Ok(raw - (raw % TT_RECORD_SIZE));
        }
        self.sync()?;
        if let Some(bw) = &mut self.file {
            Ok(bw.get_mut().stream_position()?)
        } else {
            Ok(0)
        }
    }

    /// Stage C 全引用验证通过后提交延迟尾部裁剪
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

    #[cfg(test)]
    pub(crate) fn pending_tail_truncate(&self) -> Option<u64> {
        self.pending_tail_truncate
    }

    /// 追加（单 76B 栈缓冲写入并返回帧尾偏移 `record_end`）
    pub fn append_with_end(&mut self, tt_hash: u128, rec: &TtRecord) -> Result<u64, StorageError> {
        if self.readonly {
            return Ok(self.write_end);
        }
        let hash_bytes = tt_hash.to_le_bytes();
        let rec_bytes = rec.to_bytes();
        let mut frame = [0u8; 76];
        frame[4..20].copy_from_slice(&hash_bytes);
        frame[20..76].copy_from_slice(&rec_bytes);
        let crc = crc32fast::hash(&frame[4..76]);
        frame[0..4].copy_from_slice(&crc.to_le_bytes());
        let f = self.file.as_mut().ok_or(StorageError::Unsupported)?;
        f.write_all(&frame)?;
        self.dirty = true;
        self.write_end += TT_RECORD_SIZE;
        Ok(self.write_end)
    }

    /// 追加（缓冲写盘；同 hash 重复追加由调用方查重——append-only 语义）
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn append(&mut self, tt_hash: u128, rec: &TtRecord) -> Result<(), StorageError> {
        self.append_with_end(tt_hash, rec).map(|_| ())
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
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rec(seed: u128) -> (u128, TtRecord) {
        (
            seed,
            TtRecord {
                s_hash: seed + 1,
                p_hash: seed + 2,
                o_hash: seed + 3,
                flags: (TT_MEMBER_NN << 8) | (TT_MEMBER_LIT << 10),
            },
        )
    }

    #[test]
    fn tt_store_mid_corruption_before_valid_frame_fails_without_truncating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tt.dat");
        let (h1, r1) = sample_rec(10);
        let (h2, r2) = sample_rec(20);
        let (h3, r3) = sample_rec(30);
        {
            let (mut store, recs) = TtStore::open(&path).unwrap();
            assert!(recs.is_empty());
            store.append(h1, &r1).unwrap();
            store.append(h2, &r2).unwrap();
            store.append(h3, &r3).unwrap();
            store.sync().unwrap();
        }
        let orig_bytes = std::fs::read(&path).unwrap();
        assert_eq!(orig_bytes.len() as u64, TT_RECORD_SIZE * 3);
        let mut corrupted = orig_bytes.clone();
        corrupted[TT_RECORD_SIZE as usize + 5] ^= 0xFF;
        std::fs::write(&path, &corrupted).unwrap();

        let err = match TtStore::open(&path) {
            Ok(_) => panic!("expected Corruption when TT3 follows corrupt TT2"),
            Err(e) => e,
        };
        assert!(matches!(err, StorageError::Corruption(_)), "err={err:?}");
        assert_eq!(std::fs::read(&path).unwrap(), corrupted);
    }

    #[test]
    fn tt_store_tail_truncation_is_deferred_until_commit_pending_tail_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tt.dat");
        let (h1, r1) = sample_rec(100);
        {
            let (mut store, _) = TtStore::open(&path).unwrap();
            store.append(h1, &r1).unwrap();
            store.sync().unwrap();
        }
        let mut bytes = std::fs::read(&path).unwrap();
        bytes.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0xEE]);
        std::fs::write(&path, &bytes).unwrap();
        let torn_len = bytes.len() as u64;

        let (mut store, recs) = TtStore::open(&path).unwrap();
        assert_eq!(recs, vec![(h1, r1)]);
        assert_eq!(store.pending_tail_truncate(), Some(TT_RECORD_SIZE));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), torn_len);
        store.commit_pending_tail_truncate().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), TT_RECORD_SIZE);

        let (h2, r2) = sample_rec(200);
        store.append(h2, &r2).unwrap();
        let durable = store.sync_and_durable_len().unwrap();
        assert_eq!(durable, TT_RECORD_SIZE * 2);
        drop(store);
        let (_, tail) = TtStore::open_mode_from_offset(&path, true, TT_RECORD_SIZE).unwrap();
        assert_eq!(tail, vec![(h2, r2)]);
    }
}
