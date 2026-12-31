//! 能力探测测试（P1 批 A T7，测试设计§2.5 STO-065~072）
//! v1 引擎（Memory/Disk）的 knn_neighbors/ppr_expand 均未实现，
//! 默认实现返回 StorageError::Unsupported 优雅降级（调用方按能力探测分支降级）。
//! 实参类型按 dataset.rs 现状：knn_neighbors(&[f32], usize)、
//! ppr_expand(&[NodeId], usize, f32, usize)。

use rena_storage::{Dataset, DiskDataset, MemoryDataset, StorageError};

// 覆盖:测试设计§2.5 STO-065~072（能力探测：v1 引擎返回 Unsupported 优雅降级）
#[test]
fn capability_probe_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let disk = DiskDataset::open(dir.path(), 1).unwrap();
    let mem = MemoryDataset::new(1);
    for e in [
        disk.knn_neighbors(&[], 1).unwrap_err(),
        mem.knn_neighbors(&[], 1).unwrap_err(),
    ] {
        assert!(
            matches!(e, StorageError::Unsupported),
            "knn_neighbors 未实现必须返回 Unsupported"
        );
    }
    // ppr_expand 的 Ok 类型是 Box<dyn Iterator>（无 Debug，不能 unwrap_err），match 判定
    for r in [
        disk.ppr_expand(&[], 1, 0.85, 10),
        mem.ppr_expand(&[], 1, 0.85, 10),
    ] {
        match r {
            Err(StorageError::Unsupported) => {}
            Err(other) => panic!("ppr_expand 未实现必须返回 Unsupported，实得 {other:?}"),
            Ok(_) => panic!("ppr_expand 未实现却返回 Ok"),
        }
    }
}
