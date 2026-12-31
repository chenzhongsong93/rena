//! 批 BN（ADR-BN1）：wasm32 粗粒度堆增长分配器——首次大批装载拷贝风暴根治。
//!
//! 病根（批 BN 深挖实证，2026-09-01）：
//! - 主流 wasm 引擎（V8/Node 实测；wasmtime/wasmer 同类）对无上限线性内存的
//!   `memory.grow` 走 realloc+copy 语义——每次 grow 拷贝**整段**线性内存。
//! - std 在 wasm32-unknown-unknown 的默认分配器 = dlmalloc（wasm 后端），
//!   其 `sys_alloc` 将系统请求按 `granularity`（缺省 64KB）向上取整后调
//!   `memory.grow`——即堆按 64KB 细粒度增长。首次装载大数据集（如 1M quads
//!   ≈ 1.1GB 堆）产生 ~1.7 万次 grow，拷贝总量 ~O(mem²/步长)（实测纯 grow
//!   逐页扩到 1GB = 22s；rena-wasm 1M 首装载实测 43-66s vs 复用装载 4.7s）。
//!   高水位达成后 dlmalloc 复用已释放块，不再 grow → 二次装载无税。这曾被
//!   误判为「miss 谓语查询病态」（批 BN 复现证伪：查询本体 8ms，税全在首装
//!   载，与查询形态无关）。
//! - 单次大额 grow 本身毫秒级（realloc 一次 + 新页零填充），故修法 = 把每次
//!   堆扩展的步长抬到粗粒度：`Dlmalloc::set_granularity(128MB)` 后每次
//!   `sys_alloc` 请求取整到 128MB 的倍数 → 1.1GB 堆仅 ~9 次 grow，拷贝总量
//!   ~O(mem²/128MB)（1-2GB 级，亚秒）。
//!
//! 取舍：
//! - 堆高水位最大超出 ≤ 一个粒度（128MB 地址空间承诺；未触碰页不占物理内存
//!   ——V8 线性内存按需提交）。对嵌入式目标（rena-wasm，批 AG 边界在册：
//!   单线程、4GB wasm32 上限）可接受。
//! - `free_part`/`can_release_part` 维持 wasm 后端原状（false）：线性内存
//!   不可收缩，多余空间留作 dlmalloc 空闲块复用（批 BN 探针实证：预扩后
//!   释放 → 后续小分配零 grow）。
//! - 仅 `cfg(target_arch = "wasm32")` 生效：native 全平台零变化（此模块不
//!   编入）。std 默认分配器与 dlmalloc 0.2.14 同源（rustc-dep-of-std），
//!   行为面等价——仅 granularity 一参不同。
//! - 单线程边界：wasm32-unknown-unknown（非 atomics target）无共享内存/
//!   线程，`UnsafeCell` 静态单例无竞争（同 std GlobalDlmalloc wasm 锁为
//!   no-op 的口径）；atomics target 编译期硬断言拒绝。
//!
//! 已知边界（在册）：若宿主 crate（rena-wasm）另行声明 `#[global_allocator]`
//! 会与本声明冲突（链接期重复定义报错）——rena-wasm 面禁止再声明。

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};
use dlmalloc::{Allocator, Dlmalloc};

/// wasm 线性内存页大小（memory.grow 计量单位）
const WASM_PAGE: usize = 64 * 1024;

// linker 捐赠堆区（__heap_base/__heap_end，wasm32-unknown-unknown 链接器
// 提供）——与 dlmalloc 缺省 wasm 后端逐字同语义：仅一次性捐入
extern "C" {
    static __heap_base: u8;
    static __heap_end: u8;
}

static PREEXISTING_USED: AtomicBool = AtomicBool::new(false);

/// 系统后端：与 dlmalloc 缺省 wasm 后端（wasm.rs System）逐字同语义——
/// 一次性捐入 linker 堆区 + memory_grow 取整到页。粗粒度步长由上层
/// `set_granularity` 在 sys_alloc 请求侧生效（Allocator 收到的 size 已
/// 是 128MB 取整后的值，此处无需感知）
struct WasmSystem;

unsafe impl Allocator for WasmSystem {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        if size != 0 {
            // 一次性捐入 linker 堆区（与缺省后端同源语义）
            if !PREEXISTING_USED.swap(true, Ordering::Relaxed) {
                let base = ptr::addr_of!(__heap_base) as usize;
                let end = ptr::addr_of!(__heap_end) as usize;
                if end > base && end - base >= size {
                    return (base as *mut u8, end - base, 0);
                }
            }
        }
        let pages = size.div_ceil(WASM_PAGE);
        let prev = core::arch::wasm32::memory_grow(0, pages);
        if prev == usize::MAX {
            return (ptr::null_mut(), 0, 0);
        }
        let prev_page = prev * WASM_PAGE;
        let grown = pages * WASM_PAGE;
        // 地址空间回环防护（与缺省后端逐字同源：末段缩 16B 防 ptr 回绕 0）
        if prev_page.wrapping_add(grown) == 0 {
            return (prev_page as *mut u8, grown - 16, 0);
        }
        (prev_page as *mut u8, grown, 0)
    }

    fn remap(&self, _ptr: *mut u8, _oldsize: usize, _newsize: usize, _can_move: bool) -> *mut u8 {
        ptr::null_mut()
    }

    fn free_part(&self, _ptr: *mut u8, _oldsize: usize, _newsize: usize) -> bool {
        false
    }

    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        // 线性内存不可收缩：false = dlmalloc 保留为空闲块复用（探针实证：
        // 预扩释放后后续分配零 grow）
        false
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        false
    }

    fn allocates_zeros(&self) -> bool {
        true // memory.grow 新页零填充
    }

    fn page_size(&self) -> usize {
        WASM_PAGE
    }
}

/// 堆扩展粗粒度步长（sys_alloc 请求向上取整到该粒度）。
/// 128MB 定标：1M quads（~1.1GB 堆）≈ 9 次 grow，拷贝总量 ~1-2GB（亚秒）；
/// 高水位超出 ≤128MB。幂等二（power of two）是 dlmalloc 前置校验。
const BULK_GRANULARITY: usize = 128 * 1024 * 1024;

struct Inner(UnsafeCell<Option<Dlmalloc<WasmSystem>>>);

// SAFETY：wasm32-unknown-unknown（非 atomics）单线程——无并发访问面
// （编译期断言见下）；atomics target（多线程共享内存）不支持。
unsafe impl Sync for Inner {}

static INNER: Inner = Inner(UnsafeCell::new(None));

// atomics target（wasm 多线程）下 UnsafeCell 单例有真竞争——编译期拒绝
const _: () = assert!(!cfg!(target_feature = "atomics"));

impl Inner {
    /// 惰性初始化 + 取实例（&mut 经内部可变性——单线程无竞争，见上）
    ///
    /// # SAFETY（clippy::mut_from_ref 豁免依据）
    /// 单线程 wasm（非 atomics，编译期断言在上）：`&self` 到 `&mut` 无别名
    /// 竞争面——调用方唯一（全局分配器入口，无并发调用者）。
    #[allow(clippy::mut_from_ref)]
    fn get(&self) -> &mut Dlmalloc<WasmSystem> {
        unsafe {
            let slot = &mut *self.0.get();
            slot.get_or_insert_with(|| {
                let mut d = Dlmalloc::new_with_allocator(WasmSystem);
                // 批 BN 核心：粗粒度堆扩展（失败仅回退缺省 64KB——幂等二校验恒过）
                d.set_granularity(BULK_GRANULARITY);
                d
            })
        }
    }
}

/// wasm32 全局分配器入口（lib.rs `#[global_allocator]` 挂载点）
pub struct WasmBulkGrowAlloc;

unsafe impl GlobalAlloc for WasmBulkGrowAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        INNER.get().malloc(layout.size(), layout.align())
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        INNER.get().free(ptr, layout.size(), layout.align())
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        INNER.get().calloc(layout.size(), layout.align())
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        INNER
            .get()
            .realloc(ptr, layout.size(), layout.align(), new_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // STO-113（批 BN）：分配器功能面——malloc/free/calloc/realloc 往返 +
    // 大额分配（>128MB 粒度）不炸。wasm32 专属面，native 不编译
    // （STO-111/112 = tests/sto_bn_misspath.rs native 侧数量级锁）。
    #[test]
    fn sto_113_wasm_bulk_alloc_roundtrip() {
        unsafe {
            let layouts: Vec<(usize, usize)> = vec![
                (1, 1),
                (8, 8),
                (1024, 16),
                (70_000, 64),
                (1 << 20, 4096),
                (BULK_GRANULARITY + 4096, 16), // 跨粒度大额
            ];
            for (size, align) in layouts {
                let l = Layout::from_size_align(size, align).unwrap();
                let p = INNER.get().malloc(size, align);
                assert!(!p.is_null(), "malloc {size}/{align} 失败");
                // 触碰首尾（防优化 + 真实可用性）
                *p = 0xAB;
                *(p.add(size - 1)) = 0xCD;
                assert_eq!((p as usize) % align, 0, "对齐 {align}");
                INNER.get().free(p, size, align);
                let _ = l;
                // calloc 零初始化
                let z = INNER.get().calloc(size, align);
                assert!(!z.is_null());
                assert_eq!(*z, 0, "calloc 零填充");
                INNER.get().free(z, size, align);
            }
            // realloc 语义：小 → 大内容保持
            let p = INNER.get().malloc(64, 16);
            assert!(!p.is_null());
            for i in 0..64 {
                *p.add(i) = i as u8;
            }
            let p2 = INNER.get().realloc(p, 64, 16, 4096);
            assert!(!p2.is_null());
            for i in 0..64 {
                assert_eq!(*p2.add(i), i as u8, "realloc 内容保持");
            }
            INNER.get().free(p2, 4096, 16);
        }
    }
}
