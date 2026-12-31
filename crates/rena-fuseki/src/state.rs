//! 共享状态：dataset 注册表（批 H T1 泛型化，ADR-H1：Dataset 含关联类型 G/Tx，
//! dyn Dataset 混合注册表不可行——泛型单态化，单进程单引擎类型；
//! 混合类型注册表归 rena-server DatasetEntry 接管时重评，详设 §3.6.7④）

use metrics_exporter_prometheus::PrometheusHandle;
use rena_rdf::term::{NamedNode, Quad, Term};
use rena_sparql::algebra::GraphName;
use rena_storage::hnsw::{parse_embedding_vector, HnswIndex, HnswParams};
use rena_storage::{Dataset, DatasetRegistry, Graph, RegistryDatasetFactory};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock, Weak};

/// 批 BP：均行宽估算（字节）——Bindings 行的均值锚（ADR-BJ4 映射
/// 20M 行 ≈ 2-4GB 的中值）；内存配额按此换算行配额（估算口径如实标注）
pub const ESTIMATED_BYTES_PER_ROW: u64 = 200;

/// 批 AK（ADR-AK3）：HNSW 跨查询缓存表——key = `AppState::hnsw_cache_key`
/// 形态（数据集名, 图键, 维度），value = 共享索引 Arc
pub type HnswCache = HashMap<(String, String, String, usize), Arc<HnswIndex<Term>>>;
pub type HnswCacheKey = (String, String, String, usize);
pub const DEFAULT_HNSW_CACHE_MAX_ENTRIES: usize = 64;
pub const DEFAULT_HNSW_CACHE_MAX_BYTES: usize = 512 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
enum HnswCacheIdentity {
    SnapshotTxid(u64),
    ExactQuads(Arc<HashSet<Quad>>),
}

#[inline]
fn lex_hash64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[derive(Clone, Eq)]
struct HnswPointKey {
    term: Term,
    lex_hash: u64,
    lex: Arc<str>,
}

impl PartialEq for HnswPointKey {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.lex_hash == other.lex_hash && self.term == other.term && self.lex == other.lex
    }
}

impl std::hash::Hash for HnswPointKey {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.term.hash(state);
        self.lex_hash.hash(state);
    }
}

struct HnswMetaEntry {
    dataset_ptr: usize,
    identity: HnswCacheIdentity,
    index_arc: Arc<HnswIndex<Term>>,
    point_ids: HashMap<HnswPointKey, Vec<usize>>,
    live_count: usize,
    estimated_bytes: usize,
}

#[derive(Default)]
pub(crate) struct HnswCacheMeta {
    entries: HashMap<HnswCacheKey, HnswMetaEntry>,
    lru: VecDeque<HnswCacheKey>,
}

impl HnswCacheMeta {
    fn touch(&mut self, key: &HnswCacheKey) {
        if let Some(pos) = self.lru.iter().position(|k| k == key) {
            self.lru.remove(pos);
        }
        self.lru.push_back(key.clone());
    }

    fn total_bytes(&self) -> usize {
        self.entries.values().map(|e| e.estimated_bytes).sum()
    }
}
type DatasetLifecycleGates = Arc<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>>;

/// EC 缓存身份：有快照坐标时以图视图自身的 txid 判等；无坐标时保存完整
/// quad 集并作精确集合比较。后者不以有限位哈希承担 correctness 判定。
#[derive(Clone, PartialEq, Eq)]
enum EcCacheIdentity {
    SnapshotTxid(u64),
    ExactQuads(Arc<HashSet<Quad>>),
}

/// EC 缓存条目。identity 与 EventCalculus 恒由同一个 Graph 视图生成。
pub struct EcCacheEntry {
    dataset_ptr: usize,
    dataset_uid: u64,
    budget_seq: u64,
    identity: EcCacheIdentity,
    index: Arc<rena_owl::ec::EventCalculus>,
}

/// 批 BS（ADR-BS3 / spec §2.3）+ 批 CC（E2E-030 修复）：EC 区间物化
/// 跨查询缓存表——key = `AppState::ec_cache_key`（数据集名, 图键）。
pub type EcCache = HashMap<(String, String), EcCacheEntry>;

/// 应用状态（泛型 D：MemoryDataset 或 DiskDataset；单进程单类型）
/// 批 AA（ADR-AA2）：动态 dataset 工厂类型（dbType, dbName) → 引擎实例；
/// 引擎匹配裁决在工厂内（单进程单引擎 ADR-H1）
pub type DatasetFactory<D> = Arc<dyn Fn(&str, &str) -> Result<D, String> + Send + Sync>;

/// 批 BB（ADR-BB2）：统计缓存条目。dataset_ptr + dataset_uid 标识同名 dataset 的当前
/// incarnation；旧实例在飞请求不得命中或覆盖同名新实例统计。
pub struct StatsCacheEntry {
    dataset_ptr: usize,
    dataset_uid: u64,
    budget_seq: u64,
    version: u64,
    built_at: std::time::Instant,
    triple_count: u64,
    stats: Arc<rena_sparql::optimize::MemStatsProvider>,
}

pub type StatsCacheTable = HashMap<String, StatsCacheEntry>;
pub(crate) const PLAN_CACHE_SHARDS: usize = 16;
const PLAN_CACHE_MAX_PER_SHARD: usize = 16;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PlanCacheKey {
    pub ds: String,
    pub dataset_ptr: usize,
    pub stats_ptr: usize,
    pub stats_version: u64,
    pub union_default: bool,
    pub ct_version_tag: u8,
    pub accept_version_tag: u8,
    pub protocol_dataset_key: Option<(Vec<String>, Vec<String>)>,
    pub rls_fingerprint: Option<[u8; 32]>,
    pub sparql: String,
}

pub(crate) type PlanCache =
    [RwLock<Vec<(PlanCacheKey, Arc<rena_sparql::exec::CompiledSelectAskPlan>)>>; PLAN_CACHE_SHARDS];

#[inline]
fn plan_cache_shard(ds: &str, sparql: &str) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in ds.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= 0xff;
    for &b in sparql.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    ((h ^ (h >> 32)) as usize) & (PLAN_CACHE_SHARDS - 1)
}
/// `#148`（H11）：SRL 编译规则集缓存条目（绑定 dataset_uid/指针/单调修订代际/准入序号，防陈旧冷读覆写）
#[derive(Clone)]
pub(crate) struct SrlCacheEntry {
    pub(crate) budget_seq: u64,
    pub(crate) dataset_uid: u64,
    pub(crate) dataset_ptr: usize,
    pub(crate) epoch: u64,
    pub(crate) ruleset: Arc<crate::srl_http::CachedSrlRuleset>,
}

/// `#152`（T-13）：SHACL 原子预提交增量会话与依赖计划基线（随 `ShaclIncrementalCacheEntry` 挂载）
#[derive(Clone)]
pub(crate) struct ShaclBaselineEntry {
    pub(crate) target_graph: Option<String>,
    pub(crate) data_generation: Option<u64>,
    pub(crate) committed_version: Option<u64>,
    pub(crate) session: Arc<rena_shacl::incremental::IncrementalShaclSession>,
}

/// `#152`（T-13）：跨写复用已编译 `(ShapesGraph, ShapeDependencyPlan)` 与有序版本增量 SHACL 会话
#[derive(Clone)]
pub(crate) struct ShaclIncrementalCacheEntry {
    pub(crate) budget_seq: u64,
    pub(crate) dataset_uid: u64,
    pub(crate) dataset_ptr: usize,
    pub(crate) shapes_graph_generation: Option<u64>,
    pub(crate) compiled_shapes: Arc<rena_shacl::shape::ShapesGraph>,
    pub(crate) dependency_plan: Arc<rena_shacl::incremental::ShapeDependencyPlan>,
    pub(crate) baseline: Option<ShaclBaselineEntry>,
}

/// `#152`（T-09）：跨写热态 OWL 推理物化缓存（零深拷贝复用 `Arc<CompactDerivedState>` 与 CoW `Arc<HotIdFacts>`）
#[derive(Clone)]
pub(crate) struct HotReasonerCacheEntry {
    pub(crate) budget_seq: u64,
    pub(crate) dataset_uid: u64,
    pub(crate) dataset_ptr: usize,
    pub(crate) committed_version: Option<u64>,
    pub(crate) config: ReasonerConfig,
    pub(crate) derived_state: Arc<rena_owl::materialization::CompactDerivedState>,
    pub(crate) hot_id_facts: Arc<rena_owl::id_fact_store::HotIdFacts>,
}

type ReasonerStateVersionTable = HashMap<String, (usize, Option<u64>)>;
pub(crate) type SrlRulesetsCache = HashMap<(String, String), SrlCacheEntry>;
pub(crate) type SrlRulesetEpochs = HashMap<(String, String), u64>;
pub(crate) type ShaclIncrementalCache = HashMap<(String, String), ShaclIncrementalCacheEntry>;
pub(crate) type HotReasonerCache = HashMap<String, HotReasonerCacheEntry>;

/// 批 BX2（ADR-BX2-3/BX2-6-1）：per-dataset MCP 服务表类型在
/// `crate::mcp_rmcp`（McpServiceMap——rmcp StreamableHttpService 惰性按
/// dataset 建；批 BX 手搓 mcp_sessions 轻量表随 mcp_http.rs 作废删除，
/// 会话管理由 SDK LocalSessionManager 接管）
pub struct AppState<D: Dataset> {
    /// DEC-021：平台级共享 DatasetRegistry（与 `/v1/datasets` 与 `rena-plugin-causal` 同源）。
    pub registry: Arc<DatasetRegistry<D>>,
    /// dataset 注册表只保护“名称 → 实例”映射本身。handler 在读锁内克隆 Arc，
    /// 随即释放注册表锁，再执行查询、写入、checkpoint 等长操作；动态删除只
    /// 摘除新请求入口，已取得 Arc 的在飞请求可安全收尾，实例在最后一个 Arc
    /// 释放后才 Drop。
    pub datasets: Arc<RwLock<HashMap<String, Arc<D>>>>,
    /// 查询作用域的 dataset incarnation。ExecConfig 内的 HNSW/EC resolver 克隆
    /// AppState 时设置，使 admin delete 摘册后在飞查询仍使用已取得的 Arc；共享
    /// cache 回填仍以主注册表 identity 校验，旧实例不会污染同名新实例。
    query_dataset: Option<(String, Arc<D>)>,
    /// 动态 create/delete 生命周期串行器。注册表读侧从不获取此锁；管理写侧
    /// 用它把工厂/元数据持久化与注册表切换排成全序，同时避免在注册表写锁内
    /// 执行磁盘 IO。
    pub(crate) dataset_admin_lock: Arc<tokio::sync::Mutex<()>>,
    /// CH: per-name lifecycle exclusion for administrative retirement and final writes.
    /// Weak entries are reclaimed on acquisition; the map never owns live gates.
    dataset_lifecycle_gates: DatasetLifecycleGates,
    /// 已摘册实例的弱引用。仅用于阻止同名实例与尚在收尾的旧 Arc 并存；弱引用
    /// 不延长生命周期，Arc 最后持有者退出后即可同名重建。
    pub(crate) retired_datasets: Arc<Mutex<HashMap<String, Weak<D>>>>,
    /// 批 BU（ADR-BU6）：集群注入面（None = 单机模式零触及；Some 时
    /// POST /cluster/internal/msg 消息注入 + GET /$/cluster/status 可用）
    pub cluster: Option<Arc<dyn crate::cluster_http::ClusterMessageSink>>,
    /// 批 AA（ADR-AA2）：动态 dataset 工厂（CLI 单态化分支装配——引擎知识留在
    /// 装配方；None = 动态创建禁用，安全默认）。入参 = (dbType, dbName)；
    /// Err = 引擎不匹配/构造失败（单进程单引擎 ADR-H1：memory 进程拒 rena-disk、
    /// disk 进程拒 rena-mem，不静默错语义；取值 = 批 BQ 自有引擎名）
    pub dataset_factory: Option<DatasetFactory<D>>,
    /// 批 AA（ADR-AA2）：动态建库的 unionDefaultGraph 缺省（--union-default-graph-dynamic）
    pub dynamic_union_default: bool,
    /// 批 AB（ADR-AB1）：认证策略（None = 禁用，既有部署零破坏）
    pub auth: Option<Arc<dyn crate::auth::AuthPolicy>>,
    /// 批 AI（ADR-AI2）：dataset 级 ACL 策略（None = 禁用零破坏；Some 时
    /// 经 auth 层 VerifiedUser 扩展取用户名——无 auth 前置则全 403 fail-closed）
    pub acl: Option<Arc<dyn crate::auth::AclPolicy>>,
    /// 批 AL（ADR-AL1）：速率限制策略（None = 禁用零破坏；Some 时 ip 层在
    /// auth 之外、user 层在 auth 之内双层挂载）
    pub rate_limit: Option<Arc<dyn crate::rate_limit::RateLimitPolicy>>,
    /// 批 AC（ADR-AC1）：dataset 数量配额（None = 无上限；超限动态建库 429）
    pub max_datasets: Option<usize>,
    /// /update 端点 LOAD 本地路径白名单根（ADR-H3；T3 消费，T1 预埋；
    /// 空 = 一切本地 LOAD 拒绝，安全默认）
    pub load_roots: Arc<Vec<PathBuf>>,
    /// 进程级共享 Prometheus handle 的克隆（批 H T6，评审 I-6：
    /// OnceLock<PrometheusHandle> 单例——严禁 per-router 自造 handle 渲染
    /// 未安装的空 recorder，handle 分裂陷阱；/$/metrics 渲染此共享实例）
    pub metrics: PrometheusHandle,
    /// unionDefaultGraph 数据集开关集（批 I T2，ADR-I1；AppState 为 SSOT，
    /// CLI `--union-default-graph` 仅透传至此）：集内数据集的无 GRAPH BGP
    /// 在「默认图 ∪ 全部命名图」上匹配（去重）；集外保持标准默认图语义；
    /// GRAPH 子句与写语义不受开关影响。空集（默认）= 全数据集关
    /// 批 AA（ADR-AA2）：Arc<HashSet> → Arc<RwLock<HashSet>>——动态建库时按
    /// unionDefaultGraph 参数写入（查询路径读锁点检，读者在 routes.rs）
    pub union_default_graphs: Arc<RwLock<HashSet<String>>>,
    /// 批 AK（ADR-AK3）：per-dataset HNSW 跨查询索引缓存——key =
    /// `hnsw_cache_key`（数据集名, 图键, 维度），value = 共享索引 Arc。
    /// **世代 = 该图 rena:embedding 三元组计数，惰性对齐**（裁决：查询时
    /// 对世代，不匹配重建回填——写路径〔update/GSP/bulk-insert〕零失效开销，
    /// 写热路径零锁零扫；代价 = 每查询一次 O(E) 计数扫 + 命中时索引直用）。
    /// 缓存命中检查和发布持短锁，重建在锁外；并发 miss 允许重复计算，发布前
    /// 复核 dataset incarnation，动态删除/同名重建不会接受旧实例结果。计数世代
    /// 的语义边界：同计数不同内容（值原位替换）不在对齐面——批 AK 范围口径，
    /// 内容哈希世代不在本批
    pub hnsw_cache: Arc<Mutex<HnswCache>>,
    pub(crate) hnsw_meta: Arc<Mutex<HnswCacheMeta>>,
    pub hnsw_max_entries: usize,
    pub hnsw_max_bytes: usize,
    /// 批 BS（ADR-BS3）+ 批 CC：per-dataset×图 EC 区间物化缓存。快照图以
    /// `Graph::snapshot_txid` 为世代，命中时零 quad 扫描；无快照坐标的图保存
    /// 完整 quad 集作精确判等。重建在缓存锁外执行，发布前二次检查。
    /// 消费方 = ec_http.rs（EcFnResolver 三函数 + /ec/intervals 端点）
    pub ec_cache: Arc<Mutex<EcCache>>,
    /// 批 AO（ADR-AO1）/批 AP（ADR-AP1）：action 挂载面（共享 ActionRegistry
    /// 单成员——action_http::ActionMount）。None = 禁用（action 端点 404，
    /// 既有部署零行为变化）；bulk-insert 端点独立于本字段恒可用（ADR-AO3）
    pub action: Option<Arc<crate::action_http::ActionMount>>,
    /// 批 AP（ADR-AP2）：OAG tools 挂载面（工具注册表 + action 引用——
    /// oag_tools_http::OagToolsMount）。None = 禁用（tools 端点 404，
    /// 既有部署零行为变化）
    pub oag_tools: Option<Arc<crate::oag_tools_http::OagToolsMount>>,
    /// 批 AQ（ADR-AQ3）：rena:score 神经打分解析器注入面（rena-sparql
    /// ScoreResolver 闭包形态——rena-neurosym 装配侧把 NeuralScorer 适配
    /// 为 ScoreHandle；批 AR 起生产装配单源 = neurosym_http::
    /// score_resolver_with_metrics，fuseki src 已升 rena-neurosym 正式依赖）。
    /// None = 无注入（rena:score 查询 ScorerNotFound 400 fail-closed
    /// 报错，既有部署零行为变化）
    pub score_registry: Option<Arc<rena_sparql::exec::physical::ScoreResolver>>,
    /// 批 CE Wave 2b（P3 #14）：向量字段声明表（IRI, dim）——CLI
    /// --vector-field 装配；空 = 仅内建缺省字段 rena:embedding（零退化）。
    /// resolve_hnsw 校验臂消费（未声明字段/维度不符 → None 回退内建路径）
    pub vector_fields: Vec<(String, usize)>,
    /// 批 CE（P3 #4）：SERVICE 联邦执行器（CLI --service-allowed-hosts
    /// 装配 HttpServiceExecutor；None = 非 SILENT SERVICE fail-closed）
    pub service_executor: Option<Arc<dyn rena_sparql::exec::service::ServiceExecutor>>,
    /// 批 CE（P3 #11）：scenario 注册表（(dataset, scenario IRI) → 钉扎票 +
    /// fork 坐标）——S3 不变量：可重建（钉扎票进程内，重启即失 = 诚实面；
    /// 跨重启 scenario 持久化归需求驱动）
    pub scenarios: crate::scenario_http::ScenarioRegistry,
    /// 批 AR（ADR-AR2）：neurosym 挂载面（注册表枚举 + score 注入 + key
    /// 配置状态——GET /$/neurosym/models 消费）。None = 禁用（管理端点
    /// 404，既有部署零行为变化）
    pub neurosym: Option<Arc<crate::neurosym_http::NeurosymMount>>,
    /// 批 AV（ADR-AV1）：推理配置（owl-rl / rdfs 规则集选择）。None = 禁用
    /// （update 写路径零 hook 接线、explain 端点 404——既有部署零行为变化）
    pub reasoner: Option<ReasonerConfig>,
    /// 批 AV（ADR-AV1）：per-dataset 派生标记侧表（DerivedState 持久面——
    /// 请求作用域临时 ReasonerSession 的 restore/export 载体，批 X ADR-X1
    /// 「持久介质归组装层」兑现）
    pub reasoner_states: Arc<RwLock<HashMap<String, rena_owl::materialization::DerivedState>>>,
    /// 批 CC：侧表发布时的 dataset incarnation + committedVersion。读取时若版本
    /// 不同，不丢弃侧表，而走保守标记恢复并强制全量重同步，覆盖同计数替换。
    pub(crate) reasoner_state_versions: Arc<RwLock<ReasonerStateVersionTable>>,
    /// 批 CC：per-dataset 推理写门。启用推理的 Update/Action/Bulk/Stream 从读取
    /// 侧表起串行到数据 commit 后发布，防多操作会话交错与旧态覆盖。
    pub(crate) reasoner_write_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    /// 批 BB（ADR-BB2）：per-dataset 基数统计缓存——value = (写版本号, 统计)。
    /// **世代 = 进程级写版本号**（data_version，写路径原子 +1 近零开销；
    /// 裁决：HNSW 的计数世代对统计无收益——collect 与世代计数同价 O(全图)）。
    /// 查询时版本不匹配重建回填（resolve_stats 锁内串行）
    pub stats_cache: Arc<RwLock<StatsCacheTable>>,
    /// 批 BB（ADR-BB2）：进程级数据写版本号——update/GSP/bulk-insert/action
    /// 写成功后 +1（touch；统计缓存失效判据）
    pub data_version: Arc<std::sync::atomic::AtomicU64>,
    /// 批 BC（ADR-BC3）：打分缓存命中率探针（CLI --score-cache 装配点注入；
    /// None = analyze 输出省略 cache 字段）
    pub score_cache_probe: Option<Arc<rena_sparql::exec::ScoreCacheProbe>>,
    /// 批 BI（日志规范 R4）：慢查询 WARN 阈值（毫秒；0 = 关闭——库层缺省；
    /// CLI `--slow-query-ms` 缺省 5000）。消费点 = routes::run_query 外壳
    pub slow_query_ms: u64,
    /// 批 BJ（ADR-BJ4，工单 R3）：查询墙钟上限（毫秒；0 = 引擎缺省
    /// MAX_EXEC_WALLCLOCK=60s）。消费点 = routes::run_query_guarded 的
    /// 线程局部 QueryGuard（行产检查点硬检——含 count-all 纯扫型）
    pub max_query_ms: u64,
    /// 批 BP（复评发现 3）：查询内存配额（MB，0=关）——估算口径
    /// （行数 × 均行宽 200B 换算行配额，取与 max_query_records 的 min）；
    /// 精确 per-query 字节追踪归远期（分配器层统计），口径如实标注
    pub max_query_memory_mb: u64,
    /// 批 BJ（ADR-BJ4，工单 R3）：单查询物化行配额（0 = 库缺省
    /// DEFAULT_MAX_QUERY_RECORDS=20M——单查询内存上界的行数代理量纲）
    pub max_query_records: u64,
    /// 批 BJ（ADR-BJ5，工单 R5/R6）：GSP/bulk-insert body 上限字节
    ///（None = axum 2MiB 缺省；CLI `--gsp-max-body-mb` 装配——工单 R6①
    /// 「~2MB 上限建议可配」的落地）
    pub gsp_body_limit: Option<usize>,
    /// 批 BJ（ADR-BJ2，R2）：统计重建单飞标志——并发写负载下 data_version
    /// 频繁失效统计缓存，重建收集（即便快路径化后仍是 O(全库) 行走）若在
    /// 缓存锁内逐查询串行执行 = 全局串行点（高并发基准 R2 主因之一）。
    /// true = 已有重建在飞，后续查询先吃 stale 版本统计（统计只影响计划
    /// 选序不影响结果正确性——stale-serve 裁决）。
    pub stats_inflight: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) stats_cold_lock: Arc<Mutex<()>>,
    pub(crate) plan_cache: Arc<PlanCache>,
    /// 批 BV（ADR-BV5）：备份落盘目录（CLI --backup-dir；None = 备份端点
    /// 503 明确——不做静默降级）。备份文件名白名单（routes.rs）内落此目录，
    /// 防任意路径写。
    pub backup_dir: Option<PathBuf>,
    /// 批 BW（ADR-BW3）：Agent 会话表（sessionId → 元数据 + 钉扎快照视图
    /// ——D::G 持有即钉住 MVCC 版本；MAX_AGENT_SESSIONS 守卫在 rena-oag
    /// 单源）。恒装配（默认空表——agent 端点族消费；未用零开销）
    pub agent_sessions: Arc<rena_oag::memory::AgentSessionTable<D>>,
    /// 批 BW（ADR-BW4）：Agent 图粒度权限（None = 基线集——全部 Agent 默认
    /// {ReadMemory, WriteDraft, WriteSession, SubmitPromote}；Some 时 grants
    /// 含该 agentId → 精确集判定，fail-closed）。CLI --agent-permissions 装配点
    pub agent_perms: Option<Arc<rena_oag::permission::AgentPermissions>>,
    /// 批 BX2（ADR-BX2-3/BX2-6-1）：per-dataset MCP 服务表（恒装配默认
    /// 空表——/dataset/{ds}/mcp 端点惰性按 dataset 建；dataset 不存在 →
    /// 404 不建服务；未用零开销）
    pub mcp_services: Arc<RwLock<crate::mcp_rmcp::McpServiceMap<D>>>,
    /// 批 BX2（ADR-BX2-6-5/6）：MCP Host 校验白名单（CLI
    /// `--mcp-allowed-hosts` 装配；空 = SDK 缺省 loopback-only——**生产
    /// 非 loopback 部署必须显式配置**，否则 DNS rebinding Host 校验拒）
    pub mcp_allowed_hosts: Arc<Vec<String>>,
    /// 批 BZ（ADR-BZ2）：快照钉扎镜像表——(dataset, ticketId) → 票元数据。
    /// Dataset trait 无钉扎枚举面（钉扎注册表在引擎内私有），GET /pins
    /// 列表的装配层承载；pin/release 端点同步维护，dataset 动态删除时
    /// admin_delete_dataset 同步清除；pins_list 以 read_pinned 活性探针
    /// 自愈修剪（进程重启/dataset 重建后注册表空态的镜像残留）。
    /// 权威计数恒以 dataset.pinned_count() 为准（非 HTTP 面颁发的票
    /// 不进镜像——镜像语义 = 「HTTP 面颁发票册」）
    pub pins: Arc<RwLock<HashMap<(String, u64), rena_storage::SnapshotTicket>>>,
    /// Issue #95：自定义 SRL 规则集编译读穿缓存（权威持久化源在 RDF 系统命名图 `urn:rena:sys:rulesets:{ds}`）
    pub(crate) srl_rulesets_cache: Arc<RwLock<SrlRulesetsCache>>,
    /// `#148`（H11）：SRL 规则集单调修订代际表（`(ds, id) -> u64`，防陈旧冷读回填覆写 PUT/复活 DELETE）
    pub(crate) srl_ruleset_epochs: Arc<RwLock<SrlRulesetEpochs>>,
    /// `#148`（M1）：跨数据集五辅助缓存（`ec` + `stats` + `srl` + `shacl` + `hot_reasoner`）统一字节预算协调器
    pub(crate) aux_cache_budget: Arc<crate::aux_cache::AuxCacheBudget>,
    /// `#152`（T-13）：原子更新 SHACL 增量验证会话与 Shapes 编译产物缓存
    pub(crate) shacl_incremental_cache: Arc<RwLock<ShaclIncrementalCache>>,
    /// `#152`（T-09）：跨写 OWL 推理热宇宙（CoW `HotIdFacts` + `DerivedState`）缓存
    pub(crate) hot_reasoner_cache: Arc<RwLock<HotReasonerCache>>,
    /// `#152`（T-09, T-13）：同名重建数据集单调 `dataset_uid` 表（消除指针复用 ABA）
    pub(crate) dataset_uids: Arc<RwLock<HashMap<String, (usize, u64)>>>,
    pub(crate) next_dataset_uid: Arc<std::sync::atomic::AtomicU64>,
    /// `#148`（H7/H8/H9/H10）：进程级全局查询内存预算池（库级默认 0 禁用，`rena serve` 默认 2048 MiB）
    pub(crate) global_query_memory_pool: Arc<rena_sparql::exec::guard::GlobalQueryMemoryPool>,
    /// `#148`（M1）：统计重建次数与计划重新编译次数观测（用于验证跨库热查零抖动风暴）
    pub(crate) stats_rebuilds: Arc<std::sync::atomic::AtomicU64>,
    pub(crate) plan_recompiles: Arc<std::sync::atomic::AtomicU64>,
    /// Issue #216：可选 L1 行级安全（Mandatory Marking / RLS）端口，由 L7 注入。
    pub rls_port: Option<Arc<dyn rena_storage::rls::RowSecurityFilterPort>>,
}

/// 批 AV（ADR-AV3）：推理装配配置（CLI --reasoning 构造）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasonerConfig {
    /// OWL RL 78 条规则库（RlConfig::default()——eq-ref/eq-sym 惰化 + 冲突不 fail）
    OwlRl,
    /// RDFS 15 条裁剪子集
    Rdfs,
    /// 批 CE（P2 #9 移门回拉）：OWL EL profile（rena-owl profiles.rs
    /// 补全规则表；前向物化形态——EL 语义 = 分类闭包）
    OwlEl,
    /// 批 CE（P2 #9 移门回拉）：OWL QL profile（ql_rewrite.rs PerfectRef
    /// 重写——不重物化，重写经查询面消费）
    OwlQl,
}

// 手写 Clone：derive 会强加 D: Clone bound（Memory/DiskDataset 均无 Clone），
// Arc 字段克隆本不依赖 D（ADR-H1）。批 BW（ADR-BW3）：where 同 struct
// （agent_sessions 含 D::G 钉扎视图——GAT 关联类型无 auto trait bound，
// 显式声明；全部生产实现 D::G 均 Send+Sync）
impl<D: Dataset> Clone for AppState<D> {
    fn clone(&self) -> Self {
        Self {
            registry: Arc::clone(&self.registry),
            datasets: Arc::clone(&self.datasets),
            query_dataset: self
                .query_dataset
                .as_ref()
                .map(|(name, dataset)| (name.clone(), Arc::clone(dataset))),
            dataset_admin_lock: Arc::clone(&self.dataset_admin_lock),
            dataset_lifecycle_gates: Arc::clone(&self.dataset_lifecycle_gates),
            retired_datasets: Arc::clone(&self.retired_datasets),
            cluster: self.cluster.clone(),
            load_roots: Arc::clone(&self.load_roots),
            dataset_factory: self.dataset_factory.clone(),
            dynamic_union_default: self.dynamic_union_default,
            auth: self.auth.clone(),
            acl: self.acl.clone(),
            rate_limit: self.rate_limit.clone(),
            max_datasets: self.max_datasets,
            metrics: self.metrics.clone(),
            union_default_graphs: Arc::clone(&self.union_default_graphs),
            hnsw_cache: Arc::clone(&self.hnsw_cache),
            hnsw_meta: Arc::clone(&self.hnsw_meta),
            hnsw_max_entries: self.hnsw_max_entries,
            hnsw_max_bytes: self.hnsw_max_bytes,
            ec_cache: Arc::clone(&self.ec_cache),
            action: self.action.clone(),
            oag_tools: self.oag_tools.clone(),
            score_registry: self.score_registry.clone(),
            vector_fields: self.vector_fields.clone(),
            service_executor: self.service_executor.clone(),
            scenarios: std::sync::Arc::clone(&self.scenarios),
            neurosym: self.neurosym.clone(),
            reasoner: self.reasoner,
            reasoner_states: Arc::clone(&self.reasoner_states),
            reasoner_state_versions: Arc::clone(&self.reasoner_state_versions),
            reasoner_write_locks: Arc::clone(&self.reasoner_write_locks),
            stats_cache: Arc::clone(&self.stats_cache),
            data_version: Arc::clone(&self.data_version),
            score_cache_probe: self.score_cache_probe.clone(),
            slow_query_ms: self.slow_query_ms,
            max_query_ms: self.max_query_ms,
            max_query_memory_mb: self.max_query_memory_mb,
            max_query_records: self.max_query_records,
            gsp_body_limit: self.gsp_body_limit,
            stats_inflight: Arc::clone(&self.stats_inflight),
            stats_cold_lock: Arc::clone(&self.stats_cold_lock),
            plan_cache: Arc::clone(&self.plan_cache),
            backup_dir: self.backup_dir.clone(),
            agent_sessions: Arc::clone(&self.agent_sessions),
            agent_perms: self.agent_perms.clone(),
            mcp_services: Arc::clone(&self.mcp_services),
            mcp_allowed_hosts: Arc::clone(&self.mcp_allowed_hosts),
            pins: Arc::clone(&self.pins),
            srl_rulesets_cache: Arc::clone(&self.srl_rulesets_cache),
            srl_ruleset_epochs: Arc::clone(&self.srl_ruleset_epochs),
            aux_cache_budget: Arc::clone(&self.aux_cache_budget),
            shacl_incremental_cache: Arc::clone(&self.shacl_incremental_cache),
            hot_reasoner_cache: Arc::clone(&self.hot_reasoner_cache),
            dataset_uids: Arc::clone(&self.dataset_uids),
            next_dataset_uid: Arc::clone(&self.next_dataset_uid),
            global_query_memory_pool: Arc::clone(&self.global_query_memory_pool),
            stats_rebuilds: Arc::clone(&self.stats_rebuilds),
            plan_recompiles: Arc::clone(&self.plan_recompiles),
            rls_port: self.rls_port.clone(),
        }
    }
}

fn acquire_dataset_lifecycle_gate(
    gates: &DatasetLifecycleGates,
    dataset: &str,
) -> Result<Arc<tokio::sync::Mutex<()>>, String> {
    let mut gates = gates.lock().map_err(|_| "dataset lifecycle map poisoned")?;
    gates.retain(|_, gate| gate.strong_count() > 0);
    if let Some(gate) = gates.get(dataset).and_then(Weak::upgrade) {
        return Ok(gate);
    }
    let gate = Arc::new(tokio::sync::Mutex::new(()));
    gates.insert(dataset.to_owned(), Arc::downgrade(&gate));
    Ok(gate)
}

#[derive(Clone)]
struct DatasetCleanupHandles<D: Dataset> {
    scenarios: crate::scenario_http::ScenarioRegistry,
    hnsw_cache: Arc<Mutex<HnswCache>>,
    hnsw_meta: Arc<Mutex<HnswCacheMeta>>,
    ec_cache: Arc<Mutex<EcCache>>,
    stats_cache: Arc<RwLock<StatsCacheTable>>,
    plan_cache: Arc<PlanCache>,
    reasoner_states: Arc<RwLock<HashMap<String, rena_owl::materialization::DerivedState>>>,
    reasoner_state_versions: Arc<RwLock<ReasonerStateVersionTable>>,
    reasoner_write_locks: Arc<Mutex<HashMap<String, Arc<Mutex<()>>>>>,
    pins: Arc<RwLock<HashMap<(String, u64), rena_storage::SnapshotTicket>>>,
    srl_rulesets_cache: Arc<RwLock<SrlRulesetsCache>>,
    srl_ruleset_epochs: Arc<RwLock<SrlRulesetEpochs>>,
    shacl_incremental_cache: Arc<RwLock<ShaclIncrementalCache>>,
    hot_reasoner_cache: Arc<RwLock<HotReasonerCache>>,
    dataset_uids: Arc<RwLock<HashMap<String, (usize, u64)>>>,
    aux_cache_budget: Arc<crate::aux_cache::AuxCacheBudget>,
    mcp_services: Arc<RwLock<crate::mcp_rmcp::McpServiceMap<D>>>,
    agent_sessions: Arc<rena_oag::memory::AgentSessionTable<D>>,
}

impl<D> DatasetCleanupHandles<D>
where
    D: Dataset + Send + Sync + 'static,
{
    fn clear_dataset(&self, ds: &str) -> Result<(), String> {
        crate::scenario_http::clear_dataset_scenarios(&self.scenarios, ds)?;
        self.hnsw_cache
            .lock()
            .map_err(|_| "hnsw cache lock poisoned".to_string())?
            .retain(|(dataset, _, _, _), _| dataset != ds);
        {
            let mut meta = self
                .hnsw_meta
                .lock()
                .map_err(|_| "hnsw meta lock poisoned".to_string())?;
            meta.entries.retain(|(dataset, _, _, _), _| dataset != ds);
            meta.lru.retain(|(dataset, _, _, _)| dataset != ds);
        }
        self.ec_cache
            .lock()
            .map_err(|_| "ec cache lock poisoned".to_string())?
            .retain(|(dataset, _), _| dataset != ds);
        self.stats_cache
            .write()
            .map_err(|_| "stats cache lock poisoned".to_string())?
            .remove(ds);
        for shard in self.plan_cache.iter() {
            shard
                .write()
                .map_err(|_| "plan cache lock poisoned".to_string())?
                .retain(|(k, _)| k.ds != ds);
        }
        self.reasoner_states
            .write()
            .map_err(|_| "reasoner state lock poisoned".to_string())?
            .remove(ds);
        self.reasoner_state_versions
            .write()
            .map_err(|_| "reasoner state version lock poisoned".to_string())?
            .remove(ds);
        self.reasoner_write_locks
            .lock()
            .map_err(|_| "reasoner write lock table poisoned".to_string())?
            .remove(ds);
        self.pins
            .write()
            .map_err(|_| "pins mirror lock poisoned".to_string())?
            .retain(|(dataset, _), _| dataset != ds);
        self.srl_rulesets_cache
            .write()
            .map_err(|_| "srl cache lock poisoned".to_string())?
            .retain(|(dataset, _), _| dataset != ds);
        self.srl_ruleset_epochs
            .write()
            .map_err(|_| "srl epoch lock poisoned".to_string())?
            .retain(|(dataset, _), _| dataset != ds);
        self.shacl_incremental_cache
            .write()
            .map_err(|_| "shacl incremental cache lock poisoned".to_string())?
            .retain(|(dataset, _), _| dataset != ds);
        self.hot_reasoner_cache
            .write()
            .map_err(|_| "hot reasoner cache lock poisoned".to_string())?
            .remove(ds);
        self.dataset_uids
            .write()
            .map_err(|_| "dataset uid table lock poisoned".to_string())?
            .remove(ds);
        self.aux_cache_budget.remove_dataset(ds);
        self.mcp_services
            .write()
            .map_err(|_| "mcp service table lock poisoned".to_string())?
            .remove(ds);
        self.agent_sessions.close_dataset(ds)?;
        Ok(())
    }
}

impl<D> AppState<D>
where
    D: Dataset + Send + Sync + 'static,
    D::G: Send + Sync,
{
    /// Lock order: admin operation (when applicable), lifecycle, model/scenario,
    /// reasoner, storage write. Never await a lifecycle gate under a registry lock.
    pub(crate) fn dataset_lifecycle_gate(
        &self,
        dataset: &str,
    ) -> Result<Arc<tokio::sync::Mutex<()>>, String> {
        acquire_dataset_lifecycle_gate(&self.dataset_lifecycle_gates, dataset)
    }

    pub fn new(datasets: HashMap<String, D>, load_roots: Vec<PathBuf>) -> Self {
        // 开关集置空（批 I T2：零破坏默认——既有装配方行为逐字不变）
        Self::with_options(datasets, load_roots, HashSet::new())
    }

    /// 带选项装配（批 I T2）：union_default_graphs = unionDefaultGraph
    /// 开关集（ADR-I1，按数据集名命中）
    pub fn with_options(
        datasets: HashMap<String, D>,
        load_roots: Vec<PathBuf>,
        union_default_graphs: HashSet<String>,
    ) -> Self {
        let datasets = datasets
            .into_iter()
            .map(|(name, dataset)| (name, Arc::new(dataset)))
            .collect();
        let registry = Arc::new(DatasetRegistry::with_options(
            datasets,
            union_default_graphs,
            "default",
            None,
        ));
        Self::from_registry(registry, load_roots, None)
    }

    /// 托管至平台唯一共享 [`DatasetRegistry`]，与 `/v1/datasets` 与 `rena-plugin-causal` 共用同一实例与锁序。
    pub fn from_registry(
        registry: Arc<DatasetRegistry<D>>,
        load_roots: Vec<PathBuf>,
        auth: Option<Arc<dyn crate::auth::AuthPolicy>>,
    ) -> Self {
        let datasets = registry.datasets_arc();
        let union_default_graphs = registry.union_default_graphs_arc();
        let retired_datasets = registry.retired_datasets_arc();
        let dynamic_union_default = registry.dynamic_union_default();
        let max_datasets = registry.max_datasets();
        let backup_dir = registry.backup_dir();

        let dataset_lifecycle_gates: DatasetLifecycleGates = Arc::new(Mutex::new(HashMap::new()));
        let hnsw_cache = Arc::new(Mutex::new(HashMap::new()));
        let hnsw_meta = Arc::new(Mutex::new(HnswCacheMeta::default()));
        let ec_cache = Arc::new(Mutex::new(HashMap::new()));
        let scenarios = crate::scenario_http::new_registry();
        let reasoner_states = Arc::new(RwLock::new(HashMap::new()));
        let reasoner_state_versions = Arc::new(RwLock::new(HashMap::new()));
        let reasoner_write_locks = Arc::new(Mutex::new(HashMap::new()));
        let stats_cache = Arc::new(RwLock::new(HashMap::new()));
        let plan_cache: Arc<PlanCache> = Arc::new(std::array::from_fn(|_| RwLock::new(Vec::new())));
        let agent_sessions = Arc::new(rena_oag::memory::AgentSessionTable::new());
        let mcp_services = Arc::new(RwLock::new(HashMap::new()));
        let pins = Arc::new(RwLock::new(HashMap::new()));
        let srl_rulesets_cache = Arc::new(RwLock::new(HashMap::new()));
        let srl_ruleset_epochs = Arc::new(RwLock::new(HashMap::new()));
        let aux_cache_budget = Arc::new(crate::aux_cache::AuxCacheBudget::new(
            crate::aux_cache::DEFAULT_AUX_CACHE_MAX_BYTES,
            crate::aux_cache::DEFAULT_AUX_CACHE_MAX_ENTRIES_PER_TABLE,
        ));
        let shacl_incremental_cache = Arc::new(RwLock::new(HashMap::new()));
        let hot_reasoner_cache = Arc::new(RwLock::new(HashMap::new()));
        let dataset_uids = Arc::new(RwLock::new(HashMap::new()));
        let next_dataset_uid = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let global_query_memory_pool =
            Arc::new(rena_sparql::exec::guard::GlobalQueryMemoryPool::new(0));
        let stats_rebuilds = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let plan_recompiles = Arc::new(std::sync::atomic::AtomicU64::new(0));

        let guards_gates = Arc::clone(&dataset_lifecycle_gates);
        registry.register_delete_guard_hook(Arc::new(move |ds| {
            let gate = acquire_dataset_lifecycle_gate(&guards_gates, ds)?;
            Ok(Box::new(gate.blocking_lock_owned()))
        }));
        let cleanup_handles = DatasetCleanupHandles {
            scenarios: Arc::clone(&scenarios),
            hnsw_cache: Arc::clone(&hnsw_cache),
            hnsw_meta: Arc::clone(&hnsw_meta),
            ec_cache: Arc::clone(&ec_cache),
            stats_cache: Arc::clone(&stats_cache),
            plan_cache: Arc::clone(&plan_cache),
            reasoner_states: Arc::clone(&reasoner_states),
            reasoner_state_versions: Arc::clone(&reasoner_state_versions),
            reasoner_write_locks: Arc::clone(&reasoner_write_locks),
            pins: Arc::clone(&pins),
            srl_rulesets_cache: Arc::clone(&srl_rulesets_cache),
            srl_ruleset_epochs: Arc::clone(&srl_ruleset_epochs),
            shacl_incremental_cache: Arc::clone(&shacl_incremental_cache),
            hot_reasoner_cache: Arc::clone(&hot_reasoner_cache),
            dataset_uids: Arc::clone(&dataset_uids),
            aux_cache_budget: Arc::clone(&aux_cache_budget),
            mcp_services: Arc::clone(&mcp_services),
            agent_sessions: Arc::clone(&agent_sessions),
        };
        registry.register_cleanup_hook(Arc::new(move |ds| {
            if let Err(err) = cleanup_handles.clear_dataset(ds) {
                tracing::warn!(ds = %ds, error = %err, "dataset cleanup hook warning");
            }
        }));

        Self {
            registry,
            datasets,
            query_dataset: None,
            dataset_admin_lock: Arc::new(tokio::sync::Mutex::new(())),
            dataset_lifecycle_gates,
            retired_datasets,
            cluster: None,
            load_roots: Arc::new(load_roots),
            dataset_factory: None,
            dynamic_union_default,
            auth,
            acl: None,
            rate_limit: None,
            max_datasets,
            metrics: crate::observability::shared_prometheus_handle(),
            union_default_graphs,
            hnsw_cache,
            hnsw_meta,
            hnsw_max_entries: DEFAULT_HNSW_CACHE_MAX_ENTRIES,
            hnsw_max_bytes: DEFAULT_HNSW_CACHE_MAX_BYTES,
            ec_cache,
            action: None,
            oag_tools: None,
            score_registry: None,
            vector_fields: vec![],
            service_executor: None,
            scenarios,
            neurosym: None,
            reasoner: None,
            reasoner_states,
            reasoner_state_versions,
            reasoner_write_locks,
            stats_cache,
            data_version: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            score_cache_probe: None,
            slow_query_ms: 0,
            max_query_ms: 0,
            max_query_memory_mb: 0,
            max_query_records: 0,
            gsp_body_limit: None,
            stats_inflight: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stats_cold_lock: Arc::new(Mutex::new(())),
            plan_cache,
            backup_dir,
            agent_sessions,
            agent_perms: None,
            mcp_services,
            mcp_allowed_hosts: Arc::new(Vec::new()),
            pins,
            srl_rulesets_cache,
            srl_ruleset_epochs,
            aux_cache_budget,
            shacl_incremental_cache,
            hot_reasoner_cache,
            dataset_uids,
            next_dataset_uid,
            global_query_memory_pool,
            stats_rebuilds,
            plan_recompiles,
            rls_port: None,
        }
    }

    /// 注入 L1 `RowSecurityFilterPort`（由 L7 `rena` 装配层从 `LivingOntologyPlugin` 接入）。
    pub fn with_rls_port(
        mut self,
        rls_port: Option<Arc<dyn rena_storage::rls::RowSecurityFilterPort>>,
    ) -> Self {
        self.rls_port = rls_port;
        self
    }

    /// 短锁取得 dataset 共享所有权。调用方只应在注册表读锁内做这次 Arc 克隆；
    /// 查询、写入、checkpoint、序列化等工作全部在锁外执行。
    pub(crate) fn dataset_arc(&self, ds: &str) -> Result<Option<Arc<D>>, String> {
        self.datasets
            .read()
            .map(|datasets| datasets.get(ds).cloned())
            .map_err(|_| "dataset registry lock poisoned".to_string())
    }

    /// 批 CC：取得某 dataset 的推理写门。map 锁只保护门对象创建；调用方在
    /// 锁外等待/持有返回的门，避免把不同 dataset 串成全局单写者。
    pub fn reasoner_write_lock(&self, ds: &str) -> Result<Arc<Mutex<()>>, String> {
        let mut locks = self
            .reasoner_write_locks
            .lock()
            .map_err(|_| "reasoner write lock table poisoned".to_string())?;
        Ok(Arc::clone(
            locks
                .entry(ds.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    /// 为一次查询固定已取得的 dataset incarnation。查询解析器注入的 HNSW/EC
    /// resolver 通过此 Arc 与主执行器读取同一实例，即使期间发生动态删除也不会
    /// 改读同名新实例。
    pub(crate) fn for_query(&self, ds: &str, dataset: Arc<D>) -> Self {
        let mut scoped = self.clone();
        scoped.query_dataset = Some((ds.to_string(), dataset));
        scoped
    }

    fn scoped_dataset_arc(&self, ds: &str) -> Result<Option<Arc<D>>, String> {
        if let Some((name, dataset)) = &self.query_dataset {
            if name == ds {
                return Ok(Some(Arc::clone(dataset)));
            }
        }
        self.dataset_arc(ds)
    }

    /// 批 BB（ADR-BB2）：per-dataset 统计解析（世代惰性对齐）。
    /// 批 BJ（ADR-BJ2，R2）双改造：
    /// ①收集快路径——Graph::raw_stats（DiskGraph 的 TermId 聚合，零 decode）
    /// 命中时替代解码 quad 全量 ingest（100 万档秒级 → 百毫秒级）；
    /// ②stale-serve 单飞——版本失配时若已有重建在飞，直接返回 stale 统计
    /// （统计只影响计划选序不影响正确性）；重建本身移出缓存锁执行
    /// （收集期间其余查询不排队——旧形态锁内收集 = 并发写负载全局串行点）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn plan_cache_get_ref(
        &self,
        ds: &str,
        dataset_ptr: usize,
        stats_ptr: usize,
        stats_version: u64,
        union_default: bool,
        ct_version_tag: u8,
        accept_version_tag: u8,
        protocol_dataset: Option<&rena_sparql::ast::DatasetClause>,
        sparql: &str,
    ) -> Option<Arc<rena_sparql::exec::CompiledSelectAskPlan>> {
        let shard = &self.plan_cache[plan_cache_shard(ds, sparql)];
        let guard = shard.read().ok()?;
        guard
            .iter()
            .find(|(k, _)| {
                k.dataset_ptr == dataset_ptr
                    && k.stats_ptr == stats_ptr
                    && k.stats_version == stats_version
                    && k.union_default == union_default
                    && k.ct_version_tag == ct_version_tag
                    && k.accept_version_tag == accept_version_tag
                    && k.rls_fingerprint.is_none()
                    && k.ds == ds
                    && k.sparql == sparql
                    && match (&k.protocol_dataset_key, protocol_dataset) {
                        (None, None) => true,
                        (Some((cd, cn)), Some(dc)) => *cd == dc.default && *cn == dc.named,
                        _ => false,
                    }
            })
            .map(|(_, plan)| Arc::clone(plan))
    }

    pub(crate) fn plan_cache_insert(
        &self,
        key: PlanCacheKey,
        plan: Arc<rena_sparql::exec::CompiledSelectAskPlan>,
    ) {
        self.plan_recompiles
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let shard = &self.plan_cache[plan_cache_shard(&key.ds, &key.sparql)];
        if let Ok(mut guard) = shard.try_write() {
            if let Some((_, existing)) = guard.iter_mut().find(|(k, _)| *k == key) {
                *existing = plan;
                return;
            }
            if guard.len() >= PLAN_CACHE_MAX_PER_SHARD {
                guard.clear();
            }
            guard.push((key, plan));
        }
    }

    /// **统计默认恒装配**（查询路径统一统计驱动估计；写热路径仅版本号 +1）
    pub fn resolve_stats(&self, ds: &str) -> Arc<rena_sparql::optimize::MemStatsProvider> {
        self.resolve_stats_versioned(ds).0
    }

    pub(crate) fn resolve_stats_versioned(
        &self,
        ds: &str,
    ) -> (Arc<rena_sparql::optimize::MemStatsProvider>, u64) {
        let Some(dataset) = self.scoped_dataset_arc(ds).expect("datasets lock") else {
            return (
                Arc::new(rena_sparql::optimize::MemStatsProvider::default()),
                0,
            );
        };
        self.resolve_stats_versioned_for(ds, &dataset)
    }

    pub(crate) fn resolve_stats_versioned_for(
        &self,
        ds: &str,
        dataset: &Arc<D>,
    ) -> (Arc<rena_sparql::optimize::MemStatsProvider>, u64) {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        const STATS_THROTTLE_MIN_TRIPLES: u64 = 256;
        const LARGE_GRAPH_THROTTLE_FALLBACK: u64 = 10_000;
        const STATS_THROTTLE_WINDOW: Duration = Duration::from_secs(30);

        struct InflightReset<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for InflightReset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }

        let dataset_ptr = Arc::as_ptr(dataset) as usize;
        let dataset_uid = self.dataset_uid_for(ds, dataset);
        let version = self.data_version.load(Ordering::Relaxed);
        let mut has_stale = false;
        let mut stale_candidate: Option<(Arc<rena_sparql::optimize::MemStatsProvider>, u64, u64)> =
            None;
        {
            let cache = self.stats_cache.read().expect("stats cache lock");
            if let Some(entry) = cache.get(ds) {
                if entry.dataset_ptr == dataset_ptr && entry.dataset_uid == dataset_uid {
                    if entry.version == version {
                        let hit = (Arc::clone(&entry.stats), entry.version);
                        drop(cache);
                        self.aux_cache_budget.touch_stats(ds);
                        return hit;
                    }
                    // 先无条件置位 has_stale，防止后续锁外漂移否决后误落入冷锁再返旧值
                    has_stale = true;
                    let version_delta_limit = (entry.triple_count / 20).clamp(16, 50_000);
                    if entry.triple_count >= STATS_THROTTLE_MIN_TRIPLES
                        && version.saturating_sub(entry.version) < version_delta_limit
                        && entry.built_at.elapsed() < STATS_THROTTLE_WINDOW
                    {
                        stale_candidate =
                            Some((Arc::clone(&entry.stats), entry.version, entry.triple_count));
                    }
                }
            }
        }
        if let Some((stats, cached_ver, cached_triples)) = stale_candidate {
            // 锁外调用存储计数，严守无嵌套锁序（并发规范.md §3.2）
            let within_drift = match dataset
                .default_graph()
                .ok()
                .and_then(|g| g.count_all_triples())
            {
                Some(cur) => {
                    (cur as u64).abs_diff(cached_triples).saturating_mul(5) <= cached_triples
                }
                None => cached_triples > LARGE_GRAPH_THROTTLE_FALLBACK,
            };
            if within_drift {
                self.aux_cache_budget.touch_stats(ds);
                return (stats, cached_ver);
            }
        }
        if !has_stale {
            let _cold = self.stats_cold_lock.lock().expect("stats cold lock");
            {
                let cache = self.stats_cache.read().expect("stats cache lock");
                if let Some(entry) = cache.get(ds) {
                    if entry.dataset_ptr == dataset_ptr && entry.dataset_uid == dataset_uid {
                        return (Arc::clone(&entry.stats), entry.version);
                    }
                }
            }
            let built = Self::collect_stats(dataset.as_ref());
            self.stats_rebuilds.fetch_add(1, Ordering::Relaxed);
            let triple_count = built.total_triples();
            let built_at = std::time::Instant::now();
            self.publish_stats_entry(
                ds,
                dataset,
                dataset_ptr,
                dataset_uid,
                version,
                built_at,
                triple_count,
                &built,
            );
            return (built, version);
        }
        // 单飞：已有重建在飞且存在当前 incarnation 的 stale 条目 → 先吃 stale。
        let _inflight_guard = if self
            .stats_inflight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            Some(InflightReset(&self.stats_inflight))
        } else {
            let cache = self.stats_cache.read().expect("stats cache lock");
            if let Some(entry) = cache.get(ds) {
                if entry.dataset_ptr == dataset_ptr && entry.dataset_uid == dataset_uid {
                    return (Arc::clone(&entry.stats), entry.version);
                }
            }
            None
        };
        let built = Self::collect_stats(dataset.as_ref());
        self.stats_rebuilds.fetch_add(1, Ordering::Relaxed);
        let triple_count = built.total_triples();
        let built_at = std::time::Instant::now();
        self.publish_stats_entry(
            ds,
            dataset,
            dataset_ptr,
            dataset_uid,
            version,
            built_at,
            triple_count,
            &built,
        );
        (built, version)
    }

    /// Issue #152：为在册 `dataset` 实例读取或分配严格单调 `dataset_uid`
    pub(crate) fn dataset_uid_for(&self, ds: &str, dataset: &Arc<D>) -> u64 {
        self.dataset_uid_for_ptr(ds, Arc::as_ptr(dataset) as usize)
    }

    /// 供测试与可观测诊断查询当前在册 `dataset` 的单调 `dataset_uid`
    pub fn dataset_uid_for_name(&self, ds: &str) -> Option<u64> {
        let dataset = self.dataset_arc(ds).ok()??;
        Some(self.dataset_uid_for(ds, &dataset))
    }

    #[allow(clippy::too_many_arguments)]
    fn publish_stats_entry(
        &self,
        ds: &str,
        dataset: &Arc<D>,
        dataset_ptr: usize,
        dataset_uid: u64,
        version: u64,
        built_at: std::time::Instant,
        triple_count: u64,
        built: &Arc<rena_sparql::optimize::MemStatsProvider>,
    ) {
        let est_bytes = built.estimated_bytes();
        let key = crate::aux_cache::AuxCacheKey::Stats(ds.to_string());
        let mut victims_to_evict = Vec::new();
        {
            let datasets = self.datasets.read().expect("datasets lock");
            let is_current = datasets
                .get(ds)
                .is_some_and(|current| Arc::ptr_eq(current, dataset))
                && self.peek_dataset_uid(ds, dataset_ptr) == Some(dataset_uid);
            if is_current {
                let mut cache = self.stats_cache.write().expect("stats cache lock");
                let has_newer = cache
                    .get(ds)
                    .is_some_and(|e| e.dataset_uid == dataset_uid && e.version > version);
                if !has_newer {
                    match self.aux_cache_budget.admit_with_seq(key, est_bytes) {
                        crate::aux_cache::AdmitOutcome::OversizedBypass { stale_victim } => {
                            if let Some((_, vseq)) = stale_victim {
                                if cache.get(ds).is_some_and(|e| e.budget_seq == vseq) {
                                    cache.remove(ds);
                                }
                            }
                        }
                        crate::aux_cache::AdmitOutcome::Admitted { seq, victims } => {
                            cache.insert(
                                ds.to_string(),
                                StatsCacheEntry {
                                    dataset_ptr,
                                    dataset_uid,
                                    budget_seq: seq,
                                    version,
                                    built_at,
                                    triple_count,
                                    stats: Arc::clone(built),
                                },
                            );
                            victims_to_evict = victims;
                        }
                    }
                }
            }
        }
        if !victims_to_evict.is_empty() {
            self.evict_aux_victims_seq(&victims_to_evict);
        }
    }

    /// 推理写入默认图时整条摘除对应 SHACL 增量缓存并按其 `budget_seq` 精确归还预算
    pub(crate) fn invalidate_shacl_default_graph(&self, ds: &str, shapes_iri: &str) {
        let key_tuple = (ds.to_string(), shapes_iri.to_string());
        let evicted_seq = self
            .shacl_incremental_cache
            .write()
            .ok()
            .and_then(|mut c| c.remove(&key_tuple).map(|e| e.budget_seq));
        if let Some(seq) = evicted_seq {
            self.aux_cache_budget.remove_if_seq(
                &crate::aux_cache::AuxCacheKey::Shacl(ds.to_string(), shapes_iri.to_string()),
                seq,
            );
        }
    }

    /// H11：读取 `(ds, id)` 当前 SRL 规则集修订代际
    pub(crate) fn srl_epoch(&self, ds: &str, id: &str) -> u64 {
        self.srl_ruleset_epochs
            .read()
            .ok()
            .and_then(|m| m.get(&(ds.to_string(), id.to_string())).copied())
            .unwrap_or(0)
    }

    /// H11：`tx.commit()` 成功后、`maybe_checkpoint()` 前立即推进代际并失效旧缓存
    pub(crate) fn bump_srl_epoch_and_invalidate(&self, ds: &str, id: &str) -> u64 {
        let key = (ds.to_string(), id.to_string());
        let new_epoch = if let Ok(mut m) = self.srl_ruleset_epochs.write() {
            let e = m.entry(key.clone()).or_insert(0);
            *e = e.saturating_add(1);
            *e
        } else {
            0
        };
        let evicted_seq = if let Ok(mut c) = self.srl_rulesets_cache.write() {
            c.remove(&key).map(|e| e.budget_seq)
        } else {
            None
        };
        if let Some(seq) = evicted_seq {
            self.aux_cache_budget.remove_if_seq(
                &crate::aux_cache::AuxCacheKey::Srl(ds.to_string(), id.to_string()),
                seq,
            );
        }
        new_epoch
    }

    /// H11 + M1 + `#152`：经 `(dataset_uid, dataset_ptr, expected_epoch)` 校验与统一 `AuxCacheBudget` 发布 SRL 缓存项
    pub(crate) fn publish_srl_cache_if_fresh(
        &self,
        ds: &str,
        id: &str,
        dataset_ptr: usize,
        expected_uid: u64,
        expected_epoch: u64,
        entry: Arc<crate::srl_http::CachedSrlRuleset>,
    ) -> Result<bool, String> {
        let est_bytes = entry.estimated_bytes();
        let aux_key = crate::aux_cache::AuxCacheKey::Srl(ds.to_string(), id.to_string());
        let cache_key = (ds.to_string(), id.to_string());
        let mut inserted = false;
        let mut victims_to_evict = Vec::new();
        {
            let datasets = self
                .datasets
                .read()
                .map_err(|_| "dataset registry lock poisoned".to_string())?;
            let is_current = datasets
                .get(ds)
                .is_some_and(|cur| Arc::as_ptr(cur) as usize == dataset_ptr)
                && self.peek_dataset_uid(ds, dataset_ptr) == Some(expected_uid);
            if is_current && self.srl_epoch(ds, id) == expected_epoch {
                let mut cache = self
                    .srl_rulesets_cache
                    .write()
                    .map_err(|_| "srl cache lock poisoned".to_string())?;
                let stale_or_newer = self.srl_epoch(ds, id) != expected_epoch
                    || cache
                        .get(&cache_key)
                        .is_some_and(|e| e.dataset_uid == expected_uid && e.epoch > expected_epoch);
                if !stale_or_newer {
                    match self.aux_cache_budget.admit_with_seq(aux_key, est_bytes) {
                        crate::aux_cache::AdmitOutcome::OversizedBypass { stale_victim } => {
                            if let Some((_, vseq)) = stale_victim {
                                if cache.get(&cache_key).is_some_and(|e| e.budget_seq == vseq) {
                                    cache.remove(&cache_key);
                                }
                            }
                        }
                        crate::aux_cache::AdmitOutcome::Admitted { seq, victims } => {
                            cache.insert(
                                cache_key,
                                SrlCacheEntry {
                                    budget_seq: seq,
                                    dataset_uid: expected_uid,
                                    dataset_ptr,
                                    epoch: expected_epoch,
                                    ruleset: entry,
                                },
                            );
                            victims_to_evict = victims;
                            inserted = true;
                        }
                    }
                }
            }
        }
        if !victims_to_evict.is_empty() {
            self.evict_aux_victims_seq(&victims_to_evict);
        }
        Ok(inserted)
    }

    /// Issue #152：提交成功后发布原子更新增量 SHACL 缓存（Shapes + 依赖计划 + 可选基线会话）
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_shacl_incremental(
        &self,
        ds: &str,
        shapes_iri: &str,
        dataset_ptr: usize,
        expected_uid: u64,
        shapes_graph_generation: Option<u64>,
        compiled_shapes: Arc<rena_shacl::shape::ShapesGraph>,
        dependency_plan: Arc<rena_shacl::incremental::ShapeDependencyPlan>,
        baseline: Option<ShaclBaselineEntry>,
    ) -> Result<bool, String> {
        let Some(new_shapes_gen) = shapes_graph_generation else {
            return Ok(false);
        };
        let est_bytes = 2048usize
            .saturating_add(compiled_shapes.shapes().len().saturating_mul(512))
            .saturating_add(baseline.as_ref().map_or(0, |b| b.session.estimated_bytes()));
        let aux_key = crate::aux_cache::AuxCacheKey::Shacl(ds.to_string(), shapes_iri.to_string());
        let cache_key = (ds.to_string(), shapes_iri.to_string());
        let mut inserted = false;
        let mut victims_to_evict = Vec::new();
        {
            let datasets = self
                .datasets
                .read()
                .map_err(|_| "dataset registry lock poisoned".to_string())?;
            let is_current = datasets
                .get(ds)
                .is_some_and(|cur| Arc::as_ptr(cur) as usize == dataset_ptr)
                && self.peek_dataset_uid(ds, dataset_ptr) == Some(expected_uid);
            if is_current {
                let new_base_ver = baseline.as_ref().and_then(|b| b.committed_version);
                let mut cache = self
                    .shacl_incremental_cache
                    .write()
                    .map_err(|_| "shacl incremental cache lock poisoned".to_string())?;
                let has_newer = cache.get(&cache_key).is_some_and(|e| {
                    if e.dataset_uid != expected_uid {
                        return false;
                    }
                    if e.shapes_graph_generation
                        .is_some_and(|eg| eg > new_shapes_gen)
                    {
                        return true;
                    }
                    if e.shapes_graph_generation == Some(new_shapes_gen) {
                        let old_ver = e.baseline.as_ref().and_then(|b| b.committed_version);
                        if matches!((old_ver, new_base_ver), (Some(ev), Some(nv)) if ev > nv) {
                            return true;
                        }
                    }
                    false
                });
                if !has_newer {
                    match self.aux_cache_budget.admit_with_seq(aux_key, est_bytes) {
                        crate::aux_cache::AdmitOutcome::OversizedBypass { stale_victim } => {
                            if let Some((_, vseq)) = stale_victim {
                                if cache.get(&cache_key).is_some_and(|e| e.budget_seq == vseq) {
                                    cache.remove(&cache_key);
                                }
                            }
                        }
                        crate::aux_cache::AdmitOutcome::Admitted { seq, victims } => {
                            cache.insert(
                                cache_key,
                                ShaclIncrementalCacheEntry {
                                    budget_seq: seq,
                                    dataset_uid: expected_uid,
                                    dataset_ptr,
                                    shapes_graph_generation: Some(new_shapes_gen),
                                    compiled_shapes,
                                    dependency_plan,
                                    baseline,
                                },
                            );
                            victims_to_evict = victims;
                            inserted = true;
                        }
                    }
                }
            }
        }
        if !victims_to_evict.is_empty() {
            self.evict_aux_victims_seq(&victims_to_evict);
        }
        Ok(inserted)
    }

    /// 配置跨库三辅助缓存统一字节预算与单表条目上限（`#148` M1）
    pub fn with_aux_cache_limits(
        mut self,
        max_total_bytes: usize,
        max_entries_per_table: usize,
    ) -> Self {
        self.aux_cache_budget
            .set_limits(max_total_bytes, max_entries_per_table);
        let _ = &mut self;
        self
    }

    /// 配置进程级全局查询内存预算池（MB，`0` = 禁用，`#148` H7/H8）
    pub fn with_global_query_memory_mb(mut self, limit_mb: u64) -> Self {
        self.global_query_memory_pool = Arc::new(
            rena_sparql::exec::guard::GlobalQueryMemoryPool::from_mb(limit_mb),
        );
        self
    }

    /// 配置精确字节上限的进程级全局查询内存预算池（测试/细粒度控制用）
    pub fn with_global_query_memory_bytes(mut self, limit_bytes: u64) -> Self {
        self.global_query_memory_pool = Arc::new(
            rena_sparql::exec::guard::GlobalQueryMemoryPool::new(limit_bytes),
        );
        self
    }

    /// 查询当前三表核心辅助缓存统计快照（M1 测试与诊断，维持原 7 字段签名不变）
    pub fn aux_cache_stats(&self) -> crate::aux_cache::AuxCacheBudgetStats {
        self.aux_cache_budget.stats()
    }

    /// Issue #152：查询新增二表条目计数 `(shacl_entries, hot_reasoner_entries)`
    pub fn aux_cache_extra_counts(&self) -> (usize, usize) {
        self.aux_cache_budget.extra_table_counts()
    }

    /// 查询当前进程级全局查询内存池句柄（测试与可观测）
    pub fn global_query_memory_pool(
        &self,
    ) -> &Arc<rena_sparql::exec::guard::GlobalQueryMemoryPool> {
        &self.global_query_memory_pool
    }

    /// 统计重建次数与计划重新编译次数（M1 防抖动验证）
    pub fn stats_and_plan_counters(&self) -> (u64, u64) {
        (
            self.stats_rebuilds
                .load(std::sync::atomic::Ordering::Relaxed),
            self.plan_recompiles
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// 统计收集本体。调用方已在短锁内 clone Arc；raw_stats/全图收集在锁外执行。
    fn collect_stats(dataset: &D) -> Arc<rena_sparql::optimize::MemStatsProvider> {
        let g = dataset.default_graph().expect("default graph");
        // 批 BJ 快路径：raw_stats（TermId 聚合零 decode）优先，缺省回退
        // 解码收集（MemoryDataset 等实现）
        match g.raw_stats() {
            Some(raw) => Arc::new(rena_sparql::optimize::MemStatsProvider::from_raw(raw)),
            None => Arc::new(rena_sparql::optimize::MemStatsProvider::collect(&g)),
        }
    }

    /// 批 BC（ADR-BC3）：缓存探针注入（builder 链式——build_router_full_*
    /// 从 NeurosymMount.cache_probe 透传）
    pub fn with_cache_probe(
        mut self,
        probe: Arc<dyn Fn() -> Vec<(String, u64, u64)> + Send + Sync>,
    ) -> Self {
        self.score_cache_probe = Some(probe);
        self
    }

    /// 批 BI（日志规范 R4）：慢查询阈值注入（builder 链式——0 = 关闭零
    /// 行为差；CLI `--slow-query-ms` 装配点）
    /// 批 CE（P3 #4）：SERVICE 执行器装配（CLI --service-allowed-hosts）
    pub fn with_service_executor(
        mut self,
        executor: Option<Arc<dyn rena_sparql::exec::service::ServiceExecutor>>,
    ) -> Self {
        self.service_executor = executor;
        self
    }

    /// 批 CE Wave 2b（P3 #14）：向量字段声明表装配（CLI --vector-field）
    pub fn with_vector_fields(mut self, fields: Vec<(String, usize)>) -> Self {
        self.vector_fields = fields;
        self
    }

    /// 配置 HNSW 跨查询缓存条数与总内存字节 LRU 上限（#137 §8.B）
    pub fn with_hnsw_cache_limits(mut self, max_entries: usize, max_bytes: usize) -> Self {
        self.hnsw_max_entries = max_entries.max(1);
        self.hnsw_max_bytes = max_bytes.max(1);
        self
    }

    pub fn with_slow_query_ms(mut self, slow_query_ms: u64) -> Self {
        self.slow_query_ms = slow_query_ms;
        self
    }

    /// 批 BJ（ADR-BJ4，工单 R3）：查询资源护栏注入（builder 链式——
    /// 0/0 = 库缺省〔60s / 20M 行〕零行为差；CLI `--max-query-ms` /
    /// `--max-query-records` 装配点）
    pub fn with_query_limits(mut self, max_query_ms: u64, max_query_records: u64) -> Self {
        self.max_query_ms = max_query_ms;
        self.max_query_records = max_query_records;
        self
    }

    /// 批 BP（复评发现 3）：内存配额注入（MB，0=关）
    pub fn with_query_memory_limit(mut self, max_query_memory_mb: u64) -> Self {
        self.max_query_memory_mb = max_query_memory_mb;
        self
    }

    /// 批 BP：有效行配额——行配额与内存配额（估算口径：MB×1MB/200B 均行宽
    /// 换算）取 min；两者均 0 = 无配额（guard 0=关语义）。均行宽锚 =
    /// ADR-BJ4 映射（20M 行 ≈ 2-4GB）取下界 100B 偏保守？取 200B 中值——
    /// 口径如实：**估算字节**（精确 per-query 字节追踪归远期，分配器层）
    pub fn effective_max_query_records(&self) -> u64 {
        let by_records = self.max_query_records;
        let by_memory = if self.max_query_memory_mb > 0 {
            self.max_query_memory_mb.saturating_mul(1024 * 1024) / ESTIMATED_BYTES_PER_ROW
        } else {
            0
        };
        match (by_records, by_memory) {
            (0, 0) => 0,
            (0, m) => m,
            (r, 0) => r,
            (r, m) => r.min(m),
        }
    }

    /// 批 BJ（ADR-BJ5，工单 R5/R6）：GSP body 上限注入（builder 链式——
    /// None = axum 2MiB 缺省零行为差；CLI `--gsp-max-body-mb` 装配点）
    pub fn with_gsp_body_limit(mut self, limit: Option<usize>) -> Self {
        self.gsp_body_limit = limit;
        self
    }

    /// 批 BV（ADR-BV5）：备份落盘目录注入（builder 链式——None 缺省零
    /// 破坏：备份端点 503；Some 后 POST /$/datasets/{ds}/backup?to=<文件名>
    /// 落此目录；CLI `--backup-dir` 装配点）
    pub fn with_backup_dir(mut self, backup_dir: Option<PathBuf>) -> Self {
        self.registry.set_backup_dir(backup_dir.clone());
        self.backup_dir = backup_dir;
        self
    }

    /// 批 BW（ADR-BW4）：Agent 图粒度权限注入（builder 链式——None 缺省
    /// 零破坏：基线集判定 {ReadMemory, WriteDraft, WriteSession,
    /// SubmitPromote}；Some 后 grants 含该 agentId → 精确集判定 fail-closed。
    /// CLI `--agent-permissions` 装配点）
    pub fn with_agent_perms(
        mut self,
        perms: Option<Arc<rena_oag::permission::AgentPermissions>>,
    ) -> Self {
        self.agent_perms = perms;
        self
    }

    /// 批 BX2（ADR-BX2-6-6）：MCP Host 校验白名单注入（builder 链式——
    /// 空 Vec 缺省 = SDK loopback-only 零破坏；非空 = 整表替换缺省集
    /// 〔loopback 仍需访问请显式列入〕。CLI `--mcp-allowed-hosts` 装配点）
    pub fn with_mcp_allowed_hosts(mut self, hosts: Vec<String>) -> Self {
        self.mcp_allowed_hosts = Arc::new(hosts);
        self
    }

    /// 批 BB（ADR-BB2）：写路径版本 touch（统计缓存失效）——update/GSP/
    /// bulk-insert/action 写成功后调用
    pub fn touch_data_version(&self) {
        self.data_version
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 批 AA（ADR-AA2）：带动态建库装配（工厂 + 动态建库 union 缺省）——
    /// 既有 with_options 签名零破坏（缺省 None/false 委托）
    pub fn with_admin(
        datasets: HashMap<String, D>,
        load_roots: Vec<PathBuf>,
        union_default_graphs: HashSet<String>,
        dataset_factory: Option<DatasetFactory<D>>,
        dynamic_union_default: bool,
        auth: Option<Arc<dyn crate::auth::AuthPolicy>>,
    ) -> Self {
        let mut st = Self::with_options(datasets, load_roots, union_default_graphs);
        let reg_factory: Option<RegistryDatasetFactory<D>> = dataset_factory.as_ref().map(|f| {
            let f = Arc::clone(f);
            Arc::new(move |db_type: &str, name: &str| f(db_type, name).map(Arc::new))
                as RegistryDatasetFactory<D>
        });
        st.registry.set_factory(reg_factory);
        st.registry.set_dynamic_union_default(dynamic_union_default);
        st.dataset_factory = dataset_factory;
        st.dynamic_union_default = dynamic_union_default;
        st.auth = auth;
        st
    }

    /// 批 BU（ADR-BU6）：配置集群注入面（builder 链式——None 缺省零破坏）
    pub fn with_cluster(
        mut self,
        cluster: Option<Arc<dyn crate::cluster_http::ClusterMessageSink>>,
    ) -> Self {
        self.cluster = cluster;
        self
    }

    /// 批 AC（ADR-AC1）：配置 dataset 数量配额（builder 链式——既有装配零破坏）
    pub fn with_max_datasets(mut self, max: Option<usize>) -> Self {
        self.registry.set_max_datasets(max);
        self.max_datasets = max;
        self
    }

    /// 批 AI（ADR-AI2）：配置 dataset 级 ACL 策略（builder 链式——None 缺省
    /// 零破坏；装配后 ACL 层在 auth 之内生效）
    pub fn with_acl(mut self, acl: Option<Arc<dyn crate::auth::AclPolicy>>) -> Self {
        self.acl = acl;
        self
    }

    /// 批 AL（ADR-AL1）：配置速率限制策略（builder 链式——None 缺省零
    /// 破坏；装配后 ip 层在 auth 之外、user 层在 auth 之内生效）
    pub fn with_rate_limit(
        mut self,
        rate_limit: Option<Arc<dyn crate::rate_limit::RateLimitPolicy>>,
    ) -> Self {
        self.rate_limit = rate_limit;
        self
    }

    /// 批 AO（ADR-AO1）：配置 action 挂载面（builder 链式——None 缺省零
    /// 破坏：action 端点 404；Some 后 POST 提交/GET 列表可用，bulk-insert
    /// 端点不受本字段门控）
    pub fn with_actions(mut self, action: Option<Arc<crate::action_http::ActionMount>>) -> Self {
        self.action = action;
        self
    }

    /// 批 AP（ADR-AP2）：配置 OAG tools 挂载面（builder 链式——None 缺省
    /// 零破坏：tools 端点 404；Some 后 GET 发现/POST 调用可用）
    pub fn with_oag_tools(
        mut self,
        oag_tools: Option<Arc<crate::oag_tools_http::OagToolsMount>>,
    ) -> Self {
        self.oag_tools = oag_tools;
        self
    }

    /// 批 AQ（ADR-AQ3）：配置 rena:score 神经打分解析器注入面（builder
    /// 链式——None 缺省零破坏：rena:score 查询 fail-closed 400；Some 后
    /// ScoreScan 算子经 ExecConfig.score_registry 消费注入句柄）。
    /// 批 AR（ADR-AR3）注记：生产装配走 with_neurosym（mount 携带同源
    /// 解析器——显式 with_score_registry 后调可覆盖，builder last-wins）
    pub fn with_score_registry(
        mut self,
        score_registry: Option<Arc<rena_sparql::exec::physical::ScoreResolver>>,
    ) -> Self {
        self.score_registry = score_registry;
        self
    }

    /// 批 AR（ADR-AR2）：配置 neurosym 挂载面（builder 链式——None 缺省
    /// 零破坏：GET /$/neurosym/models 404；Some 后管理端点只读发现可用）。
    /// score 注入同步物化：mount.score_registry 直传 score_registry 字段
    ///（查询面单源——显式 with_score_registry 后调可覆盖，last-wins）
    /// 批 AV（ADR-AV1）：推理装配（reasoner = None 禁用零破坏；Some 后
    /// update 写路径接物化 hook + explain 端点可用——侧表随 AppState 持有）
    pub fn with_reasoner(mut self, reasoner: Option<ReasonerConfig>) -> Self {
        self.reasoner = reasoner;
        self
    }

    pub fn with_neurosym(
        mut self,
        mount: Option<Arc<crate::neurosym_http::NeurosymMount>>,
    ) -> Self {
        if let Some(m) = &mount {
            if let Some(sr) = &m.score_registry {
                self.score_registry = Some(Arc::clone(sr));
            }
            if let Some(probe) = &m.cache_probe {
                self.score_cache_probe = Some(Arc::clone(probe));
            }
        }
        self.neurosym = mount;
        self
    }

    /// 批 AK（ADR-AK3）：HNSW 缓存键（数据集名, 图键, 维度）——图键：默认图
    /// = `"\u{0}default"` 哨兵（不可与 IRI 冲突——IRI 不含 U+0000），命名图
    /// = IRI 串。pub = 测试/运维观测面（缓存条目检查）
    /// 批 CE Wave 2b（P3 #14）：键升四元组（ds, 图, 字段, 维度）——复合
    /// 向量键 FieldId 维（缺省字段 rena:embedding 与 v1 键零碰撞：字段段恒
    /// 非空 IRI，旧三元组键不再产生）
    pub fn hnsw_cache_key(
        ds: &str,
        graph: &GraphName,
        field: &str,
        dim: usize,
    ) -> (String, String, String, usize) {
        let gk = match graph {
            GraphName::Default => "\u{0}default".to_string(),
            GraphName::Named(n) | GraphName::DefaultSource(n) => n.0.clone(),
            // 图变量/枚举上下文不入缓存（算子空结果路径，解析器不会被调用
            // ——防御性空键）
            GraphName::Variable(_) | GraphName::Enumerate { .. } => String::new(),
        };
        (ds.to_string(), gk, field.to_string(), dim)
    }

    /// 批 AK（ADR-AK3）：HNSW 注入缓存解析——rena:knn_ann 算子经
    /// ExecConfig.embedding_index 闭包到达此（(图, 维度) → 共享索引）：
    /// 世代（该图 rena:embedding 三元组计数）匹配 → 缓存直引（零拷贝）；
    /// 不匹配 → 按当前快照重建回填（建库单源 = rena-sparql
    /// build_hnsw_over_graph_content，与算子内建路径同迭代序——SPQ-200
    /// 对拍锚）。None = 数据集不可达/图上下文不适用（算子回退内建路径）。
    /// 锁序：datasets 读锁取 Graph 视图（owned，即刻释放）→ hnsw_cache 锁
    /// （重建在锁内串行——同 key 并发不重复建图）
    pub fn resolve_hnsw(
        &self,
        ds: &str,
        graph: &GraphName,
        field: &str,
        dim: usize,
    ) -> Option<Arc<HnswIndex<Term>>> {
        if field != rena_storage::hnsw::RENA_EMBEDDING {
            match self.vector_fields.iter().find(|(iri, _)| iri == field) {
                Some((_, d)) if *d == dim => {}
                Some((_, d)) => {
                    tracing::warn!(
                        field = field,
                        declared_dim = *d,
                        query_dim = dim,
                        "向量字段维度不符——回退查询期内建路径"
                    );
                    return None;
                }
                None => {
                    tracing::warn!(
                        field = field,
                        "向量字段未声明（--vector-field）——回退查询期内建路径"
                    );
                    return None;
                }
            }
        }
        if matches!(graph, GraphName::Variable(_) | GraphName::Enumerate { .. }) {
            return None;
        }
        let dataset = self.scoped_dataset_arc(ds).ok()??;
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let g = dataset.default_graph().ok()?;
        let key = Self::hnsw_cache_key(ds, graph, field, dim);
        let graph_txid = g.snapshot_txid();

        // Phase 1: check fast hit (SnapshotTxid or external whitebox override).
        enum FastState {
            Miss,
            ExternalDecoy(Arc<HnswIndex<Term>>),
        }
        let fast_state = {
            let cache = self.hnsw_cache.lock().ok()?;
            let mut meta = self.hnsw_meta.lock().ok()?;
            match cache.get(&key) {
                Some(cached_arc) => match meta.entries.get(&key) {
                    Some(me)
                        if me.dataset_ptr == dataset_ptr
                            && Arc::ptr_eq(cached_arc, &me.index_arc) =>
                    {
                        if let (HnswCacheIdentity::SnapshotTxid(cached_txid), Some(cur_txid)) =
                            (&me.identity, graph_txid)
                        {
                            if *cached_txid == cur_txid {
                                let arc = Arc::clone(cached_arc);
                                meta.touch(&key);
                                return Some(arc);
                            }
                        }
                        FastState::Miss
                    }
                    _ => FastState::ExternalDecoy(Arc::clone(cached_arc)),
                },
                None => FastState::Miss,
            }
        };

        if let FastState::ExternalDecoy(decoy_arc) = &fast_state {
            let gen = hnsw_generation(&g, graph, field)?;
            if decoy_arc.generation() == gen {
                return Some(Arc::clone(decoy_arc));
            }
        }

        // Phase 2: scan current embedding quads outside cache locks.
        let emb = NamedNode::new(field);
        let quads: Vec<Quad> = match graph {
            GraphName::Default => g.quads(None, Some(&emb), None).collect(),
            GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
                g.quads_in_graph(gn, None, Some(&emb), None).collect()
            }
            GraphName::Variable(_) | GraphName::Enumerate { .. } => return None,
        };
        let current_count = quads.len() as u64;
        let new_identity = match graph_txid {
            Some(txid) => HnswCacheIdentity::SnapshotTxid(txid),
            None => HnswCacheIdentity::ExactQuads(Arc::new(quads.iter().cloned().collect())),
        };
        let mut raw_pts: Vec<HnswPointKey> = Vec::with_capacity(quads.len());
        for q in &quads {
            if let Term::Literal(l) = &q.o {
                raw_pts.push(HnswPointKey {
                    term: q.s.clone(),
                    lex_hash: lex_hash64(&l.lexical),
                    lex: Arc::from(l.lexical.as_str()),
                });
            }
        }

        // Phase 3: check exact match or incremental delta candidate under lock (deferring float parsing to added entries).
        enum PlanAction {
            Reuse(Arc<HnswIndex<Term>>),
            Incremental {
                base_arc: Arc<HnswIndex<Term>>,
                base_point_ids: HashMap<HnswPointKey, Vec<usize>>,
                removed_ids: Vec<usize>,
                added_candidates: Vec<HnswPointKey>,
            },
            FullRebuild,
        }

        let plan = if matches!(fast_state, FastState::ExternalDecoy(_)) {
            PlanAction::FullRebuild
        } else {
            let cache = self.hnsw_cache.lock().ok()?;
            let mut meta = self.hnsw_meta.lock().ok()?;
            match (cache.get(&key), meta.entries.get_mut(&key)) {
                (Some(cached_arc), Some(me))
                    if me.dataset_ptr == dataset_ptr && Arc::ptr_eq(cached_arc, &me.index_arc) =>
                {
                    if me.identity == new_identity {
                        let arc = Arc::clone(cached_arc);
                        meta.touch(&key);
                        return Some(arc);
                    }
                    // Compute exact multiset diff between `me.point_ids` and `raw_pts` without re-parsing unchanged vectors.
                    let mut remaining_counts: HashMap<HnswPointKey, usize> =
                        HashMap::with_capacity(me.point_ids.len());
                    for (k, ids) in &me.point_ids {
                        remaining_counts.insert(k.clone(), ids.len());
                    }
                    let mut added_candidates: Vec<HnswPointKey> = Vec::new();
                    let mut cur_needed: HashMap<HnswPointKey, usize> =
                        HashMap::with_capacity(raw_pts.len());
                    for pk in &raw_pts {
                        *cur_needed.entry(pk.clone()).or_insert(0) += 1;
                        if let Some(rem) = remaining_counts.get_mut(pk) {
                            if *rem > 0 {
                                *rem -= 1;
                                continue;
                            }
                        }
                        added_candidates.push(pk.clone());
                    }
                    let mut removed_ids = Vec::new();
                    for (k, ids) in &me.point_ids {
                        let keep = cur_needed.get(k).copied().unwrap_or(0);
                        if ids.len() > keep {
                            removed_ids.extend_from_slice(&ids[..ids.len() - keep]);
                        }
                    }

                    if removed_ids.is_empty()
                        && added_candidates.is_empty()
                        && cached_arc.generation() == current_count
                    {
                        me.identity = new_identity.clone();
                        let arc = Arc::clone(cached_arc);
                        meta.touch(&key);
                        PlanAction::Reuse(arc)
                    } else {
                        let live_before = me.live_count;
                        let changed = removed_ids.len() + added_candidates.len();
                        let total_after = cached_arc.len() + added_candidates.len();
                        let deleted_after = cached_arc.deleted_len() + removed_ids.len();
                        if live_before > 0
                            && changed.saturating_mul(2) < live_before
                            && deleted_after.saturating_mul(4) <= total_after
                        {
                            PlanAction::Incremental {
                                base_arc: Arc::clone(cached_arc),
                                base_point_ids: me.point_ids.clone(),
                                removed_ids,
                                added_candidates,
                            }
                        } else {
                            PlanAction::FullRebuild
                        }
                    }
                }
                _ => PlanAction::FullRebuild,
            }
        };

        let (built_arc, point_ids, live_count) = match plan {
            PlanAction::Reuse(arc) => return Some(arc),
            PlanAction::Incremental {
                base_arc,
                mut base_point_ids,
                removed_ids,
                added_candidates,
            } => {
                let mut idx = base_arc.clone_index();
                let removed_set: HashSet<usize> = removed_ids.iter().copied().collect();
                for id in &removed_ids {
                    idx.delete(*id);
                }
                base_point_ids.retain(|_, ids| {
                    ids.retain(|id| !removed_set.contains(id));
                    !ids.is_empty()
                });
                for pk in added_candidates {
                    if let Some(v) = parse_embedding_vector(&pk.lex) {
                        if v.len() == dim {
                            let id = idx.len();
                            idx.insert(v, pk.term.clone());
                            base_point_ids.entry(pk).or_default().push(id);
                        }
                    }
                }
                idx.set_generation(current_count);
                let live = idx.live_len();
                (Arc::new(idx), base_point_ids, live)
            }
            PlanAction::FullRebuild => {
                let mut idx = HnswIndex::new(HnswParams::default());
                let mut pid_map: HashMap<HnswPointKey, Vec<usize>> =
                    HashMap::with_capacity(raw_pts.len());
                for pk in raw_pts {
                    if let Some(v) = parse_embedding_vector(&pk.lex) {
                        if v.len() == dim {
                            let id = idx.len();
                            idx.insert(v, pk.term.clone());
                            pid_map.entry(pk).or_default().push(id);
                        }
                    }
                }
                idx.set_generation(current_count);
                let live = idx.live_len();
                (Arc::new(idx), pid_map, live)
            }
        };

        let est_bytes = built_arc.estimated_bytes();
        let datasets = self.datasets.read().ok()?;
        if datasets
            .get(ds)
            .is_some_and(|current| Arc::ptr_eq(current, &dataset))
        {
            let mut cache = self.hnsw_cache.lock().ok()?;
            let mut meta = self.hnsw_meta.lock().ok()?;
            cache.insert(key.clone(), Arc::clone(&built_arc));
            meta.entries.insert(
                key.clone(),
                HnswMetaEntry {
                    dataset_ptr,
                    identity: new_identity,
                    index_arc: Arc::clone(&built_arc),
                    point_ids,
                    live_count,
                    estimated_bytes: est_bytes,
                },
            );
            meta.touch(&key);
            while (meta.entries.len() > self.hnsw_max_entries
                || meta.total_bytes() > self.hnsw_max_bytes)
                && meta.lru.len() > 1
            {
                let Some(evict_key) = meta.lru.pop_front() else {
                    break;
                };
                if evict_key == key {
                    meta.lru.push_back(evict_key);
                    break;
                }
                meta.entries.remove(&evict_key);
                cache.remove(&evict_key);
            }
        }
        Some(built_arc)
    }

    /// 批 BS（ADR-BS3）：EC 缓存键（数据集名, 图键）——图键：默认图 =
    /// `"\u{0}default"` 哨兵（HNSW 同型，不可与 IRI 冲突），命名图 = IRI 串。
    /// 图变量/枚举上下文不入缓存面（消费方恒 Default/Named）
    pub fn ec_cache_key(ds: &str, graph: &GraphName) -> (String, String) {
        let gk = match graph {
            GraphName::Default => "\u{0}default".to_string(),
            GraphName::Named(n) | GraphName::DefaultSource(n) => n.0.clone(),
            GraphName::Variable(_) | GraphName::Enumerate { .. } => String::new(),
        };
        (ds.to_string(), gk)
    }

    /// 批 BS（ADR-BS3）：EC 索引解析——rena:holdsAt/happenedBefore/intervalOverlap
    /// 三函数与 /ec/intervals 端点共用。有 `snapshot_txid` 的 Graph 先以图视图
    /// 自身坐标查缓存，命中时零 quad 扫描；miss 才从同一个 Graph 快照收集并
    /// 构建。无快照坐标时收集完整 quad 集作精确判等，不以 64 位哈希承担
    /// correctness。构建全在缓存锁外，发布前 double-check；数据病态仍 fail-closed。
    pub fn resolve_ec(
        &self,
        ds: &str,
        graph: &GraphName,
    ) -> Result<Arc<rena_owl::ec::EventCalculus>, rena_owl::error::ReasonerError> {
        if matches!(graph, GraphName::Variable(_) | GraphName::Enumerate { .. }) {
            return Err(rena_owl::error::ReasonerError::Unsupported(
                "EC 面不支持图变量/枚举上下文".to_string(),
            ));
        }
        let dataset = self
            .scoped_dataset_arc(ds)
            .map_err(rena_owl::error::ReasonerError::Storage)?
            .ok_or_else(|| {
                rena_owl::error::ReasonerError::Storage(format!("dataset 不存在: {ds}"))
            })?;
        let graph_view = dataset
            .default_graph()
            .map_err(|e| rena_owl::error::ReasonerError::Storage(e.to_string()))?;
        let dataset_ptr = Arc::as_ptr(&dataset) as usize;
        let dataset_uid = self.dataset_uid_for(ds, &dataset);
        let key = Self::ec_cache_key(ds, graph);

        let snapshot_txid = graph_view.snapshot_txid();
        if let Some(txid) = snapshot_txid {
            let identity = EcCacheIdentity::SnapshotTxid(txid);
            if let Some(hit) = self.cached_ec(&key, dataset_ptr, dataset_uid, &identity)? {
                return Ok(hit);
            }
            let quads = collect_ec_quads(&graph_view, graph);
            return self.publish_ec(ds, &dataset, dataset_uid, key, identity, &quads);
        }

        let quads = collect_ec_quads(&graph_view, graph);
        let identity = EcCacheIdentity::ExactQuads(Arc::new(quads.iter().cloned().collect()));
        if let Some(hit) = self.cached_ec(&key, dataset_ptr, dataset_uid, &identity)? {
            return Ok(hit);
        }
        self.publish_ec(ds, &dataset, dataset_uid, key, identity, &quads)
    }

    fn cached_ec(
        &self,
        key: &(String, String),
        dataset_ptr: usize,
        dataset_uid: u64,
        identity: &EcCacheIdentity,
    ) -> Result<Option<Arc<rena_owl::ec::EventCalculus>>, rena_owl::error::ReasonerError> {
        let hit = {
            let cache = self
                .ec_cache
                .lock()
                .map_err(|_| rena_owl::error::ReasonerError::Storage("ec_cache 锁中毒".into()))?;
            cache
                .get(key)
                .filter(|entry| {
                    entry.dataset_ptr == dataset_ptr
                        && entry.dataset_uid == dataset_uid
                        && entry.identity == *identity
                })
                .map(|entry| Arc::clone(&entry.index))
        };
        if hit.is_some() {
            self.aux_cache_budget
                .touch(&crate::aux_cache::AuxCacheKey::Ec(
                    key.0.clone(),
                    key.1.clone(),
                ));
        }
        Ok(hit)
    }

    fn publish_ec(
        &self,
        ds: &str,
        dataset: &Arc<D>,
        dataset_uid: u64,
        key: (String, String),
        identity: EcCacheIdentity,
        quads: &[Quad],
    ) -> Result<Arc<rena_owl::ec::EventCalculus>, rena_owl::error::ReasonerError> {
        let dataset_ptr = Arc::as_ptr(dataset) as usize;
        // 收集期间同 key 可能已由并发请求填充；构建前再查一次，避免常见竞态
        // 下重复重构。极窄的双 miss 竞态由下方发布锁内第三次检查收敛为同一 Arc。
        if let Some(hit) = self.cached_ec(&key, dataset_ptr, dataset_uid, &identity)? {
            return Ok(hit);
        }
        let built = Arc::new(rena_owl::ec::EventCalculus::from_quads(quads)?);
        let quad_bytes: usize = quads
            .iter()
            .map(crate::aux_cache::estimate_quad_bytes)
            .sum();
        let est_bytes = match &identity {
            EcCacheIdentity::ExactQuads(_) => quad_bytes
                .saturating_add(quads.len().saturating_mul(128))
                .saturating_add(256),
            EcCacheIdentity::SnapshotTxid(_) => (quad_bytes / 2)
                .saturating_add(quads.len().saturating_mul(128))
                .saturating_add(256),
        };
        let aux_key = crate::aux_cache::AuxCacheKey::Ec(key.0.clone(), key.1.clone());

        enum EcOutcome {
            Inserted(Vec<(crate::aux_cache::AuxCacheKey, u64)>),
            ReturnExisting(Arc<rena_owl::ec::EventCalculus>),
            Noop,
        }
        let outcome = {
            let datasets = self
                .datasets
                .read()
                .map_err(|_| rena_owl::error::ReasonerError::Storage("datasets 锁中毒".into()))?;
            let is_current = datasets
                .get(ds)
                .is_some_and(|current| Arc::ptr_eq(current, dataset))
                && self.peek_dataset_uid(ds, dataset_ptr) == Some(dataset_uid);
            if !is_current {
                EcOutcome::Noop
            } else {
                let mut cache = self.ec_cache.lock().map_err(|_| {
                    rena_owl::error::ReasonerError::Storage("ec_cache 锁中毒".into())
                })?;
                let existing_action = cache.get(&key).and_then(|entry| {
                    if entry.dataset_uid == dataset_uid && entry.dataset_ptr == dataset_ptr {
                        if entry.identity == identity {
                            Some(EcOutcome::ReturnExisting(Arc::clone(&entry.index)))
                        } else if matches!(
                            (&entry.identity, &identity),
                            (
                                EcCacheIdentity::SnapshotTxid(cached),
                                EcCacheIdentity::SnapshotTxid(built_txid)
                            ) if cached > built_txid
                        ) {
                            Some(EcOutcome::Noop)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                });
                if let Some(action) = existing_action {
                    action
                } else {
                    match self
                        .aux_cache_budget
                        .admit_with_seq(aux_key.clone(), est_bytes)
                    {
                        crate::aux_cache::AdmitOutcome::OversizedBypass { stale_victim } => {
                            if let Some((_, vseq)) = stale_victim {
                                if cache.get(&key).is_some_and(|e| e.budget_seq == vseq) {
                                    cache.remove(&key);
                                }
                            }
                            EcOutcome::Noop
                        }
                        crate::aux_cache::AdmitOutcome::Admitted { seq, victims } => {
                            cache.insert(
                                key,
                                EcCacheEntry {
                                    dataset_ptr,
                                    dataset_uid,
                                    budget_seq: seq,
                                    identity,
                                    index: Arc::clone(&built),
                                },
                            );
                            EcOutcome::Inserted(victims)
                        }
                    }
                }
            }
        };

        match outcome {
            EcOutcome::Inserted(victims) => {
                if !victims.is_empty() {
                    self.evict_aux_victims_seq(&victims);
                }
                Ok(built)
            }
            EcOutcome::ReturnExisting(existing) => {
                self.aux_cache_budget.touch(&aux_key);
                Ok(existing)
            }
            EcOutcome::Noop => Ok(built),
        }
    }
}

fn collect_ec_quads<G: Graph>(graph_view: &G, graph: &GraphName) -> Vec<Quad> {
    match graph {
        GraphName::Default => graph_view.quads(None, None, None).collect(),
        GraphName::Named(name) | GraphName::DefaultSource(name) => {
            graph_view.quads_in_graph(name, None, None, None).collect()
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => unreachable!(),
    }
}

/// 批 AK（ADR-AK3）：图世代 = 该图 rena:embedding 三元组计数（写路径零
/// 失效开销的惰性对齐基准；图变量/枚举上下文 = None——不入缓存面）
fn hnsw_generation<G: rena_storage::Graph>(g: &G, graph: &GraphName, field: &str) -> Option<u64> {
    // 批 CE Wave 2b（P3 #14）：世代按字段分桶（谓语计数键 = 字段 IRI）
    let emb = NamedNode::new(field);
    Some(match graph {
        GraphName::Default => g.quads(None, Some(&emb), None).count() as u64,
        GraphName::Named(gn) | GraphName::DefaultSource(gn) => {
            g.quads_in_graph(gn, None, Some(&emb), None).count() as u64
        }
        GraphName::Variable(_) | GraphName::Enumerate { .. } => return None,
    })
}

impl<D: Dataset> AppState<D> {
    pub(crate) fn dataset_uid_for_ptr(&self, ds: &str, ptr: usize) -> u64 {
        if let Ok(map) = self.dataset_uids.read() {
            if let Some(&(p, uid)) = map.get(ds) {
                if p == ptr {
                    return uid;
                }
            }
        }
        let mut map = self.dataset_uids.write().expect("dataset_uids lock");
        if let Some(&(p, uid)) = map.get(ds) {
            if p == ptr {
                return uid;
            }
        }
        let uid = self
            .next_dataset_uid
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            .max(1);
        map.insert(ds.to_string(), (ptr, uid));
        uid
    }

    pub(crate) fn peek_dataset_uid(&self, ds: &str, ptr: usize) -> Option<u64> {
        self.dataset_uids
            .read()
            .ok()
            .and_then(|map| map.get(ds).and_then(|&(p, uid)| (p == ptr).then_some(uid)))
    }

    /// 五表物理驱逐（在 `AuxCacheBudget` 叶锁释放后执行，严守无锁嵌套与 `budget_seq` 一致性核对）
    pub(crate) fn evict_aux_victims_seq(&self, victims: &[(crate::aux_cache::AuxCacheKey, u64)]) {
        for (v, victim_seq) in victims {
            match v {
                crate::aux_cache::AuxCacheKey::Ec(ds, g) => {
                    if let Ok(mut c) = self.ec_cache.lock() {
                        let k = (ds.clone(), g.clone());
                        if c.get(&k).is_some_and(|e| e.budget_seq == *victim_seq) {
                            c.remove(&k);
                        }
                    }
                }
                crate::aux_cache::AuxCacheKey::Stats(ds) => {
                    if let Ok(mut c) = self.stats_cache.write() {
                        if c.get(ds).is_some_and(|e| e.budget_seq == *victim_seq) {
                            c.remove(ds);
                        }
                    }
                }
                crate::aux_cache::AuxCacheKey::Srl(ds, id) => {
                    if let Ok(mut c) = self.srl_rulesets_cache.write() {
                        let k = (ds.clone(), id.clone());
                        if c.get(&k).is_some_and(|e| e.budget_seq == *victim_seq) {
                            c.remove(&k);
                        }
                    }
                }
                crate::aux_cache::AuxCacheKey::Shacl(ds, shapes_iri) => {
                    if let Ok(mut c) = self.shacl_incremental_cache.write() {
                        let k = (ds.clone(), shapes_iri.clone());
                        if c.get(&k).is_some_and(|e| e.budget_seq == *victim_seq) {
                            c.remove(&k);
                        }
                    }
                }
                crate::aux_cache::AuxCacheKey::HotReasoner(ds) => {
                    if let Ok(mut c) = self.hot_reasoner_cache.write() {
                        if c.get(ds).is_some_and(|e| e.budget_seq == *victim_seq) {
                            c.remove(ds);
                        }
                    }
                }
            }
        }
    }

    /// Issue #152：发布热态 OWL 推理快照至 `hot_reasoner_cache`（纳入 `AuxCacheBudget`）
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_hot_reasoner(
        &self,
        ds: &str,
        dataset: &D,
        expected_uid: u64,
        committed_version: Option<u64>,
        config: ReasonerConfig,
        derived_state: Arc<rena_owl::materialization::CompactDerivedState>,
        hot_id_facts: Arc<rena_owl::id_fact_store::HotIdFacts>,
    ) -> Result<bool, String> {
        let Some(new_ver) = committed_version else {
            return Ok(false);
        };
        let dataset_ptr = dataset as *const D as usize;
        let est_bytes = hot_id_facts
            .estimated_bytes()
            .saturating_add(derived_state.len().saturating_mul(160))
            .saturating_add(512);
        let aux_key = crate::aux_cache::AuxCacheKey::HotReasoner(ds.to_string());
        let mut inserted = false;
        let mut victims_to_evict = Vec::new();
        {
            let datasets = self
                .datasets
                .read()
                .map_err(|_| "dataset registry lock poisoned".to_string())?;
            let is_current = datasets
                .get(ds)
                .is_some_and(|cur| std::ptr::eq(cur.as_ref(), dataset))
                && self.peek_dataset_uid(ds, dataset_ptr) == Some(expected_uid);
            if is_current {
                let mut cache = self
                    .hot_reasoner_cache
                    .write()
                    .map_err(|_| "hot reasoner cache lock poisoned".to_string())?;
                let has_newer = cache.get(ds).is_some_and(|e| {
                    e.dataset_uid == expected_uid
                        && e.committed_version.is_some_and(|cv| cv > new_ver)
                });
                if !has_newer {
                    match self.aux_cache_budget.admit_with_seq(aux_key, est_bytes) {
                        crate::aux_cache::AdmitOutcome::OversizedBypass { stale_victim } => {
                            if let Some((_, vseq)) = stale_victim {
                                if cache.get(ds).is_some_and(|e| e.budget_seq == vseq) {
                                    cache.remove(ds);
                                }
                            }
                        }
                        crate::aux_cache::AdmitOutcome::Admitted { seq, victims } => {
                            cache.insert(
                                ds.to_string(),
                                HotReasonerCacheEntry {
                                    budget_seq: seq,
                                    dataset_uid: expected_uid,
                                    dataset_ptr,
                                    committed_version: Some(new_ver),
                                    config,
                                    derived_state,
                                    hot_id_facts,
                                },
                            );
                            victims_to_evict = victims;
                            inserted = true;
                        }
                    }
                }
            }
        }
        if !victims_to_evict.is_empty() {
            self.evict_aux_victims_seq(&victims_to_evict);
        }
        Ok(inserted)
    }
}

#[cfg(test)]
mod bp_tests {
    //! 批 BP 单测：字节配额换算（估算口径）。

    use super::*;

    fn st(records: u64, memory_mb: u64) -> AppState<rena_storage::MemoryDataset> {
        AppState::new(HashMap::new(), Vec::new())
            .with_query_limits(0, records)
            .with_query_memory_limit(memory_mb)
    }

    // 覆盖:测试设计批 BP 段 INT-157（换算矩阵：均关/单开/取 min）
    #[test]
    fn bp_effective_max_query_records_matrix() {
        // 双关 = 0（无配额）
        assert_eq!(st(0, 0).effective_max_query_records(), 0);
        // 仅行配额
        assert_eq!(st(1000, 0).effective_max_query_records(), 1000);
        // 仅内存：512MB / 200B = 2,684,354 行（512×1048576/200 向下取整）
        assert_eq!(
            st(0, 512).effective_max_query_records(),
            512u64 * 1024 * 1024 / ESTIMATED_BYTES_PER_ROW
        );
        // 双开取 min：内存 1MB（5,242 行）< 行配额 100 万
        assert_eq!(
            st(1_000_000, 1).effective_max_query_records(),
            1_048_576 / 200
        );
        // 行配额更紧
        assert_eq!(st(100, 1024).effective_max_query_records(), 100);
    }
}
