//! `#214`/`#224` `RCIC v1` 批并行流式构建器（`RcicStreamingWriter` 直切面零拷贝编码 + 兼容入口）。

use crate::cold::codec::{encode_block_24, encode_block_32};
use crate::cold::format::{
    RcicWriteParams, SectionDesc, SectionKind, FLAG_CHECKPOINT_BOUND, FLAG_V8_AUTHORITATIVE,
    RCIC_FOOTER_SIZE, RCIC_GRAPH_SUMMARY_ENTRY_SIZE, RCIC_GRAPH_SUMMARY_OFF, RCIC_HEADER_SIZE,
    RCIC_MAGIC, RCIC_SECTION_COUNT, RCIC_SECTION_DESC_SIZE, RCIC_SECTION_TABLE_OFF, RCIC_VERSION,
    RCIE_MAGIC,
};
use crate::cold::writer::encode_section_desc;
use crate::cold::writer_par_enc::{write_section_iter_par, write_section_slice_par};
use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const DATA_BUF_BYTES: usize = 1024 * 1024;
const DIR_BUF_BYTES: usize = 256 * 1024;

struct SpoolGuard(Option<PathBuf>);
impl Drop for SpoolGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn r24_key(r: Rec24) -> [u64; 4] {
    [0, r.a, r.b, r.c]
}

fn r32_key(r: Rec32) -> [u64; 4] {
    [r.g, r.a, r.b, r.c]
}

/// 分区级流式并行 `RCIC v1` 构建器（严格按 `0..=5` 顺序写出，支持直切面与外部迭代器混用）。
pub struct RcicStreamingWriter {
    tmp_path: PathBuf,
    final_path: PathBuf,
    dir_tmp: PathBuf,
    params: RcicWriteParams,
    default_count: u64,
    named_count: u64,
    graph_summaries: Vec<(u64, u64)>,
    dir_start_off: u64,
    dir_total_len: u64,
    data_start_off: u64,
    data_cursor: u64,
    sections: [SectionDesc; RCIC_SECTION_COUNT],
    data_w: BufWriter<File>,
    dir_w: BufWriter<File>,
    threads: usize,
    next_section: usize,
    _dir_guard: SpoolGuard,
    tmp_guard: SpoolGuard,
}

impl RcicStreamingWriter {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        tmp_path: &Path,
        final_path: &Path,
        params: &RcicWriteParams,
        default_count: u64,
        named_count: u64,
        graph_summaries: &[(u64, u64)],
        threads: usize,
    ) -> Result<Self, StorageError> {
        if (params.flags & !(FLAG_CHECKPOINT_BOUND | FLAG_V8_AUTHORITATIVE)) != 0 {
            return Err(StorageError::Corruption("rcic write unknown flags".into()));
        }
        let mut sum_named = 0u64;
        for (idx, &(gid, cnt)) in graph_summaries.iter().enumerate() {
            if cnt == 0 || (idx > 0 && graph_summaries[idx - 1].0 >= gid) {
                return Err(StorageError::Corruption(
                    "rcic graph summaries must be strictly ascending & non-zero".into(),
                ));
            }
            sum_named = sum_named
                .checked_add(cnt)
                .ok_or_else(|| StorageError::Corruption("named count overflow".into()))?;
        }
        if sum_named != named_count {
            return Err(StorageError::Corruption(
                "rcic graph summary sum mismatch".into(),
            ));
        }

        let dir_tmp = tmp_path.with_extension("dir.tmp");
        let dir_guard = SpoolGuard(Some(dir_tmp.clone()));
        let tmp_guard = SpoolGuard(Some(tmp_path.to_path_buf()));

        let g_cnt = graph_summaries.len() as u64;
        let dir_start_off = RCIC_GRAPH_SUMMARY_OFF + g_cnt * RCIC_GRAPH_SUMMARY_ENTRY_SIZE as u64;
        let kinds = [
            SectionKind::Spo,
            SectionKind::Pos,
            SectionKind::Osp,
            SectionKind::Gspo,
            SectionKind::Gosp,
            SectionKind::Gpos,
        ];
        let counts = [
            default_count,
            default_count,
            default_count,
            named_count,
            named_count,
            named_count,
        ];
        let empty_desc = SectionDesc {
            kind: SectionKind::Spo,
            record_count: 0,
            block_count: 0,
            dir_off: 0,
            dir_len: 0,
            data_off: 0,
            data_end: 0,
            min_key: [0; 4],
            max_key: [0; 4],
        };
        let mut sections = [empty_desc; RCIC_SECTION_COUNT];
        let mut cur_dir = dir_start_off;
        for i in 0..RCIC_SECTION_COUNT {
            let rc = counts[i];
            let bc = rc.div_ceil(COLD_BLOCK_CAP as u64);
            let dl = bc * kinds[i].entry_size() as u64;
            sections[i] = SectionDesc {
                kind: kinds[i],
                record_count: rc,
                block_count: bc,
                dir_off: if rc == 0 { 0 } else { cur_dir },
                dir_len: dl,
                ..empty_desc
            };
            cur_dir += dl;
        }
        let dir_total_len = cur_dir - dir_start_off;
        let data_start_off = cur_dir;

        let raw_file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(tmp_path)?;
        let mut data_w = BufWriter::with_capacity(DATA_BUF_BYTES, raw_file);
        let zeros = [0u8; 4096];
        let mut rem = data_start_off;
        while rem > 0 {
            let chunk = rem.min(4096) as usize;
            data_w.write_all(&zeros[..chunk])?;
            rem -= chunk as u64;
        }
        data_w.flush()?;
        let dir_w = BufWriter::with_capacity(
            DIR_BUF_BYTES,
            OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&dir_tmp)?,
        );

        Ok(Self {
            tmp_path: tmp_path.to_path_buf(),
            final_path: final_path.to_path_buf(),
            dir_tmp,
            _dir_guard: dir_guard,
            tmp_guard,
            params: params.clone(),
            default_count,
            named_count,
            graph_summaries: graph_summaries.to_vec(),
            dir_start_off,
            dir_total_len,
            data_start_off,
            data_cursor: data_start_off,
            sections,
            data_w,
            dir_w,
            threads: threads.max(1),
            next_section: 0,
        })
    }

    fn expect_section(&mut self, sec_idx: usize, want_rec32: bool) -> Result<(), StorageError> {
        if self.next_section != sec_idx || sec_idx >= RCIC_SECTION_COUNT {
            return Err(StorageError::Corruption(format!(
                "rcic section out of order: expected={} got={sec_idx}",
                self.next_section
            )));
        }
        let is_rec32 = sec_idx >= 3;
        if is_rec32 != want_rec32 {
            return Err(StorageError::Corruption(format!(
                "rcic section {sec_idx} record width mismatch"
            )));
        }
        Ok(())
    }

    pub fn write_section_slice_24(
        &mut self,
        sec_idx: usize,
        rows: &[Rec24],
    ) -> Result<(), StorageError> {
        self.expect_section(sec_idx, false)?;
        write_section_slice_par(
            &mut self.data_w,
            &mut self.dir_w,
            &mut self.sections[sec_idx],
            false,
            rows,
            self.threads,
            &mut self.data_cursor,
            encode_block_24,
            r24_key,
        )?;
        self.next_section += 1;
        Ok(())
    }

    pub fn write_section_slice_32(
        &mut self,
        sec_idx: usize,
        rows: &[Rec32],
    ) -> Result<(), StorageError> {
        self.expect_section(sec_idx, true)?;
        write_section_slice_par(
            &mut self.data_w,
            &mut self.dir_w,
            &mut self.sections[sec_idx],
            true,
            rows,
            self.threads,
            &mut self.data_cursor,
            encode_block_32,
            r32_key,
        )?;
        self.next_section += 1;
        Ok(())
    }

    pub fn write_section_iter_24<I>(&mut self, sec_idx: usize, iter: I) -> Result<(), StorageError>
    where
        I: Iterator<Item = Result<Rec24, StorageError>>,
    {
        self.expect_section(sec_idx, false)?;
        write_section_iter_par(
            &mut self.data_w,
            &mut self.dir_w,
            &mut self.sections[sec_idx],
            false,
            iter,
            self.threads,
            &mut self.data_cursor,
            encode_block_24,
            r24_key,
        )?;
        self.next_section += 1;
        Ok(())
    }

    pub fn write_section_iter_32<I>(&mut self, sec_idx: usize, iter: I) -> Result<(), StorageError>
    where
        I: Iterator<Item = Result<Rec32, StorageError>>,
    {
        self.expect_section(sec_idx, true)?;
        write_section_iter_par(
            &mut self.data_w,
            &mut self.dir_w,
            &mut self.sections[sec_idx],
            true,
            iter,
            self.threads,
            &mut self.data_cursor,
            encode_block_32,
            r32_key,
        )?;
        self.next_section += 1;
        Ok(())
    }

    pub fn finish(mut self) -> Result<u64, StorageError> {
        if self.next_section != RCIC_SECTION_COUNT {
            return Err(StorageError::Corruption(format!(
                "rcic finish before all sections written: {}/{RCIC_SECTION_COUNT}",
                self.next_section
            )));
        }
        self.data_w.flush()?;
        let mut f = self
            .data_w
            .into_inner()
            .map_err(|e| StorageError::Io(e.into_error()))?;
        self.dir_w.flush()?;
        drop(self.dir_w);

        f.seek(SeekFrom::Start(RCIC_GRAPH_SUMMARY_OFF))?;
        for &(gid, cnt) in &self.graph_summaries {
            f.write_all(&gid.to_le_bytes())?;
            f.write_all(&cnt.to_le_bytes())?;
        }
        f.seek(SeekFrom::Start(self.dir_start_off))?;
        let mut dr = BufReader::with_capacity(DIR_BUF_BYTES, File::open(&self.dir_tmp)?);
        let mut copy_buf = vec![0u8; DIR_BUF_BYTES];
        let mut copied = 0u64;
        loop {
            let n = dr.read(&mut copy_buf)?;
            if n == 0 {
                break;
            }
            f.write_all(&copy_buf[..n])?;
            copied += n as u64;
        }
        drop(dr);
        if copied != self.dir_total_len {
            return Err(StorageError::Corruption(format!(
                "rcic dir.tmp length mismatch: copied={copied} expected={}",
                self.dir_total_len
            )));
        }
        f.seek(SeekFrom::Start(RCIC_SECTION_TABLE_OFF))?;
        let mut desc_buf = [0u8; RCIC_SECTION_DESC_SIZE];
        for s in &self.sections {
            encode_section_desc(s, &mut desc_buf);
            f.write_all(&desc_buf)?;
        }
        f.flush()?;

        f.seek(SeekFrom::Start(RCIC_SECTION_TABLE_OFF))?;
        let mut hasher = crc32fast::Hasher::new();
        let mut stream = [0u8; 4096];
        let mut to_hash = self.data_start_off - RCIC_SECTION_TABLE_OFF;
        while to_hash > 0 {
            let n = to_hash.min(4096) as usize;
            f.read_exact(&mut stream[..n])?;
            hasher.update(&stream[..n]);
            to_hash -= n as u64;
        }
        let dir_crc32 = hasher.finalize();

        let g_cnt = self.graph_summaries.len() as u64;
        let mut hdr = [0u8; RCIC_HEADER_SIZE];
        hdr[0..4].copy_from_slice(&RCIC_MAGIC);
        hdr[4..8].copy_from_slice(&RCIC_VERSION.to_le_bytes());
        hdr[8..12].copy_from_slice(&self.params.flags.to_le_bytes());
        hdr[12..16].copy_from_slice(&self.params.tenant.to_le_bytes());
        hdr[16..24].copy_from_slice(&self.params.super_gen.to_le_bytes());
        hdr[24..32].copy_from_slice(&self.params.last_ckpt_txid.to_le_bytes());
        hdr[32..36].copy_from_slice(&self.params.spo_pages.to_le_bytes());
        hdr[36..40].copy_from_slice(&self.params.gspo_pages.to_le_bytes());
        hdr[40..48].copy_from_slice(&self.params.spo_digest.to_le_bytes());
        hdr[48..56].copy_from_slice(&self.params.gspo_digest.to_le_bytes());
        hdr[56..64].copy_from_slice(&self.default_count.to_le_bytes());
        hdr[64..72].copy_from_slice(&self.named_count.to_le_bytes());
        hdr[72..80].copy_from_slice(&g_cnt.to_le_bytes());
        hdr[80..88].copy_from_slice(&RCIC_SECTION_TABLE_OFF.to_le_bytes());
        hdr[88..96].copy_from_slice(&self.dir_start_off.to_le_bytes());
        hdr[96..104].copy_from_slice(&self.dir_total_len.to_le_bytes());
        hdr[104..112].copy_from_slice(&self.data_start_off.to_le_bytes());
        hdr[112..116].copy_from_slice(&dir_crc32.to_le_bytes());
        let header_crc32 = crc32fast::hash(&hdr[0..124]);
        hdr[124..128].copy_from_slice(&header_crc32.to_le_bytes());
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&hdr)?;

        let total_file_len = self.data_cursor + RCIC_FOOTER_SIZE as u64;
        let mut ftr = [0u8; RCIC_FOOTER_SIZE];
        ftr[0..4].copy_from_slice(&RCIE_MAGIC);
        ftr[4..8].copy_from_slice(&dir_crc32.to_le_bytes());
        ftr[8..16].copy_from_slice(&total_file_len.to_le_bytes());
        ftr[16..20].copy_from_slice(&header_crc32.to_le_bytes());
        let footer_crc32 = crc32fast::hash(&ftr[0..20]);
        ftr[20..24].copy_from_slice(&footer_crc32.to_le_bytes());
        f.seek(SeekFrom::Start(self.data_cursor))?;
        f.write_all(&ftr)?;
        f.sync_all()?;
        crate::cold::page_hint::advise_file_dontneed_if_large(
            &f,
            crate::cold::page_hint::LIVE_COLD_SEGMENT_ADVISE_MIN_BYTES,
        );
        drop(f);
        let bytes = std::fs::metadata(&self.tmp_path)?.len();
        std::fs::rename(&self.tmp_path, &self.final_path)?;
        self.tmp_guard.0 = None;
        Ok(bytes)
    }
}

#[allow(clippy::too_many_arguments)]
pub fn write_rcic_from_sorted_parallel<I0, I1, I2, I3, I4, I5>(
    tmp_path: &Path,
    final_path: &Path,
    params: &RcicWriteParams,
    default_count: u64,
    named_count: u64,
    graph_summaries: &[(u64, u64)],
    spo: I0,
    pos: I1,
    osp: I2,
    gspo: I3,
    gosp: I4,
    gpos: I5,
    threads: usize,
) -> Result<u64, StorageError>
where
    I0: Iterator<Item = Result<Rec24, StorageError>>,
    I1: Iterator<Item = Result<Rec24, StorageError>>,
    I2: Iterator<Item = Result<Rec24, StorageError>>,
    I3: Iterator<Item = Result<Rec32, StorageError>>,
    I4: Iterator<Item = Result<Rec32, StorageError>>,
    I5: Iterator<Item = Result<Rec32, StorageError>>,
{
    let mut w = RcicStreamingWriter::create(
        tmp_path,
        final_path,
        params,
        default_count,
        named_count,
        graph_summaries,
        threads,
    )?;
    w.write_section_iter_24(0, spo)?;
    w.write_section_iter_24(1, pos)?;
    w.write_section_iter_24(2, osp)?;
    w.write_section_iter_32(3, gspo)?;
    w.write_section_iter_32(4, gosp)?;
    w.write_section_iter_32(5, gpos)?;
    w.finish()
}
