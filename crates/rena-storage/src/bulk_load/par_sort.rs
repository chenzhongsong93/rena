//! Stage 3 原地并行排序（Issue `#214`：零额外堆、median-of-9、3-way DNF 分区、显式线程配额防爆炸）。

use std::cmp::Ordering;

const PAR_SORT_MIN_LEN: usize = 32_768;
const MAX_PAR_DEPTH: usize = 8;

#[inline]
fn median_of_3<T: Ord + Copy>(a: T, b: T, c: T) -> T {
    if a <= b {
        if b <= c {
            b
        } else if a <= c {
            c
        } else {
            a
        }
    } else if a <= c {
        a
    } else if b <= c {
        c
    } else {
        b
    }
}

#[inline]
fn median_of_9<T: Ord + Copy>(slice: &[T]) -> T {
    let n = slice.len();
    let step = n / 8;
    let m0 = median_of_3(slice[0], slice[step], slice[step * 2]);
    let m1 = median_of_3(slice[step * 3], slice[n / 2], slice[step * 5]);
    let m2 = median_of_3(slice[step * 6], slice[step * 7], slice[n - 1]);
    median_of_3(m0, m1, m2)
}

fn par_sort_inner<T: Ord + Copy + Send>(slice: &mut [T], threads: usize, depth: usize) {
    let n = slice.len();
    if threads <= 1 || n <= PAR_SORT_MIN_LEN || depth >= MAX_PAR_DEPTH {
        slice.sort_unstable();
        return;
    }
    let pivot = median_of_9(slice);
    let mut lt = 0usize;
    let mut i = 0usize;
    let mut gt = n;
    while i < gt {
        match slice[i].cmp(&pivot) {
            Ordering::Less => {
                slice.swap(lt, i);
                lt += 1;
                i += 1;
            }
            Ordering::Greater => {
                gt -= 1;
                slice.swap(i, gt);
            }
            Ordering::Equal => {
                i += 1;
            }
        }
    }
    let right_len = n - gt;
    if lt == 0 && right_len == 0 {
        return;
    }
    // 严重偏斜立即回退标准库保证最坏 O(N log N)（#224 放宽至 n / 32 避免轻微偏斜误退单线程）
    if (lt > 0 && right_len > 0) && (lt < n / 32 || right_len < n / 32) {
        slice.sort_unstable();
        return;
    }
    let (left, rest) = slice.split_at_mut(lt);
    let right = &mut rest[(gt - lt)..];
    if left.len() > PAR_SORT_MIN_LEN && right.len() > PAR_SORT_MIN_LEN {
        let left_t = threads / 2;
        let right_t = threads - left_t;
        std::thread::scope(|s| {
            s.spawn(|| par_sort_inner(left, left_t, depth + 1));
            par_sort_inner(right, right_t, depth + 1);
        });
    } else {
        if left.len() > 1 {
            left.sort_unstable();
        }
        if right.len() > 1 {
            right.sort_unstable();
        }
    }
}

/// 纯安全原地并行不稳定排序（严格约束并发线程 `<= threads`，零额外堆分配）。
pub(crate) fn par_sort_unstable<T: Ord + Copy + Send>(slice: &mut [T], threads: usize) {
    par_sort_inner(slice, threads.max(1), 0);
}

#[inline]
fn split_bucket_idx<T: Ord>(splits: &[T], has_eq_buckets: bool, v: &T) -> usize {
    if !has_eq_buckets {
        splits.partition_point(|s| s <= v)
    } else {
        match splits.binary_search(v) {
            Ok(i) => i * 2 + 1,
            Err(i) => i * 2,
        }
    }
}

/// 纯安全并行多路样本排序（精确 `1× slice` 临时缓冲；预算不足时无损回退 `par_sort_unstable`）。
pub(crate) fn par_sort_with_scratch<T: Ord + Copy + Default + Send + Sync>(
    slice: &mut [T],
    threads: usize,
    scratch_budget_bytes: usize,
) {
    let n = slice.len();
    let t = threads.max(1);
    if t <= 1 || n <= PAR_SORT_MIN_LEN {
        slice.sort_unstable();
        return;
    }
    let need = n.saturating_mul(std::mem::size_of::<T>());
    if need > scratch_budget_bytes {
        par_sort_unstable(slice, t);
        return;
    }
    let target_b = if n >= 4_000_000 {
        (t * 8).clamp(32, 128)
    } else {
        (t * 4).clamp(16, 64)
    };
    let s_cnt = (target_b * 16).min(n);
    let mut samples = Vec::with_capacity(s_cnt);
    for i in 0..s_cnt {
        let idx = ((i as u64).saturating_mul(n as u64) / (s_cnt as u64)) as usize;
        samples.push(slice[idx.min(n - 1)]);
    }
    samples.sort_unstable();
    let mut splits = Vec::with_capacity(target_b - 1);
    for b in 1..target_b {
        let idx = (b * s_cnt) / target_b;
        splits.push(samples[idx.min(s_cnt - 1)]);
    }
    let has_dups = splits.windows(2).any(|w| w[0] == w[1]);
    let has_eq_buckets = has_dups;
    if has_eq_buckets {
        splits.dedup();
    }
    let num_buckets = if has_eq_buckets {
        splits.len() * 2 + 1
    } else {
        splits.len() + 1
    };

    let chunk_len = n.div_ceil(t);
    let splits_ref = &splits;
    let parts: Vec<(Vec<T>, Vec<usize>, Vec<usize>)> = std::thread::scope(|scope| {
        let mut handles = Vec::with_capacity(t);
        for chunk in slice.chunks(chunk_len) {
            handles.push(scope.spawn(move || {
                let mut counts = vec![0usize; num_buckets];
                for x in chunk {
                    counts[split_bucket_idx(splits_ref, has_eq_buckets, x)] += 1;
                }
                let mut starts = vec![0usize; num_buckets];
                let mut cur = 0usize;
                for b in 0..num_buckets {
                    starts[b] = cur;
                    cur += counts[b];
                }
                let mut cursors = starts.clone();
                let mut tmp = vec![T::default(); chunk.len()];
                for &x in chunk {
                    let b = split_bucket_idx(splits_ref, has_eq_buckets, &x);
                    tmp[cursors[b]] = x;
                    cursors[b] += 1;
                }
                (tmp, starts, counts)
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("par_sort_with_scratch pass1 panicked"))
            .collect()
    });

    let mut b_totals = vec![0usize; num_buckets];
    for (_, _, counts) in &parts {
        for b in 0..num_buckets {
            b_totals[b] += counts[b];
        }
    }
    let mut rem: &mut [T] = slice;
    let mut jobs: Vec<(usize, &mut [T])> = Vec::with_capacity(num_buckets);
    for (b, &len) in b_totals.iter().enumerate() {
        let (head, tail) = rem.split_at_mut(len);
        rem = tail;
        if len > 0 {
            jobs.push((b, head));
        }
    }
    debug_assert!(rem.is_empty());
    jobs.sort_unstable_by_key(|(_, sl)| std::cmp::Reverse(sl.len()));

    let worker_count = t.min(jobs.len());
    let queue = std::sync::Mutex::new(jobs.into_iter());
    let parts_ref = &parts;
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                let job = queue.lock().ok().and_then(|mut q| q.next());
                let Some((b, dst)) = job else { break };
                let mut pos = 0usize;
                for (tmp, starts, counts) in parts_ref {
                    let c = counts[b];
                    if c > 0 {
                        let s = starts[b];
                        dst[pos..pos + c].copy_from_slice(&tmp[s..s + c]);
                        pos += c;
                    }
                }
                debug_assert_eq!(pos, dst.len());
                let is_eq_bucket = has_eq_buckets && (b & 1) == 1;
                if !is_eq_bucket && dst.len() > 1 {
                    dst.sort_unstable();
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{par_sort_unstable, par_sort_with_scratch};
    use crate::index::Rec24;

    #[test]
    fn par_sort_matches_std_across_patterns_and_sizes() {
        for n in [0usize, 1, 32_768, 32_769, 90_000] {
            let cases: Vec<Vec<u64>> = vec![
                vec![7u64; n],
                (0..n as u64).collect(),
                (0..n as u64).rev().collect(),
                (0..n as u64)
                    .map(|i| {
                        i.wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407)
                    })
                    .collect(),
            ];
            for mut got in cases {
                let mut expected = got.clone();
                expected.sort_unstable();
                par_sort_unstable(&mut got, 4);
                assert_eq!(got, expected, "mismatch for len={n}");
            }
        }
    }

    #[test]
    fn par_sort_with_scratch_handles_all_patterns_fallback_and_skewed_pos() {
        for n in [0usize, 1, 32_768, 32_769, 120_000] {
            let cases: Vec<Vec<u64>> = vec![
                vec![42u64; n],
                (0..n as u64).collect(),
                (0..n as u64).rev().collect(),
                (0..n as u64)
                    .map(|i| {
                        i.wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407)
                    })
                    .collect(),
            ];
            for base in cases {
                let mut expected = base.clone();
                expected.sort_unstable();
                let mut got_scratch = base.clone();
                par_sort_with_scratch(&mut got_scratch, 4, n * 8 + 1024);
                assert_eq!(got_scratch, expected, "scratch mismatch len={n}");
                let mut got_fb = base;
                par_sort_with_scratch(&mut got_fb, 4, 0);
                assert_eq!(got_fb, expected, "fallback mismatch len={n}");
            }
        }
        // 40 谓词偏态 POS 分布（其中前 2 个谓词占 60%）
        let n = 120_000usize;
        let mut pos_rows = Vec::with_capacity(n);
        for i in 0..n as u64 {
            let p = if i % 10 < 3 {
                1
            } else if i % 10 < 6 {
                2
            } else {
                3 + (i % 38)
            };
            let o = i.wrapping_mul(2654435761) & 0xFFFF;
            pos_rows.push(Rec24::new(p, o, i));
        }
        let mut exp_pos = pos_rows.clone();
        exp_pos.sort_unstable();
        par_sort_with_scratch(&mut pos_rows, 4, n * std::mem::size_of::<Rec24>());
        assert_eq!(pos_rows, exp_pos);
    }
}
