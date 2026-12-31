//! `#155` SIMD 向量化核心（唯一隔离 `#[cfg]` 硬件内联汇编/intrinsics + 零 `unsafe` 标量等价核）
//!
//! - x86_64：运行期检测 `avx2`（处理 4x `u64` 并利用 `_mm256_movemask_pd` 压位掩码；无符号比较先异或
//!   `0x8000_0000_0000_0000` 避开 `_mm256_cmpgt_epi64` 有符号陷阱！），SSE2 `_mm_movemask_epi8` 匹配 SwissTable H2；
//! - aarch64：NEON 并行向量核；
//! - 其他 / `wasm32-unknown-unknown`：纯安全标量等价实现，0 行 `unsafe`。

use crate::exec::vec_batch::{BATCH_CAP, MASK_WORDS};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[cfg(target_arch = "x86_64")]
#[inline]
fn clear_excess_bits(mask: &mut [u64; MASK_WORDS], len: usize) {
    let n = len.min(BATCH_CAP);
    let full = n / 64;
    let rem = n & 63;
    if full < MASK_WORDS {
        if rem > 0 {
            mask[full] &= (1u64 << rem) - 1;
            mask[full + 1..].fill(0);
        } else {
            mask[full..].fill(0);
        }
    }
}

#[inline]
fn splitmix64_scalar(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[inline]
fn cmp_u64_const_scalar(op: CmpOp, col: &[u64], c: u64, len: usize) -> [u64; MASK_WORDS] {
    let n = len.min(col.len()).min(BATCH_CAP);
    let mut out = [0u64; MASK_WORDS];
    for (i, &v) in col[..n].iter().enumerate() {
        let hit = match op {
            CmpOp::Eq => v == c,
            CmpOp::Ne => v != c,
            CmpOp::Lt => v < c,
            CmpOp::Le => v <= c,
            CmpOp::Gt => v > c,
            CmpOp::Ge => v >= c,
        };
        if hit {
            out[i >> 6] |= 1u64 << (i & 63);
        }
    }
    out
}

#[cfg(test)]
#[inline]
fn not_unbound_scalar(col: &[u64], len: usize) -> [u64; MASK_WORDS] {
    let n = len.min(col.len()).min(BATCH_CAP);
    let mut out = [0u64; MASK_WORDS];
    for (i, &v) in col[..n].iter().enumerate() {
        if v != 0 {
            out[i >> 6] |= 1u64 << (i & 63);
        }
    }
    out
}

#[inline]
fn hash_u64_batch_scalar(col: &[u64], len: usize, out: &mut [u64]) {
    let n = len.min(col.len()).min(out.len());
    for i in 0..n {
        out[i] = splitmix64_scalar(col[i]);
    }
}

#[inline]
fn match_h2_group_scalar(ctrl: &[u8; 16], h2: u8) -> u16 {
    let mut mask = 0u16;
    for (i, &b) in ctrl.iter().enumerate() {
        if b == h2 {
            mask |= 1u16 << i;
        }
    }
    mask
}

#[cfg(target_arch = "x86_64")]
mod x86_impl {
    use super::*;
    use std::arch::x86_64::*;

    const SIGN_BIT: i64 = i64::MIN; // 0x8000_0000_0000_0000u64 as i64

    /// Safety: 仅在运行期验证 `is_x86_feature_detected!("avx2")` 后调用。
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn cmp_u64_const_avx2(
        op: CmpOp,
        col: &[u64],
        c: u64,
        len: usize,
    ) -> [u64; MASK_WORDS] {
        let n = len.min(col.len()).min(BATCH_CAP);
        let mut out = [0u64; MASK_WORDS];
        let mut i = 0usize;
        let ptr = col.as_ptr() as *const __m256i;
        let sign = _mm256_set1_epi64x(SIGN_BIT);
        let cv = _mm256_set1_epi64x(c as i64);
        let cv_u = _mm256_xor_si256(cv, sign);
        let all_ones = _mm256_set1_epi64x(-1);

        while i + 4 <= n {
            let v = _mm256_loadu_si256(ptr.add(i / 4));
            let cmp = match op {
                CmpOp::Eq => _mm256_cmpeq_epi64(v, cv),
                CmpOp::Ne => _mm256_xor_si256(_mm256_cmpeq_epi64(v, cv), all_ones),
                CmpOp::Gt => {
                    let vu = _mm256_xor_si256(v, sign);
                    _mm256_cmpgt_epi64(vu, cv_u)
                }
                CmpOp::Le => {
                    let vu = _mm256_xor_si256(v, sign);
                    _mm256_xor_si256(_mm256_cmpgt_epi64(vu, cv_u), all_ones)
                }
                CmpOp::Lt => {
                    let vu = _mm256_xor_si256(v, sign);
                    _mm256_cmpgt_epi64(cv_u, vu)
                }
                CmpOp::Ge => {
                    let vu = _mm256_xor_si256(v, sign);
                    _mm256_xor_si256(_mm256_cmpgt_epi64(cv_u, vu), all_ones)
                }
            };
            let bits = _mm256_movemask_pd(_mm256_castsi256_pd(cmp)) as u64;
            out[i >> 6] |= bits << (i & 63);
            i += 4;
        }
        while i < n {
            let v = col[i];
            let hit = match op {
                CmpOp::Eq => v == c,
                CmpOp::Ne => v != c,
                CmpOp::Lt => v < c,
                CmpOp::Le => v <= c,
                CmpOp::Gt => v > c,
                CmpOp::Ge => v >= c,
            };
            if hit {
                out[i >> 6] |= 1u64 << (i & 63);
            }
            i += 1;
        }
        clear_excess_bits(&mut out, n);
        out
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn mul64_avx2(a: __m256i, k: __m256i, k_hi: __m256i) -> __m256i {
        // 64x64->64 mod 2^64 via 32-bit _mm256_mul_epu32:
        // lo(a)*lo(k) + ((lo(a)*hi(k) + hi(a)*lo(k)) << 32)
        let a_hi = _mm256_srli_epi64(a, 32);
        let lo_lo = _mm256_mul_epu32(a, k);
        let lo_hi = _mm256_mul_epu32(a, k_hi);
        let hi_lo = _mm256_mul_epu32(a_hi, k);
        let cross = _mm256_slli_epi64(_mm256_add_epi64(lo_hi, hi_lo), 32);
        _mm256_add_epi64(lo_lo, cross)
    }

    /// Safety: 仅在运行期验证 `is_x86_feature_detected!("avx2")` 后调用。
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn hash_u64_batch_avx2(col: &[u64], len: usize, out: &mut [u64]) {
        let n = len.min(col.len()).min(out.len());
        let mut i = 0usize;
        let k1 = _mm256_set1_epi64x(0xBF58_476D_1CE4_E5B9u64 as i64);
        let k1_hi = _mm256_srli_epi64(k1, 32);
        let k2 = _mm256_set1_epi64x(0x94D0_49BB_1331_11EBu64 as i64);
        let k2_hi = _mm256_srli_epi64(k2, 32);

        while i + 4 <= n {
            let mut z = _mm256_loadu_si256(col.as_ptr().add(i) as *const __m256i);
            z = _mm256_xor_si256(z, _mm256_srli_epi64(z, 30));
            z = mul64_avx2(z, k1, k1_hi);
            z = _mm256_xor_si256(z, _mm256_srli_epi64(z, 27));
            z = mul64_avx2(z, k2, k2_hi);
            z = _mm256_xor_si256(z, _mm256_srli_epi64(z, 31));
            _mm256_storeu_si256(out.as_mut_ptr().add(i) as *mut __m256i, z);
            i += 4;
        }
        while i < n {
            out[i] = splitmix64_scalar(col[i]);
            i += 1;
        }
    }

    #[inline]
    pub(super) fn match_h2_group_sse2(ctrl: &[u8; 16], h2: u8) -> u16 {
        // Safety: x86_64 架构基线保证 SSE2 恒可用，`_mm_loadu_si128` 允许非对齐 16B 加载。
        unsafe {
            let g = _mm_loadu_si128(ctrl.as_ptr() as *const __m128i);
            let target = _mm_set1_epi8(h2 as i8);
            let eq = _mm_cmpeq_epi8(g, target);
            _mm_movemask_epi8(eq) as u16
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod aarch64_impl {
    use super::*;
    use std::arch::aarch64::*;

    #[inline]
    pub(super) fn cmp_u64_const_neon(
        op: CmpOp,
        col: &[u64],
        c: u64,
        len: usize,
    ) -> [u64; MASK_WORDS] {
        let n = len.min(col.len()).min(BATCH_CAP);
        let mut out = [0u64; MASK_WORDS];
        let mut i = 0usize;
        // Safety: aarch64 保证 NEON 恒可用，非对齐 `vld1q_u64` 安全。
        unsafe {
            let cv = vdupq_n_u64(c);
            while i + 2 <= n {
                let v = vld1q_u64(col.as_ptr().add(i));
                let r = match op {
                    CmpOp::Eq => vceqq_u64(v, cv),
                    CmpOp::Ne => {
                        vreinterpretq_u64_u32(vmvnq_u32(vreinterpretq_u32_u64(vceqq_u64(v, cv))))
                    }
                    CmpOp::Gt => vcltq_u64(cv, v),
                    CmpOp::Lt => vcltq_u64(v, cv),
                    CmpOp::Ge => vcleq_u64(cv, v),
                    CmpOp::Le => vcleq_u64(v, cv),
                };
                if vgetq_lane_u64::<0>(r) != 0 {
                    out[i >> 6] |= 1u64 << (i & 63);
                }
                if vgetq_lane_u64::<1>(r) != 0 {
                    out[(i + 1) >> 6] |= 1u64 << ((i + 1) & 63);
                }
                i += 2;
            }
        }
        while i < n {
            let v = col[i];
            let hit = match op {
                CmpOp::Eq => v == c,
                CmpOp::Ne => v != c,
                CmpOp::Lt => v < c,
                CmpOp::Le => v <= c,
                CmpOp::Gt => v > c,
                CmpOp::Ge => v >= c,
            };
            if hit {
                out[i >> 6] |= 1u64 << (i & 63);
            }
            i += 1;
        }
        out
    }

    #[inline]
    pub(super) fn match_h2_group_neon(ctrl: &[u8; 16], h2: u8) -> u16 {
        // Safety: aarch64 NEON 恒可用
        unsafe {
            let g = vld1q_u8(ctrl.as_ptr());
            let eq = vceqq_u8(g, vdupq_n_u8(h2));
            let weights =
                vld1q_u8([1, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128].as_ptr());
            let weighted = vandq_u8(eq, weights);
            let lo = vget_low_u8(weighted);
            let hi = vget_high_u8(weighted);
            (vaddv_u8(lo) as u16) | ((vaddv_u8(hi) as u16) << 8)
        }
    }
}

/// 运行期派发 `col[0..len] <op> c` 返回 1024-bit 位图。
#[inline]
pub(crate) fn cmp_u64_const_mask(op: CmpOp, col: &[u64], c: u64, len: usize) -> [u64; MASK_WORDS] {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") {
            // Safety: 已通过 `is_x86_feature_detected!("avx2")` 检查。
            return unsafe { x86_impl::cmp_u64_const_avx2(op, col, c, len) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        return aarch64_impl::cmp_u64_const_neon(op, col, c, len);
    }
    #[allow(unreachable_code)]
    cmp_u64_const_scalar(op, col, c, len)
}

#[inline]
pub(crate) fn cmp_lt_u64_const(col: &[u64], c: u64, len: usize) -> [u64; MASK_WORDS] {
    cmp_u64_const_mask(CmpOp::Lt, col, c, len)
}

#[inline]
pub(crate) fn cmp_ge_u64_const(col: &[u64], c: u64, len: usize) -> [u64; MASK_WORDS] {
    cmp_u64_const_mask(CmpOp::Ge, col, c, len)
}

/// 生成 `col[i] != 0` 的 1024-bit 掩码。
#[inline]
pub(crate) fn not_unbound_mask(col: &[u64], len: usize) -> [u64; MASK_WORDS] {
    cmp_u64_const_mask(CmpOp::Ne, col, 0, len)
}

/// 检测 `col[i] ∈ set`（对小常量集按 SIMD 等值归约，大集转切片迭代）。
pub(crate) fn in_set_u64_mask(col: &[u64], len: usize, set: &[u64]) -> [u64; MASK_WORDS] {
    let mut acc = [0u64; MASK_WORDS];
    let n = len.min(col.len()).min(BATCH_CAP);
    if set.is_empty() || n == 0 {
        return acc;
    }
    if set.len() <= 8 {
        for &target in set {
            let m = cmp_u64_const_mask(CmpOp::Eq, col, target, n);
            for (a, b) in acc.iter_mut().zip(m.iter()) {
                *a |= *b;
            }
        }
        return acc;
    }
    for (i, &v) in col[..n].iter().enumerate() {
        if set.contains(&v) {
            acc[i >> 6] |= 1u64 << (i & 63);
        }
    }
    acc
}

/// 仅对活跃行掩码 `act` 执行有序集合成员检测（大集走二分查找，小集与高活跃率复用 SIMD 归约）。
pub(crate) fn in_sorted_set_u64_mask(
    col: &[u64],
    act: &[u64; MASK_WORDS],
    len: usize,
    sorted_set: &[u64],
) -> [u64; MASK_WORDS] {
    let mut acc = [0u64; MASK_WORDS];
    let n = len.min(col.len()).min(BATCH_CAP);
    if sorted_set.is_empty() || n == 0 {
        return acc;
    }
    let active_cnt: u32 = act.iter().map(|w| w.count_ones()).sum();
    if active_cnt == 0 {
        return acc;
    }
    if sorted_set.len() <= 8 && active_cnt >= 64 {
        let raw = in_set_u64_mask(col, n, sorted_set);
        for (dst, (r, a)) in acc.iter_mut().zip(raw.iter().zip(act.iter())) {
            *dst = *r & *a;
        }
        return acc;
    }
    let use_bin = sorted_set.len() > 8;
    for (wi, &word) in act.iter().enumerate() {
        let base = wi << 6;
        if base >= n {
            break;
        }
        let mut w = word;
        while w != 0 {
            let bit = w.trailing_zeros() as usize;
            w &= w - 1;
            let idx = base + bit;
            if idx >= n {
                break;
            }
            let v = col[idx];
            let hit = if use_bin {
                sorted_set.binary_search(&v).is_ok()
            } else {
                sorted_set.contains(&v)
            };
            if hit {
                acc[wi] |= 1u64 << bit;
            }
        }
    }
    acc
}

/// 确定性批量 64-bit 哈希混合（SIMD 与标量 100% 逐比特一致）。
#[inline]
pub(crate) fn hash_u64_batch(col: &[u64], len: usize, out: &mut [u64]) {
    #[cfg(target_arch = "x86_64")]
    {
        if is_x86_feature_detected!("avx2") {
            // Safety: 已检测 avx2
            unsafe { x86_impl::hash_u64_batch_avx2(col, len, out) };
            return;
        }
    }
    hash_u64_batch_scalar(col, len, out);
}

/// SwissTable 16B 控制字组快速探测。
#[inline]
pub(crate) fn match_h2_group(ctrl: &[u8; 16], h2: u8) -> u16 {
    #[cfg(target_arch = "x86_64")]
    {
        return x86_impl::match_h2_group_sse2(ctrl, h2);
    }
    #[cfg(target_arch = "aarch64")]
    {
        return aarch64_impl::match_h2_group_neon(ctrl, h2);
    }
    #[allow(unreachable_code)]
    match_h2_group_scalar(ctrl, h2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn t005_simd_scalar_bit_exact_equivalence_0_to_1025() {
        let mut seed = 0x1234_5678_9ABC_DEF0u64;
        let mut rng = || {
            seed = splitmix64_scalar(seed.wrapping_add(0x9E37_79B9_7F4A_7C15));
            seed
        };
        let edges = [
            0u64,
            1,
            2,
            0x7FFF_FFFF_FFFF_FFFE,
            0x7FFF_FFFF_FFFF_FFFF,
            0x8000_0000_0000_0000,
            0x8000_0000_0000_0001,
            u64::MAX - 1,
            u64::MAX,
        ];
        // 测试非对齐 + 0..=1025 边界长度（超过 1024 自动截断至 BATCH_CAP）
        let mut buf = vec![0u64; 1033];
        for v in &mut buf {
            *v = rng();
        }
        for (i, &e) in edges.iter().enumerate() {
            buf[1 + i] = e;
            buf[127 + i] = e;
            buf[1010 + i] = e;
        }
        let unaligned = &buf[1..]; // offset 1 -> 非 32B 对齐

        for &len in &[
            0usize, 1, 3, 4, 5, 63, 64, 65, 255, 256, 513, 1023, 1024, 1025,
        ] {
            for &c in &edges {
                for &op in &[
                    CmpOp::Eq,
                    CmpOp::Ne,
                    CmpOp::Lt,
                    CmpOp::Le,
                    CmpOp::Gt,
                    CmpOp::Ge,
                ] {
                    let simd_m = cmp_u64_const_mask(op, unaligned, c, len);
                    let scalar_m = cmp_u64_const_scalar(op, unaligned, c, len);
                    assert_eq!(simd_m, scalar_m, "mismatch op={op:?} len={len} c={c:#x}");
                }
            }
            assert_eq!(
                not_unbound_mask(unaligned, len),
                not_unbound_scalar(unaligned, len)
            );

            let mut out_simd = vec![0u64; len];
            let mut out_scalar = vec![0u64; len];
            hash_u64_batch(unaligned, len, &mut out_simd);
            hash_u64_batch_scalar(unaligned, len, &mut out_scalar);
            assert_eq!(out_simd, out_scalar, "hash mismatch at len={len}");
        }

        // IN 集合验证与 H2 组匹配等价
        let set = [edges[0], edges[3], edges[5], edges[8], 42];
        let in_m = in_set_u64_mask(unaligned, 1024, &set);
        for i in 0..1024 {
            let expected = set.contains(&unaligned[i]);
            let got = ((in_m[i >> 6] >> (i & 63)) & 1) != 0;
            assert_eq!(got, expected);
        }

        let ctrl: [u8; 16] = [
            0x80, 0x12, 0xFF, 0x12, 0x00, 0x7F, 0x12, 0x80, 1, 2, 3, 4, 5, 6, 7, 0x12,
        ];
        for h in [0x00u8, 0x12, 0x7F, 0x80, 0xFF, 0x55] {
            assert_eq!(match_h2_group(&ctrl, h), match_h2_group_scalar(&ctrl, h));
        }
    }

    #[test]
    fn in_sorted_set_u64_mask_matches_scalar_all_modes() {
        let col: Vec<u64> = (0..1030).map(|i| (i as u64 * 17) % 257).collect();
        let small_set = vec![0u64, 5, 17, 42, 100];
        let mut large_set: Vec<u64> = (0..64).map(|i| i * 3 + 1).collect();
        large_set.sort_unstable();
        let dense_act = [!0u64; MASK_WORDS];
        let mut sparse_act = [0u64; MASK_WORDS];
        sparse_act[0] = (1u64 << 0) | (1u64 << 7) | (1u64 << 63);
        sparse_act[1] = 1u64 << 1;
        sparse_act[15] = 1u64 << 63;

        for len in [0usize, 1, 7, 8, 63, 64, 65, 1024, 1025] {
            let n = len.min(col.len()).min(BATCH_CAP);
            assert_eq!(
                in_sorted_set_u64_mask(&col, &dense_act, len, &[]),
                [0u64; MASK_WORDS]
            );
            for act in [&dense_act, &sparse_act] {
                for set in [&small_set, &large_set] {
                    let got = in_sorted_set_u64_mask(&col, act, len, set);
                    let mut exp = [0u64; MASK_WORDS];
                    for (i, &v) in col[..n].iter().enumerate() {
                        if ((act[i >> 6] >> (i & 63)) & 1) != 0 && set.contains(&v) {
                            exp[i >> 6] |= 1u64 << (i & 63);
                        }
                    }
                    assert_eq!(got, exp, "len={len}, set_len={}", set.len());
                }
            }
        }
    }
}
