//! `#191` 零堆 64B Cache-Line Blocked Bloom Filter
//!
//! 物理布局与字长/大小端完全解耦：
//! - 每块 64 字节 = 512 bits，`~10 bits/key`：`bloom_blocks = ((entry_count * 10 + 511) / 512).max(1)`；
//! - `k = 6` 个探针位置 `pos_i` 直接按字节与比特掩码作用于 `[u8; 64]`：
//!   `byte_idx = (pos_i >> 3) as usize; bit_mask = 1u8 << (pos_i & 7);`
//! - 查询仅借用 `ColdRegion::read_slice_or(offset, 64, &mut scratch)`，0 B 常驻堆开销；
//! - 写盘期间全部 Bloom 块同步受文件 `dir_crc32` 保护，彻底封死磁盘 `1->0` 比特翻转导致漏查。

use crate::cold::region::ColdRegion;
use crate::error::StorageError;
use crate::node::dict_cold::rdi_corrupt;

/// 单条缓存行 64B = 512 bits Blocked Bloom Filter
pub const BLOOM_BLOCK_BYTES: usize = 64;
/// 每个 key 的哈希探针次数
pub const BLOOM_NUM_PROBES: usize = 6;
/// 每个 key 目标比特负载（约 10 bits/key → ~0.9% 假阳性率）
pub const BLOOM_BITS_PER_KEY: u64 = 10;

#[inline]
pub fn compute_bloom_block_count(entry_count: u64) -> Result<u32, StorageError> {
    if entry_count == 0 {
        return Ok(0);
    }
    let blocks = entry_count
        .saturating_mul(BLOOM_BITS_PER_KEY)
        .saturating_add(511)
        / 512;
    let clamped = blocks.max(1);
    u32::try_from(clamped)
        .map_err(|_| rdi_corrupt(format!("bloom_blocks overflow for {entry_count}")))
}

#[inline]
pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
pub(crate) fn hash_u64_key(k: u64) -> (u64, u64) {
    (
        splitmix64(k ^ 0x517C_C1B7_2722_0A95),
        splitmix64(k.rotate_left(23) ^ 0x9E37_79B9_7F4A_7C15),
    )
}

/// 为 40B `EncodedTerm` 生成 128-bit 双独立混合哈希 `(lo, hi)`（覆盖全 40B，零外部依赖）
#[inline]
pub fn hash_fwd_key(enc: &[u8; 40]) -> (u64, u64) {
    let mut lo = 0x517C_C1B7_2722_0A95_u64;
    let mut hi = 0x9E37_79B9_7F4A_7C15_u64;
    for (idx, chunk) in enc.chunks_exact(8).enumerate() {
        let w = u64::from_le_bytes(chunk.try_into().unwrap());
        lo = splitmix64(lo ^ w.wrapping_add((idx as u64).wrapping_mul(0x94D0_49BB_1331_11EB)));
        hi = splitmix64(hi.rotate_left(19) ^ w ^ lo);
    }
    (splitmix64(lo), splitmix64(hi ^ lo.rotate_right(29)))
}

/// 为 `str_index` 的 128-bit 帧哈希拆出 `(lo, hi)`（再做一次快速混淆消除局部相关）
#[inline]
pub fn hash_str_key(hash: u128) -> (u64, u64) {
    let lo = hash as u64;
    let hi = (hash >> 64) as u64;
    (splitmix64(lo ^ hi.rotate_left(13)), splitmix64(hi ^ lo))
}

#[inline]
pub fn bloom_probe_positions(
    lo: u64,
    hi: u64,
    bloom_blocks: u32,
) -> (usize, [u16; BLOOM_NUM_PROBES]) {
    let block_idx = (lo as usize) % (bloom_blocks as usize);
    let odd_lo = lo | 1;
    let mut positions = [0u16; BLOOM_NUM_PROBES];
    for (i, slot) in positions.iter_mut().enumerate() {
        let pos =
            (hi.wrapping_add((i as u64).wrapping_mul(odd_lo))).rotate_left(i as u32 * 7) & 511;
        *slot = pos as u16;
    }
    (block_idx, positions)
}

/// 向 64B Bloom 块缓冲写入单键 `k = 6` 比特（大小端与字长无关的 `[u8; 64]` 字节映射）
#[inline]
pub fn insert_into_block(block: &mut [u8], pos: &[u16; BLOOM_NUM_PROBES]) {
    debug_assert_eq!(block.len(), BLOOM_BLOCK_BYTES);
    for &p in pos {
        let byte_idx = (p >> 3) as usize;
        let bit_mask = 1u8 << (p & 7);
        block[byte_idx] |= bit_mask;
    }
}

/// 零堆向完整 `ColdRegion` 探测指定键是否可能存在
#[inline]
pub fn region_may_contain(
    region: &ColdRegion,
    bloom_off: u64,
    bloom_blocks: u32,
    lo: u64,
    hi: u64,
    scratch: &mut Vec<u8>,
) -> Result<bool, StorageError> {
    if bloom_blocks == 0 {
        return Ok(false);
    }
    let (block_idx, positions) = bloom_probe_positions(lo, hi, bloom_blocks);
    let offset = bloom_off
        .checked_add((block_idx as u64) * (BLOOM_BLOCK_BYTES as u64))
        .ok_or_else(|| rdi_corrupt("bloom probe offset overflow"))?;
    let block = region.read_slice_or(offset, BLOOM_BLOCK_BYTES, scratch)?;
    for p in positions {
        let byte_idx = (p >> 3) as usize;
        let bit_mask = 1u8 << (p & 7);
        if (block[byte_idx] & bit_mask) == 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn bloom_64b_zero_false_negative_and_reasonable_fp() {
        let n = 4096u64;
        let blocks = compute_bloom_block_count(n).unwrap();
        let mut buf = vec![0u8; (blocks as usize) * BLOOM_BLOCK_BYTES];
        for i in 0..n {
            let mut key = [0u8; 40];
            key[0..8].copy_from_slice(&i.to_le_bytes());
            key[8..16].copy_from_slice(&(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
            let (lo, hi) = hash_fwd_key(&key);
            let (bidx, pos) = bloom_probe_positions(lo, hi, blocks);
            let start = bidx * BLOOM_BLOCK_BYTES;
            insert_into_block(&mut buf[start..start + BLOOM_BLOCK_BYTES], &pos);
        }
        let region = ColdRegion::from_bytes(Arc::<[u8]>::from(buf));
        let mut scratch = Vec::new();
        for i in 0..n {
            let mut key = [0u8; 40];
            key[0..8].copy_from_slice(&i.to_le_bytes());
            key[8..16].copy_from_slice(&(i.wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
            let (lo, hi) = hash_fwd_key(&key);
            assert!(
                region_may_contain(&region, 0, blocks, lo, hi, &mut scratch).unwrap(),
                "false negative at key {i}"
            );
        }
        let mut fp = 0u64;
        for i in n..(n * 2) {
            let mut key = [0u8; 40];
            key[0..8].copy_from_slice(&i.to_le_bytes());
            let (lo, hi) = hash_fwd_key(&key);
            if region_may_contain(&region, 0, blocks, lo, hi, &mut scratch).unwrap() {
                fp += 1;
            }
        }
        assert!(fp < n / 20, "unexpected high false positive rate: {fp}/{n}");
    }

    #[test]
    fn bloom_str_key_zero_false_negative_and_empty_returns_false() {
        let region_empty = ColdRegion::from_bytes(Arc::<[u8]>::from(Vec::<u8>::new()));
        let mut scratch = Vec::new();
        assert!(!region_may_contain(&region_empty, 0, 0, 1, 2, &mut scratch).unwrap());

        let blocks = compute_bloom_block_count(256).unwrap();
        let mut buf = vec![0u8; (blocks as usize) * BLOOM_BLOCK_BYTES];
        for i in 0u128..256 {
            let h = i.wrapping_mul(0xDEAD_BEEF_CAFE_BABE_1234_5678_u128) | 1;
            let (lo, hi) = hash_str_key(h);
            let (bidx, pos) = bloom_probe_positions(lo, hi, blocks);
            let start = bidx * BLOOM_BLOCK_BYTES;
            insert_into_block(&mut buf[start..start + BLOOM_BLOCK_BYTES], &pos);
        }
        let region = ColdRegion::from_bytes(Arc::<[u8]>::from(buf));
        for i in 0u128..256 {
            let h = i.wrapping_mul(0xDEAD_BEEF_CAFE_BABE_1234_5678_u128) | 1;
            let (lo, hi) = hash_str_key(h);
            assert!(region_may_contain(&region, 0, blocks, lo, hi, &mut scratch).unwrap());
        }
    }
}
