//! `#155` 1024 行对齐列块抽象（`AlignedU64Col`、`SelectionVec`、`ColumnBatch`）
//!
//! - 固定批容 `BATCH_CAP = 1024`（仅占 ~8 KiB/列，契合 L1d cache）；
//! - 列数组按 32 字节对齐以配合 AVX2 256-bit 向量加载；
//! - 全零动态槽位依赖，供 `VecFilter` / `VecInlStream` / `FlatHashJoin` / `VecAgg` 复用。

use crate::exec::slot::{SlotRow, SlotVal, SLOT_UNBOUND};

/// 向量化批处理固定容量（1024 行 = 16 个 `u64` 位掩码字）
pub(crate) const BATCH_CAP: usize = 1024;
/// 覆盖 `BATCH_CAP` 所需的 64-bit 位图字数
pub(crate) const MASK_WORDS: usize = BATCH_CAP / 64;

/// 32 字节对齐的 1024 元 64-bit 列存储。
#[repr(C, align(32))]
#[derive(Clone)]
pub(crate) struct AlignedU64Col(pub(crate) [u64; BATCH_CAP]);

impl Default for AlignedU64Col {
    #[inline]
    fn default() -> Self {
        Self([0u64; BATCH_CAP])
    }
}

impl AlignedU64Col {
    #[inline]
    pub(crate) fn new_unbound() -> Self {
        Self([0u64; BATCH_CAP])
    }

    #[inline]
    pub(crate) fn as_slice(&self, len: usize) -> &[u64] {
        &self.0[..len.min(BATCH_CAP)]
    }
}

/// 1024 行稀疏/稠密选择向量（`is_dense == true` 时逻辑上等价 `[0..len]`）。
#[derive(Clone)]
pub(crate) struct SelectionVec {
    pub(crate) indices: [u16; BATCH_CAP],
    pub(crate) len: usize,
    pub(crate) is_dense: bool,
}

impl Default for SelectionVec {
    fn default() -> Self {
        Self::empty()
    }
}

impl SelectionVec {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            indices: [0u16; BATCH_CAP],
            len: 0,
            is_dense: true,
        }
    }

    /// 重置为 `[0..n)` 稠密选择向量。
    #[inline]
    pub(crate) fn reset_dense(&mut self, n: usize) {
        self.len = n.min(BATCH_CAP);
        self.is_dense = true;
    }

    #[inline]
    pub(crate) fn get(&self, pos: usize) -> u16 {
        if self.is_dense {
            pos as u16
        } else {
            self.indices[pos]
        }
    }

    /// 将位图掩码（bit `row_idx` 为 1 保留）应用到当前选择向量上。
    pub(crate) fn apply_mask(&mut self, mask: &[u64; MASK_WORDS]) {
        if self.len == 0 {
            return;
        }
        let mut out_len = 0usize;
        if self.is_dense {
            for (word_idx, &w_raw) in mask.iter().enumerate() {
                let base = word_idx * 64;
                if base >= self.len {
                    break;
                }
                let mut w = w_raw;
                while w != 0 {
                    let tz = w.trailing_zeros() as usize;
                    let idx = base + tz;
                    if idx >= self.len {
                        break;
                    }
                    self.indices[out_len] = idx as u16;
                    out_len += 1;
                    w &= w - 1;
                }
            }
            if out_len != self.len {
                self.is_dense = false;
                self.len = out_len;
            }
        } else {
            for pos in 0..self.len {
                let idx = self.indices[pos] as usize;
                let word = idx >> 6;
                let bit = idx & 63;
                if word < MASK_WORDS && ((mask[word] >> bit) & 1) != 0 {
                    self.indices[out_len] = idx as u16;
                    out_len += 1;
                }
            }
            self.len = out_len;
        }
    }

    /// 生成代表当前有效行下标的 1024-bit 初始位图。
    #[inline]
    pub(crate) fn to_active_mask(&self) -> [u64; MASK_WORDS] {
        let mut m = [0u64; MASK_WORDS];
        if self.is_dense {
            let full = self.len / 64;
            for w in &mut m[..full] {
                *w = u64::MAX;
            }
            let rem = self.len & 63;
            if rem > 0 && full < MASK_WORDS {
                m[full] = (1u64 << rem) - 1;
            }
        } else {
            for pos in 0..self.len {
                let idx = self.indices[pos] as usize;
                if idx < BATCH_CAP {
                    m[idx >> 6] |= 1u64 << (idx & 63);
                }
            }
        }
        m
    }

    /// 迭代当前活跃物理行下标（`u16`）。
    #[inline]
    pub(crate) fn for_each_idx(&self, mut f: impl FnMut(usize)) {
        if self.is_dense {
            for idx in 0..self.len {
                f(idx);
            }
        } else {
            for pos in 0..self.len {
                f(self.indices[pos] as usize);
            }
        }
    }
}

/// 1024 行列式批载体（每槽位一列 32B 对齐 `[u64; 1024]`）。
#[derive(Clone)]
pub(crate) struct ColumnBatch {
    pub(crate) cols: Vec<AlignedU64Col>,
    pub(crate) sel: SelectionVec,
    pub(crate) len: usize,
    pub(crate) row_len: usize,
}

impl ColumnBatch {
    pub(crate) fn with_row_len(row_len: usize) -> Self {
        Self {
            cols: (0..row_len).map(|_| AlignedU64Col::new_unbound()).collect(),
            sel: SelectionVec::empty(),
            len: 0,
            row_len,
        }
    }

    #[inline]
    pub(crate) fn reset_len(&mut self, n: usize) {
        let cap = n.min(BATCH_CAP);
        self.len = cap;
        self.sel.reset_dense(cap);
    }

    #[inline]
    pub(crate) fn clear_all_unbound(&mut self, n: usize) {
        let cap = n.min(BATCH_CAP);
        for col in &mut self.cols {
            col.0[..cap].fill(SLOT_UNBOUND.0);
        }
        self.reset_len(cap);
    }

    #[inline]
    pub(crate) fn active_len(&self) -> usize {
        self.sel.len
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.sel.len == 0
    }

    #[inline]
    pub(crate) fn allocated_bytes(&self) -> u64 {
        (self.cols.len() as u64)
            .saturating_mul((BATCH_CAP as u64) * 8)
            .saturating_add(std::mem::size_of::<Self>() as u64)
    }

    #[inline]
    pub(crate) fn get_raw(&self, slot: usize, phys_row: usize) -> u64 {
        self.cols
            .get(slot)
            .map_or(SLOT_UNBOUND.0, |c| c.0[phys_row])
    }

    /// 将物理行 `phys_row` 拷贝进行式 `SlotRow`。
    #[inline]
    pub(crate) fn copy_row_into(&self, phys_row: usize, out: &mut SlotRow) {
        let slice = out.as_mut_slice();
        let n = slice.len().min(self.row_len);
        for (slot, dst) in slice[..n].iter_mut().enumerate() {
            *dst = SlotVal(self.cols[slot].0[phys_row]);
        }
        for dst in &mut slice[n..] {
            *dst = SLOT_UNBOUND;
        }
    }

    /// 将行式 `SlotRow` 切片按批填入本列块（批物化/桥接用）。
    pub(crate) fn load_from_rows(&mut self, rows: &[SlotRow]) {
        let n = rows.len().min(BATCH_CAP);
        self.clear_all_unbound(n);
        for (r_idx, row) in rows[..n].iter().enumerate() {
            let s = row.as_slice();
            let cols_n = s.len().min(self.row_len);
            for (c_idx, &v) in s[..cols_n].iter().enumerate() {
                self.cols[c_idx].0[r_idx] = v.0;
            }
        }
    }

    /// 批级 `0xF` 守卫：检查指定列在活跃选区内是否存在任意临时句柄（`val.is_ephemeral()`）。
    ///
    /// 若任一活跃行命中 `0xF`，`VecJoin` / `VecAgg` / `VecSort` / `VecInl` 必须在父线程回退处理，
    /// 严禁把 `0xF` 传入 Worker 或调用 `decode_term_id(0xF)`！
    pub(crate) fn any_ephemeral_in_cols(&self, col_indices: &[usize]) -> bool {
        if self.sel.len == 0 {
            return false;
        }
        if self.sel.is_dense {
            for &col_idx in col_indices {
                if let Some(col) = self.cols.get(col_idx) {
                    if col.0[..self.len]
                        .iter()
                        .any(|&raw| SlotVal(raw).is_ephemeral())
                    {
                        return true;
                    }
                }
            }
        } else {
            for &col_idx in col_indices {
                if let Some(col) = self.cols.get(col_idx) {
                    for pos in 0..self.sel.len {
                        let r = self.sel.indices[pos] as usize;
                        if SlotVal(col.0[r]).is_ephemeral() {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

/// 生成保留前 `len` 位为 1 的 `[u64; 16]` 掩码（供位运算规范掩码裁剪尾部）。
#[inline]
pub(crate) fn tail_mask(len: usize) -> [u64; MASK_WORDS] {
    let mut m = [0u64; MASK_WORDS];
    let n = len.min(BATCH_CAP);
    let full = n / 64;
    for w in &mut m[..full] {
        *w = u64::MAX;
    }
    let rem = n & 63;
    if rem > 0 && full < MASK_WORDS {
        m[full] = (1u64 << rem) - 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_batch_allocated_bytes_counts_full_capacity_at_active_one() {
        let mut b = ColumnBatch::with_row_len(10);
        b.reset_len(1);
        let bytes = b.allocated_bytes();
        assert_eq!(
            bytes,
            (10 * BATCH_CAP * 8 + std::mem::size_of::<ColumnBatch>()) as u64
        );
        assert!(bytes > 80 * 1024);
    }
}
