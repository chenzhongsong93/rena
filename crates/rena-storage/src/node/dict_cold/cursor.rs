#![cfg_attr(target_arch = "wasm32", allow(dead_code))]
//! `#191` `RDIC v1` 有序块级流式游标（K 路归并专用）

use crate::cold::region::ColdSegmentHandle;
use crate::error::StorageError;
use crate::node::dict_cold::format::{
    block_byte_size, block_entry_count, SectionSlice, BLOCK_HEADER_SIZE, FWD_BLOCK_CAP,
    FWD_FULL_BLOCK_BYTES, FWD_REC_SIZE, STR_BLOCK_CAP, STR_FULL_BLOCK_BYTES, STR_REC_SIZE,
};
use crate::node::dict_cold::reader::{validate_fwd_block, validate_str_block};
use crate::node::dict_cold::reader_v2::{FwdRunCursorV2, StrRunCursorV2};
use crate::node::str_store::StrLoc;
use rena_rdf::dict::TermId;
use std::sync::Arc;

enum FwdRunCursorInner {
    V1(FwdRunCursorV1),
    V2(FwdRunCursorV2),
}

pub struct FwdRunCursor(FwdRunCursorInner);

impl FwdRunCursor {
    pub(super) fn new_v1(
        handle: Arc<ColdSegmentHandle>,
        data_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
        checkpoint_bound: bool,
    ) -> Result<Self, StorageError> {
        FwdRunCursorV1::new(handle, data_sec, total_count, block_count, checkpoint_bound)
            .map(|c| Self(FwdRunCursorInner::V1(c)))
    }

    pub(super) fn new_v2(
        handle: Arc<ColdSegmentHandle>,
        dir_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
        allow_tombstones: bool,
    ) -> Result<Self, StorageError> {
        FwdRunCursorV2::new(handle, dir_sec, total_count, block_count, allow_tombstones)
            .map(|c| Self(FwdRunCursorInner::V2(c)))
    }

    pub fn next_entry(&mut self) -> Result<Option<([u8; 40], TermId)>, StorageError> {
        match &mut self.0 {
            FwdRunCursorInner::V1(c) => c.next_entry(),
            FwdRunCursorInner::V2(c) => c.next_entry(),
        }
    }
}

pub struct FwdRunCursorV1 {
    handle: Arc<ColdSegmentHandle>,
    data_sec: SectionSlice,
    total_count: u64,
    block_count: u32,
    checkpoint_bound: bool,
    cur_block: u32,
    cur_idx: usize,
    cur_entry_count: usize,
    buf: Vec<u8>,
}

impl FwdRunCursorV1 {
    pub(super) fn new(
        handle: Arc<ColdSegmentHandle>,
        data_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
        checkpoint_bound: bool,
    ) -> Result<Self, StorageError> {
        let mut s = Self {
            handle,
            data_sec,
            total_count,
            block_count,
            checkpoint_bound,
            cur_block: 0,
            cur_idx: 0,
            cur_entry_count: 0,
            buf: Vec::with_capacity(FWD_FULL_BLOCK_BYTES),
        };
        if s.block_count > 0 {
            s.load_block(0)?;
        }
        Ok(s)
    }

    fn load_block(&mut self, blk: u32) -> Result<(), StorageError> {
        let count = block_entry_count(self.total_count, blk, FWD_BLOCK_CAP);
        let bytes = block_byte_size(count, FWD_REC_SIZE);
        let off = self.data_sec.offset + (blk as u64) * (FWD_FULL_BLOCK_BYTES as u64);
        self.buf.resize(bytes, 0);
        self.handle.region()?.read_into(off, &mut self.buf)?;
        validate_fwd_block(&self.buf, count, None, self.checkpoint_bound)?;
        self.cur_block = blk;
        self.cur_idx = 0;
        self.cur_entry_count = count;
        Ok(())
    }

    pub fn next_entry(&mut self) -> Result<Option<([u8; 40], TermId)>, StorageError> {
        while self.cur_block < self.block_count {
            if self.cur_idx < self.cur_entry_count {
                let off = BLOCK_HEADER_SIZE + self.cur_idx * FWD_REC_SIZE;
                let k: [u8; 40] = self.buf[off..off + 40].try_into().unwrap();
                let v = u64::from_le_bytes(self.buf[off + 40..off + 48].try_into().unwrap());
                self.cur_idx += 1;
                return Ok(Some((k, v)));
            }
            let next_blk = self.cur_block + 1;
            if next_blk >= self.block_count {
                self.cur_block = next_blk;
                break;
            }
            self.load_block(next_blk)?;
        }
        Ok(None)
    }
}

pub(crate) enum StrRunCursor {
    V1(StrRunCursorV1),
    V2(StrRunCursorV2),
}

impl StrRunCursor {
    pub(super) fn new_v1(
        handle: Arc<ColdSegmentHandle>,
        data_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
    ) -> Result<Self, StorageError> {
        StrRunCursorV1::new(handle, data_sec, total_count, block_count).map(Self::V1)
    }

    pub(super) fn new_v2(
        handle: Arc<ColdSegmentHandle>,
        dir_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
    ) -> Result<Self, StorageError> {
        StrRunCursorV2::new(handle, dir_sec, total_count, block_count).map(Self::V2)
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<(u128, StrLoc)>, StorageError> {
        match self {
            Self::V1(c) => c.next_entry(),
            Self::V2(c) => c.next_entry(),
        }
    }
}

pub(crate) struct StrRunCursorV1 {
    handle: Arc<ColdSegmentHandle>,
    data_sec: SectionSlice,
    total_count: u64,
    block_count: u32,
    cur_block: u32,
    cur_idx: usize,
    cur_entry_count: usize,
    buf: Vec<u8>,
}

impl StrRunCursorV1 {
    pub(super) fn new(
        handle: Arc<ColdSegmentHandle>,
        data_sec: SectionSlice,
        total_count: u64,
        block_count: u32,
    ) -> Result<Self, StorageError> {
        let mut s = Self {
            handle,
            data_sec,
            total_count,
            block_count,
            cur_block: 0,
            cur_idx: 0,
            cur_entry_count: 0,
            buf: Vec::with_capacity(STR_FULL_BLOCK_BYTES),
        };
        if s.block_count > 0 {
            s.load_block(0)?;
        }
        Ok(s)
    }

    fn load_block(&mut self, blk: u32) -> Result<(), StorageError> {
        let count = block_entry_count(self.total_count, blk, STR_BLOCK_CAP);
        let bytes = block_byte_size(count, STR_REC_SIZE);
        let off = self.data_sec.offset + (blk as u64) * (STR_FULL_BLOCK_BYTES as u64);
        self.buf.resize(bytes, 0);
        self.handle.region()?.read_into(off, &mut self.buf)?;
        validate_str_block(&self.buf, count, None)?;
        self.cur_block = blk;
        self.cur_idx = 0;
        self.cur_entry_count = count;
        Ok(())
    }

    pub(crate) fn next_entry(&mut self) -> Result<Option<(u128, StrLoc)>, StorageError> {
        while self.cur_block < self.block_count {
            if self.cur_idx < self.cur_entry_count {
                let off = BLOCK_HEADER_SIZE + self.cur_idx * STR_REC_SIZE;
                let h = u128::from_be_bytes(self.buf[off..off + 16].try_into().unwrap());
                let offset = u64::from_le_bytes(self.buf[off + 16..off + 24].try_into().unwrap());
                let len = u32::from_le_bytes(self.buf[off + 24..off + 28].try_into().unwrap());
                self.cur_idx += 1;
                return Ok(Some((h, StrLoc { offset, len })));
            }
            let next_blk = self.cur_block + 1;
            if next_blk >= self.block_count {
                self.cur_block = next_blk;
                break;
            }
            self.load_block(next_blk)?;
        }
        Ok(None)
    }
}
