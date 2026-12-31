//! 深遍历算子：BFS 多跳邻域展开（深查02§10.1 ifa/walk.rs）。
//! pub 内部方法（ADR-B2 裁决：不进 Graph trait，待主会话批 B/D 接口调和）。
//! IFA 路径只触达 frontier 邻居（O(frontier 度数)/跳），不全扫全图边。
//!
//! 方案 b（T6）：BFS 实现落在 IfaSnapshot 上——neighbors_out 统一走内存 out 表
//! （含稠密节点，无 Edge Page 路由臂），超点邻域展开天然不退化；
//! IfaIndex 薄委托保持 T5 独立测试路径 API 不变。

use crate::error::StorageError;
use crate::ifa::{IfaIndex, IfaSnapshot};

impl IfaSnapshot {
    /// 可传错 BFS 多跳邻域展开
    pub fn try_bfs_neighbors(
        &self,
        start: u64,
        max_hops: usize,
        predicate: Option<u32>,
    ) -> Result<Vec<u64>, StorageError> {
        let mut visited = std::collections::BTreeSet::new();
        let mut frontier = vec![start];
        for _ in 0..max_hops {
            let mut next = Vec::new();
            for &node in &frontier {
                for neighbor in self.try_neighbors_out(node, predicate)? {
                    if neighbor != start && !visited.contains(&neighbor) {
                        visited.insert(neighbor);
                        next.push(neighbor);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            frontier = next;
        }
        Ok(visited.into_iter().collect())
    }

    /// 可传错 BFS 带深度标记展开
    pub fn try_bfs_neighbors_layered(
        &self,
        start: u64,
        max_hops: usize,
        predicate: Option<u32>,
    ) -> Result<Vec<Vec<u64>>, StorageError> {
        let mut layers = Vec::new();
        let mut visited = std::collections::BTreeSet::new();
        let mut frontier = vec![start];
        for _ in 0..max_hops {
            let mut next = Vec::new();
            for &node in &frontier {
                for neighbor in self.try_neighbors_out(node, predicate)? {
                    if neighbor != start && !visited.contains(&neighbor) {
                        visited.insert(neighbor);
                        next.push(neighbor);
                    }
                }
            }
            if next.is_empty() {
                break;
            }
            layers.push(next.clone());
            frontier = next;
        }
        Ok(layers)
    }

    /// BFS 多跳邻域展开：从 start 出发，沿出边扩展 max_hops 跳。
    /// predicate = Some(p) 只沿谓语 p 扩展；None = 全谓语。
    /// 返回所有可达节点（不含 start 自身），去重且有序（BTreeSet 收敛）。
    pub fn bfs_neighbors(&self, start: u64, max_hops: usize, predicate: Option<u32>) -> Vec<u64> {
        self.try_bfs_neighbors(start, max_hops, predicate)
            .expect("sync IfaSnapshot::bfs_neighbors encountered corrupted cold segment")
    }

    /// BFS 带深度标记（每跳的节点分层返回，供批 D property path / 批 H 可观测性用）
    pub fn bfs_neighbors_layered(
        &self,
        start: u64,
        max_hops: usize,
        predicate: Option<u32>,
    ) -> Vec<Vec<u64>> {
        self.try_bfs_neighbors_layered(start, max_hops, predicate)
            .expect("sync IfaSnapshot::bfs_neighbors_layered encountered corrupted cold segment")
    }
}

/// T5 独立测试路径兼容：薄委托到 IfaSnapshot（方案 b 下语义不变）
impl IfaIndex {
    /// BFS 多跳邻域展开（委托 IfaSnapshot::bfs_neighbors）
    pub fn bfs_neighbors(&self, start: u64, max_hops: usize, predicate: Option<u32>) -> Vec<u64> {
        self.snap.bfs_neighbors(start, max_hops, predicate)
    }

    /// BFS 带深度标记（委托 IfaSnapshot::bfs_neighbors_layered）
    pub fn bfs_neighbors_layered(
        &self,
        start: u64,
        max_hops: usize,
        predicate: Option<u32>,
    ) -> Vec<Vec<u64>> {
        self.snap.bfs_neighbors_layered(start, max_hops, predicate)
    }
}
