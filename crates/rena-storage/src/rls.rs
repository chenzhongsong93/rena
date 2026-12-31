//! L1 Mandatory Marking / Row-Level Security (RLS) 依赖倒置端口与过滤包装器。
//!
//! 设计红线：
//! - 零上层 `rena-lo-*` / `rena-world-*` 反向依赖，零新增第三方 crate 依赖；
//! - 非传递强制策略：`ExplicitDeny ≻ SystemAdmin ≻ ConjunctiveAllow`；
//! - `RlsFilteredGraph` 关闭全部未过滤原语、并行读句柄、原始统计与基数侧信道；
//! - `UnrestrictedPassThrough` 不做任何包装，保留原生 `NativeReadHandle` Morsel 并行。

use crate::dataset::{Dataset, Graph, TenantId, WriteTx};
use crate::error::StorageError;
use rena_rdf::term::{NamedNode, Quad, Term};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

/// 调用主体安全分层（L1 独立镜像，零依赖上层网关 crate）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum RlsPrincipalTier {
    #[default]
    RestrictedCaller,
    HumanAuthor,
    TrustedPlatformProxy,
    SystemAdmin,
}

impl RlsPrincipalTier {
    pub fn as_u8(self) -> u8 {
        match self {
            Self::RestrictedCaller => 0,
            Self::HumanAuthor => 1,
            Self::TrustedPlatformProxy => 2,
            Self::SystemAdmin => 3,
        }
    }
}

/// 调用主体持有的强制访问标记凭证（`Deny ≻ Allow`，非传递）。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct PrincipalMarkings {
    pub tenant: String,
    pub principal_id: String,
    pub tier: RlsPrincipalTier,
    pub allow_markings: BTreeSet<String>,
    pub deny_markings: BTreeSet<String>,
}

impl PrincipalMarkings {
    /// 计算稳定 SHA-256 摘要，隔离不同 `(tier, tenant, allow, deny)` 的缓存键。
    pub fn policy_cache_fingerprint(&self) -> [u8; 32] {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(b"rena-rls-fp-v1");
        buf.push(self.tier.as_u8());
        push_len_prefixed(&mut buf, self.tenant.as_bytes());
        buf.extend_from_slice(&(self.allow_markings.len() as u64).to_be_bytes());
        for m in &self.allow_markings {
            push_len_prefixed(&mut buf, m.as_bytes());
        }
        buf.extend_from_slice(&(self.deny_markings.len() as u64).to_be_bytes());
        for m in &self.deny_markings {
            push_len_prefixed(&mut buf, m.as_bytes());
        }
        sha256_bytes(&buf)
    }
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    buf.extend_from_slice(bytes);
}

/// 解析 `X-Rena-Principal-Markings` 头（格式：`allow=M1,M2;deny=D1`，段序无关，禁重复键）。
///
/// 返回 `(Option<allow_set>, deny_set)`；`allow_set == None` 表示请求头未显式限制 allow 上界。
pub fn parse_marking_header_value(
    raw: &str,
) -> Result<(Option<BTreeSet<String>>, BTreeSet<String>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("X-Rena-Principal-Markings header must not be empty".into());
    }
    let mut allow: Option<BTreeSet<String>> = None;
    let mut deny: BTreeSet<String> = BTreeSet::new();
    let mut saw_deny = false;
    for seg in trimmed.split(';') {
        let seg = seg.trim();
        if seg.is_empty() {
            continue;
        }
        let Some((k, v)) = seg.split_once('=') else {
            return Err(format!(
                "invalid marking header segment '{seg}', expected allow=... or deny=..."
            ));
        };
        let key = k.trim().to_ascii_lowercase();
        let vals = parse_marking_csv(v)?;
        match key.as_str() {
            "allow" => {
                if allow.is_some() {
                    return Err("duplicate 'allow' clause in X-Rena-Principal-Markings".into());
                }
                allow = Some(vals);
            }
            "deny" => {
                if saw_deny {
                    return Err("duplicate 'deny' clause in X-Rena-Principal-Markings".into());
                }
                saw_deny = true;
                deny = vals;
            }
            other => {
                return Err(format!(
                    "unknown clause '{other}' in X-Rena-Principal-Markings"
                ));
            }
        }
    }
    if allow.is_none() && !saw_deny {
        return Err("X-Rena-Principal-Markings must specify allow= and/or deny=".into());
    }
    Ok((allow, deny))
}

fn parse_marking_csv(raw: &str) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    if raw.trim().is_empty() {
        return Ok(out);
    }
    for tok in raw.split(',') {
        let t = tok.trim();
        if t.is_empty()
            || !t
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
        {
            return Err(format!("invalid marking token '{t}'"));
        }
        out.insert(t.to_string());
    }
    Ok(out)
}

/// 128-bit 紧凑位掩码（超 128 个独立标签时回退 `overflow` 有序集）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompiledMarkingMask {
    pub bits_lo: u128,
    pub overflow: BTreeSet<u16>,
}

impl CompiledMarkingMask {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.bits_lo == 0 && self.overflow.is_empty()
    }

    #[inline]
    pub fn insert_bit(&mut self, idx: u16) {
        if idx < 128 {
            self.bits_lo |= 1u128 << idx;
        } else {
            self.overflow.insert(idx);
        }
    }

    #[inline]
    pub fn union_with(&mut self, other: &Self) {
        self.bits_lo |= other.bits_lo;
        for &bit in &other.overflow {
            self.overflow.insert(bit);
        }
    }

    #[inline]
    pub fn intersects(&self, other: &Self) -> bool {
        (self.bits_lo & other.bits_lo) != 0
            || (!self.overflow.is_empty()
                && !other.overflow.is_empty()
                && !self.overflow.is_disjoint(&other.overflow))
    }

    #[inline]
    pub fn is_subset_of(&self, superset: &Self) -> bool {
        (self.bits_lo & !superset.bits_lo) == 0
            && (self.overflow.is_empty() || self.overflow.is_subset(&superset.overflow))
    }
}

/// 资源编译后的必选与禁入位掩码要求。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompiledResourceRequirement {
    pub required_allow: CompiledMarkingMask,
    pub explicit_deny: CompiledMarkingMask,
}

impl CompiledResourceRequirement {
    /// 非传递判定：`ExplicitDeny ≻ (SystemAdmin ∨ ConjunctiveAllow)`。
    #[inline]
    pub fn permits(
        &self,
        tier: RlsPrincipalTier,
        caller_allow: &CompiledMarkingMask,
        caller_deny: &CompiledMarkingMask,
    ) -> bool {
        if caller_deny.intersects(&self.required_allow)
            || caller_allow.intersects(&self.explicit_deny)
            || caller_deny.intersects(&self.explicit_deny)
        {
            return false;
        }
        tier == RlsPrincipalTier::SystemAdmin || self.required_allow.is_subset_of(caller_allow)
    }

    #[inline]
    pub fn merge_from(&mut self, other: &Self) {
        self.required_allow.union_with(&other.required_allow);
        self.explicit_deny.union_with(&other.explicit_deny);
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.required_allow.is_empty() && self.explicit_deny.is_empty()
    }
}

/// 单快照预求值行/图级安全过滤器（线程安全，零锁热读）。
pub trait CompiledSnapshotFilter: Send + Sync + 'static {
    fn is_graph_visible(&self, graph_iri: Option<&str>) -> bool;
    fn is_graph_uniformly_visible(&self, graph_iri: Option<&str>) -> bool;
    fn is_quad_visible(&self, graph_iri: Option<&str>, quad: &Quad) -> bool;
}

/// 单次读请求的安全执行计划。
pub enum RlsReadPlan {
    UnrestrictedPassThrough,
    Enforced(Arc<dyn CompiledSnapshotFilter>),
}

/// L1 依赖倒置端口：由 `LivingOntologyPlugin::row_security_port()` 实现并在 L7 注入 L4。
pub trait RowSecurityFilterPort: Send + Sync + 'static {
    fn is_marking_policy_active(
        &self,
        snap: &dyn Graph,
        dataset_incarnation: usize,
        dataset_name: &str,
    ) -> Result<bool, StorageError>;

    fn plan_read_for_graph(
        &self,
        snap: &dyn Graph,
        dataset_incarnation: usize,
        dataset_name: &str,
        principal: &PrincipalMarkings,
    ) -> Result<RlsReadPlan, StorageError>;
}

/// 只读行级过滤 `Dataset` 包装器（写操作恒 `Unsupported`）。
pub struct RlsFilteredDataset<'a, D: Dataset> {
    pub inner: &'a D,
    pub filter: Arc<dyn CompiledSnapshotFilter>,
}

/// 只读 Oracle-Free `Graph` 过滤视图：屏蔽所有未过滤原语、并行读句柄与基数统计。
pub struct RlsFilteredGraph<G: Graph> {
    pub inner: G,
    pub filter: Arc<dyn CompiledSnapshotFilter>,
}

impl<G: Graph> Graph for RlsFilteredGraph<G> {
    fn has_named_graph_registry(&self) -> bool {
        self.inner.has_named_graph_registry()
    }

    fn named_graph_exists(&self, graph: &NamedNode) -> Option<bool> {
        if !self.filter.is_graph_visible(Some(graph.0.as_str())) {
            return Some(false);
        }
        self.inner.named_graph_exists(graph)
    }

    fn quads(
        &self,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        if !self.filter.is_graph_visible(None) {
            return Box::new(std::iter::empty());
        }
        let f = Arc::clone(&self.filter);
        if f.is_graph_uniformly_visible(None) {
            return self.inner.quads(s, p, o);
        }
        Box::new(
            self.inner
                .quads(s, p, o)
                .filter(move |q| f.is_quad_visible(None, q)),
        )
    }

    fn named_graphs(&self) -> Box<dyn Iterator<Item = NamedNode> + '_> {
        let f = Arc::clone(&self.filter);
        Box::new(
            self.inner
                .named_graphs()
                .filter(move |ng| f.is_graph_visible(Some(ng.0.as_str()))),
        )
    }

    fn len(&self) -> usize {
        if !self.filter.is_graph_visible(None) {
            return 0;
        }
        if self.filter.is_graph_uniformly_visible(None) {
            return self.inner.len();
        }
        self.quads(None, None, None).count()
    }

    fn quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> Box<dyn Iterator<Item = Quad> + '_> {
        let g_iri = g.0.as_str();
        if !self.filter.is_graph_visible(Some(g_iri)) {
            return Box::new(std::iter::empty());
        }
        let f = Arc::clone(&self.filter);
        if f.is_graph_uniformly_visible(Some(g_iri)) {
            return self.inner.quads_in_graph(g, s, p, o);
        }
        let g_owned = g.0.clone();
        Box::new(
            self.inner
                .quads_in_graph(g, s, p, o)
                .filter(move |q| f.is_quad_visible(Some(g_owned.as_str()), q)),
        )
    }

    fn graph_nonempty(&self, g: &NamedNode) -> Option<bool> {
        if !self.filter.is_graph_visible(Some(g.0.as_str())) {
            return Some(false);
        }
        if self.filter.is_graph_uniformly_visible(Some(g.0.as_str())) {
            return self.inner.graph_nonempty(g);
        }
        Some(self.quads_in_graph(g, None, None, None).next().is_some())
    }

    fn count_quads_in_graph(
        &self,
        g: &NamedNode,
        s: Option<&Term>,
        p: Option<&NamedNode>,
        o: Option<&Term>,
    ) -> usize {
        if !self.filter.is_graph_visible(Some(g.0.as_str())) {
            return 0;
        }
        if self.filter.is_graph_uniformly_visible(Some(g.0.as_str())) {
            return self.inner.count_quads_in_graph(g, s, p, o);
        }
        self.quads_in_graph(g, s, p, o).count()
    }

    fn count_quads(&self, s: Option<&Term>, p: Option<&NamedNode>, o: Option<&Term>) -> usize {
        if !self.filter.is_graph_visible(None) {
            return 0;
        }
        if self.filter.is_graph_uniformly_visible(None) {
            return self.inner.count_quads(s, p, o);
        }
        self.quads(s, p, o).count()
    }

    fn snapshot_txid(&self) -> Option<u64> {
        self.inner.snapshot_txid()
    }

    fn graph_generation(&self, graph: Option<&NamedNode>) -> Option<u64> {
        if !self.filter.is_graph_visible(graph.map(|n| n.0.as_str())) {
            return None;
        }
        self.inner.graph_generation(graph)
    }

    fn take_scan_error(&self) -> Option<StorageError> {
        self.inner.take_scan_error()
    }
}

pub struct UnsupportedWriteTx;

impl WriteTx for UnsupportedWriteTx {
    fn insert(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn remove(&mut self, _quad: &Quad) -> Result<bool, StorageError> {
        Err(StorageError::Unsupported)
    }
    fn commit(self: Box<Self>) -> Result<(), StorageError> {
        Err(StorageError::Unsupported)
    }
}

impl<D: Dataset> Dataset for RlsFilteredDataset<'_, D> {
    type G = RlsFilteredGraph<D::G>;
    type Tx = UnsupportedWriteTx;

    fn tenant(&self) -> TenantId {
        self.inner.tenant()
    }

    fn default_graph(&self) -> Result<Self::G, StorageError> {
        Ok(RlsFilteredGraph {
            inner: self.inner.default_graph()?,
            filter: Arc::clone(&self.filter),
        })
    }

    fn begin_write(&self) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn begin_write_wait(&self, _timeout: Duration) -> Result<Box<Self::Tx>, StorageError> {
        Err(StorageError::Unsupported)
    }

    fn committed_version(&self) -> Option<u64> {
        self.inner.committed_version()
    }

    fn read_pinned(&self, ticket_id: u64) -> Result<Self::G, StorageError> {
        Ok(RlsFilteredGraph {
            inner: self.inner.read_pinned(ticket_id)?,
            filter: Arc::clone(&self.filter),
        })
    }
}

/// 纯 Rust FIPS 180-4 SHA-256（零外部依赖，供 `policy_cache_fingerprint` 使用）。
fn sha256_bytes(input: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = Vec::with_capacity((input.len() + 9 + 63) & !63);
    data.extend_from_slice(input);
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, delta) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(delta);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}
