//! `#154` 冷块自描述压缩编解码：2 级 CSR + Reset/Delta 分离 + `CanonTermId` + 65-bin PForDelta

use crate::cold::COLD_BLOCK_CAP;
use crate::error::StorageError;
use crate::index::{Rec24, Rec32};
use rena_rdf::dict::INLINE_ZERO_BIAS;

pub const BLOCK_FLAG_SAME_G: u8 = 0b001;
pub const BLOCK_FLAG_CONST_A: u8 = 0b010;
pub const BLOCK_FLAG_CONST_B: u8 = 0b100;
const VALID_FLAG_MASK: u8 = BLOCK_FLAG_SAME_G | BLOCK_FLAG_CONST_A | BLOCK_FLAG_CONST_B;
const MODE_IDENTITY: u8 = 0;
const MODE_CANON_TERM_ID: u8 = 1;

#[inline]
fn canon_term_id(x: u64) -> u64 {
    let tag = x >> 60;
    let unb = if (0xB..=0xE).contains(&tag) {
        x ^ INLINE_ZERO_BIAS
    } else {
        x
    };
    unb.rotate_left(4)
}

#[inline]
fn uncanon_term_id(y: u64) -> u64 {
    let u = y.rotate_right(4);
    let tag = u >> 60;
    if (0xB..=0xE).contains(&tag) {
        u ^ INLINE_ZERO_BIAS
    } else {
        u
    }
}

#[inline]
fn low_mask(bw: u8) -> u64 {
    if bw == 0 {
        0
    } else if bw >= 64 {
        u64::MAX
    } else {
        (1u64 << bw) - 1
    }
}

fn choose_best_bw(vals: &[u64]) -> (u8, usize, usize) {
    let n = vals.len();
    let mut hist = [0usize; 65];
    for &v in vals {
        hist[64 - v.leading_zeros() as usize] += 1;
    }
    let mut best_bw = 64u8;
    let mut best_cost = usize::MAX;
    let mut best_exc = 0usize;
    let mut exc_count = n;
    for (bw, &cnt) in hist.iter().enumerate() {
        exc_count -= cnt;
        let payload_bytes = (n * bw).div_ceil(8) + exc_count * 9;
        if payload_bytes < best_cost {
            best_cost = payload_bytes;
            best_bw = bw as u8;
            best_exc = exc_count;
        }
    }
    (best_bw, best_cost, best_exc)
}

fn emit_bp_packed(vals: &[u64], mode: u8, best_bw: u8, final_exc: usize, out: &mut Vec<u8>) {
    out.push(mode);
    out.push(best_bw);
    out.push(final_exc as u8);

    if best_bw > 0 {
        let mask = low_mask(best_bw);
        let mut acc: u128 = 0;
        let mut bits_in_acc: u32 = 0;
        for &tv in vals {
            acc |= ((tv & mask) as u128) << bits_in_acc;
            bits_in_acc += best_bw as u32;
            while bits_in_acc >= 8 {
                out.push((acc & 0xFF) as u8);
                acc >>= 8;
                bits_in_acc -= 8;
            }
        }
        if bits_in_acc > 0 {
            out.push((acc & 0xFF) as u8);
        }
    }
    let max_in_bw = low_mask(best_bw);
    for (i, &tv) in vals.iter().enumerate() {
        if tv > max_in_bw {
            out.push(i as u8);
            out.extend_from_slice(&tv.to_le_bytes());
        }
    }
}

fn bp_pack_u64(vals: &[u64], allow_canon: bool, out: &mut Vec<u8>) {
    let n = vals.len();
    if n == 0 {
        return;
    }
    let (bw_id, cost_id, exc_id) = choose_best_bw(vals);
    if !allow_canon {
        emit_bp_packed(vals, MODE_IDENTITY, bw_id, exc_id, out);
        return;
    }
    let mut canon = [0u64; COLD_BLOCK_CAP];
    for (i, &v) in vals.iter().enumerate() {
        canon[i] = canon_term_id(v);
    }
    let (bw_cn, cost_cn, exc_cn) = choose_best_bw(&canon[..n]);
    if cost_cn < cost_id {
        emit_bp_packed(&canon[..n], MODE_CANON_TERM_ID, bw_cn, exc_cn, out);
    } else {
        emit_bp_packed(vals, MODE_IDENTITY, bw_id, exc_id, out);
    }
}

fn bp_unpack_u64(
    payload: &[u8],
    pos: &mut usize,
    len: usize,
    allow_canon: bool,
    out: &mut [u64; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    if len == 0 {
        return Ok(());
    }
    if *pos + 3 > payload.len() {
        return Err(StorageError::Corruption(
            "cold block frame truncated header".into(),
        ));
    }
    let mode = payload[*pos];
    let base_bw = payload[*pos + 1];
    let exc_count = payload[*pos + 2] as usize;
    *pos += 3;
    if mode != MODE_IDENTITY && !(allow_canon && mode == MODE_CANON_TERM_ID) {
        return Err(StorageError::Corruption(
            "cold block invalid transform mode".into(),
        ));
    }
    if base_bw > 64 || exc_count > len || len > COLD_BLOCK_CAP {
        return Err(StorageError::Corruption(
            "cold block invalid bitwidth or exception count".into(),
        ));
    }
    let packed_bytes = (len * base_bw as usize).div_ceil(8);
    if *pos + packed_bytes > payload.len() {
        return Err(StorageError::Corruption(
            "cold block packed payload truncated".into(),
        ));
    }
    if base_bw == 0 {
        out[..len].fill(0);
    } else {
        let slice = &payload[*pos..*pos + packed_bytes];
        *pos += packed_bytes;
        let mask = low_mask(base_bw);
        let mut s_idx = 0usize;
        let mut acc: u128 = 0;
        let mut bits_in_acc: u32 = 0;
        for dst in &mut out[..len] {
            while bits_in_acc < base_bw as u32 {
                acc |= (slice[s_idx] as u128) << bits_in_acc;
                s_idx += 1;
                bits_in_acc += 8;
            }
            *dst = (acc as u64) & mask;
            acc >>= base_bw as u32;
            bits_in_acc -= base_bw as u32;
        }
        if bits_in_acc > 0 && acc != 0 {
            return Err(StorageError::Corruption(
                "cold block non-zero bitpack padding".into(),
            ));
        }
    }
    if *pos + exc_count * 9 > payload.len() {
        return Err(StorageError::Corruption(
            "cold block exception list truncated".into(),
        ));
    }
    let mut prev_idx: Option<usize> = None;
    for _ in 0..exc_count {
        let idx = payload[*pos] as usize;
        if idx >= len || prev_idx.is_some_and(|p| idx <= p) {
            return Err(StorageError::Corruption(
                "cold block invalid or unsorted exception index".into(),
            ));
        }
        prev_idx = Some(idx);
        let full = u64::from_le_bytes(payload[*pos + 1..*pos + 9].try_into().unwrap());
        out[idx] = full;
        *pos += 9;
    }
    if mode == MODE_CANON_TERM_ID {
        for v in &mut out[..len] {
            *v = uncanon_term_id(*v);
        }
    }
    Ok(())
}

fn encode_masked_col(vals: &[u64], reset_mask: u128, allow_canon: bool, out: &mut Vec<u8>) {
    let n = vals.len();
    let mut resets = [0u64; COLD_BLOCK_CAP];
    let mut deltas = [0u64; COLD_BLOCK_CAP];
    let mut r_len = 0usize;
    let mut d_len = 0usize;
    for i in 0..n {
        if ((reset_mask >> i) & 1) != 0 {
            resets[r_len] = vals[i];
            r_len += 1;
        } else {
            deltas[d_len] = vals[i] - vals[i - 1] - 1;
            d_len += 1;
        }
    }
    bp_pack_u64(&resets[..r_len], allow_canon, out);
    bp_pack_u64(&deltas[..d_len], false, out);
}

fn decode_masked_col(
    payload: &[u8],
    pos: &mut usize,
    n: usize,
    reset_mask: u128,
    out: &mut [u64; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    let r_len = reset_mask.count_ones() as usize;
    let d_len = n - r_len;
    let mut resets = [0u64; COLD_BLOCK_CAP];
    let mut deltas = [0u64; COLD_BLOCK_CAP];
    bp_unpack_u64(payload, pos, r_len, true, &mut resets)?;
    bp_unpack_u64(payload, pos, d_len, false, &mut deltas)?;
    let mut ri = 0usize;
    let mut di = 0usize;
    for i in 0..n {
        if ((reset_mask >> i) & 1) != 0 {
            out[i] = resets[ri];
            ri += 1;
        } else {
            out[i] = out[i - 1]
                .checked_add(1)
                .and_then(|v| v.checked_add(deltas[di]))
                .ok_or_else(|| StorageError::Corruption("cold block delta overflow".into()))?;
            di += 1;
        }
    }
    Ok(())
}

fn collect_rle_heads(
    n: usize,
    self_mask: u128,
    parent_mask: u128,
    mut fill: Option<(&[u64], &mut [u64; COLD_BLOCK_CAP])>,
) -> (usize, u128) {
    let mut dk = 0usize;
    let mut sub_mask = 0u128;
    for i in 0..n {
        if ((self_mask >> i) & 1) != 0 {
            if i == 0 || ((parent_mask >> i) & 1) != 0 {
                sub_mask |= 1u128 << dk;
            }
            if let Some((vals, ref mut dst)) = fill {
                dst[dk] = vals[i];
            }
            dk += 1;
        }
    }
    (dk, sub_mask)
}

fn encode_rle_masked_col(vals: &[u64], self_mask: u128, parent_mask: u128, out: &mut Vec<u8>) {
    let mut distinct = [0u64; COLD_BLOCK_CAP];
    let (dk, sub_mask) = collect_rle_heads(
        vals.len(),
        self_mask,
        parent_mask,
        Some((vals, &mut distinct)),
    );
    encode_masked_col(&distinct[..dk], sub_mask, true, out);
}

fn decode_rle_masked_col(
    payload: &[u8],
    pos: &mut usize,
    n: usize,
    self_mask: u128,
    parent_mask: u128,
    out: &mut [u64; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    let (dk, sub_mask) = collect_rle_heads(n, self_mask, parent_mask, None);
    let mut distinct = [0u64; COLD_BLOCK_CAP];
    decode_masked_col(payload, pos, dk, sub_mask, &mut distinct)?;
    let mut di = 0usize;
    let mut cur = 0u64;
    for (i, slot) in out.iter_mut().enumerate().take(n) {
        if ((self_mask >> i) & 1) != 0 {
            cur = distinct[di];
            di += 1;
        }
        *slot = cur;
    }
    Ok(())
}

fn read_u64_le(payload: &[u8], pos: &mut usize) -> Result<u64, StorageError> {
    if *pos + 8 > payload.len() {
        return Err(StorageError::Corruption("cold block truncated u64".into()));
    }
    let v = u64::from_le_bytes(payload[*pos..*pos + 8].try_into().unwrap());
    *pos += 8;
    Ok(v)
}

fn read_mask_le(payload: &[u8], pos: &mut usize, count: usize) -> Result<u128, StorageError> {
    if *pos + 16 > payload.len() {
        return Err(StorageError::Corruption("cold block truncated mask".into()));
    }
    let m = u128::from_le_bytes(payload[*pos..*pos + 16].try_into().unwrap());
    *pos += 16;
    if (m & 1) == 0 || (count < 128 && (m >> count) != 0) {
        return Err(StorageError::Corruption(
            "cold block invalid reset mask bounds".into(),
        ));
    }
    Ok(m)
}

fn rle_mask(n: usize, parent_mask: u128, vals: &[u64]) -> u128 {
    let mut mask = 1u128;
    for i in 1..n {
        if ((parent_mask >> i) & 1) != 0 || vals[i] != vals[i - 1] {
            mask |= 1u128 << i;
        }
    }
    mask
}

fn encode_columns(
    is_rec32: bool,
    n: usize,
    g: &[u64],
    a: &[u64],
    b: &[u64],
    c: &[u64],
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    if n == 0 || n > COLD_BLOCK_CAP {
        return Err(StorageError::Corruption(
            "cold block invalid record count".into(),
        ));
    }
    let same_g = is_rec32 && g[0] == g[n - 1];
    let const_a = (!is_rec32 || same_g) && a[0] == a[n - 1];
    let const_b = if const_a {
        b[0] == b[n - 1]
    } else {
        b[1..].iter().all(|&x| x == b[0])
    };
    let flags = (u8::from(same_g) * BLOCK_FLAG_SAME_G)
        | (u8::from(const_a) * BLOCK_FLAG_CONST_A)
        | (u8::from(const_b) * BLOCK_FLAG_CONST_B);
    out.push(flags);
    out.push(n as u8);

    let effective_reset_g: u128 = if !is_rec32 {
        1u128
    } else if same_g {
        out.extend_from_slice(&g[0].to_le_bytes());
        1u128
    } else {
        let mask = rle_mask(n, 1u128, g);
        out.extend_from_slice(&mask.to_le_bytes());
        encode_rle_masked_col(g, mask, 1u128, out);
        mask
    };

    let effective_reset_a: u128 = if const_a {
        out.extend_from_slice(&a[0].to_le_bytes());
        1u128
    } else {
        let mask = rle_mask(n, effective_reset_g, a);
        out.extend_from_slice(&mask.to_le_bytes());
        encode_rle_masked_col(a, mask, effective_reset_g, out);
        mask
    };

    let effective_reset_c: u128 = if const_b {
        out.extend_from_slice(&b[0].to_le_bytes());
        effective_reset_a
    } else {
        let mask = rle_mask(n, effective_reset_a, b);
        out.extend_from_slice(&mask.to_le_bytes());
        encode_rle_masked_col(b, mask, effective_reset_a, out);
        mask
    };

    encode_masked_col(c, effective_reset_c, true, out);
    Ok(())
}

fn decode_columns(
    payload: &[u8],
    is_rec32: bool,
    expected_count: usize,
    g_out: &mut [u64; COLD_BLOCK_CAP],
    a_out: &mut [u64; COLD_BLOCK_CAP],
    b_out: &mut [u64; COLD_BLOCK_CAP],
    c_out: &mut [u64; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    if expected_count == 0 || expected_count > COLD_BLOCK_CAP || payload.len() < 2 {
        return Err(StorageError::Corruption("cold block header invalid".into()));
    }
    let flags = payload[0];
    let count = payload[1] as usize;
    if (flags & !VALID_FLAG_MASK) != 0
        || count == 0
        || count > COLD_BLOCK_CAP
        || count != expected_count
    {
        return Err(StorageError::Corruption(
            "cold block flags or count mismatch".into(),
        ));
    }
    let same_g = (flags & BLOCK_FLAG_SAME_G) != 0;
    let const_a = (flags & BLOCK_FLAG_CONST_A) != 0;
    let const_b = (flags & BLOCK_FLAG_CONST_B) != 0;
    if (!is_rec32 && same_g) || (is_rec32 && const_a && !same_g) {
        return Err(StorageError::Corruption(
            "cold block invalid flag combination".into(),
        ));
    }

    let mut pos = 2usize;
    let effective_reset_g: u128 = if !is_rec32 {
        1u128
    } else if same_g {
        g_out[..count].fill(read_u64_le(payload, &mut pos)?);
        1u128
    } else {
        let mask = read_mask_le(payload, &mut pos, count)?;
        decode_rle_masked_col(payload, &mut pos, count, mask, 1u128, g_out)?;
        mask
    };

    let effective_reset_a: u128 = if const_a {
        a_out[..count].fill(read_u64_le(payload, &mut pos)?);
        1u128
    } else {
        let mask = read_mask_le(payload, &mut pos, count)?;
        if (effective_reset_g & !mask) != 0 {
            return Err(StorageError::Corruption(
                "cold block g/a reset mask violation".into(),
            ));
        }
        decode_rle_masked_col(payload, &mut pos, count, mask, effective_reset_g, a_out)?;
        mask
    };

    let effective_reset_c: u128 = if const_b {
        b_out[..count].fill(read_u64_le(payload, &mut pos)?);
        effective_reset_a
    } else {
        let mask = read_mask_le(payload, &mut pos, count)?;
        if (effective_reset_a & !mask) != 0 {
            return Err(StorageError::Corruption(
                "cold block a/b reset mask violation".into(),
            ));
        }
        decode_rle_masked_col(payload, &mut pos, count, mask, effective_reset_a, b_out)?;
        mask
    };

    decode_masked_col(payload, &mut pos, count, effective_reset_c, c_out)?;
    if pos != payload.len() {
        return Err(StorageError::Corruption(
            "cold block has unconsumed trailing bytes".into(),
        ));
    }
    Ok(())
}

fn encode_block_rows<K: Copy + Ord>(
    is_rec32: bool,
    rows: &[K],
    key_of: impl Fn(K) -> [u64; 4],
    out: &mut Vec<u8>,
) -> Result<(), StorageError> {
    let n = rows.len();
    if n == 0 || n > COLD_BLOCK_CAP {
        return Err(StorageError::Corruption(
            "cold block size out of range".into(),
        ));
    }
    let (mut g, mut a, mut b, mut c) = (
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
    );
    for i in 0..n {
        if i > 0 && rows[i - 1] >= rows[i] {
            return Err(StorageError::Corruption(
                "cold block not strictly ascending".into(),
            ));
        }
        [g[i], a[i], b[i], c[i]] = key_of(rows[i]);
    }
    encode_columns(is_rec32, n, &g[..n], &a[..n], &b[..n], &c[..n], out)
}

fn decode_block_rows<K: Copy + Ord>(
    payload: &[u8],
    is_rec32: bool,
    expected_count: usize,
    mk: impl Fn(u64, u64, u64, u64) -> K,
    out: &mut [K; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    let (mut g, mut a, mut b, mut c) = (
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
        [0u64; COLD_BLOCK_CAP],
    );
    decode_columns(
        payload,
        is_rec32,
        expected_count,
        &mut g,
        &mut a,
        &mut b,
        &mut c,
    )?;
    for i in 0..expected_count {
        out[i] = mk(g[i], a[i], b[i], c[i]);
        if i > 0 && out[i - 1] >= out[i] {
            return Err(StorageError::Corruption(
                "cold decoded block non-ascending".into(),
            ));
        }
    }
    Ok(())
}

pub fn encode_block_24(rows: &[Rec24], out: &mut Vec<u8>) -> Result<(), StorageError> {
    encode_block_rows(false, rows, |r| [0, r.a, r.b, r.c], out)
}

pub fn decode_block_24(
    payload: &[u8],
    expected_count: usize,
    out: &mut [Rec24; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    decode_block_rows(
        payload,
        false,
        expected_count,
        |_, a, b, c| Rec24::new(a, b, c),
        out,
    )
}

pub fn encode_block_32(rows: &[Rec32], out: &mut Vec<u8>) -> Result<(), StorageError> {
    encode_block_rows(true, rows, |r| [r.g, r.a, r.b, r.c], out)
}

pub fn decode_block_32(
    payload: &[u8],
    expected_count: usize,
    out: &mut [Rec32; COLD_BLOCK_CAP],
) -> Result<(), StorageError> {
    decode_block_rows(payload, true, expected_count, Rec32::new, out)
}

#[cfg(test)]
#[path = "codec_tests.rs"]
mod tests;
